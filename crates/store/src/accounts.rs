use model::Account;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::StoreError;

/// 按排序值和账户 id 读取所有账户，包括已停用账户。
pub fn query_accounts(connection: &Connection) -> Result<Vec<Account>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT id, plugin_id, auto, label, inputs, secret_refs, refresh_secs, enabled, sort
         FROM quota_accounts ORDER BY sort, id",
    )?;
    let mut rows = statement.query([])?;
    let mut accounts = Vec::new();
    while let Some(row) = rows.next()? {
        accounts.push(Account {
            id: row.get(0)?,
            plugin_id: row.get(1)?,
            auto: row.get(2)?,
            label: row.get(3)?,
            inputs: serde_json::from_str(&row.get::<_, String>(4)?)?,
            secret_refs: serde_json::from_str(&row.get::<_, String>(5)?)?,
            refresh_secs: row.get(6)?,
            enabled: row.get(7)?,
            sort: row.get(8)?,
        });
    }
    Ok(accounts)
}

/// 指定账户的分组覆盖值；没有记录表示沿用清单默认值。
pub fn query_quota_group_visibility(
    connection: &Connection,
    account_id: i64,
) -> Result<std::collections::BTreeMap<String, bool>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT group_name, visible FROM quota_group_visibility WHERE account_id = ?1",
    )?;
    Ok(statement
        .query_map([account_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

pub(crate) fn set_quota_group_visibility(
    connection: &Connection,
    account_id: i64,
    group_name: &str,
    visible: bool,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO quota_group_visibility(account_id, group_name, visible)
         SELECT id, ?2, ?3 FROM quota_accounts WHERE id = ?1
         ON CONFLICT(account_id, group_name) DO UPDATE SET visible=excluded.visible",
        params![account_id, group_name, visible],
    )?;
    Ok(())
}

pub(crate) fn reorder_accounts(
    connection: &mut Connection,
    order: &[i64],
) -> Result<(), StoreError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    {
        let mut stmt = transaction.prepare("UPDATE quota_accounts SET sort=?1 WHERE id=?2")?;
        for (sort, account_id) in (0_i32..).zip(order) {
            stmt.execute(params![sort, account_id])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

pub(crate) fn save_account(
    connection: &mut Connection,
    account: &Account,
) -> Result<i64, StoreError> {
    let inputs = serde_json::to_string(&account.inputs)?;
    let secret_refs = serde_json::to_string(&account.secret_refs)?;
    let sql = if account.id == 0 {
        "INSERT INTO quota_accounts
         (auto, label, inputs, secret_refs, refresh_secs, enabled, sort, plugin_id, id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULLIF(?9, 0)) RETURNING id"
    } else {
        "UPDATE quota_accounts
         SET auto = ?1, label = ?2, inputs = ?3, secret_refs = ?4,
             refresh_secs = ?5, enabled = ?6, sort = ?7
         WHERE plugin_id = ?8 AND id = ?9 RETURNING id"
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = transaction.query_row(
        sql,
        params![
            account.auto,
            account.label,
            inputs,
            secret_refs,
            account.refresh_secs,
            account.enabled,
            account.sort,
            account.plugin_id,
            account.id,
        ],
        |row| row.get(0),
    )?;
    transaction.commit()?;
    Ok(id)
}

pub(crate) fn delete_account(connection: &mut Connection, id: i64) -> Result<(), StoreError> {
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute("DELETE FROM quota_accounts WHERE id = ?1", [id])?;
    transaction.execute(
        "DELETE FROM app_state WHERE key = ?1",
        [crate::quota::observation_key(id)],
    )?;
    transaction.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_group_choices_are_isolated_and_cascade_without_changing_account_order() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
            CREATE TABLE quota_accounts(id INTEGER PRIMARY KEY, sort INTEGER);
            CREATE TABLE app_state(key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO quota_accounts VALUES (1, 10), (2, 20);",
        )
        .unwrap();
        db.execute_batch(include_str!("migration_14.sql")).unwrap();

        assert!(query_quota_group_visibility(&db, 1).unwrap().is_empty());
        set_quota_group_visibility(&db, 1, "extra", true).unwrap();
        set_quota_group_visibility(&db, 2, "extra", false).unwrap();
        set_quota_group_visibility(&db, 1, "extra", false).unwrap();
        assert_eq!(
            query_quota_group_visibility(&db, 1).unwrap().get("extra"),
            Some(&false)
        );
        assert_eq!(
            query_quota_group_visibility(&db, 2).unwrap().get("extra"),
            Some(&false)
        );

        reorder_accounts(&mut db, &[2, 1]).unwrap();
        assert_eq!(
            db.query_row(
                "SELECT id FROM quota_accounts ORDER BY sort LIMIT 1",
                [],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        delete_account(&mut db, 1).unwrap();
        assert!(query_quota_group_visibility(&db, 1).unwrap().is_empty());
        assert_eq!(
            query_quota_group_visibility(&db, 2).unwrap().get("extra"),
            Some(&false)
        );
    }
}
