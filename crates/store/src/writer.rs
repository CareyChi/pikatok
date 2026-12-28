use std::{
    collections::BTreeSet,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, TryRecvError, unbounded};
use jiff::{civil::Date, tz::TimeZone};
use model::{DuplicatePolicy, FileState, PluginPatch, Pricer, UsageRecord, WriteRequest};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{
    StoreError, UsageFile, WAL_SIZE_LIMIT,
    accounts::{delete_account, save_account},
    drop_secondary_indexes, ensure_indexes,
    profiles::{append_switch_log, delete_profile, save_profile},
    quota::{clear_alert, passive_quota, prune_snapshots, quota_result, set_alert},
    rebuild_rollup, reprice_with_state, reset_file, restore_missing_indexes, truncate_wal_busy,
    write::{
        RepriceProgress, UsageBatchItem, purge, reprice_scoped_with_state,
        write_usage_group_with_target,
    },
};

/// 连续写入合并进同一事务的上限：兼顾吞吐与导入期间界面每秒可见新数据。
const MAX_TX_RECORDS: usize = 4_000;
const MAX_TX_BATCHES: usize = 256;
const MAX_TX_WINDOW: Duration = Duration::from_millis(250);
const IDLE_CHECKPOINT_DELAY: Duration = Duration::from_secs(1);

#[cfg(test)]
#[path = "writer_tests.rs"]
mod writer_tests;

struct BulkPragmas {
    cache_size: i64,
    wal_autocheckpoint: i64,
}

impl BulkPragmas {
    // 负数以 KiB 为单位；检查点阈值以页为单位，默认页大小下约为 256 MiB。
    const IMPORT: Self = Self {
        cache_size: -256 * 1024,
        wal_autocheckpoint: 65_536,
    };

    // 常规并发导入期（保留全部二级索引）：64 MiB 页缓存 + 64 MiB 自动检查点，严控内存峰值。
    const STREAMING_IMPORT: Self = Self {
        cache_size: -64 * 1024,
        wal_autocheckpoint: 16_384,
    };

    fn read(connection: &Connection) -> Result<Self, StoreError> {
        Ok(Self {
            cache_size: connection.pragma_query_value(None, "cache_size", |row| row.get(0))?,
            wal_autocheckpoint: connection.pragma_query_value(
                None,
                "wal_autocheckpoint",
                |row| row.get(0),
            )?,
        })
    }

    fn apply(&self, connection: &Connection) -> Result<(), StoreError> {
        connection.pragma_update(None, "cache_size", self.cache_size)?;
        connection.pragma_update(None, "wal_autocheckpoint", self.wal_autocheckpoint)?;
        Ok(())
    }
}

/// 写请求提交或计价函数切换生效后的变更信号。
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangeSignal {
    Usage {
        plugin_id: String,
        days: BTreeSet<Date>,
    },
    /// 展示名已改变，名称独立于计费日期，不刷新日汇总。
    SessionNamesChanged {
        plugin_id: String,
    },
    PricerApplied,
    Repriced,
    RollupRebuilt,
    PluginChanged {
        id: String,
    },
    /// 账户写入或删除提交后的变更信号。
    AccountChanged {
        id: i64,
    },
    QuotaChanged {
        account_id: i64,
    },
    AlertsChanged {
        account_id: i64,
    },
    SnapshotsPruned,
    /// 配置写入或删除提交后的变更信号。
    ProfileChanged {
        id: i64,
    },
    /// 切换记录追加提交后的变更信号。
    SwitchLogged {
        target: String,
    },
    FileReset {
        plugin_id: String,
        stream_id: String,
    },
    /// 清理请求提交后的变更信号，`days` 为被删除请求所在的本地日期，无删除时为空。
    Purged {
        days: BTreeSet<Date>,
    },
}

