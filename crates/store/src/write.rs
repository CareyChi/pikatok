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

pub(crate) fn write_usage_batch(
    connection: &mut Connection,
    records: &[(UsageRecord, DuplicatePolicy)],
    file: UsageFile<'_>,
    pricer: &Pricer,
    tz: &TimeZone,
    bulk: bool,
) -> Result<WriteStats, StoreError> {
    let limit = if bulk { BULK_BATCH_SIZE } else { BATCH_SIZE };
    if records.len() > limit {
        return Err(StoreError::BatchTooLarge(records.len()));
    }
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_zone(&tx, tz)?;
    let purge_before = read_purge_before(&tx)?;
    let (file_id, plugin_id, stream_id) = match file {
        UsageFile::Existing(id) => {
            let (plugin, stream) = tx.query_row(
                "SELECT plugin_id, stream_id FROM files WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            (id, plugin, stream)
        }
        UsageFile::State(state) => (
            upsert_file(&tx, state)?,
            state.plugin_id.clone(),
            state.stream_id.clone(),
        ),
    };
    let mut stats = WriteStats::default();
    let mut find = tx.prepare_cached(&format!(
        "SELECT {CONTRIBUTION_COLUMNS} FROM usage_events WHERE plugin_id = ?1 AND dedup = ?2",
    ))?;
    let mut select_project = None;
    let mut insert_project = None;
    let mut projects = HashMap::new();
    let mut save = None;
    let mut rollup = RollupAppender::default();
    for (record, policy) in records {
        if record.plugin_id != plugin_id || record.stream_id != stream_id {
            return Err(StoreError::FileScopeMismatch);
        }
        let cwd = record.cwd.as_deref();
        let mut record = Cow::Borrowed(record);
        let timestamp = Timestamp::from_millisecond(record.ts.as_millisecond())?;
        if timestamp != record.ts {
            record.to_mut().ts = timestamp;
        }
        // 早于清理截止日期的记录在去重查找之前丢弃，不改动已有的同键记录。
        if purge_before.is_some_and(|before| timestamp.to_zoned(tz.clone()).date() < before) {
            stats.purged += 1;
            continue;
        }
        let mut rows = find.query(params![record.plugin_id, record.dedup])?;
        let old = rows
            .next()?
            .map(|row| Contribution::read(row, 0))
            .transpose()?;
        drop(rows);
        if old.is_some() && *policy == DuplicatePolicy::Ignore {
            stats.ignored += 1;
            continue;
        }

        if let Some(old) = &old
            && *policy == DuplicatePolicy::Max
        {
            let record = record.to_mut();
            record.tokens.input = record.tokens.input.max(old.tokens.input);
            record.tokens.cache_read = record.tokens.cache_read.max(old.tokens.cache_read);
            record.tokens.cache_write_5m =
                record.tokens.cache_write_5m.max(old.tokens.cache_write_5m);
            record.tokens.cache_write_1h =
                record.tokens.cache_write_1h.max(old.tokens.cache_write_1h);
            record.tokens.output = record.tokens.output.max(old.tokens.output);
            record.tokens.reasoning = record.tokens.reasoning.max(old.tokens.reasoning);
        }
        let project = if let Some(path) = cwd {
            let id = match projects.get(path) {
                Some(&id) => id,
                None => {
                    let id = project_id(&tx, &mut select_project, &mut insert_project, path)?;
                    projects.insert(path, id);
                    id
                }
            };
            Some(id)
        } else {
            None
        };
        let price = checked_price(pricer, &record)?;
        let saved = save_record(
            batch_statement(&tx, &mut save, SAVE_RECORD_SQL)?,
            &record,
            file_id,
            project,
            &price,
        )?;
        if let Some(old) = old {
            if *policy == DuplicatePolicy::Max {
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
        };
        let day = item.day(tz);
        rollup.add(&tx, item, day, bulk)?;
        stats.affected_days.insert(day);
    }
    rollup.flush(&tx)?;
    drop((find, select_project, insert_project, save, rollup));
    tx.commit()?;
    Ok(stats)
}

fn file_path(path: &Path) -> Result<&str, StoreError> {
    if !path.is_absolute() {
        return Err(StoreError::InvalidFilePath);
    }
    path.to_str().ok_or(StoreError::InvalidFilePath)
}

/// 文件行不存在，或插件页展示的状态（坏记录数、最近错误、不适用）与 `state` 不同。
pub(crate) fn file_status_changed(
    connection: &Connection,
    state: &FileState,
) -> Result<bool, StoreError> {
    let path = file_path(&state.path)?;
    let stored: Option<(u64, Option<String>, bool)> = connection
        .query_row(
            "SELECT bad_records, last_error, inapplicable FROM files
             WHERE plugin_id = ?1 AND stream_id = ?2 AND path = ?3",
            params![state.plugin_id, state.stream_id, path],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(stored
        != Some((
            state.bad_records,
            state.last_error.clone(),
            state.inapplicable,
        )))
}

fn upsert_file(tx: &Transaction<'_>, state: &FileState) -> Result<i64, StoreError> {
    let path = file_path(&state.path)?;
    let cursor = state
        .cursor
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let context = serde_json::to_string(&state.context)?;
    Ok(tx.query_row(
        "INSERT INTO files (plugin_id, stream_id, path, file_key, size, mtime, offset, cursor,
                            context, bad_records, last_error, inapplicable, read_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(plugin_id, stream_id, path) DO UPDATE SET
           file_key = excluded.file_key, size = excluded.size, mtime = excluded.mtime,
           offset = excluded.offset, cursor = excluded.cursor, context = excluded.context,
           bad_records = excluded.bad_records, last_error = excluded.last_error,
           inapplicable = excluded.inapplicable, read_at = excluded.read_at
         RETURNING id",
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
    )?)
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

const SAVE_RECORD_SQL: &str = "INSERT INTO usage_events
           (plugin_id, file_id, dedup, ts, model, provider, service_tier, session, project_id,
            subagent, granularity, input, cache_read, cache_write_5m, cache_write_1h, output,
            reasoning, reported_cost, reported_currency, status, price_model, price_from, tier, currency, cost, session_title)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                 ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)
         ON CONFLICT(plugin_id, dedup) DO UPDATE SET
           file_id = excluded.file_id, ts = excluded.ts, model = excluded.model,
           provider = excluded.provider, service_tier = excluded.service_tier, session = excluded.session,
           project_id = excluded.project_id, subagent = excluded.subagent, granularity = excluded.granularity,
           input = excluded.input, cache_read = excluded.cache_read, cache_write_5m = excluded.cache_write_5m,
           cache_write_1h = excluded.cache_write_1h, output = excluded.output, reasoning = excluded.reasoning,
           reported_cost = excluded.reported_cost, reported_currency = excluded.reported_currency,
           status = excluded.status, price_model = excluded.price_model, price_from = excluded.price_from,
           tier = excluded.tier, currency = excluded.currency, cost = excluded.cost,
           session_title = excluded.session_title
         WHERE (file_id, ts, model, provider, service_tier, session, project_id, subagent, granularity,
                input, cache_read, cache_write_5m, cache_write_1h, output, reasoning,
                reported_cost, reported_currency, status, price_model, price_from, tier, currency, cost, session_title)
           IS NOT (excluded.file_id, excluded.ts, excluded.model, excluded.provider,
                excluded.service_tier, excluded.session, excluded.project_id, excluded.subagent,
                excluded.granularity, excluded.input, excluded.cache_read, excluded.cache_write_5m,
                excluded.cache_write_1h, excluded.output, excluded.reasoning, excluded.reported_cost,
                excluded.reported_currency, excluded.status, excluded.price_model,
                excluded.price_from, excluded.tier, excluded.currency, excluded.cost, excluded.session_title)";

/// 返回是否插入或改动了行。
fn save_record(
    statement: &mut Statement<'_>,
    record: &UsageRecord,
    file_id: i64,
    project: Option<i64>,
    price: &Priced,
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
        let mut delete = tx.prepare("DELETE FROM usage_events WHERE id = ?1")?;
        for id in expired {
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
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_zone(&tx, tz)?;
    let mut affected = BTreeSet::new();
    for (provider, model) in groups {
        reprice_group(&tx, provider.as_deref(), model, pricer, tz, &mut affected)?;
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
    provider: Option<&str>,
    model: &str,
    pricer: &Pricer,
    tz: &TimeZone,
    affected: &mut BTreeSet<Date>,
) -> Result<(), StoreError> {
    let ids = tx
        .prepare_cached(
            "SELECT id FROM usage_events
             WHERE provider IS ?1 AND model = ?2 ORDER BY id",
        )?
        .query_map(params![provider, model], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut update = tx.prepare_cached(
        "UPDATE usage_events SET status = ?1, price_model = ?2, price_from = ?3,
           tier = ?4, currency = ?5, cost = ?6 WHERE id = ?7",
    )?;
    for chunk in ids.chunks(REPRICE_CHUNK_SIZE) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let page = tx
            .prepare_cached(&format!(
                "SELECT {CONTRIBUTION_COLUMNS}, usage_events.id, stream_id, dedup, provider, service_tier,
                        session, projects.path, subagent, granularity, reported_cost, reported_currency,
                        usage_events.session_title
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
            let day = item.day(tz);
            let currency = price.cost.map(|money| currency_name(money.currency));
            let cost = price.cost.map(|money| money.nano);
            update.execute(params![
                i64::from(price.status),
                price.price_model,
                price.price_from.map(|date| date.to_string()),
                price.tier,
                currency,
                cost,
                id,
            ])?;
            affected.insert(day);
        }
    }
    Ok(())
}

fn read_for_reprice(row: &Row<'_>) -> Result<(i64, Contribution, UsageRecord), StoreError> {
    let item = Contribution::read(row, 0)?;
    let granularity = match row.get::<_, i64>(22)? {
        0 => Granularity::Request,
        1 => Granularity::Aggregate,
        _ => return Err(StoreError::InvalidStoredValue("granularity")),
    };
    let reported_cost = match (row.get(23)?, row.get::<_, Option<String>>(24)?.as_deref()) {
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
        stream_id: row.get(15)?,
        dedup: row.get(16)?,
        // 去重组成仅供样本与开发工具使用，数据库只保存摘要。
        dedup_parts: Vec::new(),
        ts: item.ts,
        model: item.model.clone(),
        provider: row.get(17)?,
        service_tier: row.get::<_, String>(18)?.parse()?,
        session: row.get(19)?,
        session_title: row.get(25)?,
        cwd: row.get(20)?,
        subagent: row.get(21)?,
        granularity,
        tokens: item.tokens.clone(),
        reported_cost,
    };
    Ok((row.get(14)?, item, record))
}
