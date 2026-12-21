use std::collections::HashSet;

use jiff::Timestamp;
use model::{Balance, Currency, Decimal, QuotaErrorKind, QuotaReport, QuotaWindow, Unit};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::StoreError;

/// 最近一次主动查询的成功信息与当前错误。
#[derive(Debug, PartialEq, Eq)]
pub struct QuotaState {
    pub plan: Option<String>,
    pub fetched_at: Option<Timestamp>,
    pub error_kind: Option<QuotaErrorKind>,
    pub error_message: Option<String>,
    pub error_at: Option<Timestamp>,
}

/// 指定账户下一个额度项目的最近快照。
#[derive(Debug, PartialEq, Eq)]
pub struct QuotaSnapshot {
    pub item: String,
    pub group: Option<String>,
    pub at: Timestamp,
    pub label: Option<String>,
    pub used_ppm: Option<u32>,
    pub used: Option<Decimal>,
    pub limit: Option<Decimal>,
    pub unit: Unit,
    pub window_minutes: Option<u32>,
    pub resets_at: Option<Timestamp>,
    pub amount: Option<Decimal>,
    pub total: Option<Decimal>,
}

pub fn query_quota_state(
    connection: &Connection,
    account_id: i64,
) -> Result<Option<QuotaState>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT plan, fetched_at, error_kind, error_message, error_at
         FROM quota_state WHERE account_id = ?1",
    )?;
    let mut rows = statement.query([account_id])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    Ok(Some(QuotaState {
        plan: row.get(0)?,
        fetched_at: timestamp(row.get(1)?)?,
        error_kind: read_error_kind(row.get(2)?)?,
        error_message: row.get(3)?,
        error_at: timestamp(row.get(4)?)?,
    }))
}

pub fn query_quota_snapshots(
    connection: &Connection,
    account_id: i64,
) -> Result<Vec<QuotaSnapshot>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT item, ts, label, used_ppm, used, \"limit\", unit, window_minutes,
                resets_at, amount, total, currency, window_group
         FROM quota_snapshots AS snapshot
         WHERE account_id = ?1 AND id = (
             SELECT latest.id FROM quota_snapshots AS latest
             WHERE latest.account_id = ?1 AND latest.item = snapshot.item
             ORDER BY latest.ts DESC, latest.id DESC LIMIT 1
         ) ORDER BY item",
    )?;
    let mut rows = statement.query([account_id])?;
    let mut snapshots = Vec::new();
    while let Some(row) = rows.next()? {
        snapshots.push(QuotaSnapshot {
            item: row.get(0)?,
            at: Timestamp::from_millisecond(row.get(1)?)?,
            label: row.get(2)?,
            group: row.get(12)?,
            used_ppm: row.get(3)?,
            used: decimal(row.get(4)?, "used")?,
            limit: decimal(row.get(5)?, "limit")?,
            unit: read_unit(
                &row.get::<_, String>(6)?,
                row.get::<_, Option<String>>(11)?.as_deref(),
            )?,
            window_minutes: row.get(7)?,
            resets_at: timestamp(row.get(8)?)?,
            amount: decimal(row.get(9)?, "amount")?,
            total: decimal(row.get(10)?, "total")?,
        });
    }
    Ok(snapshots)
}

