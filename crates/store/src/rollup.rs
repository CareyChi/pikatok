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
     input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost";

const ADD_CONTRIBUTION_SQL: &str = "INSERT INTO daily_rollup
   (day, plugin_id, model, project_id, status, tier, currency, requests,
    input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost)
 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
 ON CONFLICT(day, plugin_id, model, project_id, status, tier, currency) DO UPDATE SET
   requests = requests + 1, input = input + excluded.input,
   cache_read = cache_read + excluded.cache_read,
   cache_write_5m = cache_write_5m + excluded.cache_write_5m,
   cache_write_1h = cache_write_1h + excluded.cache_write_1h,
   output = output + excluded.output, reasoning = reasoning + excluded.reasoning,
   cost = cost + excluded.cost
 RETURNING requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost";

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
        })
    }

    pub(crate) fn day(&self, tz: &TimeZone) -> Date {
        self.ts.to_zoned(tz.clone()).date()
    }

    pub(crate) fn add(&self, tx: &Transaction<'_>, day: Date) -> Result<(), StoreError> {
        let mut statement = tx.prepare_cached(ADD_CONTRIBUTION_SQL)?;
        self.adjust(tx, day, &mut statement).map(|_| ())
    }

    pub(crate) fn remove(&self, tx: &Transaction<'_>, day: Date) -> Result<(), StoreError> {
        let mut statement = tx.prepare_cached(
            "UPDATE daily_rollup SET
               requests = requests - 1, input = input - ?8, cache_read = cache_read - ?9,
               cache_write_5m = cache_write_5m - ?10, cache_write_1h = cache_write_1h - ?11,
               output = output - ?12, reasoning = reasoning - ?13, cost = cost - ?14
             WHERE day = ?1 AND plugin_id = ?2 AND model = ?3 AND project_id = ?4
               AND status = ?5 AND tier = ?6 AND currency = ?7
             RETURNING requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost",
        )?;
        self.adjust(tx, day, &mut statement).map(|_| ())
    }

    fn adjust(
        &self,
        tx: &Transaction<'_>,
        day: Date,
        statement: &mut Statement<'_>,
    ) -> Result<[i64; 8], StoreError> {
        let day = day.to_string();
        let project = self.project_id.unwrap_or(0);
        let status = i64::from(self.status);
        let tier = self.tier.map_or(-1, i64::from);
        let currency = self.currency.as_deref().unwrap_or("");
        let totals = statement
            .query_row(
                params![
                    day,
                    self.plugin_id,
                    self.model,
                    project,
                    status,
                    tier,
                    currency,
                    self.tokens.input,
                    self.tokens.cache_read,
                    self.tokens.cache_write_5m,
                    self.tokens.cache_write_1h,
                    self.tokens.output,
                    self.tokens.reasoning,
                    self.cost.unwrap_or(0),
                ],
                |row| {
                    // SQLite 整数运算溢出会转成 REAL，读取 i64 时必须报错并回滚。
                    let mut totals = [0_i64; 8];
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
                day,
                self.plugin_id,
                self.model,
                project,
                status,
                tier,
                currency
            ])?;
        }
        Ok(totals)
    }
}

/// 批量导入时按键合并同一批内的新增量，遇到旧行回减前必须先落库。
#[derive(Default)]
pub(crate) struct RollupAppender<'conn> {
    statement: Option<CachedStatement<'conn>>,
    groups: Vec<PendingGroup>,
    last_group: usize,
}

/// 同一（插件、模型、币种）下按（日期、项目、状态、档位）索引的待落库汇总。
struct PendingGroup {
    plugin_id: String,
    model: String,
    currency: Option<String>,
    rows: HashMap<PendingKey, PendingRollup>,
}

type PendingKey = (Date, Option<i64>, i64, i64);

struct PendingRollup {
    first: Contribution,
    day: Date,
    totals: [i64; 8],
    dirty: bool,
}

