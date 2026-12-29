use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

use jiff::{Timestamp, civil::Date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
    UsageRecord,
};
use rusqlite::{
    CachedStatement, Connection, OptionalExtension, Row, Statement, Transaction,
    TransactionBehavior, params, params_from_iter,
};

use crate::{
    StoreError,
    pricing_state::replace_pricing_state,
    request_timing::{Timing, remove_source},
    rollup::{
        CONTRIBUTION_COLUMNS, Contribution, RollupAppender, check_zone, day_search_bounds,
        rebuild_days,
    },
};

const BATCH_SIZE: usize = 1000;
const BULK_BATCH_SIZE: usize = 64_000;
#[cfg(not(test))]
const REPRICE_CHUNK_SIZE: usize = BATCH_SIZE;
#[cfg(test)]
pub(crate) const REPRICE_CHUNK_SIZE: usize = 2;

/// 一批记录所属的文件。提交状态时按插件、数据流、绝对路径定位或新建文件。
#[derive(Clone, Copy)]
pub enum UsageFile<'a> {
    Existing(i64),
    State(&'a FileState),
}

/// 已提交的写入结果与受影响的本地日期。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct WriteStats {
    pub inserted: usize,
    pub replaced: usize,
    pub merged: usize,
    pub ignored: usize,
    /// 早于清理截止日期而丢弃的记录，不计价、不入汇总。
    pub purged: usize,
    pub affected_days: BTreeSet<Date>,
}

pub(crate) struct UsageBatchItem<'a> {
    pub records: &'a [(UsageRecord, DuplicatePolicy)],
    pub infos: &'a [model::SessionInfo],
    pub file: UsageFile<'a>,
    pub bulk: bool,
    pub ranked: bool,
}

pub(crate) struct BatchOutcome {
    pub plugin_id: String,
    pub status_changed: bool,
    pub names_changed: bool,
    pub stats: WriteStats,
}

