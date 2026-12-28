//! 额度服务（[dev-core.md](../../../docs/dev-core.md) §6）：自动账户同步、刷新计划、结果落库、
//! 阈值提醒与快照清理。
//!
//! 服务线程持有 [`Accounts`] 与写请求发送端，按到达顺序处理句柄请求和查询结果；查询在另一线程
//! 由 [`QuotaEngine::run_with_refresh_status`] 逐个执行。没有到期刷新与新请求时各线程都阻塞在通道上。

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{SignedDuration, Timestamp};
use model::{
    Account, Currency, DecimalError, QuotaErrorKind, QuotaReport, QuotaWindow, WriteRequest,
};
use plugin::{Environment, LoadedPlugin, PluginStatus};
use quota::{
    AlertRecord, CredentialReader, HttpClient, QuotaCommand, QuotaEngine, QuotaError, QuotaOutcome,
    RefreshIo, ScheduledAccount, SystemClock, SystemCredentialReader, UreqClient, evaluate_alerts,
};
use store::{
    StoreError, open_read_only, query_accounts, query_alert_sent, query_quota_group_visibility,
    query_quota_state,
};

use crate::accounts::{AccountError, AccountForm, Accounts, AutoFailure};
use crate::platform;
use crate::secrets::{SecretStore, SystemSecretStore};
use crate::settings::{self, Settings};

pub(crate) fn quota_group_visible(
    declarations: &[plugin::QuotaGroup],
    overrides: &std::collections::BTreeMap<String, bool>,
    group: Option<&str>,
) -> bool {
    group
        .and_then(|name| declarations.iter().find(|entry| entry.name == name))
        .is_none_or(|entry| {
            overrides
                .get(&entry.name)
                .copied()
                .unwrap_or(entry.default_visible.unwrap_or(true))
        })
}

/// 额度快照的保留期（[data-model.md](../../../docs/data-model.md) `quota_snapshots`）。
const SNAPSHOT_RETENTION: SignedDuration = SignedDuration::from_hours(180 * 24);
const SECS_PER_DAY: i64 = 86_400;