impl PendingRollup {
    fn add(&mut self, item: &Contribution) -> Result<(), StoreError> {
        const COLUMNS: [&str; 8] = [
            "requests",
            "input",
            "cache_read",
            "cache_write_5m",
            "cache_write_1h",
            "output",
            "reasoning",
            "cost",
        ];
        let deltas = [
            1,
            i128::from(item.tokens.input),
            i128::from(item.tokens.cache_read),
            i128::from(item.tokens.cache_write_5m),
            i128::from(item.tokens.cache_write_1h),
            i128::from(item.tokens.output),
            i128::from(item.tokens.reasoning),
            i128::from(item.cost.unwrap_or(0)),
        ];
        // 逐条检查同一组中的增量，保留 SQLite 整数加法溢出时的错误。
        for (index, (total, delta)) in self.totals.iter_mut().zip(deltas).enumerate() {
            *total = i64::try_from(i128::from(*total) + delta).map_err(|_| {
                rusqlite::Error::InvalidColumnType(index, COLUMNS[index].into(), Type::Real)
            })?;
        }
        self.dirty = true;
        Ok(())
    }
}

impl PendingGroup {
    fn holds(&self, item: &Contribution) -> bool {
        self.plugin_id == item.plugin_id
            && self.model == item.model
            && self.currency == item.currency
    }
}

impl<'conn> RollupAppender<'conn> {
    pub(crate) fn add(
        &mut self,
        tx: &'conn Transaction<'_>,
        item: Contribution,
        day: Date,
        coalesce: bool,
    ) -> Result<(), StoreError> {
        let key = (
            day,
            item.project_id,
            i64::from(item.status),
            item.tier.map_or(-1, i64::from),
        );
        let group = if coalesce {
            self.find_group(&item)
        } else {
            None
        };
        if let Some(index) = group
            && let Some(pending) = self.groups[index].rows.get_mut(&key)
        {
            return pending.add(&item);
        }
        let statement = match self.statement.as_mut() {
            Some(statement) => statement,
            None => self
                .statement
                .insert(tx.prepare_cached(ADD_CONTRIBUTION_SQL)?),
        };
        // 每个键的首条进 SQLite 检查库内原值，后续增量只在检查通过的整数上累加。
        let totals = item.adjust(tx, day, statement)?;
        if coalesce && totals[0] > 0 {
            let index = group.unwrap_or_else(|| {
                self.groups.push(PendingGroup {
                    plugin_id: item.plugin_id.clone(),
                    model: item.model.clone(),
                    currency: item.currency.clone(),
                    rows: HashMap::new(),
                });
                self.groups.len() - 1
            });
            self.last_group = index;
            self.groups[index].rows.insert(
                key,
                PendingRollup {
                    first: item,
                    day,
                    totals,
                    dirty: false,
                },
            );
        }
        Ok(())
    }

    fn find_group(&self, item: &Contribution) -> Option<usize> {
        if self
            .groups
            .get(self.last_group)
            .is_some_and(|group| group.holds(item))
        {
            return Some(self.last_group);
        }
        self.groups.iter().position(|group| group.holds(item))
    }

    pub(crate) fn flush(&mut self, tx: &Transaction<'_>) -> Result<(), StoreError> {
        let mut update = None;
        for group in self.groups.drain(..) {
            for pending in group.rows.into_values().filter(|pending| pending.dirty) {
                let update = match &mut update {
                    Some(update) => update,
                    None => update.insert(tx.prepare_cached(
                        "UPDATE daily_rollup SET requests = ?8, input = ?9, cache_read = ?10,
                             cache_write_5m = ?11, cache_write_1h = ?12, output = ?13,
                             reasoning = ?14, cost = ?15
                         WHERE day = ?1 AND plugin_id = ?2 AND model = ?3 AND project_id = ?4
                           AND status = ?5 AND tier = ?6 AND currency = ?7",
                    )?),
                };
                let item = pending.first;
                let [
                    requests,
                    input,
                    cache_read,
                    cache_write_5m,
                    cache_write_1h,
                    output,
                    reasoning,
                    cost,
                ] = pending.totals;
                update.execute(params![
                    pending.day.to_string(),
                    item.plugin_id,
                    item.model,
                    item.project_id.unwrap_or(0),
                    i64::from(item.status),
                    item.tier.map_or(-1, i64::from),
                    item.currency.as_deref().unwrap_or(""),
                    requests,
                    input,
                    cache_read,
                    cache_write_5m,
                    cache_write_1h,
                    output,
                    reasoning,
                    cost,
                ])?;
            }
        }
        self.last_group = 0;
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
