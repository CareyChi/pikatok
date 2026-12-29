use std::collections::{BTreeSet, HashMap};

use jiff::{Timestamp, Unit, civil::Date, tz::TimeZone};
use model::{PricingStatus, TokenCounts};
use rusqlite::{
    CachedStatement, OptionalExtension, Row, Statement, Transaction, TransactionBehavior, params,
    types::Type,
};

use crate::StoreError;

pub(crate) const CONTRIBUTION_COLUMNS: &str =
    "ts, usage_events.plugin_id, model, project_id, status, tier, currency,
     input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, duration_ms, first_token_ms";

const ADD_CONTRIBUTION_SQL: &str = "INSERT INTO daily_rollup
   (day, plugin_id, model, project_id, status, tier, currency, requests,
    input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost,
    timed_output, timed_duration_ms, timed_first_token_ms, first_token_requests)
 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)
 ON CONFLICT(day, plugin_id, model, project_id, status, tier, currency) DO UPDATE SET
   requests = requests + excluded.requests, input = input + excluded.input,
   cache_read = cache_read + excluded.cache_read,
   cache_write_5m = cache_write_5m + excluded.cache_write_5m,
   cache_write_1h = cache_write_1h + excluded.cache_write_1h,
   output = output + excluded.output, reasoning = reasoning + excluded.reasoning,
   cost = cost + excluded.cost,
   timed_output = timed_output + excluded.timed_output,
   timed_duration_ms = timed_duration_ms + excluded.timed_duration_ms,
   timed_first_token_ms = timed_first_token_ms + excluded.timed_first_token_ms,
   first_token_requests = first_token_requests + excluded.first_token_requests
 RETURNING requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost,
           timed_output, timed_duration_ms, timed_first_token_ms, first_token_requests";

const UPDATE_CONTRIBUTION_SQL: &str = "UPDATE daily_rollup SET
   requests = requests + ?8, input = input + ?9, cache_read = cache_read + ?10,
   cache_write_5m = cache_write_5m + ?11, cache_write_1h = cache_write_1h + ?12,
   output = output + ?13, reasoning = reasoning + ?14, cost = cost + ?15,
   timed_output = timed_output + ?16, timed_duration_ms = timed_duration_ms + ?17,
   timed_first_token_ms = timed_first_token_ms + ?18, first_token_requests = first_token_requests + ?19
 WHERE day = ?1 AND plugin_id = ?2 AND model = ?3 AND project_id = ?4
   AND status = ?5 AND tier = ?6 AND currency = ?7
 RETURNING requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost,
           timed_output, timed_duration_ms, timed_first_token_ms, first_token_requests";

pub(crate) struct Contribution {
    pub ts: Timestamp,
    pub plugin_id: String,
    pub model: String,
    pub project_id: Option<i64>,
    pub status: PricingStatus,
    pub tier: Option<u8>,
    pub currency: Option<String>,
    pub tokens: TokenCounts,
    pub cost: Option<i64>,
    pub duration_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
}

impl Contribution {
    pub(crate) fn read(row: &Row<'_>, start: usize) -> Result<Self, StoreError> {
        Ok(Self {
            ts: Timestamp::from_millisecond(row.get(start)?)?,
            plugin_id: row.get(start + 1)?,
            model: row.get(start + 2)?,
            project_id: row.get(start + 3)?,
            status: PricingStatus::try_from(row.get::<_, i64>(start + 4)?)?,
            tier: row.get(start + 5)?,
            currency: row.get(start + 6)?,
            tokens: TokenCounts {
                input: row.get(start + 7)?,
                cache_read: row.get(start + 8)?,
                cache_write_5m: row.get(start + 9)?,
                cache_write_1h: row.get(start + 10)?,
                output: row.get(start + 11)?,
                reasoning: row.get(start + 12)?,
            },
            cost: row.get(start + 13)?,
            duration_ms: row.get(start + 14)?,
            first_token_ms: row.get(start + 15)?,
        })
    }

    fn timed(&self) -> (u64, u64) {
        match self.duration_ms {
            Some(ms) if ms > 0 => (self.tokens.output, ms),
            _ => (0, 0),
        }
    }

