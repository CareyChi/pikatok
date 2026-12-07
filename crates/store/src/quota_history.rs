use jiff::{SignedDuration, Timestamp};
use model::{Currency, Decimal, Unit};
use rusqlite::{Connection, Row, params};

use crate::{QuotaSnapshot, StoreError};

/// 返回闭区间内的快照，以及每个项目在区间之前的最后一条快照。
pub fn query_quota_history(
    connection: &Connection,
    account_id: i64,
    from: Timestamp,
    to: Timestamp,
) -> Result<Vec<QuotaSnapshot>, StoreError> {
    let mut statement = connection.prepare_cached(
        "WITH items AS (SELECT DISTINCT item FROM quota_snapshots WHERE account_id = ?1)
         SELECT * FROM (
         SELECT snapshot.item, snapshot.ts, label, used_ppm, used, \"limit\", unit,
                window_minutes, resets_at, amount, total, currency, snapshot.id
         FROM items
         CROSS JOIN quota_snapshots AS snapshot
         WHERE snapshot.account_id = ?1 AND snapshot.item = items.item
           AND snapshot.ts BETWEEN ?2 AND ?3
         UNION ALL
         SELECT snapshot.item, snapshot.ts, label, used_ppm, used, \"limit\", unit,
                window_minutes, resets_at, amount, total, currency, snapshot.id
         FROM items
         JOIN quota_snapshots AS snapshot ON snapshot.id = (
             SELECT id FROM quota_snapshots
             WHERE account_id = ?1 AND item = items.item AND ts < ?2
             ORDER BY ts DESC, id DESC LIMIT 1
         )
         ) ORDER BY item, ts, id",
    )?;
    let mut rows = statement.query(params![
        account_id,
        from.as_millisecond(),
        to.as_millisecond()
    ])?;
    let mut snapshots = Vec::new();
    while let Some(row) = rows.next()? {
        snapshots.push(read_snapshot(row)?);
    }
    Ok(snapshots)
}

fn read_snapshot(row: &Row<'_>) -> Result<QuotaSnapshot, StoreError> {
    let unit = row.get::<_, String>(6)?;
    let currency = row.get::<_, Option<String>>(11)?;
    let unit = match (unit.as_str(), currency.as_deref()) {
        ("percent", None) => Unit::Percent,
        ("tokens", None) => Unit::Tokens,
        ("requests", None) => Unit::Requests,
        ("credits", None) => Unit::Credits,
        ("money", Some("USD")) => Unit::Money(Currency::Usd),
        ("money", Some("CNY")) => Unit::Money(Currency::Cny),
        _ => return Err(StoreError::InvalidStoredValue("unit / currency")),
    };
    Ok(QuotaSnapshot {
        item: row.get(0)?,
        at: Timestamp::from_millisecond(row.get(1)?)?,
        label: row.get(2)?,
        used_ppm: row.get(3)?,
        used: decimal(row.get(4)?, "used")?,
        limit: decimal(row.get(5)?, "limit")?,
        unit,
        window_minutes: row.get(7)?,
        resets_at: row
            .get::<_, Option<i64>>(8)?
            .map(Timestamp::from_millisecond)
            .transpose()?,
        amount: decimal(row.get(9)?, "amount")?,
        total: decimal(row.get(10)?, "total")?,
    })
}

fn decimal(value: Option<String>, column: &'static str) -> Result<Option<Decimal>, StoreError> {
    value
        .map(|value| {
            value
                .parse()
                .map_err(|_| StoreError::InvalidStoredValue(column))
        })
        .transpose()
}