/// 写线程的请求入口、变更信号及退出句柄。
pub struct WriterHandle {
    pub sender: Sender<WriteRequest>,
    /// 静默更新待提示版本，None 表示删除。
    pub update_notice: Sender<Option<String>>,
    pub signals: Receiver<ChangeSignal>,
    thread: thread::JoinHandle<Result<(), StoreError>>,
}

impl WriterHandle {
    /// 关闭句柄持有的发送端并等待退出。调用方须先丢弃自己的发送端克隆。
    pub fn join(self) -> Result<(), StoreError> {
        drop(self.sender);
        self.thread.join().map_err(|_| StoreError::WriterPanicked)?
    }
}

/// 将已迁移的写连接交给写线程。线程先补齐索引并核对汇总时区，再处理请求。
pub fn spawn_writer(
    mut connection: Connection,
    mut pricer: Pricer,
    tz: TimeZone,
) -> Result<WriterHandle, StoreError> {
    let zone = tz
        .iana_name()
        .ok_or(StoreError::UnnamedTimeZone)?
        .to_owned();
    let (sender, requests) = unbounded();
    let (update_notice, notices) = unbounded::<Option<String>>();
    // 写线程生命周期仍由普通请求通道决定。
    let notice_guard = update_notice.clone();
    let (notifications, signals) = unbounded();
    let thread = thread::Builder::new()
        .name("pikatok-writer".into())
        .spawn(move || {
            restore_missing_indexes(&mut connection)?;
            let stored: Option<String> = connection
                .query_row(
                    "SELECT value FROM app_state WHERE key = 'rollup_tz'",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if stored.as_deref() != Some(zone.as_str()) {
                rebuild_rollup(&mut connection, None, &tz)?;
                let _ = notifications.send(ChangeSignal::RollupRebuilt);
            }

            let _notice_guard = notice_guard;
            let mut original_pragmas = None;
            let mut streaming_pragmas: Option<BulkPragmas> = None;
            let wal_path = database_wal_path(&connection)?;
            // open 的检查点可能遇到读取方，启动时的索引或汇总重建也可能写大日志。
            let mut check_wal = true;
            let mut next_request: Option<WriteRequest> = None;
            let mut transient_target = None;
            loop {
                let first = match next_request.take() {
                    Some(req) => req,
                    None => {
                        let checkpoint = if requests.is_empty()
                            && notices.is_empty()
                            && (streaming_pragmas.is_some()
                                || (check_wal && wal_over_limit(wal_path.as_deref())?))
                        {
                            crossbeam_channel::after(IDLE_CHECKPOINT_DELAY)
                        } else {
                            crossbeam_channel::never()
                        };
                        crossbeam_channel::select_biased! {
                            recv(notices) -> version => {
                                let version = version.expect("写线程持有发送端");
                                crate::write::set_update_notice(&connection, version.as_deref())?;
                                check_wal = true;
                                continue;
                            }
                            recv(requests) -> request => match request {
                                Ok(req) => req,
                                Err(_) => break,
                            },
                            recv(checkpoint) -> _ => {
                                restore_streaming_pragmas(&connection, &mut streaming_pragmas)?;
                                check_wal = wal_over_limit(wal_path.as_deref())?
                                    && truncate_wal_busy(&connection)?;
                                continue;
                            }
                        }
                    }
                };
                check_wal = true;

                if matches!(
                    first,
                    WriteRequest::Usage { .. }
                        | WriteRequest::UsageWithSessionInfo { .. }
                        | WriteRequest::UsageRanked { .. }
                ) {
                    let mut group = Vec::new();
                    let mut total_records = 0usize;
                    let window_start = Instant::now();
                    push_usage_request(first, &mut group, &mut total_records);

                    while group.len() < MAX_TX_BATCHES
                        && total_records < MAX_TX_RECORDS
                        && window_start.elapsed() < MAX_TX_WINDOW
                    {
                        match requests.try_recv() {
                            Ok(
                                req @ (WriteRequest::Usage { .. }
                                | WriteRequest::UsageWithSessionInfo { .. }
                                | WriteRequest::UsageRanked { .. }),
                            ) => {
                                push_usage_request(req, &mut group, &mut total_records);
                            }
                            Ok(other) => {
                                next_request = Some(other);
                                break;
                            }
                            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
                        }
                    }

                    if original_pragmas.is_none()
                        && streaming_pragmas.is_none()
                        && (group.len() >= 2 || total_records >= 500)
                    {
                        let previous = BulkPragmas::read(&connection)?;
                        BulkPragmas::STREAMING_IMPORT.apply(&connection)?;
                        streaming_pragmas = Some(previous);
                    }

                    let bulk_flag = original_pragmas.is_some();
                    let items: Vec<UsageBatchItem<'_>> = group
                        .iter()
                        .map(|(records, file, ranked, infos)| UsageBatchItem {
                            infos,
                            records,
                            file: UsageFile::State(file),
                            bulk: bulk_flag || *ranked,
                            ranked: *ranked,
                        })
                        .collect();
                    let outcomes = write_usage_group_with_target(
                        &mut connection,
                        &items,
                        &pricer,
                        &tz,
                        transient_target.as_deref(),
                    )?;
                    let mut renamed = BTreeSet::new();
                    for outcome in outcomes {
                        if outcome.names_changed {
                            renamed.insert(outcome.plugin_id.clone());
                        }
                        if outcome.stats.affected_days.is_empty() && !outcome.status_changed {
                            continue;
                        }
                        let _ = notifications.send(ChangeSignal::Usage {
                            plugin_id: outcome.plugin_id,
                            days: outcome.stats.affected_days,
                        });
                    }
                    for plugin_id in renamed {
                        let _ = notifications.send(ChangeSignal::SessionNamesChanged { plugin_id });
                    }
                    continue;
                }

                if matches!(first, WriteRequest::ImportFence(_)) {
                    restore_streaming_pragmas(&connection, &mut streaming_pragmas)?;
                }
                if matches!(first, WriteRequest::DropIndexes)
                    && let Some(prev) = streaming_pragmas.take()
                    && original_pragmas.is_none()
                {
                    original_pragmas = Some(prev);
                }

                if let Some(signal) = apply_request(
                    &mut connection,
                    &mut pricer,
                    &tz,
                    first,
                    &mut original_pragmas,
                    &mut transient_target,
                )? {
                    // 观察方关闭信号通道后，写线程仍须处理已入队的请求。
                    let _ = notifications.send(signal);
                }
            }
            restore_streaming_pragmas(&connection, &mut streaming_pragmas)?;
            Ok(())
        })
        .map_err(StoreError::WriterSpawn)?;
    Ok(WriterHandle {
        update_notice,
        sender,
        signals,
        thread,
    })
}

type QueuedUsage = (
    Vec<(UsageRecord, DuplicatePolicy)>,
    FileState,
    bool,
    Vec<model::SessionInfo>,
);

fn push_usage_request(
    request: WriteRequest,
    group: &mut Vec<QueuedUsage>,
    total_records: &mut usize,
) {
    match request {
        WriteRequest::Usage { records, file } => {
            *total_records += records.len();
            group.push((records, file, false, Vec::new()));
        }
        WriteRequest::UsageRanked { records, file } => {
            *total_records += records.len();
            group.push((records, file, true, Vec::new()));
        }
        WriteRequest::UsageWithSessionInfo {
            records,
            file,
            ranked,
            session_info,
        } => {
            *total_records += records.len() + session_info.len();
            group.push((records, file, ranked, session_info));
        }
        _ => unreachable!("只传入用量写请求"),
    }
}

fn restore_streaming_pragmas(
    connection: &Connection,
    streaming_pragmas: &mut Option<BulkPragmas>,
) -> Result<(), StoreError> {
    if let Some(previous) = streaming_pragmas.take() {
        previous.apply(connection)?;
    }
    Ok(())
}

fn database_wal_path(connection: &Connection) -> Result<Option<PathBuf>, StoreError> {
    let mut name = connection.query_row(
        "SELECT file FROM pragma_database_list WHERE name = 'main'",
        [],
        |row| {
            #[cfg(unix)]
            if let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(0)? {
                use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
                return Ok(OsStr::from_bytes(bytes).to_owned());
            }
            row.get::<_, String>(0).map(OsString::from)
        },
    )?;
    if name.is_empty() {
        return Ok(None);
    }
    name.push("-wal");
    Ok(Some(name.into()))
}

fn wal_over_limit(path: Option<&Path>) -> Result<bool, StoreError> {
    let Some(path) = path else { return Ok(false) };
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len() > WAL_SIZE_LIMIT),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn apply_request(
    connection: &mut Connection,
    pricer: &mut Pricer,
    tz: &TimeZone,
    request: WriteRequest,
    original_pragmas: &mut Option<BulkPragmas>,
    transient_target: &mut Option<String>,
) -> Result<Option<ChangeSignal>, StoreError> {
    let signal = match request {
        WriteRequest::Usage { .. }
        | WriteRequest::UsageWithSessionInfo { .. }
        | WriteRequest::UsageRanked { .. } => {
            unreachable!("用量写请求已在主循环批量处理")
        }
        WriteRequest::RequestTiming { timings, file } => {
            let (days, status_changed) =
                crate::request_timing::write_snapshot(connection, &timings, &file, tz)?;
            return Ok(
                (!days.is_empty() || status_changed).then_some(ChangeSignal::Usage {
                    plugin_id: file.plugin_id,
                    days,
                }),
            );
        }
        WriteRequest::BackfillPrompts {
            file_id,
            file_key,
            plugin_id,
            prompts,
        } => {
            return Ok(crate::session_names::backfill_prompts(
                connection, file_id, &plugin_id, &file_key, &prompts,
            )?
            .then_some(ChangeSignal::SessionNamesChanged { plugin_id }));
        }
        WriteRequest::BackfillPromptFailed {
            file_id,
            file_key,
            plugin_id,
            size,
            mtime,
        } => {
            crate::session_names::record_prompt_failure(
                connection, file_id, &plugin_id, &file_key, size, &mtime,
            )?;
            return Ok(None);
        }
        WriteRequest::ResetFile {
            plugin_id,
            stream_id,
            path,
        } => {
            reset_file(connection, &plugin_id, &stream_id, &path, tz)?;
            Ok(ChangeSignal::FileReset {
                plugin_id,
                stream_id,
            })
        }
        WriteRequest::ImportFence(done) => {
            let _ = done.send(());
            return Ok(None);
        }
        WriteRequest::RebuildRollup => {
            rebuild_rollup(connection, None, tz)?;
            Ok(ChangeSignal::RollupRebuilt)
        }
        WriteRequest::DropIndexes => {
            if original_pragmas.is_none() {
                let previous = BulkPragmas::read(connection)?;
                BulkPragmas::IMPORT.apply(connection)?;
                *original_pragmas = Some(previous);
            }
            drop_secondary_indexes(connection)?;
            return Ok(None);
        }
        WriteRequest::EnsureIndexes => {
            ensure_indexes(connection)?;
            if let Some(previous) = original_pragmas.take() {
                previous.apply(connection)?;
            }
            return Ok(None);
        }
        WriteRequest::PluginRegistered { id, installed } => {
            register_plugin(connection, &id, installed)?;
            Ok(ChangeSignal::PluginChanged { id })
        }
        WriteRequest::PluginUsageDiscovered { id } => {
            // 不改变安装标志；即使探测后用户关了插件也不覆盖其选择。
            enable_plugin_from_usage(connection, &id)?;
            // 与前置转发器的 Detection 确认保持一一对应，no-op 也发信号。
            Ok(ChangeSignal::PluginChanged { id })
        }
        WriteRequest::PluginState { id, patch } => {
            patch_plugin(connection, &id, &patch)?;
            Ok(ChangeSignal::PluginChanged { id })
        }
        WriteRequest::SetPricer(next) => {
            *pricer = next;
            *transient_target = None;
            Ok(ChangeSignal::PricerApplied)
        }
        WriteRequest::SetSyncPricer {
            pricer: next,
            target,
        } => {
            *pricer = next;
            *transient_target = Some(target);
            Ok(ChangeSignal::PricerApplied)
        }
        WriteRequest::FinishIdlePricingSync(done) => {
            // 无需重算时，先前所有其他目标的记录已由同步器确认不存在。
            connection.execute("DELETE FROM reprice_ingest", [])?;
            *transient_target = None;
            let _ = done.send(());
            return Ok(None);
        }
        WriteRequest::Reprice { groups, digests } => {
            reprice_with_state(connection, &groups, digests.as_ref(), pricer, tz)?;
            Ok(ChangeSignal::Repriced)
        }
        WriteRequest::RepriceScoped {
            plan,
            groups,
            legacy_before,
            digests,
        } => {
            reprice_scoped_with_state(
                connection,
                &groups,
                &legacy_before,
                RepriceProgress {
                    plan: plan.as_ref(),
                    transient_target: transient_target.as_deref(),
                },
                digests.as_ref(),
                pricer,
                tz,
            )?;
            if digests.is_some() {
                *transient_target = None;
            }
            Ok(ChangeSignal::Repriced)
        }
        WriteRequest::Purge { before } => {
            let days = purge(connection, before, tz)?;
            Ok(ChangeSignal::Purged { days })
        }
        WriteRequest::PassiveQuota { plugin_id, reports } => {
            return Ok(passive_quota(connection, &plugin_id, reports)?
                .map(|account_id| ChangeSignal::QuotaChanged { account_id }));
        }
        WriteRequest::QuotaResult { account_id, result } => {
            return Ok(quota_result(connection, account_id, result)?
                .then_some(ChangeSignal::QuotaChanged { account_id }));
        }
        WriteRequest::QuotaResultForAlert {
            account_id,
            report,
            committed,
        } => {
            let (changed, report) =
                crate::quota::apply_quota_result(connection, account_id, Ok(report))?;
            // 普通无界通道；服务已停止时不等待接收方。
            let _ = committed.send(report);
            return Ok(changed.then_some(ChangeSignal::QuotaChanged { account_id }));
        }
        WriteRequest::AccountSave(account) => {
            let id = save_account(connection, &account)?;
            Ok(ChangeSignal::AccountChanged { id })
        }
        WriteRequest::AccountReorder { order } => {
            crate::accounts::reorder_accounts(connection, &order)?;
            Ok(ChangeSignal::AccountChanged {
                id: order.first().copied().unwrap_or(0),
            })
        }
        WriteRequest::QuotaGroupVisibility {
            account_id,
            group_name,
            visible,
        } => {
            crate::accounts::set_quota_group_visibility(
                connection,
                account_id,
                &group_name,
                visible,
            )?;
            Ok(ChangeSignal::AccountChanged { id: account_id })
        }
        WriteRequest::AccountDelete { id } => {
            delete_account(connection, id)?;
            Ok(ChangeSignal::AccountChanged { id })
        }
        WriteRequest::AlertSet {
            account_id,
            item,
            threshold,
            period,
        } => {
            return Ok(
                set_alert(connection, account_id, &item, &threshold, period)?
                    .then_some(ChangeSignal::AlertsChanged { account_id }),
            );
        }
        WriteRequest::AlertClear {
            account_id,
            item,
            threshold,
            period,
        } => {
            return Ok(
                clear_alert(connection, account_id, &item, &threshold, period)?
                    .then_some(ChangeSignal::AlertsChanged { account_id }),
            );
        }
        WriteRequest::PruneSnapshots { before } => {
            return Ok(
                prune_snapshots(connection, before)?.then_some(ChangeSignal::SnapshotsPruned)
            );
        }
        WriteRequest::ProfileSave(profile) => {
            let id = save_profile(connection, &profile)?;
            Ok(ChangeSignal::ProfileChanged { id })
        }
        WriteRequest::ProfileDelete { id } => {
            delete_profile(connection, id)?;
            Ok(ChangeSignal::ProfileChanged { id })
        }
        WriteRequest::SwitchLog(entry) => {
            append_switch_log(connection, &entry)?;
            Ok(ChangeSignal::SwitchLogged {
                target: entry.target,
            })
        }
    };
    signal.map(Some)
}

/// 在写入时依据最新开关执行转换；检测过程中发生的用户选择不会被旧快照覆盖。
pub fn register_plugin(
    connection: &Connection,
    id: &str,
    installed: Option<bool>,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO plugins(id,enabled,extra_roots,enabled_origin,last_detected)
         VALUES (?1,coalesce(?2,1),'[]','auto',?2)
         ON CONFLICT(id) DO UPDATE SET
           enabled = CASE WHEN last_detected = 0 AND ?2 = 1 THEN 1
                          WHEN enabled_origin = 'auto' THEN ?2 ELSE enabled END,
           last_detected = ?2
         WHERE ?2 IS NOT NULL AND last_detected IS NOT ?2",
        params![id, installed],
    )?;
    Ok(())
}

