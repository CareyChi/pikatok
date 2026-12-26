//! 独立请求计时快照：补齐展示元数据，不改变账本的用量或计价。

use std::collections::{BTreeMap, BTreeSet};

use jiff::{civil::Date, tz::TimeZone};
use model::{FileState, RequestTiming};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::{
    StoreError,
    rollup::{CONTRIBUTION_COLUMNS, Contribution, check_zone},
    write::upsert_file_with_status,
};

type Key = [u8; 32];
// NULL 总耗时标记同一来源内的冲突观测，不能用于补录或被其他来源掩盖。
type SourceTiming = (Option<u64>, Option<u64>);

const DURATION_FILLED: i64 = 1;
const FIRST_FILLED: i64 = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Timing {
    pub duration: Option<u64>,
    pub first: Option<u64>,
    pub mask: i64,
}

impl Timing {
    // 还原原生字段，使来源的撤回与普通用量更新都能重新裁决补录。
    pub(crate) fn native(duration: Option<u64>, first: Option<u64>, mask: i64) -> Self {
        Self {
            duration: if mask & DURATION_FILLED == 0 {
                duration
            } else {
                None
            },
            first: if mask & FIRST_FILLED == 0 {
                first
            } else {
                None
            },
            mask: 0,
        }
    }

    pub(crate) fn supplement(
        mut self,
        tx: &Transaction<'_>,
        plugin_id: &str,
        dedup: &Key,
    ) -> Result<Self, StoreError> {
        if self.duration.is_some() && self.first.is_some() {
            return Ok(self);
        }
        let mut stmt = tx.prepare_cached(
            "SELECT DISTINCT duration_ms, first_token_ms FROM request_timing_sources
             WHERE plugin_id=?1 AND dedup=?2 LIMIT 2",
        )?;
        let mut rows = stmt.query(params![plugin_id, dedup])?;
        let Some(row) = rows.next()? else {
            return Ok(self);
        };
        let Some(duration) = row.get::<_, Option<u64>>(0)? else {
            return Ok(self);
        };
        let first: Option<u64> = row.get(1)?;
        // 同键的不同来源若给出不同计时，不选任意赢家。原生已有首字也必须落在总耗时内。
        if rows.next()?.is_some()
            || self.duration.is_some_and(|ms| ms != duration)
            || self.first.is_some_and(|ms| ms > duration)
        {
            return Ok(self);
        }
        if self.duration.is_none() {
            self.duration = Some(duration);
            self.mask |= DURATION_FILLED;
        }
        if self.first.is_none() && first.is_some() {
            self.first = first;
            self.mask |= FIRST_FILLED;
        }
        Ok(self)
    }
}