fn timestamp(value: Option<i64>) -> Result<Option<Timestamp>, StoreError> {
    Ok(value.map(Timestamp::from_millisecond).transpose()?)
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

fn read_unit(unit: &str, currency: Option<&str>) -> Result<Unit, StoreError> {
    match (unit, currency) {
        ("percent", None) => Ok(Unit::Percent),
        ("tokens", None) => Ok(Unit::Tokens),
        ("requests", None) => Ok(Unit::Requests),
        ("credits", None) => Ok(Unit::Credits),
        ("money", Some("USD")) => Ok(Unit::Money(Currency::Usd)),
        ("money", Some("CNY")) => Ok(Unit::Money(Currency::Cny)),
        _ => Err(StoreError::InvalidStoredValue("unit / currency")),
    }
}

fn read_error_kind(value: Option<String>) -> Result<Option<QuotaErrorKind>, StoreError> {
    value
        .map(|value| match value.as_str() {
            "credential_missing" => Ok(QuotaErrorKind::CredentialMissing),
            "credential_expired" => Ok(QuotaErrorKind::CredentialExpired),
            "credential_rejected" => Ok(QuotaErrorKind::CredentialRejected),
            "rate_limited" => Ok(QuotaErrorKind::RateLimited),
            "host_not_allowed" => Ok(QuotaErrorKind::HostNotAllowed),
            "network" => Ok(QuotaErrorKind::Network),
            "http_status" => Ok(QuotaErrorKind::HttpStatus),
            "rejected" => Ok(QuotaErrorKind::Rejected),
            "bad_input" => Ok(QuotaErrorKind::BadInput),
            "bad_response" => Ok(QuotaErrorKind::BadResponse),
            "program_missing" => Ok(QuotaErrorKind::ProgramMissing),
            "program_failed" => Ok(QuotaErrorKind::ProgramFailed),
            _ => Err(StoreError::InvalidStoredValue("error_kind")),
        })
        .transpose()
}

fn stored_error_kind(kind: QuotaErrorKind) -> &'static str {
    match kind {
        QuotaErrorKind::CredentialMissing => "credential_missing",
        QuotaErrorKind::CredentialExpired => "credential_expired",
        QuotaErrorKind::CredentialRejected => "credential_rejected",
        QuotaErrorKind::RateLimited => "rate_limited",
        QuotaErrorKind::HostNotAllowed => "host_not_allowed",
        QuotaErrorKind::Network => "network",
        QuotaErrorKind::HttpStatus => "http_status",
        QuotaErrorKind::Rejected => "rejected",
        QuotaErrorKind::BadInput => "bad_input",
        QuotaErrorKind::BadResponse => "bad_response",
        QuotaErrorKind::ProgramMissing => "program_missing",
        QuotaErrorKind::ProgramFailed => "program_failed",
    }
}

fn stored_unit(unit: Unit) -> (&'static str, Option<&'static str>) {
    match unit {
        Unit::Percent => ("percent", None),
        Unit::Tokens => ("tokens", None),
        Unit::Requests => ("requests", None),
        Unit::Credits => ("credits", None),
        Unit::Money(Currency::Usd) => ("money", Some("USD")),
        Unit::Money(Currency::Cny) => ("money", Some("CNY")),
    }
}

impl QuotaSnapshot {
    fn window(window: QuotaWindow, at: Timestamp) -> Self {
        Self {
            item: window.id,
            at,
            label: window.label,
            group: window.group,
            used_ppm: Some(window.used_ppm),
            used: window.used,
            limit: window.limit,
            unit: window.unit,
            window_minutes: window.window_minutes,
            resets_at: window.resets_at,
            amount: None,
            total: None,
        }
    }

    fn balance(balance: Balance, at: Timestamp) -> Self {
        Self {
            item: format!("balance:{}", balance.id),
            at,
            label: balance.label,
            group: None,
            used_ppm: None,
            used: None,
            limit: None,
            unit: balance.unit,
            window_minutes: None,
            resets_at: None,
            amount: Some(balance.amount),
            total: balance.total,
        }
    }

    fn insert(&self, connection: &Connection, account_id: i64) -> Result<bool, StoreError> {
        let (unit, currency) = stored_unit(self.unit);
        let changed = connection
            .prepare_cached(
                "INSERT INTO quota_snapshots
             (account_id, item, ts, label, used_ppm, used, \"limit\", unit,
              window_minutes, resets_at, amount, total, currency, window_group)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14
             WHERE NOT COALESCE((
                 SELECT ts > ?3 OR (label, used_ppm, used, \"limit\", unit,
                                    window_minutes, resets_at, amount, total, currency, window_group)
                                   IS (?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                 FROM quota_snapshots WHERE account_id = ?1 AND item = ?2
                 ORDER BY ts DESC, id DESC LIMIT 1
             ), 0)",
            )?
            .execute(params![
                account_id,
                self.item,
                self.at.as_millisecond(),
                self.label,
                self.used_ppm,
                self.used.map(|value| value.to_string()),
                self.limit.map(|value| value.to_string()),
                unit,
                self.window_minutes,
                self.resets_at.map(Timestamp::as_millisecond),
                self.amount.map(|value| value.to_string()),
                self.total.map(|value| value.to_string()),
                currency,
                self.group,
            ])?;
        Ok(changed != 0)
    }
}

pub(crate) fn passive_quota(
    connection: &mut Connection,
    plugin_id: &str,
    reports: Vec<(Vec<QuotaWindow>, Timestamp)>,
) -> Result<Option<i64>, StoreError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let account_id = tx
        .query_row(
            "SELECT id FROM quota_accounts WHERE plugin_id = ?1 AND auto = 1",
            [plugin_id],
            |row| row.get(0),
        )
        .optional()?;
    // 账户可能在请求排队期间被删除。
    let Some(account_id) = account_id else {
        return Ok(None);
    };
    let mut changed = false;
    for (windows, at) in reports {
        for window in windows {
            changed |= QuotaSnapshot::window(window, at).insert(&tx, account_id)?;
        }
    }
    tx.commit()?;
    Ok(changed.then_some(account_id))
}

