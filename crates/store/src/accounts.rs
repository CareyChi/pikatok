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

pub(crate) fn delete_account(connection: &Connection, id: i64) -> Result<(), StoreError> {
    connection.execute("DELETE FROM quota_accounts WHERE id = ?1", [id])?;
    Ok(())
}