/// 批量写入请求，并提交对应的文件读取位置。
pub fn write_usage(
    connection: &mut Connection,
    records: &[(UsageRecord, DuplicatePolicy)],
    file: UsageFile<'_>,
    pricer: &Pricer,
    tz: &TimeZone,
) -> Result<WriteStats, StoreError> {
    write_usage_batch(connection, records, file, pricer, tz, false)
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn write_usage_batch(
    connection: &mut Connection,
    records: &[(UsageRecord, DuplicatePolicy)],
    file: UsageFile<'_>,
    pricer: &Pricer,
    tz: &TimeZone,
    bulk: bool,
) -> Result<WriteStats, StoreError> {
    let mut outcomes = write_usage_group(
        connection,
        &[UsageBatchItem {
            records,
            infos: &[],
            file,
            bulk,
            ranked: false,
        }],
        pricer,
        tz,
    )?;
    Ok(outcomes.pop().expect("单批必然返回一个结果").stats)
}

#[cfg(test)]
pub(crate) fn write_ranked(
    connection: &mut Connection,
    records: &[(UsageRecord, DuplicatePolicy)],
    file: &FileState,
    pricer: &Pricer,
    tz: &TimeZone,
) -> Result<WriteStats, StoreError> {
    let mut outcomes = write_usage_group(
        connection,
        &[UsageBatchItem {
            records,
            infos: &[],
            file: UsageFile::State(file),
            bulk: true,
            ranked: true,
        }],
        pricer,
        tz,
    )?;
    Ok(outcomes.pop().expect("单批必然返回一个结果").stats)
}

pub(crate) fn write_usage_group(
    connection: &mut Connection,
    batches: &[UsageBatchItem<'_>],
    pricer: &Pricer,
    tz: &TimeZone,
) -> Result<Vec<BatchOutcome>, StoreError> {
    write_usage_group_with_target(connection, batches, pricer, tz, None)
}

pub(crate) fn write_usage_group_with_target(
    connection: &mut Connection,
    batches: &[UsageBatchItem<'_>],
    pricer: &Pricer,
    tz: &TimeZone,
    transient_target: Option<&str>,
) -> Result<Vec<BatchOutcome>, StoreError> {
    for batch in batches {
        let limit = if batch.bulk {
            BULK_BATCH_SIZE
        } else {
            BATCH_SIZE
        };
        if batch.records.len() > limit {
            return Err(StoreError::BatchTooLarge(batch.records.len()));
        }
    }
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_zone(&tx, tz)?;
    let purge_before = read_purge_before(&tx)?;

    let mut find = tx.prepare_cached(&format!(
        "SELECT {CONTRIBUTION_COLUMNS}, file_id, timing_filled_mask FROM usage_events WHERE plugin_id = ?1 AND dedup = ?2",
    ))?;
    let mut select_project = None;
    let mut insert_project = None;
    let mut projects = HashMap::new();
    let mut insert_rec = None;
    let mut save_rec = None;
    let mut record_pending = None;
    let mut rollup = RollupAppender::default();
    let mut outcomes = Vec::with_capacity(batches.len());

    for batch in batches {
        let (file_id, plugin_id, stream_id, status_changed) = match batch.file {
            UsageFile::Existing(id) => {
                let (plugin, stream) = tx.query_row(
                    "SELECT plugin_id, stream_id FROM files WHERE id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                (id, plugin, stream, false)
            }
            UsageFile::State(state) => {
                let (id, changed) = upsert_file_with_status(&tx, state)?;
                (
                    id,
                    state.plugin_id.clone(),
                    state.stream_id.clone(),
                    changed,
                )
            }
        };
        let info_changed =
            crate::session_names::write_infos(&tx, file_id, &plugin_id, batch.infos)?;
        let has_timing_sources: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM request_timing_sources WHERE plugin_id=?1)",
            [&plugin_id],
            |row| row.get(0),
        )?;
        let mut stats = WriteStats::default();
        // 先在同文件同批次内按 dedup 预合并同策略重复记录，省去大量流式增量造成的反复 SQLite UPDATE 与触发器开销。
        let mut coalesced: Vec<(Cow<'_, UsageRecord>, DuplicatePolicy)> =
            Vec::with_capacity(batch.records.len());
        let mut seen_in_batch: HashMap<[u8; 32], usize> = HashMap::new();
        for (record, policy) in batch.records {
            if record.plugin_id != plugin_id || record.stream_id != stream_id {
                return Err(StoreError::FileScopeMismatch);
            }
            let timestamp = Timestamp::from_millisecond(record.ts.as_millisecond())?;
            // 早于清理截止日期的记录在去重查找之前丢弃，不改动已有的同键记录。
            if purge_before.is_some_and(|before| timestamp.to_zoned(tz.clone()).date() < before) {
                stats.purged += 1;
                continue;
            }
            let mut normalized = Cow::Borrowed(record);
            if timestamp != normalized.ts {
                normalized.to_mut().ts = timestamp;
            }
            if let Some(&idx) = seen_in_batch.get(&normalized.dedup)
                && coalesced[idx].1 == *policy
            {
                match policy {
                    DuplicatePolicy::Ignore => {
                        stats.ignored += 1;
                    }
                    DuplicatePolicy::Replace => {
                        stats.replaced += 1;
                        coalesced[idx].0 = normalized;
                    }
                    DuplicatePolicy::Max => {
                        stats.merged += 1;
                        let prev_tokens = coalesced[idx].0.tokens.clone();
                        let t = &mut normalized.to_mut().tokens;
                        t.input = t.input.max(prev_tokens.input);
                        t.cache_read = t.cache_read.max(prev_tokens.cache_read);
                        t.cache_write_5m = t.cache_write_5m.max(prev_tokens.cache_write_5m);
                        t.cache_write_1h = t.cache_write_1h.max(prev_tokens.cache_write_1h);
                        t.output = t.output.max(prev_tokens.output);
                        t.reasoning = t.reasoning.max(prev_tokens.reasoning);
                        coalesced[idx].0 = normalized;
                    }
                }
                continue;
            }
            let idx = coalesced.len();
            seen_in_batch.insert(normalized.dedup, idx);
            coalesced.push((normalized, *policy));
        }
        for (mut record, policy) in coalesced {
            let mut rows = find.query(params![record.plugin_id, record.dedup])?;
            let (old, orig_file, old_mask) = match rows.next()? {
                Some(row) => (
                    Some(Contribution::read(row, 0)?),
                    row.get::<_, i64>(16)?,
                    row.get::<_, i64>(17)?,
                ),
                None => (None, file_id, 0),
            };
            drop(rows);
            let mut save_file = file_id;
            let mut skip = old.is_some() && policy == DuplicatePolicy::Ignore;
            if batch.ranked
                && orig_file != file_id
                && let UsageFile::State(state) = batch.file
            {
                let (path, stream): (String, String) = tx
                    .prepare_cached("SELECT path, stream_id FROM files WHERE id=?1")?
                    .query_row([orig_file], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let original_later = (Path::new(&path), stream.as_str())
                    > (state.path.as_path(), state.stream_id.as_str());
                match policy {
                    DuplicatePolicy::Ignore => skip = !original_later,
                    DuplicatePolicy::Replace => skip = original_later,
                    DuplicatePolicy::Max if original_later => {
                        let sql = format!(
                            "SELECT {CONTRIBUTION_COLUMNS},usage_events.id,stream_id,dedup,provider,service_tier,session,projects.path,subagent,granularity,reported_cost,reported_currency,session_title,effort FROM usage_events JOIN files ON files.id=file_id LEFT JOIN projects ON projects.id=project_id WHERE usage_events.plugin_id=?1 AND dedup=?2"
                        );
                        let mut stmt = tx.prepare_cached(&sql)?;
                        let mut rows = stmt.query(params![record.plugin_id, record.dedup])?;
                        let (_, _, mut winner) =
                            read_for_reprice(rows.next()?.ok_or(StoreError::InconsistentRollup)?)?;
                        // 元数据归规范次序最后一条；下面再合并库内累计的最大 token。
                        winner.tokens = record.tokens.clone();
                        let native =
                            Timing::native(winner.duration_ms, winner.first_token_ms, old_mask);
                        winner.duration_ms = native.duration;
                        winner.first_token_ms = native.first;
                        record = Cow::Owned(winner);
                        save_file = orig_file;
                    }
                    DuplicatePolicy::Max => {}
                }
            }
            if skip {
                stats.ignored += 1;
                continue;
            }
            if let Some(old) = &old
                && policy == DuplicatePolicy::Max
            {
                let t = &mut record.to_mut().tokens;
                t.input = t.input.max(old.tokens.input);
                t.cache_read = t.cache_read.max(old.tokens.cache_read);
                t.cache_write_5m = t.cache_write_5m.max(old.tokens.cache_write_5m);
                t.cache_write_1h = t.cache_write_1h.max(old.tokens.cache_write_1h);
                t.output = t.output.max(old.tokens.output);
                t.reasoning = t.reasoning.max(old.tokens.reasoning);
            }
            let project = if let Some(path) = record.cwd.as_deref() {
                let id = match projects.get(path) {
                    Some(&id) => id,
                    None => {
                        let id = project_id(&tx, &mut select_project, &mut insert_project, path)?;
                        projects.insert(path.to_owned(), id);
                        id
                    }
                };
                Some(id)
            } else {
                None
            };
            let price = checked_price(pricer, &record)?;
            let timing = Timing::native(record.duration_ms, record.first_token_ms, 0);
            let timing = if has_timing_sources && record.granularity == Granularity::Request {
                timing.supplement(&tx, &record.plugin_id, &record.dedup)?
            } else {
                timing
            };
            let saved = if old.is_none() {
                save_record(
                    batch_statement(&tx, &mut insert_rec, INSERT_RECORD_SQL)?,
                    &record,
                    save_file,
                    project,
                    &price,
                    timing,
                )?
            } else {
                save_record(
                    batch_statement(&tx, &mut save_rec, SAVE_RECORD_SQL)?,
                    &record,
                    save_file,
                    project,
                    &price,
                    timing,
                )?
            };
            if let Some(old) = old {
                if policy == DuplicatePolicy::Max {
                    stats.merged += 1;
                } else {
                    stats.replaced += 1;
                }
                // 重发的记录与库内逐列相同：不改汇总，所在日期不算受影响。
                if !saved {
                    continue;
                }
                rollup.flush(&tx)?;
                let day = old.day(tz);
                old.remove(&tx, day)?;
                stats.affected_days.insert(day);
            } else {
                stats.inserted += 1;
            }
            if let Some(target) = transient_target {
                batch_statement(
                    &tx,
                    &mut record_pending,
                    "INSERT INTO reprice_ingest(plugin_id,dedup,target) VALUES (?1,?2,?3)
                     ON CONFLICT(plugin_id,dedup) DO UPDATE SET target=excluded.target",
                )?
                .execute(params![record.plugin_id, record.dedup, target])?;
            }
            let item = Contribution {
                ts: record.ts,
                plugin_id: record.plugin_id.clone(),
                model: record.model.clone(),
                project_id: project,
                status: price.status,
                tier: price.tier,
                currency: price.cost.map(|money| currency_name(money.currency).into()),
                tokens: record.tokens.clone(),
                cost: price.cost.map(|money| money.nano),
                duration_ms: timing.duration,
                first_token_ms: timing.first,
            };
            let day = item.day(tz);
            rollup.add(&item, day)?;
            stats.affected_days.insert(day);
        }
        outcomes.push(BatchOutcome {
            plugin_id,
            status_changed,
            names_changed: info_changed,
            stats,
        });
    }
    rollup.flush(&tx)?;
    drop((
        find,
        select_project,
        insert_project,
        insert_rec,
        save_rec,
        record_pending,
        rollup,
    ));
    tx.commit()?;
    Ok(outcomes)
}

fn file_path(path: &Path) -> Result<&str, StoreError> {
    if !path.is_absolute() {
        return Err(StoreError::InvalidFilePath);
    }
    path.to_str().ok_or(StoreError::InvalidFilePath)
}

/// 在事务内写入或更新文件状态，并返回 `(file_id, status_changed)`。
pub(crate) fn upsert_file_with_status(
    tx: &Transaction<'_>,
    state: &FileState,
) -> Result<(i64, bool), StoreError> {
    let path = file_path(&state.path)?;
    let existing: Option<(i64, u64, Option<String>, bool)> = tx
        .prepare_cached(
            "SELECT id, bad_records, last_error, inapplicable FROM files
             WHERE plugin_id = ?1 AND stream_id = ?2 AND path = ?3",
        )?
        .query_row(params![state.plugin_id, state.stream_id, path], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()?;
    let cursor = state
        .cursor
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let context = serde_json::to_string(&state.context)?;
    if let Some((id, bad_records, last_error, inapplicable)) = existing {
        let changed = (bad_records, last_error, inapplicable)
            != (
                state.bad_records,
                state.last_error.clone(),
                state.inapplicable,
            );
        tx.prepare_cached(
            "UPDATE files SET
               file_key = ?1, size = ?2, mtime = ?3, offset = ?4, cursor = ?5,
               context = ?6, bad_records = ?7, last_error = ?8, inapplicable = ?9, read_at = ?10
             WHERE id = ?11",
        )?
        .execute(params![
            state.file_key,
            state.size,
            state.mtime.as_millisecond(),
            state.offset,
            cursor,
            context,
            state.bad_records,
            state.last_error,
            state.inapplicable,
            state.read_at.as_millisecond(),
            id,
        ])?;
        return Ok((id, changed));
    }
    let id = tx
        .prepare_cached(
            "INSERT INTO files (plugin_id, stream_id, path, file_key, size, mtime, offset, cursor,
                                context, bad_records, last_error, inapplicable, read_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
             RETURNING id",
        )?
        .query_row(
            params![
                state.plugin_id,
                state.stream_id,
                path,
                state.file_key,
                state.size,
                state.mtime.as_millisecond(),
                state.offset,
                cursor,
                context,
                state.bad_records,
                state.last_error,
                state.inapplicable,
                state.read_at.as_millisecond(),
            ],
            |row| row.get(0),
        )?;
    Ok((id, true))
}

fn batch_statement<'stmt, 'conn>(
    tx: &'conn Transaction<'_>,
    statement: &'stmt mut Option<CachedStatement<'conn>>,
    sql: &str,
) -> Result<&'stmt mut Statement<'conn>, StoreError> {
    Ok(match statement {
        Some(statement) => statement,
        None => statement.insert(tx.prepare_cached(sql)?),
    })
}

fn project_id<'conn>(
    tx: &'conn Transaction<'_>,
    select: &mut Option<CachedStatement<'conn>>,
    insert: &mut Option<CachedStatement<'conn>>,
    path: &str,
) -> Result<i64, StoreError> {
    if let Some(id) = batch_statement(tx, select, "SELECT id FROM projects WHERE path = ?1")?
        .query_row([path], |row| row.get(0))
        .optional()?
    {
        return Ok(id);
    }
    Ok(batch_statement(
        tx,
        insert,
        "INSERT INTO projects (path) VALUES (?1) RETURNING id",
    )?
    .query_row([path], |row| row.get(0))?)
}

fn currency_name(currency: Currency) -> &'static str {
    match currency {
        Currency::Usd => "USD",
        Currency::Cny => "CNY",
    }
}

fn checked_price(pricer: &Pricer, record: &UsageRecord) -> Result<Priced, StoreError> {
    let price = pricer(record);
    if (price.status == PricingStatus::Priced) != price.cost.is_some() {
        return Err(StoreError::InvalidPrice);
    }
    if price.cost.is_some_and(|money| money.nano < 0) {
        return Err(StoreError::NegativePrice);
    }
    Ok(price)
}

const INSERT_RECORD_SQL: &str = "INSERT INTO usage_events
           (plugin_id, file_id, dedup, ts, model, provider, service_tier, session, project_id,
            subagent, granularity, input, cache_read, cache_write_5m, cache_write_1h, output,
            reasoning, reported_cost, reported_currency, status, price_model, price_from, tier, currency, cost, session_title, effort, duration_ms, first_token_ms, timing_filled_mask)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30)";

const SAVE_RECORD_SQL: &str = "INSERT INTO usage_events
           (plugin_id, file_id, dedup, ts, model, provider, service_tier, session, project_id,
            subagent, granularity, input, cache_read, cache_write_5m, cache_write_1h, output,
            reasoning, reported_cost, reported_currency, status, price_model, price_from, tier, currency, cost, session_title, effort, duration_ms, first_token_ms, timing_filled_mask)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30)
         ON CONFLICT(plugin_id, dedup) DO UPDATE SET
           file_id = excluded.file_id, ts = excluded.ts, model = excluded.model,
           provider = excluded.provider, service_tier = excluded.service_tier, session = excluded.session,
           project_id = excluded.project_id, subagent = excluded.subagent, granularity = excluded.granularity,
           input = excluded.input, cache_read = excluded.cache_read, cache_write_5m = excluded.cache_write_5m,
           cache_write_1h = excluded.cache_write_1h, output = excluded.output, reasoning = excluded.reasoning,
           reported_cost = excluded.reported_cost, reported_currency = excluded.reported_currency,
           status = excluded.status, price_model = excluded.price_model, price_from = excluded.price_from,
           tier = excluded.tier, currency = excluded.currency, cost = excluded.cost,
           session_title = excluded.session_title, effort = excluded.effort,
           duration_ms = excluded.duration_ms, first_token_ms = excluded.first_token_ms,
           timing_filled_mask = excluded.timing_filled_mask
         WHERE (file_id, ts, model, provider, service_tier, session, project_id, subagent, granularity,
                input, cache_read, cache_write_5m, cache_write_1h, output, reasoning,
                reported_cost, reported_currency, status, price_model, price_from, tier, currency, cost, session_title, effort, duration_ms, first_token_ms, timing_filled_mask)
           IS NOT (excluded.file_id, excluded.ts, excluded.model, excluded.provider,
                excluded.service_tier, excluded.session, excluded.project_id, excluded.subagent,
                excluded.granularity, excluded.input, excluded.cache_read, excluded.cache_write_5m,
                excluded.cache_write_1h, excluded.output, excluded.reasoning, excluded.reported_cost,
                excluded.reported_currency, excluded.status, excluded.price_model,
                excluded.price_from, excluded.tier, excluded.currency, excluded.cost, excluded.session_title, excluded.effort, excluded.duration_ms, excluded.first_token_ms, excluded.timing_filled_mask)";

/// 返回是否插入或改动了行。
fn save_record(
    statement: &mut Statement<'_>,
    record: &UsageRecord,
    file_id: i64,
    project: Option<i64>,
    price: &Priced,
    timing: Timing,
) -> Result<bool, StoreError> {
    let tokens = &record.tokens;
    let granularity = match record.granularity {
        Granularity::Request => 0,
        Granularity::Aggregate => 1,
    };
    let changed = statement.execute(params![
        record.plugin_id,
        file_id,
        record.dedup,
        record.ts.as_millisecond(),
        record.model,
        record.provider,
        record.service_tier.as_str(),
        record.session,
        project,
        record.subagent,
        granularity,
        tokens.input,
        tokens.cache_read,
        tokens.cache_write_5m,
        tokens.cache_write_1h,
        tokens.output,
        tokens.reasoning,
        record.reported_cost.map(|money| money.nano),
        record
            .reported_cost
            .map(|money| currency_name(money.currency)),
        i64::from(price.status),
        price.price_model,
        price.price_from.map(|date| date.to_string()),
        price.tier,
        price.cost.map(|money| currency_name(money.currency)),
        price.cost.map(|money| money.nano),
        record.session_title,
        record.effort,
        timing.duration,
        timing.first,
        timing.mask,
    ])?;
    Ok(changed > 0)
}

/// 删除指定文件当前归属的请求及其读取状态，返回受影响的本地日期。
pub fn reset_file(
    connection: &mut Connection,
    plugin_id: &str,
    stream_id: &str,
    path: &Path,
    tz: &TimeZone,
) -> Result<BTreeSet<Date>, StoreError> {
    let path = file_path(path)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_zone(&tx, tz)?;
    let file_id: Option<i64> = tx
        .query_row(
            "SELECT id FROM files WHERE plugin_id = ?1 AND stream_id = ?2 AND path = ?3",
            params![plugin_id, stream_id, path],
            |row| row.get(0),
        )
        .optional()?;
    let mut affected = BTreeSet::new();
    if let Some(id) = file_id {
        {
            let mut query = tx.prepare(&format!(
                "SELECT {CONTRIBUTION_COLUMNS} FROM usage_events WHERE file_id = ?1",
            ))?;
            let mut rows = query.query([id])?;
            while let Some(row) = rows.next()? {
                let item = Contribution::read(row, 0)?;
                let day = item.day(tz);
                item.remove(&tx, day)?;
                affected.insert(day);
            }
        }
        tx.execute("DELETE FROM usage_events WHERE file_id = ?1", [id])?;
        crate::session_names::reset_file_infos(&tx, id)?;
        remove_source(&tx, id, plugin_id, tz, &mut affected)?;
        tx.execute("DELETE FROM files WHERE id = ?1", [id])?;
    }
    tx.commit()?;
    Ok(affected)
}

/// 删除本地日期早于 `before` 的请求并重建受影响日期的汇总，同一事务内记录清理截止日期。
/// 截止日期取已记录值与 `before` 中较晚者，只前进不回退。返回受影响的本地日期。
pub(crate) fn purge(
    connection: &mut Connection,
    before: Date,
    tz: &TimeZone,
) -> Result<BTreeSet<Date>, StoreError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_zone(&tx, tz)?;
    let cutoff = read_purge_before(&tx)?.map_or(before, |stored| stored.max(before));
    // 本地日期早于截止日期的请求，其 UTC 时间必早于截止日期的 UTC 午夜后 26 小时。
    // 以同一查询上界取候选，再逐行核对本地日期。
    let (_, search_end) = day_search_bounds(cutoff)?;
    let mut affected = BTreeSet::new();
    let mut expired = Vec::new();
    {
        let mut query = tx.prepare("SELECT id, ts FROM usage_events WHERE ts < ?1")?;
        let mut rows = query.query([search_end])?;
        while let Some(row) = rows.next()? {
            let day = Timestamp::from_millisecond(row.get(1)?)?
                .to_zoned(tz.clone())
                .date();
            if day < cutoff {
                expired.push(row.get::<_, i64>(0)?);
                affected.insert(day);
            }
        }
    }
    {
        let mut delete_timing = tx.prepare(
            "DELETE FROM request_timing_sources WHERE (plugin_id, dedup) =
             (SELECT plugin_id, dedup FROM usage_events WHERE id = ?1)",
        )?;
        let mut delete = tx.prepare("DELETE FROM usage_events WHERE id = ?1")?;
        for id in expired {
            delete_timing.execute([id])?;
            delete.execute([id])?;
        }
    }
    rebuild_days(&tx, &affected, tz)?;
    tx.execute(
        "INSERT INTO app_state (key, value) VALUES ('purge_before', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [cutoff.to_string()],
    )?;
    tx.commit()?;
    Ok(affected)
}