    pub(crate) fn day(&self, tz: &TimeZone) -> Date {
        self.ts.to_zoned(tz.clone()).date()
    }

    pub(crate) fn add(&self, tx: &Transaction<'_>, day: Date) -> Result<(), StoreError> {
        let mut statement = tx.prepare_cached(ADD_CONTRIBUTION_SQL)?;
        let deltas = self.deltas(1)?;
        apply_rollup_deltas(
            tx,
            &day.to_string(),
            &self.plugin_id,
            &self.model,
            self.project_id.unwrap_or(0),
            i64::from(self.status),
            self.tier.map_or(-1, i64::from),
            self.currency.as_deref().unwrap_or(""),
            deltas,
            &mut statement,
        )
        .map(|_| ())
    }

    pub(crate) fn remove(&self, tx: &Transaction<'_>, day: Date) -> Result<(), StoreError> {
        let mut statement = tx.prepare_cached(UPDATE_CONTRIBUTION_SQL)?;
        let deltas = self.deltas(-1)?;
        apply_rollup_deltas(
            tx,
            &day.to_string(),
            &self.plugin_id,
            &self.model,
            self.project_id.unwrap_or(0),
            i64::from(self.status),
            self.tier.map_or(-1, i64::from),
            self.currency.as_deref().unwrap_or(""),
            deltas,
            &mut statement,
        )
        .map(|_| ())
    }

    fn deltas(&self, sign: i64) -> Result<[i64; 12], StoreError> {
        let (timed_output, timed_duration_ms) = self.timed();
        let raw = [
            1i128,
            i128::from(self.tokens.input),
            i128::from(self.tokens.cache_read),
            i128::from(self.tokens.cache_write_5m),
            i128::from(self.tokens.cache_write_1h),
            i128::from(self.tokens.output),
            i128::from(self.tokens.reasoning),
            i128::from(self.cost.unwrap_or(0)),
            i128::from(timed_output),
            i128::from(timed_duration_ms),
            i128::from(self.first_token_ms.unwrap_or(0)),
            i128::from(self.first_token_ms.is_some()),
        ];
        let mut out = [0i64; 12];
        for (index, (slot, value)) in out.iter_mut().zip(raw).enumerate() {
            *slot = i64::try_from(value * i128::from(sign)).map_err(|_| {
                rusqlite::Error::InvalidColumnType(index, ROLLUP_COLUMNS[index].into(), Type::Real)
            })?;
        }
        Ok(out)
    }
}

const ROLLUP_COLUMNS: [&str; 12] = [
    "requests",
    "input",
    "cache_read",
    "cache_write_5m",
    "cache_write_1h",
    "output",
    "reasoning",
    "cost",
    "timed_output",
    "timed_duration_ms",
    "timed_first_token_ms",
    "first_token_requests",
];

#[allow(clippy::too_many_arguments)]
fn apply_rollup_deltas(
    tx: &Transaction<'_>,
    day: &str,
    plugin_id: &str,
    model: &str,
    project: i64,
    status: i64,
    tier: i64,
    currency: &str,
    deltas: [i64; 12],
    statement: &mut Statement<'_>,
) -> Result<[i64; 12], StoreError> {
    let totals = statement
        .query_row(
            params![
                day, plugin_id, model, project, status, tier, currency, deltas[0], deltas[1],
                deltas[2], deltas[3], deltas[4], deltas[5], deltas[6], deltas[7], deltas[8],
                deltas[9], deltas[10], deltas[11],
            ],
            |row| {
                // SQLite 整数运算溢出会转成 REAL，读取 i64 时必须报错并回滚。
                let mut totals = [0_i64; 12];
                for (index, total) in totals.iter_mut().enumerate() {
                    *total = row.get(index)?;
                }
                Ok(totals)
            },
        )
        .optional()?
        .ok_or(StoreError::InconsistentRollup)?;
    if totals.iter().any(|&total| total < 0) {
        return Err(StoreError::InconsistentRollup);
    }
    if totals[0] == 0 {
        if totals[1..].iter().any(|&total| total != 0) {
            return Err(StoreError::InconsistentRollup);
        }
        tx.prepare_cached(
            "DELETE FROM daily_rollup WHERE day = ?1 AND plugin_id = ?2 AND model = ?3
               AND project_id = ?4 AND status = ?5 AND tier = ?6 AND currency = ?7",
        )?
        .execute(params![
            day, plugin_id, model, project, status, tier, currency
        ])?;
    }
    Ok(totals)
}