pub(crate) fn quota_result(
    connection: &mut Connection,
    account_id: i64,
    result: Result<QuotaReport, (QuotaErrorKind, String)>,
) -> Result<bool, StoreError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // 账户可能在查询进行期间被删除。
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM quota_accounts WHERE id = ?1)",
        [account_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok(false);
    }
    match result {
        Ok(report) => {
            for window in report.windows {
                QuotaSnapshot::window(window, report.fetched_at).insert(&tx, account_id)?;
            }
            for balance in report.balances {
                QuotaSnapshot::balance(balance, report.fetched_at).insert(&tx, account_id)?;
            }
            tx.execute(
                "INSERT INTO quota_state (account_id, plan, fetched_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id) DO UPDATE SET plan = excluded.plan,
                     fetched_at = excluded.fetched_at, error_kind = NULL,
                     error_message = NULL, error_at = NULL
                 WHERE quota_state.fetched_at IS NULL OR quota_state.fetched_at <= excluded.fetched_at",
                params![account_id, report.plan, report.fetched_at.as_millisecond()],
            )?;
        }
        Err((kind, message)) => {
            tx.execute(
                "INSERT INTO quota_state (account_id, error_kind, error_message, error_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(account_id) DO UPDATE SET error_kind = excluded.error_kind,
                     error_message = excluded.error_message, error_at = excluded.error_at",
                params![
                    account_id,
                    stored_error_kind(kind),
                    message,
                    Timestamp::now().as_millisecond()
                ],
            )?;
        }
    }
    tx.commit()?;
    Ok(true)
}

/// 读取指定账户的全部提醒记录，返回项目、阈值原文和周期。
pub fn query_alert_sent(
    connection: &Connection,
    account_id: i64,
) -> Result<HashSet<(String, String, i64)>, StoreError> {
    let mut statement = connection
        .prepare_cached("SELECT item, threshold, period FROM alerts_sent WHERE account_id = ?1")?;
    let rows = statement.query_map([account_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub(crate) fn set_alert(
    connection: &Connection,
    account_id: i64,
    item: &str,
    threshold: &str,
    period: i64,
) -> Result<bool, StoreError> {
    Ok(connection.execute(
        "INSERT INTO alerts_sent (account_id, item, threshold, period)
         SELECT ?1, ?2, ?3, ?4 WHERE EXISTS(SELECT 1 FROM quota_accounts WHERE id = ?1)
         ON CONFLICT(account_id, item, threshold, period) DO NOTHING",
        params![account_id, item, threshold, period],
    )? != 0)
}

pub(crate) fn clear_alert(
    connection: &Connection,
    account_id: i64,
    item: &str,
    threshold: &str,
    period: i64,
) -> Result<bool, StoreError> {
    Ok(connection.execute(
        "DELETE FROM alerts_sent WHERE account_id = ?1 AND item = ?2 AND threshold = ?3 AND period = ?4",
        params![account_id, item, threshold, period],
    )? != 0)
}

pub(crate) fn prune_snapshots(
    connection: &Connection,
    before: Timestamp,
) -> Result<bool, StoreError> {
    Ok(connection.execute(
        "DELETE FROM quota_snapshots WHERE ts < ?1",
        [before.as_millisecond()],
    )? != 0)
}