/// 读取已记录的清理截止日期，值不是有效日期时返回错误。
fn read_purge_before(tx: &Transaction<'_>) -> Result<Option<Date>, StoreError> {
    let stored: Option<String> = tx
        .query_row(
            "SELECT value FROM app_state WHERE key = 'purge_before'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    stored
        .map(|value| {
            value
                .parse::<Date>()
                .map_err(|_| StoreError::InvalidStoredValue("purge_before"))
        })
        .transpose()
}

/// 重算指定的（服务商，模型）组合，返回受影响的本地日期。
pub fn reprice(
    connection: &mut Connection,
    groups: &[(Option<String>, String)],
    pricer: &Pricer,
    tz: &TimeZone,
) -> Result<BTreeSet<Date>, StoreError> {
    reprice_with_state(connection, groups, None, pricer, tz)
}

/// 重算指定的（服务商，模型）组合并重建受影响日期的日汇总；
/// 当 `digests` 为 `Some`（最后一批）时，在同一事务内写入 `pricing_state`。
pub fn reprice_with_state(
    connection: &mut Connection,
    groups: &[(Option<String>, String)],
    digests: Option<&BTreeMap<String, String>>,
    pricer: &Pricer,
    tz: &TimeZone,
) -> Result<BTreeSet<Date>, StoreError> {
    let groups = groups
        .iter()
        .map(|(provider, model)| (None, provider.as_deref(), model.as_str()));
    reprice_transaction(connection, groups, &[], None, digests, pricer, tz)
}

#[derive(Default)]
pub(crate) struct RepriceProgress<'a> {
    pub plan: Option<&'a model::RepricePlan>,
    pub transient_target: Option<&'a str>,
}