#[derive(Debug, thiserror::Error)]
pub enum QuotaServiceError {
    #[error(transparent)]
    Account(#[from] AccountError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("写线程已关闭")]
    WriterClosed,
    #[error("额度服务已关闭")]
    Closed,
    #[error("无法启动额度线程: {0}")]
    Spawn(#[source] io::Error),
    #[error("额度线程发生 panic")]
    Panicked,
}

/// 不使服务停止的失败。
#[derive(Debug, thiserror::Error)]
pub enum QuotaWarning {
    #[error("同步插件 {} 的自动账户失败：{}", .0.plugin_id, .0.error)]
    AutoAccount(AutoFailure),
    #[error("发送额度提醒通知失败：{0}")]
    Notify(#[source] io::Error),
    #[error("余额提醒阈值无效：{0}")]
    Threshold(#[source] DecimalError),
}

/// 发送一条系统通知：标题、正文。
pub type Notify = Box<dyn FnMut(&str, &str) -> io::Result<()> + Send>;

/// 服务使用的外部访问。
pub struct QuotaIo {
    pub http: Arc<dyn HttpClient>,
    /// 额度引擎按需读取自填密钥。
    pub query_secrets: Arc<dyn quota::SecretStore + Send + Sync>,
    /// 账户保存与删除时写入、删除自填密钥。
    pub account_secrets: Box<dyn SecretStore>,
    pub credentials: Arc<dyn CredentialReader + Send + Sync>,
    pub notify: Notify,
}

impl QuotaIo {
    pub fn system() -> Self {
        Self {
            http: Arc::new(UreqClient),
            query_secrets: Arc::new(SystemSecretStore),
            account_secrets: Box::new(SystemSecretStore),
            credentials: Arc::new(SystemCredentialReader),
            notify: Box::new(platform::send_notification),
        }
    }
}

pub struct QuotaServiceConfig {
    /// 已迁移的数据库文件。
    pub db_path: PathBuf,
    pub writer: Sender<WriteRequest>,
    /// 来自 [`split_account_signals`](crate::accounts::split_account_signals)。
    pub account_changes: Receiver<i64>,
    pub plugins: Vec<LoadedPlugin>,
    pub env: Environment,
    pub settings: Settings,
    pub io: QuotaIo,
    /// 开始查询某账户时在服务线程调用；查询结束以写线程的 `QuotaChanged` 信号为准。
    pub on_started: Box<dyn FnMut(i64) + Send>,
    pub on_attempt: Arc<dyn Fn(Timestamp) + Send + Sync>,
}

struct AttemptLog {
    last: Arc<Mutex<Option<Timestamp>>>,
    on_attempt: Arc<dyn Fn(Timestamp) + Send + Sync>,
}

impl quota::AttemptLog for AttemptLog {
    fn record(&self, at: Timestamp) {
        *self.last.lock().unwrap() = Some(at);
        (self.on_attempt)(at);
    }
}

type AccountJob = Box<dyn FnOnce(&mut Accounts) + Send>;
type TrialDone = Box<dyn FnOnce(Result<QuotaReport, QuotaError>) + Send>;

enum Message {
    Refresh(i64),
    RefreshAll,
    PanelOpened,
    Reload(Vec<LoadedPlugin>),
    Settings {
        quota: settings::Quota,
        alerts: settings::Alerts,
    },
    Accounts(AccountJob),
    Trial {
        plugin_id: String,
        form: AccountForm,
        done: TrialDone,
    },
    Passive {
        plugin_id: String,
        reports: Vec<(Vec<QuotaWindow>, Timestamp)>,
    },
    Outcome(QuotaOutcome),
    Stop,
}

/// 向服务线程发请求；各方法立即返回，可在界面线程调用。不持有写请求发送端。
#[derive(Clone)]
pub struct QuotaControl(Sender<Message>);

impl QuotaControl {
    pub fn refresh(&self, account_id: i64) -> Result<(), QuotaServiceError> {
        self.send(Message::Refresh(account_id))
    }

    pub fn refresh_all(&self) -> Result<(), QuotaServiceError> {
        self.send(Message::RefreshAll)
    }

    pub fn panel_opened(&self) -> Result<(), QuotaServiceError> {
        self.send(Message::PanelOpened)
    }

    pub fn reload_plugins(&self, plugins: Vec<LoadedPlugin>) -> Result<(), QuotaServiceError> {
        self.send(Message::Reload(plugins))
    }

    pub fn apply_settings(&self, settings: &Settings) -> Result<(), QuotaServiceError> {
        self.send(Message::Settings {
            quota: settings.quota.clone(),
            alerts: settings.alerts.clone(),
        })
    }

    /// 在服务线程执行账户操作，完成后按最新账户重新下发刷新计划。
    /// 操作结果由 `job` 自行送回调用方。
    pub fn accounts(
        &self,
        job: impl FnOnce(&mut Accounts) + Send + 'static,
    ) -> Result<(), QuotaServiceError> {
        self.send(Message::Accounts(Box::new(job)))
    }

    /// 异步预览表单对应的额度报告。
    pub fn trial(
        &self,
        plugin_id: String,
        form: AccountForm,
        done: impl FnOnce(Result<QuotaReport, QuotaError>) + Send + 'static,
    ) -> Result<(), QuotaServiceError> {
        self.send(Message::Trial {
            plugin_id,
            form,
            done: Box::new(done),
        })
    }

    /// 提交一批被动额度；服务先确保插件的自动账户存在，再交给写线程。
    pub fn passive_quota(
        &self,
        plugin_id: &str,
        reports: Vec<(Vec<QuotaWindow>, Timestamp)>,
    ) -> Result<(), QuotaServiceError> {
        self.send(Message::Passive {
            plugin_id: plugin_id.to_owned(),
            reports,
        })
    }

    fn send(&self, message: Message) -> Result<(), QuotaServiceError> {
        self.0.send(message).map_err(|_| QuotaServiceError::Closed)
    }
}

pub struct QuotaService {
    pub control: QuotaControl,
    /// 服务线程退出后通道关闭。
    pub warnings: Receiver<QuotaWarning>,
    thread: JoinHandle<Result<(), QuotaServiceError>>,
}

impl QuotaService {
    /// 等进行中的查询完成并落库后退出，释放写请求发送端；须在 `WriterHandle::join` 之前调用。
    /// 之前经 [`QuotaControl`] 发出的请求都会先处理完。
    pub fn stop(self) -> Result<(), QuotaServiceError> {
        // 若线程已经退出，直接取回退出原因。
        let _ = self.control.send(Message::Stop);
        self.thread
            .join()
            .map_err(|_| QuotaServiceError::Panicked)?
    }
}

pub fn spawn_quota_service(config: QuotaServiceConfig) -> Result<QuotaService, QuotaServiceError> {
    spawn_quota_service_with_refresh(config, |_| {})
}

/// 订阅手动刷新批次的开始与结束，包含等待查询的时间。
pub fn spawn_quota_service_with_refresh(
    config: QuotaServiceConfig,
    on_refreshing: impl FnMut(bool) + Send + 'static,
) -> Result<QuotaService, QuotaServiceError> {
    let (sender, messages) = unbounded();
    let (warnings_tx, warnings) = unbounded();
    let accounts = Accounts::new(
        config.db_path.clone(),
        config.writer.clone(),
        config.account_changes,
        config.io.account_secrets,
    )?;
    let worker = Worker {
        db_path: config.db_path,
        writer: config.writer,
        accounts,
        plugins: config.plugins,
        env: config.env,
        default_refresh_secs: config.settings.quota.default_refresh_secs,
        quota_refresh_secs: config.settings.quota.quota_refresh_secs,
        alerts: config.settings.alerts,
        http: config.io.http,
        query_secrets: config.io.query_secrets,
        credentials: config.io.credentials,
        notify: config.io.notify,
        on_started: config.on_started,
        on_refreshing: Box::new(on_refreshing),
        refreshing: false,
        last: Arc::new(Mutex::new(config.settings.quota.last_refresh_at())),
        on_attempt: config.on_attempt,
        messages: sender.clone(),
        warnings: warnings_tx,
        known: Vec::new(),
        sent: HashMap::new(),
        pruned_day: None,
    };
    let thread = thread::Builder::new()
        .name("pikatok-quota".into())
        .spawn(move || worker.run(&messages))
        .map_err(QuotaServiceError::Spawn)?;
    Ok(QuotaService {
        control: QuotaControl(sender),
        warnings,
        thread,
    })
}

/// 运行中的查询线程与结果转发线程。
struct Engine {
    commands: mpsc::Sender<QuotaCommand>,
    query: JoinHandle<()>,
    forward: JoinHandle<()>,
}

impl Engine {
    fn send(&self, command: QuotaCommand) -> Result<(), QuotaServiceError> {
        // 未收到停止请求时查询线程不会自行退出。
        self.commands
            .send(command)
            .map_err(|_| QuotaServiceError::Panicked)
    }

    /// 进行中的查询先完成，其结果在返回前已进入服务队列。
    fn stop(self) -> Result<(), QuotaServiceError> {
        // 发送失败时由 join 取回原因。
        let _ = self.commands.send(QuotaCommand::Stop);
        self.query.join().map_err(|_| QuotaServiceError::Panicked)?;
        self.forward.join().map_err(|_| QuotaServiceError::Panicked)
    }
}

struct Worker {
    db_path: PathBuf,
    writer: Sender<WriteRequest>,
    accounts: Accounts,
    plugins: Vec<LoadedPlugin>,
    env: Environment,
    default_refresh_secs: u64,
    /// 设置中的额度查询间隔，见 [`settings::Quota`]。
    quota_refresh_secs: Option<u32>,
    alerts: settings::Alerts,
    http: Arc<dyn HttpClient>,
    query_secrets: Arc<dyn quota::SecretStore + Send + Sync>,
    credentials: Arc<dyn CredentialReader + Send + Sync>,
    notify: Notify,
    on_started: Box<dyn FnMut(i64) + Send>,
    on_refreshing: Box<dyn FnMut(bool) + Send>,
    refreshing: bool,
    last: Arc<Mutex<Option<Timestamp>>>,
    on_attempt: Arc<dyn Fn(Timestamp) + Send + Sync>,
    messages: Sender<Message>,
    warnings: Sender<QuotaWarning>,
    /// 最近一次下发时的全部账户。
    known: Vec<Account>,
    /// 各账户的已提醒记录：首次判定时读库，之后只在内存中跟随本服务发出的写请求，
    /// 写线程尚未提交时的下一次判定也不会重复通知。账户 id 不复用。
    sent: HashMap<i64, HashSet<AlertRecord>>,
    /// 最近一次清理快照的 UTC 日序号。
    pruned_day: Option<i64>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        if self.refreshing {
            (self.on_refreshing)(false);
        }
    }
}

impl Worker {
    fn run(mut self, messages: &Receiver<Message>) -> Result<(), QuotaServiceError> {
        let mut engine = self.start_engine()?;
        self.sync_auto()?;
        self.configure(&engine)?;
        // 不为清理定时唤醒：启动时与跨日后处理完非试查询请求时执行。
        self.prune_if_due()?;
        loop {
            let Ok(message) = messages.recv() else { break };
            match message {
                Message::Refresh(id) => engine.send(QuotaCommand::Refresh(id))?,
                Message::RefreshAll => {
                    self.sync_auto()?;
                    self.configure(&engine)?;
                    engine.send(QuotaCommand::RefreshAll)?;
                }
                Message::PanelOpened => {
                    self.sync_auto()?;
                    self.configure(&engine)?;
                    engine.send(QuotaCommand::PanelOpened)?;
                }
                Message::Reload(plugins) => {
                    engine.stop()?;
                    self.plugins = plugins;
                    engine = self.start_engine()?;
                    self.sync_auto()?;
                    self.configure(&engine)?;
                }
                Message::Settings { quota, alerts } => {
                    self.default_refresh_secs = quota.default_refresh_secs;
                    self.quota_refresh_secs = quota.quota_refresh_secs;
                    self.alerts = alerts;
                    self.configure(&engine)?;
                }
                Message::Accounts(job) => {
                    job(&mut self.accounts);
                    self.configure(&engine)?;
                }
                Message::Trial {
                    plugin_id,
                    form,
                    done,
                } => {
                    self.trial(&engine, &plugin_id, &form, done)?;
                    continue;
                }
                Message::Passive { plugin_id, reports } => {
                    self.passive(&engine, plugin_id, reports)?;
                }
                Message::Outcome(outcome) => self.outcome(outcome)?,
                Message::Stop => break,
            }
            self.prune_if_due()?;
        }
        engine.stop()?;
        // 停止期间完成的查询仍须落库。
        for message in messages.try_iter() {
            if let Message::Outcome(outcome) = message {
                self.outcome(outcome)?;
            }
        }
        Ok(())
    }

    fn trial(
        &self,
        engine: &Engine,
        plugin_id: &str,
        form: &AccountForm,
        done: TrialDone,
    ) -> Result<(), QuotaServiceError> {
        let result = self
            .plugins
            .iter()
            .find(|plugin| plugin.id == plugin_id && plugin.status == PluginStatus::Enabled)
            .and_then(|plugin| plugin.manifest.as_ref())
            .filter(|manifest| manifest.quota.is_some())
            .ok_or_else(|| QuotaError {
                kind: QuotaErrorKind::BadInput,
                message: crate::tr!("插件没有可用的额度查询"),
            })
            .and_then(|manifest| {
                self.accounts
                    .prepare_trial(manifest, form)
                    .map_err(|error| {
                        let message = match error {
                            AccountError::Store(_) => crate::tr!("无法读取额度账户"),
                            _ => error.to_string(),
                        };
                        QuotaError {
                            kind: QuotaErrorKind::BadInput,
                            message,
                        }
                    })
            });
        match result {
            Ok((account, secrets)) => engine.send(QuotaCommand::Trial {
                account,
                secrets,
                done,
            }),
            Err(error) => {
                done(Err(error));
                Ok(())
            }
        }
    }

    fn start_engine(&self) -> Result<Engine, QuotaServiceError> {
        let engine = QuotaEngine::new(&self.plugins, self.env.clone())
            .with_commands(Arc::new(quota::SystemCommand))
            .with_attempt_log(
                *self.last.lock().unwrap(),
                Arc::new(AttemptLog {
                    last: Arc::clone(&self.last),
                    on_attempt: Arc::clone(&self.on_attempt),
                }),
            );
        let (commands, command_queue) = mpsc::channel();
        let (outcome_sender, outcomes) = mpsc::channel();
        let messages = self.messages.clone();
        let forward = thread::Builder::new()
            .name("pikatok-quota-outcomes".into())
            .spawn(move || {
                for outcome in outcomes {
                    if messages.send(Message::Outcome(outcome)).is_err() {
                        return;
                    }
                }
                // 查询线程异常退出时也结束尚未完成的手动刷新。
                let _ = messages.send(Message::Outcome(QuotaOutcome::Refreshing(false)));
            })
            .map_err(QuotaServiceError::Spawn)?;
        let http = Arc::clone(&self.http);
        let secrets = Arc::clone(&self.query_secrets);
        let credentials = Arc::clone(&self.credentials);
        let query = thread::Builder::new()
            .name("pikatok-quota-query".into())
            .spawn(move || {
                let io = RefreshIo {
                    http: &*http,
                    secrets: &*secrets,
                    fs: &*credentials,
                    clock: &SystemClock,
                };
                engine.run_with_refresh_status(&io, &command_queue, &outcome_sender);
            })
            .map_err(QuotaServiceError::Spawn)?;
        Ok(Engine {
            commands,
            query,
            forward,
        })
    }

    fn sync_auto(&mut self) -> Result<(), QuotaServiceError> {
        let failures = self.accounts.sync_auto(
            &self.plugins,
            &self.env,
            &*self.credentials,
            Timestamp::now(),
        )?;
        for failure in failures {
            self.warn(QuotaWarning::AutoAccount(failure));
        }
        Ok(())
    }

    /// 下发启用账户；输入或密钥有变化的账户随即刷新。
    fn configure(&mut self, engine: &Engine) -> Result<(), QuotaServiceError> {
        let db = open_read_only(&self.db_path)?;
        let accounts = query_accounts(&db)?;
        let mut scheduled = Vec::new();
        for account in accounts.iter().filter(|account| account.enabled) {
            scheduled.push(ScheduledAccount {
                // 账户自己的间隔优先于设置；两者都没有时由刷新计划取插件建议值或缺省值。
                account: Account {
                    refresh_secs: account.refresh_secs.or(self.quota_refresh_secs),
                    ..account.clone()
                },
                fetched_at: query_quota_state(&db, account.id)?.and_then(|state| state.fetched_at),
            });
        }
        let edited: Vec<i64> = accounts
            .iter()
            .filter(|account| {
                self.known.iter().any(|old| {
                    old.id == account.id
                        && (old.inputs != account.inputs || old.secret_refs != account.secret_refs)
                })
            })
            .map(|account| account.id)
            .collect();
        self.known = accounts;
        engine.send(QuotaCommand::Configure {
            accounts: scheduled,
            default_refresh_secs: self.default_refresh_secs,
        })?;
        for id in edited {
            engine.send(QuotaCommand::AccountChanged(id))?;
        }
        Ok(())
    }

    fn passive(
        &mut self,
        engine: &Engine,
        plugin_id: String,
        reports: Vec<(Vec<QuotaWindow>, Timestamp)>,
    ) -> Result<(), QuotaServiceError> {
        if let Some(manifest) = self
            .plugins
            .iter()
            .find(|plugin| plugin.id == plugin_id)
            .and_then(|plugin| plugin.manifest.as_ref())
        {
            self.accounts
                .ensure_auto(&plugin_id, &manifest.plugin.name)?;
            if !self
                .known
                .iter()
                .any(|account| account.auto && account.plugin_id == plugin_id)
            {
                self.configure(engine)?;
            }
        }
        self.write(WriteRequest::PassiveQuota { plugin_id, reports })
    }

    fn outcome(&mut self, outcome: QuotaOutcome) -> Result<(), QuotaServiceError> {
        match outcome {
            QuotaOutcome::Started { account_id } => (self.on_started)(account_id),
            QuotaOutcome::Refreshing(refreshing) => {
                if self.refreshing != refreshing {
                    self.refreshing = refreshing;
                    (self.on_refreshing)(refreshing);
                }
            }
            QuotaOutcome::Finished { account_id, result } => match result {
                Ok(report) => {
                    let (committed, receipt) = std::sync::mpsc::channel();
                    self.write(WriteRequest::QuotaResultForAlert {
                        account_id,
                        report,
                        committed,
                    })?;
                    if let Some(report) = receipt
                        .recv()
                        .map_err(|_| QuotaServiceError::WriterClosed)?
                    {
                        self.alert(account_id, &report)?;
                    }
                }
                Err(error) => self.write(WriteRequest::QuotaResult {
                    account_id,
                    result: Err((error.kind, error.message)),
                })?,
            },
        }
        Ok(())
    }

    fn alert(&mut self, account_id: i64, report: &QuotaReport) -> Result<(), QuotaServiceError> {
        // 账户可能在查询期间被删除。
        let Some(account) = self.known.iter().find(|account| account.id == account_id) else {
            return Ok(());
        };
        let declarations = self
            .plugins
            .iter()
            .find(|entry| entry.id == account.plugin_id)
            .and_then(|entry| entry.manifest.as_ref())
            .and_then(|manifest| manifest.quota.as_ref())
            .map_or(&[][..], |quota| quota.group.as_slice());
        let visible_report;
        let report = if declarations
            .iter()
            .any(|group| group.default_visible == Some(false) || group.toggle_label.is_some())
        {
            let overrides =
                query_quota_group_visibility(&open_read_only(&self.db_path)?, account_id)?;
            visible_report = QuotaReport {
                windows: report
                    .windows
                    .iter()
                    .filter(|window| {
                        quota_group_visible(declarations, &overrides, window.group.as_deref())
                    })
                    .cloned()
                    .collect(),
                ..report.clone()
            };
            &visible_report
        } else {
            report
        };
        let sent = match self.sent.entry(account_id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(query_alert_sent(
                &open_read_only(&self.db_path)?,
                account_id,
            )?),
        };
        let balance_thresholds: Vec<_> = self
            .alerts
            .balance_below
            .iter()
            .map(|threshold| {
                let currency = match threshold.currency {
                    settings::BalanceCurrency::Usd => Currency::Usd,
                    settings::BalanceCurrency::Cny => Currency::Cny,
                };
                (currency, threshold.amount.as_str())
            })
            .collect();
        let decision = match evaluate_alerts(
            account_id,
            &account.label,
            report,
            &self.alerts.thresholds,
            &balance_thresholds,
            sent,
            Timestamp::now(),
            &crate::i18n::translate,
        ) {
            Ok(decision) => decision,
            Err(error) => {
                self.warn(QuotaWarning::Threshold(error));
                return Ok(());
            }
        };
        // 先清除再记录：同一键可能在本次到期清除后随即重新记录。
        for request in decision.clear.into_iter().chain(decision.set) {
            match &request {
                WriteRequest::AlertClear {
                    item,
                    threshold,
                    period,
                    ..
                } => {
                    sent.remove(&(item.clone(), threshold.clone(), *period));
                }
                WriteRequest::AlertSet {
                    item,
                    threshold,
                    period,
                    ..
                } => {
                    sent.insert((item.clone(), threshold.clone(), *period));
                }
                _ => {}
            }
            self.writer
                .send(request)
                .map_err(|_| QuotaServiceError::WriterClosed)?;
        }
        for notification in decision.notifications {
            if let Err(error) = (self.notify)(&notification.title, &notification.body) {
                self.warn(QuotaWarning::Notify(error));
            }
        }
        Ok(())
    }

    fn prune_if_due(&mut self) -> Result<(), QuotaServiceError> {
        let now = Timestamp::now();
        let day = now.as_second().div_euclid(SECS_PER_DAY);
        if self.pruned_day != Some(day) {
            self.write(WriteRequest::PruneSnapshots {
                before: now - SNAPSHOT_RETENTION,
            })?;
            self.pruned_day = Some(day);
        }
        Ok(())
    }

    fn write(&self, request: WriteRequest) -> Result<(), QuotaServiceError> {
        self.writer
            .send(request)
            .map_err(|_| QuotaServiceError::WriterClosed)
    }

    fn warn(&self, warning: QuotaWarning) {
        // 接收方已丢弃表示调用方不再关心。
        let _ = self.warnings.send(warning);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn quota_group_visibility_only_applies_to_declared_windows() {
        let groups = vec![plugin::QuotaGroup {
            name: "extra".into(),
            order: 1,
            default_visible: Some(false),
            toggle_label: Some("显示扩展".into()),
            badge_plugin: None,
        }];
        let mut saved = std::collections::BTreeMap::new();
        assert!(!super::quota_group_visible(&groups, &saved, Some("extra")));
        assert!(super::quota_group_visible(&groups, &saved, Some("other")));
        assert!(super::quota_group_visible(&groups, &saved, None));
        saved.insert("extra".to_owned(), true);
        saved.insert("other".to_owned(), false);
        assert!(super::quota_group_visible(&groups, &saved, Some("extra")));
        assert!(super::quota_group_visible(&groups, &saved, Some("other")));
    }

    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use jiff::tz::TimeZone;
    use model::Unit;
    use plugin::{BuiltinPlugin, HostInfo, load_plugins};
    use quota::{HttpRequest, HttpResponse, QuotaError};
    use store::{ChangeSignal, WriterHandle, query_quota_snapshots, spawn_writer};

    use super::*;
    use crate::accounts::{AccountForm, split_account_signals};
    use crate::secrets::{Secret, SecretError};

    const WAIT: Duration = Duration::from_secs(10);
    /// 断言“没有发生”时的观察时长。
    const QUIET: Duration = Duration::from_millis(300);

    const MANUAL: &str = r#"
[plugin]
api_version = 1
id = "example-manual"
name = "Example Manual"
version = "1.0.0"
kind = "service"

[[input]]
id = "key"
label = "密钥"
type = "secret"

[quota]
hosts = ["api.example.com"]
account = "manual"

[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/usage"
headers = { Authorization = "Bearer {{input.key}}" }

[[quota.report.window]]
id = "primary"
label = "示例窗口"
used_percent = { response = "usage", path = "/used" }
"#;

    const AUTO: &str = r#"
[plugin]
api_version = 1
id = "example-auto"
name = "Example Auto"
version = "1.0.0"
kind = "service"

[[credential]]
id = "login"
from = [{ path = "{home}/login.json" }]
format = "json"
fields = { token = "/access" }

[quota]
hosts = ["api.example.com"]
account = "auto"

[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/usage"
headers = { Authorization = "Bearer {{cred.login.token}}" }

[[quota.report.window]]
id = "primary"
used_percent = { response = "usage", path = "/used" }
"#;

    /// 只有被动额度、不主动查询的插件。
    const PASSIVE: &str = r#"
[plugin]
api_version = 1
id = "example-passive"
name = "Example Passive"
version = "1.0.0"
kind = "service"

[[root]]
path = "{home}/events"

[[stream]]
id = "events"
globs = ["*.jsonl"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "limit" }]
quota_time = { path = "/at", time = "rfc3339" }
quota = [{ id = "primary", used_percent = { path = "/used" } }]
"#;

    #[derive(Clone, Default)]
    struct MemorySecrets(Arc<Mutex<BTreeMap<String, String>>>);

    impl SecretStore for MemorySecrets {
        fn set(&self, name: &str, secret: &Secret) -> Result<(), SecretError> {
            let mut entries = self.0.lock().unwrap();
            entries.insert(name.to_owned(), secret.expose().to_owned());
            Ok(())
        }

        fn get(&self, name: &str) -> Result<Option<Secret>, SecretError> {
            Ok(self.0.lock().unwrap().get(name).map(Secret::new))
        }

        fn delete(&self, name: &str) -> Result<(), SecretError> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
    }

    impl quota::SecretStore for MemorySecrets {
        fn read(&self, name: &str) -> Result<Option<String>, quota::SecretError> {
            Ok(self.0.lock().unwrap().get(name).cloned())
        }
    }

    /// 固定返回已用 85%，把请求的鉴权头送给测试。
    struct FakeHttp(Sender<String>, Option<Receiver<u16>>);

    impl HttpClient for FakeHttp {
        fn send(
            &self,
            request: &HttpRequest,
            _timeout: Duration,
        ) -> Result<HttpResponse, QuotaError> {
            self.0
                .send(request.headers["Authorization"].clone())
                .unwrap();
            Ok(HttpResponse {
                status: match &self.1 {
                    Some(status) => status.recv_timeout(WAIT).unwrap(),
                    None => 200,
                },
                location: None,
                body: br#"{"used":85}"#.to_vec(),
            })
        }
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "pikatok-quota-service-{}-{}-{}",
                std::process::id(),
                Timestamp::now().as_nanosecond(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn db(&self) -> PathBuf {
            self.0.join("pikatok.db")
        }

        fn env(&self) -> Environment {
            let mut env = Environment::current().unwrap();
            env.home = self.0.clone();
            env.variables.clear();
            env
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let cleanup = fs::remove_dir_all(&self.0);
            if !std::thread::panicking() {
                cleanup.unwrap();
            }
        }
    }

    fn writer(db: &Path) -> WriterHandle {
        crate::resources::init_from_repository();
        let prices = Arc::new(crate::resources::builtin_prices().clone());
        spawn_writer(
            store::open(db).unwrap(),
            pricing::make_pricer(prices),
            TimeZone::UTC,
        )
        .unwrap()
    }

    fn load(directory: &str, manifest: &str) -> Vec<LoadedPlugin> {
        let host = HostInfo {
            api_version: 1,
            version: env!("CARGO_PKG_VERSION").parse().unwrap(),
            other_ids: Vec::new(),
        };
        let builtin = [BuiltinPlugin {
            directory,
            manifest,
        }];
        let plugins =
            load_plugins(&builtin, Path::new("no-user-plugins"), &host, &[]).expect("加载测试插件");
        assert!(plugins[0].errors.is_empty(), "{:?}", plugins[0].errors);
        plugins
    }

    struct Fixture {
        service: QuotaService,
        writer: WriterHandle,
        signals: Receiver<ChangeSignal>,
        requests: Receiver<String>,
        started: Receiver<i64>,
        refreshing: Receiver<bool>,
        notifications: Receiver<(String, String)>,
    }

    fn interval_settings(quota_refresh_secs: Option<u32>) -> Settings {
        let mut settings = Settings::default();
        settings.quota.quota_refresh_secs = quota_refresh_secs;
        settings
    }

    impl Fixture {
        fn new(dir: &TestDir, plugins: Vec<LoadedPlugin>, secrets: &MemorySecrets) -> Self {
            Self::with_settings(dir, plugins, secrets, Settings::default())
        }

        /// 新建示例账户，返回账户 id。
        fn save_account(&self, refresh_secs: Option<u32>) -> i64 {
            let (saved, result) = unbounded();
            self.service
                .control
                .accounts(move |accounts| {
                    let form = AccountForm {
                        id: 0,
                        label: "示例账户".into(),
                        values: BTreeMap::from([("key".into(), Secret::new("fictional-key"))]),
                        refresh_secs,
                        enabled: true,
                        sort: 0,
                    };
                    let manifest = plugin::parse_manifest(MANUAL).unwrap();
                    saved
                        .send(accounts.save(&manifest, &form).unwrap().id)
                        .unwrap();
                })
                .unwrap();
            let id = result.recv_timeout(WAIT).unwrap();
            self.barrier();
            id
        }

        fn with_settings(
            dir: &TestDir,
            plugins: Vec<LoadedPlugin>,
            secrets: &MemorySecrets,
            settings: Settings,
        ) -> Self {
            Self::with_response(dir, plugins, secrets, settings, None)
        }

        fn with_response(
            dir: &TestDir,
            plugins: Vec<LoadedPlugin>,
            secrets: &MemorySecrets,
            settings: Settings,
            status: Option<Receiver<u16>>,
        ) -> Self {
            let writer = writer(&dir.db());
            let (signals, account_changes) = split_account_signals(writer.signals.clone()).unwrap();
            let (request_tx, requests) = unbounded();
            let (started_tx, started) = unbounded();
            let (refresh_tx, refreshing) = unbounded();
            let (notification_tx, notifications) = unbounded();
            let config = QuotaServiceConfig {
                db_path: dir.db(),
                writer: writer.sender.clone(),
                account_changes,
                plugins,
                env: dir.env(),
                settings,
                io: QuotaIo {
                    http: Arc::new(FakeHttp(request_tx, status)),
                    query_secrets: Arc::new(secrets.clone()),
                    account_secrets: Box::new(secrets.clone()),
                    credentials: Arc::new(SystemCredentialReader),
                    notify: Box::new(move |title, body| {
                        notification_tx
                            .send((title.to_owned(), body.to_owned()))
                            .map_err(io::Error::other)
                    }),
                },
                on_started: Box::new(move |id| started_tx.send(id).unwrap()),
                on_attempt: Arc::new(|_| {}),
            };
            let service = spawn_quota_service_with_refresh(config, move |value| {
                refresh_tx.send(value).unwrap();
            })
            .unwrap();
            Self {
                service,
                writer,
                signals,
                requests,
                started,
                refreshing,
                notifications,
            }
        }

        /// 等服务线程处理完此前发出的请求。
        fn barrier(&self) {
            let (done, wait) = unbounded();
            self.service
                .control
                .accounts(move |_| done.send(()).unwrap())
                .unwrap();
            wait.recv_timeout(WAIT).unwrap();
        }

        fn quota_changed(&self) -> i64 {
            loop {
                if let ChangeSignal::QuotaChanged { account_id } =
                    self.signals.recv_timeout(WAIT).unwrap()
                {
                    return account_id;
                }
            }
        }

        fn shutdown(self) {
            self.service.stop().unwrap();
            // 服务仍持有写请求发送端时这里不会返回。
            self.writer.join().unwrap();
        }
    }

    #[test]
    fn manual_refresh_ends_after_failure_or_account_deletion_in_flight() {
        for delete in [false, true] {
            let dir = TestDir::new();
            let (reply, status) = unbounded();
            let fixture = Fixture::with_response(
                &dir,
                load("example-manual", MANUAL),
                &MemorySecrets::default(),
                Settings::default(),
                Some(status),
            );
            let id = fixture.save_account(Some(0));
            fixture.service.control.refresh(id).unwrap();
            assert!(fixture.refreshing.recv_timeout(WAIT).unwrap());
            fixture.requests.recv_timeout(WAIT).unwrap();
            if delete {
                fixture
                    .service
                    .control
                    .accounts(move |accounts| accounts.delete(id).unwrap())
                    .unwrap();
                fixture.barrier();
            }
            reply.send(if delete { 200 } else { 429 }).unwrap();
            assert!(!fixture.refreshing.recv_timeout(WAIT).unwrap());
            fixture.shutdown();
        }
    }

    #[test]
    fn stopping_clears_queued_manual_refresh() {
        let dir = TestDir::new();
        let fixture = Fixture::new(
            &dir,
            load("example-manual", MANUAL),
            &MemorySecrets::default(),
        );
        let id = fixture.save_account(Some(0));
        // 等首次刷新完成再排队，避免建库和保存账户耗尽手动刷新间隔。
        fixture.service.control.refresh(id).unwrap();
        assert!(fixture.refreshing.recv_timeout(WAIT).unwrap());
        assert_eq!(fixture.started.recv_timeout(WAIT).unwrap(), id);
        assert!(!fixture.refreshing.recv_timeout(WAIT).unwrap());
        fixture.service.control.refresh_all().unwrap();
        let refreshing = fixture.refreshing.clone();
        assert!(refreshing.recv_timeout(WAIT).unwrap());
        assert!(fixture.started.try_recv().is_err());
        fixture.shutdown();
        assert!(!refreshing.try_recv().unwrap());
        assert!(refreshing.try_recv().is_err());
    }

    #[test]
    fn recent_attempt_delays_first_query() {
        let dir = TestDir::new();
        let secrets = MemorySecrets::default();
        let mut settings = Settings::default();
        settings.quota.set_last_refresh_at(Some(Timestamp::now()));
        let fixture =
            Fixture::with_settings(&dir, load("example-manual", MANUAL), &secrets, settings);
        fixture.save_account(None);
        assert!(matches!(
            fixture.requests.recv_timeout(QUIET),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ));
        fixture.shutdown();
    }

    #[test]
    fn attempt_log_records_and_notifies_once() {
        use quota::AttemptLog as _;
        let last = Arc::new(Mutex::new(None));
        let (tx, rx) = unbounded();
        let log = AttemptLog {
            last: Arc::clone(&last),
            on_attempt: Arc::new(move |at| tx.send(at).unwrap()),
        };
        let at: Timestamp = "2026-12-12T03:30:05Z".parse().unwrap();
        log.record(at);
        assert_eq!(*last.lock().unwrap(), Some(at));
        assert_eq!(rx.try_recv().unwrap(), at);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn trial_uses_form_and_stored_secrets_without_side_effects() {
        let dir = TestDir::new();
        let secrets = MemorySecrets::default();
        let fixture = Fixture::new(&dir, load("example-manual", MANUAL), &secrets);
        let mut form = AccountForm {
            id: 0,
            label: "示例账户".into(),
            values: BTreeMap::new(),
            refresh_secs: Some(0),
            enabled: false,
            sort: 0,
        };
        let trial = |form: &AccountForm| {
            let (done, result) = unbounded();
            fixture
                .service
                .control
                .trial("example-manual".into(), form.clone(), move |report| {
                    done.send(report).unwrap();
                })
                .unwrap();
            result.recv_timeout(WAIT).unwrap()
        };

        assert_eq!(trial(&form).unwrap_err().kind, QuotaErrorKind::BadInput);
        assert!(fixture.requests.try_recv().is_err());

        form.values
            .insert("key".into(), Secret::new("fictional-draft"));
        assert_eq!(trial(&form).unwrap().windows.len(), 1);
        assert_eq!(
            fixture.requests.recv_timeout(WAIT).unwrap(),
            "Bearer fictional-draft"
        );
        assert!(secrets.0.lock().unwrap().is_empty());
        let db = open_read_only(dir.db()).unwrap();
        assert!(query_accounts(&db).unwrap().is_empty());

        form.values
            .insert("key".into(), Secret::new("fictional-saved"));
        let saved_form = form.clone();
        let (saved, id) = unbounded();
        fixture
            .service
            .control
            .accounts(move |accounts| {
                let manifest = plugin::parse_manifest(MANUAL).unwrap();
                saved
                    .send(accounts.save(&manifest, &saved_form).unwrap().id)
                    .unwrap();
            })
            .unwrap();
        form.id = id.recv_timeout(WAIT).unwrap();
        form.values.insert("key".into(), Secret::new(""));
        assert_eq!(trial(&form).unwrap().windows.len(), 1);
        assert_eq!(
            fixture.requests.recv_timeout(WAIT).unwrap(),
            "Bearer fictional-saved"
        );

        assert!(fixture.started.try_recv().is_err());
        assert!(fixture.notifications.try_recv().is_err());
        assert!(query_quota_snapshots(&db, form.id).unwrap().is_empty());
        assert!(query_quota_state(&db, form.id).unwrap().is_none());
        drop(db);
        fixture.shutdown();
    }

    #[test]
    fn old_quota_switch_yields_to_approval_for_existing_accounts() {
        let dir = TestDir::new();
        let secrets = MemorySecrets::default();
        let db = store::open(dir.db()).unwrap();
        db.execute(
            "INSERT INTO plugins (id,enabled,extra_roots) VALUES ('example-manual',0,'[]')",
            [],
        )
        .unwrap();
        drop(db);
        let mut rows = crate::usage::read_plugin_rows(&dir.db()).unwrap();
        let host = HostInfo {
            api_version: 1,
            version: env!("CARGO_PKG_VERSION").parse().unwrap(),
            other_ids: Vec::new(),
        };
        let user_dir = dir.0.join("plugins");
        let path = user_dir.join("example-manual");
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("plugin.toml"), MANUAL).unwrap();
        let pending = load_plugins(&[], &user_dir, &host, &rows).unwrap();
        assert_eq!(pending[0].status, PluginStatus::NeedsApproval);
        let fixture = Fixture::new(&dir, pending, &secrets);
        let id = fixture.save_account(None);
        let requests = fixture.requests.clone();
        fixture.shutdown();
        assert!(requests.try_recv().is_err());

        // 用已有账户重启服务，覆盖启动调度和手动刷新。
        for (digest, expected) in [
            (None, PluginStatus::NeedsApproval),
            (Some("old-access".into()), PluginStatus::NeedsReapproval),
        ] {
            rows[0].approved_digest = digest;
            let pending = load_plugins(&[], &user_dir, &host, &rows).unwrap();
            assert_eq!(pending[0].status, expected);
            let fixture = Fixture::new(&dir, pending, &secrets);
            fixture.service.control.refresh(id).unwrap();
            fixture.barrier();
            let requests = fixture.requests.clone();
            fixture.shutdown();
            assert!(requests.try_recv().is_err(), "{expected:?}");
        }

        let builtin = [BuiltinPlugin {
            directory: "example-manual",
            manifest: MANUAL,
        }];
        let available = load_plugins(&builtin, &dir.0.join("empty"), &host, &rows).unwrap();
        let fixture = Fixture::new(&dir, available, &secrets);
        assert_eq!(fixture.started.recv_timeout(WAIT).unwrap(), id);
        assert_eq!(
            fixture.requests.recv_timeout(WAIT).unwrap(),
            "Bearer fictional-key"
        );
        assert_eq!(fixture.quota_changed(), id);
        fixture.shutdown();
        assert!(!crate::usage::read_plugin_rows(&dir.db()).unwrap()[0].enabled);
    }

    #[test]
    fn manual_account_is_queried_stored_and_alerted_once() {
        let dir = TestDir::new();
        let secrets = MemorySecrets::default();
        let fixture = Fixture::new(&dir, load("example-manual", MANUAL), &secrets);
        let (saved, id) = unbounded();
        fixture
            .service
            .control
            .accounts(move |accounts| {
                let form = AccountForm {
                    id: 0,
                    label: "示例账户".into(),
                    values: BTreeMap::from([("key".into(), Secret::new("fictional-key"))]),
                    refresh_secs: None,
                    enabled: true,
                    sort: 0,
                };
                let manifest = plugin::parse_manifest(MANUAL).unwrap();
                saved
                    .send(accounts.save(&manifest, &form).unwrap().id)
                    .unwrap();
            })
            .unwrap();
        let id = id.recv_timeout(WAIT).unwrap();

        assert_eq!(fixture.started.recv_timeout(WAIT).unwrap(), id);
        assert_eq!(
            fixture.requests.recv_timeout(WAIT).unwrap(),
            "Bearer fictional-key"
        );
        assert_eq!(fixture.quota_changed(), id);
        assert_eq!(
            fixture.notifications.recv_timeout(WAIT).unwrap(),
            ("示例账户".to_owned(), "示例窗口 已用 85%".to_owned())
        );

        // 下限内的手动刷新保持待处理，同一周期的再次查询不重复通知。
        assert!(fixture.refreshing.try_recv().is_err());
        fixture.service.control.refresh(id).unwrap();
        assert!(fixture.refreshing.recv_timeout(WAIT).unwrap());
        assert!(fixture.started.recv_timeout(QUIET).is_err());
        assert_eq!(fixture.started.recv_timeout(WAIT).unwrap(), id);
        assert!(!fixture.refreshing.recv_timeout(WAIT).unwrap());
        assert_eq!(fixture.quota_changed(), id);
        fixture.barrier();
        assert!(fixture.notifications.try_recv().is_err());
        fixture.shutdown();

        let db = open_read_only(dir.db()).unwrap();
        assert_eq!(query_quota_snapshots(&db, id).unwrap().len(), 1);
        assert_eq!(
            query_alert_sent(&db, id).unwrap(),
            HashSet::from([("primary".to_owned(), "80".to_owned(), 0)])
        );
        drop(db);

        // 重启后：数据未到间隔不查询；已提醒记录从库中读回。
        let fixture = Fixture::new(&dir, load("example-manual", MANUAL), &secrets);
        fixture.barrier();
        assert!(fixture.requests.recv_timeout(QUIET).is_err());
        fixture.service.control.refresh_all().unwrap();
        assert_eq!(fixture.quota_changed(), id);
        fixture.barrier();
        assert!(fixture.notifications.try_recv().is_err());
        fixture.shutdown();
    }

    /// 间隔优先级：账户 > 设置 > 插件建议值；未设置时按插件建议值。
    #[test]
    fn quota_interval_setting_ranks_between_account_and_plugin() {
        let dir = TestDir::new();
        let secrets = MemorySecrets::default();
        let manifest = MANUAL.replace(
            "account = \"manual\"",
            "account = \"manual\"\nrefresh_secs = 600",
        );
        let plugins = || load("example-manual", &manifest);
        let start =
            |setting| Fixture::with_settings(&dir, plugins(), &secrets, interval_settings(setting));

        // 设置的“仅手动”优先于插件建议值：从未查询过的账户也不查询。
        let fixture = start(Some(0));
        let id = fixture.save_account(None);
        assert!(fixture.started.recv_timeout(QUIET).is_err());
        // 账户自己的间隔优先于设置。
        let own = fixture.save_account(Some(900));
        assert_eq!(fixture.started.recv_timeout(WAIT).unwrap(), own);
        assert_eq!(fixture.quota_changed(), own);

        // 为尚未查询过的账户写入 100 秒前的数据：只有短于它的间隔会让它到期。
        let (done, report) = unbounded();
        let form = AccountForm {
            id,
            label: "示例账户".into(),
            values: BTreeMap::new(),
            refresh_secs: None,
            enabled: true,
            sort: 0,
        };
        fixture
            .service
            .control
            .trial("example-manual".into(), form, move |result| {
                done.send(result).unwrap();
            })
            .unwrap();
        let mut report = report.recv_timeout(WAIT).unwrap().unwrap();
        report.fetched_at = Timestamp::now() - SignedDuration::from_secs(100);
        fixture
            .writer
            .sender
            .send(WriteRequest::QuotaResult {
                account_id: id,
                result: Ok(report),
            })
            .unwrap();
        assert_eq!(fixture.quota_changed(), id);
        fixture.shutdown();

        // 未设置时按插件建议的 600 秒，尚未到期；改为 60 秒后立即到期。
        let fixture = start(None);
        fixture.barrier();
        assert!(fixture.started.recv_timeout(QUIET).is_err());
        fixture
            .service
            .control
            .apply_settings(&interval_settings(Some(60)))
            .unwrap();
        assert_eq!(fixture.started.recv_timeout(WAIT).unwrap(), id);
        assert_eq!(fixture.quota_changed(), id);
        // 账户的“仅手动”优先于设置。
        fixture.save_account(Some(0));
        assert!(fixture.started.recv_timeout(QUIET).is_err());
        fixture.shutdown();
    }

    #[test]
    fn auto_account_is_synced_on_panel_open_and_reload() {
        let dir = TestDir::new();
        let fixture = Fixture::new(&dir, load("example-auto", AUTO), &MemorySecrets::default());
        fixture.barrier();
        let rows = || query_accounts(&open_read_only(dir.db()).unwrap()).unwrap();
        assert!(rows().is_empty());

        fs::write(dir.0.join("login.json"), r#"{"access":"fictional-token"}"#).unwrap();
        fixture.service.control.panel_opened().unwrap();
        assert_eq!(
            fixture.requests.recv_timeout(WAIT).unwrap(),
            "Bearer fictional-token"
        );
        assert_eq!(fixture.quota_changed(), rows()[0].id);

        // 重新加载后插件消失：账户保留，不再查询。
        fixture.service.control.reload_plugins(Vec::new()).unwrap();
        fixture.service.control.refresh_all().unwrap();
        fixture.barrier();
        assert!(fixture.requests.recv_timeout(QUIET).is_err());
        assert!(fixture.refreshing.try_recv().is_err());
        assert_eq!(rows().len(), 1);
        fixture.shutdown();
    }

    #[test]
    fn passive_quota_creates_the_account_and_old_snapshots_are_pruned() {
        let dir = TestDir::new();
        let window = |used_ppm| QuotaWindow {
            group: None,
            id: "primary".into(),
            label: None,
            used_ppm,
            used: None,
            limit: None,
            unit: Unit::Percent,
            window_minutes: None,
            resets_at: None,
        };
        let day = SignedDuration::from_hours(24);
        let plugins = || load("example-passive", PASSIVE);
        let snapshots = || {
            let db = open_read_only(dir.db()).unwrap();
            let id = query_accounts(&db).unwrap()[0].id;
            query_quota_snapshots(&db, id).unwrap()
        };

        let fixture = Fixture::new(&dir, plugins(), &MemorySecrets::default());
        fixture
            .service
            .control
            .passive_quota(
                "example-passive",
                vec![(vec![window(100_000)], Timestamp::now() - day * 181)],
            )
            .unwrap();
        // 停止前提交的被动额度须落库。
        fixture.shutdown();
        assert_eq!(snapshots().len(), 1);

        let fixture = Fixture::new(&dir, plugins(), &MemorySecrets::default());
        fixture.barrier();
        fixture.shutdown();
        assert!(snapshots().is_empty());
    }
}
