use jiff::{SignedDuration, Timestamp};
use model::Decimal;
use rusqlite::{Connection, params};

use crate::StoreError;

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