pub(crate) fn reprice_scoped_with_state(
    connection: &mut Connection,
    groups: &[model::RepriceGroup],
    legacy_before: &[(model::RepriceGroup, model::PriceFrom)],
    progress: RepriceProgress<'_>,
    digests: Option<&BTreeMap<String, String>>,
    pricer: &Pricer,
    tz: &TimeZone,
) -> Result<BTreeSet<Date>, StoreError> {
    let scoped = groups.iter().map(|group| {
        (
            Some(group.plugin_id.as_str()),
            group.provider.as_deref(),
            group.model.as_str(),
        )
    });
    reprice_transaction(
        connection,
        scoped,
        legacy_before,
        Some((groups, progress)),
        digests,
        pricer,
        tz,
    )
}

fn reprice_transaction<'a>(
    connection: &mut Connection,
    groups: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>, &'a str)>,
    legacy_before: &[(model::RepriceGroup, model::PriceFrom)],
    progress: Option<(&[model::RepriceGroup], RepriceProgress<'_>)>,
    digests: Option<&BTreeMap<String, String>>,
    pricer: &Pricer,
    tz: &TimeZone,
) -> Result<BTreeSet<Date>, StoreError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_zone(&tx, tz)?;
    let mut affected = BTreeSet::new();
    for (plugin_id, provider, model) in groups {
        reprice_group(&tx, plugin_id, provider, model, pricer, tz, &mut affected)?;
    }
    for (group, first) in legacy_before {
        let at = first.timestamp();
        // 按库存整数毫秒上取整，使亚毫秒生效时刻也保留严格的 < 比较。
        let ms = at.as_millisecond();
        let cutoff = if Timestamp::from_millisecond(ms)? < at {
            ms + 1
        } else {
            ms
        };
        let mut stmt = tx.prepare_cached(
            "UPDATE usage_events SET status = ?1
             WHERE provider IS ?2 AND model = ?3 AND plugin_id = ?4
               AND status <> 0 AND status = ?5 AND ts < ?6
             RETURNING ts",
        )?;
        let timestamps = stmt.query_map(
            params![
                i64::from(PricingStatus::NoEffectivePrice),
                group.provider.as_deref(),
                group.model,
                group.plugin_id,
                i64::from(PricingStatus::UnpricedVariant),
                cutoff,
            ],
            |row| row.get::<_, i64>(0),
        )?;
        for timestamp in timestamps {
            affected.insert(
                Timestamp::from_millisecond(timestamp?)?
                    .to_zoned(tz.clone())
                    .date(),
            );
        }
    }
    if let Some((scopes, progress)) = progress {
        if digests.is_some()
            && let Some(target) = progress.transient_target
        {
            // 定向核价：只读此前中断目标下真正写入的请求，不把其整个组合当成已处理。
            let ids = tx
                .prepare_cached(
                    "SELECT u.id FROM reprice_ingest p CROSS JOIN usage_events u
                 ON u.plugin_id=p.plugin_id AND u.dedup=p.dedup WHERE p.target<>?1",
                )?
                .query_map([target], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            reprice_events(&tx, &ids, pricer, tz, &mut affected)?;
            tx.execute("DELETE FROM reprice_ingest", [])?;
        }
        crate::pricing_state::checkpoint(&tx, progress.plan, scopes, digests.is_some())?;
    }
    rebuild_days(&tx, &affected, tz)?;
    if let Some(digests) = digests {
        replace_pricing_state(&tx, digests)?;
    }
    tx.commit()?;
    Ok(affected)
}