/// 使用最近七天的余额下降量估算可用的整天数，充值不抵扣消耗。
pub fn query_balance_days_left(
    connection: &Connection,
    account_id: i64,
    item: &str,
    now: Timestamp,
) -> Result<Option<u32>, StoreError> {
    let since = now.checked_sub(SignedDuration::from_hours(7 * 24))?;
    let mut statement = connection.prepare_cached(
        "SELECT amount FROM (
             SELECT amount, ts, id FROM (
                 SELECT amount, ts, id FROM quota_snapshots
                 WHERE account_id = ?1 AND item = ?2 AND ts < ?3
                 ORDER BY ts DESC, id DESC LIMIT 1
             )
             UNION ALL
             SELECT amount, ts, id FROM quota_snapshots
             WHERE account_id = ?1 AND item = ?2 AND ts BETWEEN ?3 AND ?4
         ) WHERE amount IS NOT NULL ORDER BY ts, id",
    )?;
    let mut rows = statement.query(params![
        account_id,
        item,
        since.as_millisecond(),
        now.as_millisecond()
    ])?;
    let invalid = |_| StoreError::InvalidStoredValue("amount");
    let zero = Decimal::from_integer(0).map_err(invalid)?;
    let mut consumed = zero;
    let mut balance = None;
    while let Some(row) = rows.next()? {
        let amount: Decimal = row.get::<_, String>(0)?.parse().map_err(invalid)?;
        if let Some(previous) = balance.replace(amount)
            && previous > amount
        {
            let decrease = previous.checked_sub(amount).map_err(invalid)?;
            consumed = consumed.checked_add(decrease).map_err(invalid)?;
        }
    }
    let Some(balance) = balance.filter(|_| consumed > zero) else {
        return Ok(None);
    };
    let week = Decimal::from_integer(7).map_err(invalid)?;
    let budget = balance.max(zero).checked_mul(week).map_err(invalid)?;
    // 比较整天对应的消耗，避免先将日均或可用天数舍入。
    let mut low = 0;
    let mut high = u32::MAX;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let days = Decimal::from_integer(i128::from(mid)).map_err(invalid)?;
        if consumed.checked_mul(days).is_ok_and(|cost| cost <= budget) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    Ok(Some(low))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Connection {
        let db = crate::open(":memory:").unwrap();
        db.execute(
            "INSERT INTO quota_accounts VALUES (1, 'example', 0, '示例', '{}', '{}', NULL, 1, 0)",
            [],
        )
        .unwrap();
        db
    }

    fn point(db: &Connection, item: &str, at: i64, amount: &str) {
        db.execute(
            "INSERT INTO quota_snapshots (account_id, item, ts, unit, currency, amount)
             VALUES (1, ?1, ?2, 'money', 'USD', ?3)",
            params![item, at, amount],
        )
        .unwrap();
    }

    #[test]
    fn history_includes_each_predecessor_and_both_endpoints() {
        let db = database();
        for (item, at) in [("b", 2), ("a", 1), ("a", 2), ("a", 3), ("a", 4), ("a", 5)] {
            point(&db, item, at, "1");
        }
        let snapshots = query_quota_history(
            &db,
            1,
            Timestamp::from_millisecond(3).unwrap(),
            Timestamp::from_millisecond(4).unwrap(),
        )
        .unwrap();
        let points: Vec<_> = snapshots
            .iter()
            .map(|row| (row.item.as_str(), row.at.as_millisecond()))
            .collect();
        assert_eq!(points, [("a", 2), ("a", 3), ("a", 4), ("b", 2)]);
    }

    #[test]
    fn balance_counts_decreases_and_rejects_invalid_amounts() {
        let db = database();
        let day = 86_400_000;
        let now = Timestamp::from_millisecond(8 * day).unwrap();
        point(&db, "balance", 0, "12.5");
        assert_eq!(
            query_balance_days_left(&db, 1, "balance", now).unwrap(),
            None
        );
        point(&db, "balance", day, "10");
        point(&db, "balance", 2 * day, "18");
        point(&db, "balance", 8 * day, "14");
        point(&db, "balance", 8 * day + 1, "0");
        assert_eq!(
            query_balance_days_left(&db, 1, "balance", now).unwrap(),
            Some(15)
        );
        point(&db, "balance", 8 * day, "invalid");
        assert!(matches!(
            query_balance_days_left(&db, 1, "balance", now),
            Err(StoreError::InvalidStoredValue("amount"))
        ));
    }
}