fn enable_plugin_from_usage(connection: &Connection, id: &str) -> Result<(), StoreError> {
    connection.execute(
        "UPDATE plugins SET enabled=1
         WHERE id=?1 AND enabled=0 AND enabled_origin='auto'
           AND approved_digest IS NULL AND last_detected=0",
        [id],
    )?;
    Ok(())
}

fn patch_plugin(connection: &Connection, id: &str, patch: &PluginPatch) -> Result<(), StoreError> {
    let roots = patch
        .extra_roots
        .as_ref()
        .map(|roots| {
            let roots = roots
                .iter()
                .map(|root| {
                    let path = serde_json::to_value(&root.path)?;
                    Ok(serde_json::json!({"id": root.id, "path": path}))
                })
                .collect::<Result<Vec<_>, serde_json::Error>>()?;
            serde_json::to_string(&roots)
        })
        .transpose()?;
    connection.execute(
        "INSERT INTO plugins
           (id, enabled, approved_digest, extra_roots, usage_digest, dedup_digest, approved_access, enabled_origin)
         VALUES (?1, coalesce(?2, 0), ?3, coalesce(?4, '[]'), ?5, ?6, ?10, CASE WHEN ?2 IS NOT NULL THEN 'user' ELSE 'auto' END)
         ON CONFLICT(id) DO UPDATE SET
           enabled_origin = CASE WHEN ?2 IS NOT NULL THEN 'user' ELSE enabled_origin END,
           enabled = coalesce(?2, enabled),
           approved_digest = CASE WHEN ?7 THEN ?3 ELSE approved_digest END,
           extra_roots = coalesce(?4, extra_roots),
           usage_digest = CASE WHEN ?8 THEN ?5 ELSE usage_digest END,
           dedup_digest = CASE WHEN ?9 THEN ?6 ELSE dedup_digest END,
           approved_access = CASE WHEN ?11 THEN ?10 ELSE approved_access END",
        params![
            id,
            patch.enabled,
            patch.approved_digest.as_ref().and_then(Option::as_deref),
            roots,
            patch.usage_digest.as_ref().and_then(Option::as_deref),
            patch.dedup_digest.as_ref().and_then(Option::as_deref),
            patch.approved_digest.is_some(),
            patch.usage_digest.is_some(),
            patch.dedup_digest.is_some(),
            patch.approved_access.as_ref().and_then(Option::as_deref),
            patch.approved_access.is_some(),
        ],
    )?;
    Ok(())
}