fn reprice_group(
    tx: &Transaction<'_>,
    plugin_id: Option<&str>,
    provider: Option<&str>,
    model: &str,
    pricer: &Pricer,
    tz: &TimeZone,
    affected: &mut BTreeSet<Date>,
) -> Result<(), StoreError> {
    let row_id = |row: &Row<'_>| row.get::<_, i64>(0);
    let ids = if let Some(plugin_id) = plugin_id {
        tx.prepare_cached(
            "SELECT id FROM usage_events
             WHERE provider IS ?1 AND model = ?2 AND plugin_id = ?3 ORDER BY id",
        )?
        .query_map(params![provider, model, plugin_id], row_id)?
        .collect::<Result<Vec<_>, _>>()?
    } else {
        tx.prepare_cached(
            "SELECT id FROM usage_events
             WHERE provider IS ?1 AND model = ?2 ORDER BY id",
        )?
        .query_map(params![provider, model], row_id)?
        .collect::<Result<Vec<_>, _>>()?
    };
    reprice_events(tx, &ids, pricer, tz, affected)
}

fn reprice_events(
    tx: &Transaction<'_>,
    ids: &[i64],
    pricer: &Pricer,
    tz: &TimeZone,
    affected: &mut BTreeSet<Date>,
) -> Result<(), StoreError> {
    let mut update = tx.prepare_cached(
        "UPDATE usage_events SET status = ?1, price_model = ?2, price_from = ?3,
           tier = ?4, currency = ?5, cost = ?6
         WHERE id = ?7 AND (status IS NOT ?1 OR price_model IS NOT ?2 OR price_from IS NOT ?3
           OR tier IS NOT ?4 OR currency IS NOT ?5 OR cost IS NOT ?6)",
    )?;
    for chunk in ids.chunks(REPRICE_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let page = tx
            .prepare_cached(&format!(
                "SELECT {CONTRIBUTION_COLUMNS}, usage_events.id, stream_id, dedup, provider, service_tier,
                        session, projects.path, subagent, granularity, reported_cost, reported_currency,
                        usage_events.session_title, usage_events.effort
                 FROM usage_events
                 JOIN files ON files.id = file_id
                 LEFT JOIN projects ON projects.id = project_id
                 WHERE usage_events.id IN ({placeholders})
                 ORDER BY usage_events.id",
            ))?
            .query_and_then(params_from_iter(chunk), read_for_reprice)?
            .collect::<Result<Vec<_>, StoreError>>()?;
        for (id, item, record) in page {
            let price = checked_price(pricer, &record)?;
            // 整个模型没有可用来源时保留已核算的历史快照；有来源但不适用的档位不能沿用旧价。
            if price.status == PricingStatus::UnpricedModel && item.status == PricingStatus::Priced
            {
                continue;
            }
            let day = item.day(tz);
            let currency = price.cost.map(|money| currency_name(money.currency));
            let cost = price.cost.map(|money| money.nano);
            let changed = update.execute(params![
                i64::from(price.status),
                price.price_model,
                price.price_from.map(|date| date.to_string()),
                price.tier,
                currency,
                cost,
                id,
            ])?;
            if changed != 0 {
                affected.insert(day);
            }
        }
    }
    Ok(())
}