#[derive(Hash, PartialEq, Eq)]
struct RollupKey {
    day: Date,
    plugin_id: String,
    model: String,
    project_id: i64,
    status: i64,
    tier: i64,
    currency: String,
}

/// 事务级日汇总聚合器：在内存中合并同一事务内的全部新增量，遇到旧行回减前先落库。
#[derive(Default)]
pub(crate) struct RollupAppender {
    deltas: HashMap<RollupKey, [i64; 12]>,
}

impl RollupAppender {
    pub(crate) fn add(&mut self, item: &Contribution, day: Date) -> Result<(), StoreError> {
        let key = RollupKey {
            day,
            plugin_id: item.plugin_id.clone(),
            model: item.model.clone(),
            project_id: item.project_id.unwrap_or(0),
            status: i64::from(item.status),
            tier: item.tier.map_or(-1, i64::from),
            currency: item.currency.clone().unwrap_or_default(),
        };
        let raw = item.deltas(1)?;
        let entry = self.deltas.entry(key).or_insert([0; 12]);
        for (index, (slot, value)) in entry.iter_mut().zip(raw).enumerate() {
            *slot = i64::try_from(i128::from(*slot) + i128::from(value)).map_err(|_| {
                rusqlite::Error::InvalidColumnType(index, ROLLUP_COLUMNS[index].into(), Type::Real)
            })?;
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self, tx: &Transaction<'_>) -> Result<(), StoreError> {
        if self.deltas.is_empty() {
            return Ok(());
        }
        let mut insert_stmt: Option<CachedStatement<'_>> = None;
        for (key, deltas) in self.deltas.drain() {
            if deltas == [0; 12] {
                continue;
            }
            let stmt = match insert_stmt.as_mut() {
                Some(stmt) => stmt,
                None => insert_stmt.insert(tx.prepare_cached(ADD_CONTRIBUTION_SQL)?),
            };
            apply_rollup_deltas(
                tx,
                &key.day.to_string(),
                &key.plugin_id,
                &key.model,
                key.project_id,
                key.status,
                key.tier,
                &key.currency,
                deltas,
                stmt,
            )?;
        }
        Ok(())
    }
}

fn zone_name(tz: &TimeZone) -> Result<&str, StoreError> {
    tz.iana_name().ok_or(StoreError::UnnamedTimeZone)
}

/// 已记录的时区必须匹配。未记录时返回 false，写入、文件重置和重算仍可继续。
/// K05 写线程启动时须先全量重建以记录时区，部分重建要求时区已记录。
pub(crate) fn check_zone(tx: &Transaction<'_>, tz: &TimeZone) -> Result<bool, StoreError> {
    let requested = zone_name(tz)?;
    let stored: Option<String> = tx
        .query_row(
            "SELECT value FROM app_state WHERE key = 'rollup_tz'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let Some(stored) = stored else {
        return Ok(false);
    };
    if stored != requested {
        return Err(StoreError::RollupTimeZoneChanged {
            stored,
            requested: requested.into(),
        });
    }
    Ok(true)
}

/// 重建指定日期的汇总，要求已记录且匹配的 IANA 时区。
/// 传入 None 时全量重建并在同一事务内记录时区，未记录或切换时区时须走此路径。
/// 写入、文件重置和重算允许未记录时区，K05 写线程启动时须先全量重建。
pub fn rebuild_rollup(
    connection: &mut rusqlite::Connection,
    dates: Option<&BTreeSet<Date>>,
    tz: &TimeZone,
) -> Result<(), StoreError> {
    let name = zone_name(tz)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(dates) = dates {
        if !check_zone(&tx, tz)? {
            return Err(StoreError::RollupTimeZoneUnset);
        }
        rebuild_days(&tx, dates, tz)?;
        if dates.is_empty() {
            return Ok(());
        }
    } else {
        tx.execute("DELETE FROM daily_rollup", [])?;
        let mut query = tx.prepare(&format!("SELECT {CONTRIBUTION_COLUMNS} FROM usage_events"))?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let item = Contribution::read(row, 0)?;
            item.add(&tx, item.day(tz))?;
        }
        tx.execute(
            "INSERT INTO app_state (key, value) VALUES ('rollup_tz', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [name],
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// 逐日重建汇总：先删除该日的全部汇总行，再按该日的请求重新累加。时区核对与事务由调用方负责。
pub(crate) fn rebuild_days(
    tx: &Transaction<'_>,
    dates: &BTreeSet<Date>,
    tz: &TimeZone,
) -> Result<(), StoreError> {
    for &day in dates {
        tx.prepare_cached("DELETE FROM daily_rollup WHERE day = ?1")?
            .execute([day.to_string()])?;
        let (start, end) = day_search_bounds(day)?;
        let mut query = tx.prepare_cached(&format!(
            "SELECT {CONTRIBUTION_COLUMNS} FROM usage_events WHERE ts >= ?1 AND ts < ?2",
        ))?;
        let mut rows = query.query(params![start, end])?;
        while let Some(row) = rows.next()? {
            let item = Contribution::read(row, 0)?;
            if item.day(tz) == day {
                item.add(tx, day)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn day_search_bounds(day: Date) -> Result<(i64, i64), StoreError> {
    const HOUR_MS: i64 = 3_600_000;
    let days = day
        .since((Unit::Day, jiff::civil::date(1970, 1, 1)))?
        .get_days();
    let midnight = i64::from(days) * 24 * HOUR_MS;
    // 保留所有可能的 UTC 偏移，逐行转换可覆盖午夜回拨与跳日。
    Ok((midnight - 26 * HOUR_MS, midnight + 50 * HOUR_MS))
}

/// SQL 不认识账本的 IANA 时区。用与重建相同的日期转换，仅向已有日桶追加新列；
/// 顺序扫描有首字的请求、按完整主键更新，不在每个桶内重扫整张明细。
pub(crate) fn backfill_first_token_days(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let stored: Option<String> = tx
        .query_row(
            "SELECT value FROM app_state WHERE key='rollup_tz'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    // 写线程在接收第一条写入前记录时区。未初始化的账本在写线程启动时完整重建。
    let Some(stored) = stored else {
        return Ok(());
    };
    let tz = TimeZone::get(&stored)?;
    let mut read = tx.prepare(
        "SELECT ts,plugin_id,model,ifnull(project_id,0),status,ifnull(tier,-1),
                ifnull(currency,''),first_token_ms FROM usage_events WHERE first_token_ms IS NOT NULL",
    )?;
    let mut update = tx.prepare(
        "UPDATE daily_rollup SET timed_first_token_ms=timed_first_token_ms+?8,
             first_token_requests=first_token_requests+1
         WHERE day=?1 AND plugin_id=?2 AND model=?3 AND project_id=?4 AND status=?5 AND tier=?6
           AND currency=?7
         RETURNING timed_first_token_ms",
    )?;
    let mut rows = read.query([])?;
    while let Some(row) = rows.next()? {
        let day = Timestamp::from_millisecond(row.get(0)?)?
            .to_zoned(tz.clone())
            .date();
        update.query_row(
            params![
                day.to_string(),
                row.get::<_, rusqlite::types::Value>(1)?,
                row.get::<_, rusqlite::types::Value>(2)?,
                row.get::<_, rusqlite::types::Value>(3)?,
                row.get::<_, rusqlite::types::Value>(4)?,
                row.get::<_, rusqlite::types::Value>(5)?,
                row.get::<_, rusqlite::types::Value>(6)?,
                row.get::<_, rusqlite::types::Value>(7)?
            ],
            |r| r.get::<_, i64>(0),
        )?;
    }
    Ok(())
}