fn source_rows(
    tx: &Transaction<'_>,
    file_id: i64,
) -> Result<BTreeMap<Key, SourceTiming>, StoreError> {
    let mut stmt = tx.prepare_cached(
        "SELECT dedup, duration_ms, first_token_ms FROM request_timing_sources WHERE file_id=?1",
    )?;
    let rows = stmt.query_map([file_id], |row| {
        Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// 用量可能还没有到，来源记录本身就是待匹配数据，不插入空用量。
fn reconcile(
    tx: &Transaction<'_>,
    plugin_id: &str,
    dedup: &Key,
    tz: &TimeZone,
    days: &mut BTreeSet<Date>,
) -> Result<(), StoreError> {
    let row: Option<(Contribution, Option<u64>, i64)> = {
        let mut stmt = tx.prepare_cached(&format!(
            "SELECT {CONTRIBUTION_COLUMNS}, first_token_ms, timing_filled_mask
             FROM usage_events WHERE plugin_id=?1 AND dedup=?2 AND granularity=0",
        ))?;
        let mut rows = stmt.query(params![plugin_id, dedup])?;
        rows.next()?
            .map(|row| {
                Ok::<_, StoreError>((Contribution::read(row, 0)?, row.get(15)?, row.get(16)?))
            })
            .transpose()?
    };
    let Some((mut item, old_first, old_mask)) = row else {
        return Ok(());
    };
    let old = Timing {
        duration: item.duration_ms,
        first: old_first,
        mask: old_mask,
    };
    let next =
        Timing::native(old.duration, old.first, old.mask).supplement(tx, plugin_id, dedup)?;
    if next == old {
        return Ok(());
    }
    tx.execute(
        "UPDATE usage_events SET duration_ms=?1, first_token_ms=?2, timing_filled_mask=?3
         WHERE plugin_id=?4 AND dedup=?5",
        params![next.duration, next.first, next.mask, plugin_id, dedup],
    )?;
    let day = item.day(tz);
    // 小时统计由现有 UPDATE 触发器维护；日汇总同一事务按旧、新贡献调整。
    if old.duration != next.duration {
        item.remove(tx, day)?;
        item.duration_ms = next.duration;
        item.add(tx, day)?;
    }
    if old.duration != next.duration || old.first != next.first {
        days.insert(day);
    }
    Ok(())
}

/// 只接受成功读取的完整快照。文件状态与计时来源在同一事务提交。
pub(crate) fn write_snapshot(
    connection: &mut Connection,
    timings: &[RequestTiming],
    file: &FileState,
    tz: &TimeZone,
) -> Result<(BTreeSet<Date>, bool), StoreError> {
    let mut snapshot = BTreeMap::<Key, Option<SourceTiming>>::new();
    for timing in timings {
        if timing.plugin_id != file.plugin_id {
            return Err(StoreError::FileScopeMismatch);
        }
        if !timing.is_valid() {
            continue;
        }
        let pair = (Some(timing.duration_ms), timing.first_token_ms);
        snapshot
            .entry(timing.dedup)
            .and_modify(|prior| {
                if *prior != Some(pair) {
                    *prior = None;
                }
            })
            .or_insert(Some(pair));
    }
    let snapshot: BTreeMap<_, _> = snapshot
        .into_iter()
        .map(|(key, pair)| (key, pair.unwrap_or((None, None))))
        .collect();
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_zone(&tx, tz)?;
    let (file_id, status_changed) = upsert_file_with_status(&tx, file)?;
    let old = source_rows(&tx, file_id)?;
    let mut changed = BTreeSet::new();
    for (key, pair) in &old {
        if snapshot.get(key) != Some(pair) {
            tx.execute(
                "DELETE FROM request_timing_sources WHERE file_id=?1 AND dedup=?2",
                params![file_id, key],
            )?;
            changed.insert(*key);
        }
    }
    for (key, pair) in &snapshot {
        if old.get(key) != Some(pair) {
            tx.execute(
                "INSERT INTO request_timing_sources(file_id,plugin_id,dedup,duration_ms,first_token_ms)
                 VALUES(?1,?2,?3,?4,?5)",
                params![file_id, file.plugin_id, key, pair.0, pair.1],
            )?;
            changed.insert(*key);
        }
    }
    let mut days = BTreeSet::new();
    for key in changed {
        reconcile(&tx, &file.plugin_id, &key, tz, &mut days)?;
    }
    tx.commit()?;
    Ok((days, status_changed))
}

/// 明确重置来源时撤回它的计时，再用剩余来源裁决；自然消失不调用此函数。
pub(crate) fn remove_source(
    tx: &Transaction<'_>,
    file_id: i64,
    plugin_id: &str,
    tz: &TimeZone,
    days: &mut BTreeSet<Date>,
) -> Result<(), StoreError> {
    let old = source_rows(tx, file_id)?;
    if old.is_empty() {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM request_timing_sources WHERE file_id=?1",
        [file_id],
    )?;
    for key in old.keys() {
        reconcile(tx, plugin_id, key, tz, days)?;
    }
    Ok(())
}