fn read_for_reprice(row: &Row<'_>) -> Result<(i64, Contribution, UsageRecord), StoreError> {
    let item = Contribution::read(row, 0)?;
    let granularity = match row.get::<_, i64>(24)? {
        0 => Granularity::Request,
        1 => Granularity::Aggregate,
        _ => return Err(StoreError::InvalidStoredValue("granularity")),
    };
    let reported_cost = match (row.get(25)?, row.get::<_, Option<String>>(26)?.as_deref()) {
        (None, None) => None,
        (Some(nano), Some("USD")) => Some(Money {
            nano,
            currency: Currency::Usd,
        }),
        (Some(nano), Some("CNY")) => Some(Money {
            nano,
            currency: Currency::Cny,
        }),
        _ => {
            return Err(StoreError::InvalidStoredValue(
                "reported_cost / reported_currency",
            ));
        }
    };
    let record = UsageRecord {
        plugin_id: item.plugin_id.clone(),
        stream_id: row.get(17)?,
        dedup: row.get(18)?,
        // 去重组成仅供样本与开发工具使用，数据库只保存摘要。
        dedup_parts: Vec::new(),
        ts: item.ts,
        model: item.model.clone(),
        provider: row.get(19)?,
        service_tier: row.get::<_, String>(20)?.parse()?,
        session: row.get(21)?,
        session_title: row.get(27)?,
        effort: row.get(28)?,
        cwd: row.get(22)?,
        subagent: row.get(23)?,
        granularity,
        tokens: item.tokens.clone(),
        reported_cost,
        duration_ms: item.duration_ms,
        first_token_ms: item.first_token_ms,
    };
    Ok((row.get(16)?, item, record))
}

pub(crate) fn set_update_notice(
    connection: &Connection,
    version: Option<&str>,
) -> Result<(), StoreError> {
    if let Some(version) = version {
        connection.execute(
            "INSERT INTO app_state (key, value) VALUES ('update_notice_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [version],
        )?;
    } else {
        connection.execute(
            "DELETE FROM app_state WHERE key = 'update_notice_version'",
            [],
        )?;
    }
    Ok(())
}
