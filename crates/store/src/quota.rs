use std::collections::{BTreeMap, HashSet};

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
        "SELECT snapshot.item, ts, label, used_ppm, used, \"limit\", unit, window_minutes,
                resets_at, amount, total, currency, window_group
         FROM quota_snapshots AS snapshot
         LEFT JOIN app_state AS state ON state.key = ?2
         LEFT JOIN json_each(json_extract(state.value, '$.active_items')) AS active ON active.value = snapshot.item
         LEFT JOIN json_each(json_extract(state.value, '$.passive_items')) AS passive ON passive.value = snapshot.item
         WHERE snapshot.account_id = ?1 AND snapshot.id = (
             SELECT latest.id FROM quota_snapshots AS latest
             WHERE latest.account_id = ?1 AND latest.item = snapshot.item
             ORDER BY latest.ts DESC, latest.id DESC LIMIT 1
         ) AND (json_extract(state.value, '$.active_items') IS NULL OR active.key IS NOT NULL OR passive.key IS NOT NULL)
         ORDER BY active.key IS NULL, active.key, passive.key IS NULL, passive.key, snapshot.item",
    )?;
    let mut rows = statement.query(params![account_id, observation_key(account_id)])?;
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

const OBSERVATION_PREFIX: &str = "quota_observation:";

pub(crate) fn observation_key(account_id: i64) -> String {
    format!("{OBSERVATION_PREFIX}{account_id}")
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Observation {
    /// NULL 兼容尚未获得新主动报告的旧账户。
    active_items: Option<Vec<String>>,
    passive_items: Vec<String>,
    /// 最后一次含有效项目的被动报告时间；与项目值的观测时间独立。
    passive_order_at: Option<i64>,
    observed_at: BTreeMap<String, i64>,
}

impl Observation {
    fn parse(json: &str) -> Result<Self, StoreError> {
        let value: serde_json::Value = serde_json::from_str(json)?;
        let field = |name| value.get(name).cloned().unwrap_or(serde_json::Value::Null);
        let mut state = Self {
            active_items: serde_json::from_value(field("active_items"))?,
            passive_items: serde_json::from_value(field("passive_items"))?,
            passive_order_at: serde_json::from_value(field("passive_order_at"))?,
            observed_at: serde_json::from_value(field("observed_at"))?,
        };
        if value.get("passive_order_at").is_none() {
            state.passive_order_at = state
                .passive_items
                .iter()
                .filter_map(|id| state.observed_at.get(id).copied())
                .max();
        }
        Ok(state)
    }

    fn accept(
        &mut self,
        connection: &Connection,
        account_id: i64,
        item: &str,
        at: Timestamp,
    ) -> Result<bool, StoreError> {
        let millis = at.as_millisecond();
        if self
            .observed_at
            .get(item)
            .is_some_and(|previous| *previous > millis)
        {
            return Ok(false);
        }
        // 回退到旧版期间写入的历史快照也可能比 JSON 中的水位更新。
        // 只按账户、项目索引找末条，不重扫历史。
        let latest: Option<i64> = connection
            .prepare_cached(
                "SELECT ts FROM quota_snapshots WHERE account_id = ?1 AND item = ?2
             ORDER BY ts DESC, id DESC LIMIT 1",
            )?
            .query_row(params![account_id, item], |row| row.get(0))
            .optional()?;
        if latest.is_some_and(|previous| previous > millis) {
            return Ok(false);
        }
        self.observed_at.insert(item.to_owned(), millis);
        Ok(true)
    }

    fn save(&self, connection: &Connection, key: &str) -> Result<(), StoreError> {
        let value = serde_json::json!({
            "active_items": self.active_items,
            "passive_items": self.passive_items,
            "passive_order_at": self.passive_order_at,
            "observed_at": self.observed_at,
        });
        connection.execute(
            "INSERT INTO app_state(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, serde_json::to_string(&value)?],
        )?;
        Ok(())
    }
}

/// 首份有效报告以前只推导旧账户已知的时间与被动窗口；以后直接读取状态。
fn observation(connection: &Connection, account_id: i64) -> Result<Observation, StoreError> {
    let json: Option<String> = connection
        .query_row(
            "SELECT value FROM app_state WHERE key = ?1",
            [observation_key(account_id)],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(json) = json {
        return Observation::parse(&json);
    }
    let auto: bool = connection.query_row(
        "SELECT auto FROM quota_accounts WHERE id = ?1",
        [account_id],
        |row| row.get(0),
    )?;
    let mut state = Observation::default();
    for snapshot in query_quota_snapshots(connection, account_id)? {
        state
            .observed_at
            .insert(snapshot.item.clone(), snapshot.at.as_millisecond());
        if auto && snapshot.used_ppm.is_some() {
            state.passive_order_at = state
                .passive_order_at
                .max(Some(snapshot.at.as_millisecond()));
            state.passive_items.push(snapshot.item);
        }
    }
    Ok(state)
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
    let mut accepted = false;
    let mut state = observation(&tx, account_id)?;
    let original = state.passive_items.clone();
    for (windows, at) in reports {
        let mut ids = Vec::with_capacity(windows.len());
        let millis = at.as_millisecond();
        let mut late = state
            .passive_order_at
            .is_some_and(|previous| previous > millis);
        for window in windows {
            if !state.accept(&tx, account_id, &window.id, at)? {
                late = true;
                continue;
            }
            accepted = true;
            ids.push(window.id.clone());
            changed |= QuotaSnapshot::window(window, at).insert(&tx, account_id)?;
        }
        // 同一毫秒的报告依提交顺序处理，与历史快照同一时刻的裁决一致。
        if !ids.is_empty() {
            state.passive_order_at = state.passive_order_at.max(Some(millis));
        }
        // 迟到报告不重排现有项目，但首次看到的有效项目可追加。
        if late {
            for id in ids {
                if !state.passive_items.contains(&id) {
                    state.passive_items.push(id);
                }
            }
        } else if !ids.is_empty() {
            let first = state
                .passive_items
                .iter()
                .position(|id| ids.contains(id))
                .unwrap_or(state.passive_items.len());
            state.passive_items.retain(|id| !ids.contains(id));
            state.passive_items.splice(first..first, ids);
        }
    }
    if accepted {
        changed |= state.passive_items != original;
        state.save(&tx, &observation_key(account_id))?;
    }
    tx.commit()?;
    Ok(changed.then_some(account_id))
}

pub(crate) fn quota_result(
    connection: &mut Connection,
    account_id: i64,
    result: Result<QuotaReport, (QuotaErrorKind, String)>,
) -> Result<bool, StoreError> {
    Ok(apply_quota_result(connection, account_id, result)?.0)
}

/// 返回写入已提交的、可用于提醒的有效主动报告；过时值不参与提醒。
pub(crate) fn apply_quota_result(
    connection: &mut Connection,
    account_id: i64,
    result: Result<QuotaReport, (QuotaErrorKind, String)>,
) -> Result<(bool, Option<QuotaReport>), StoreError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // 账户可能在查询进行期间被删除。
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM quota_accounts WHERE id = ?1)",
        [account_id],
        |row| row.get(0),
    )?;
    if !exists {
        return Ok((false, None));
    }
    let mut alert_report = None;
    match result {
        Ok(mut report) => {
            if query_quota_state(&tx, account_id)?
                .and_then(|state| state.fetched_at)
                .is_some_and(|at| at > report.fetched_at)
            {
                return Ok((false, None));
            }
            let mut state = observation(&tx, account_id)?;
            let mut order = Vec::with_capacity(report.windows.len() + report.balances.len());
            let mut accepted_windows = Vec::new();
            let mut accepted_balances = Vec::new();
            for window in std::mem::take(&mut report.windows) {
                order.push(window.id.clone());
                if state.accept(&tx, account_id, &window.id, report.fetched_at)? {
                    QuotaSnapshot::window(window.clone(), report.fetched_at)
                        .insert(&tx, account_id)?;
                    accepted_windows.push(window);
                }
            }
            for balance in std::mem::take(&mut report.balances) {
                let item = format!("balance:{}", balance.id);
                if state.accept(&tx, account_id, &item, report.fetched_at)? {
                    QuotaSnapshot::balance(balance.clone(), report.fetched_at)
                        .insert(&tx, account_id)?;
                    accepted_balances.push(balance);
                }
                order.push(item);
            }
            state.active_items = Some(order);
            state.save(&tx, &observation_key(account_id))?;
            tx.execute(
                "INSERT INTO quota_state (account_id, plan, fetched_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id) DO UPDATE SET plan = excluded.plan,
                     fetched_at = excluded.fetched_at, error_kind = NULL,
                     error_message = NULL, error_at = NULL
                 WHERE quota_state.fetched_at IS NULL OR quota_state.fetched_at <= excluded.fetched_at",
                params![account_id, report.plan, report.fetched_at.as_millisecond()],
            )?;
            report.windows = accepted_windows;
            report.balances = accepted_balances;
            alert_report = Some(report);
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
    Ok((true, alert_report))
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
    connection: &mut Connection,
    before: Timestamp,
) -> Result<bool, StoreError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "DELETE FROM quota_snapshots WHERE ts < ?1",
        [before.as_millisecond()],
    )? != 0;
    if changed {
        // 被动规则可能逐渐遇到不同的项目名；其顺序只保留到最后一条对应的历史快照到期。
        let states: Vec<(String, String)> = {
            let mut stmt = tx
                .prepare("SELECT key, value FROM app_state WHERE key GLOB 'quota_observation:*'")?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<_, _>>()?
        };
        for (key, json) in states {
            let account_id: i64 = key[OBSERVATION_PREFIX.len()..]
                .parse()
                .map_err(|_| StoreError::InvalidStoredValue("quota_observation key"))?;
            let mut state = Observation::parse(&json)?;
            let items: HashSet<String> = {
                let mut stmt = tx.prepare_cached(
                    "SELECT DISTINCT item FROM quota_snapshots WHERE account_id = ?1",
                )?;
                stmt.query_map([account_id], |row| row.get(0))?
                    .collect::<Result<_, _>>()?
            };
            let original = state.passive_items.len();
            state.passive_items.retain(|id| items.contains(id));
            let count = state.observed_at.len();
            state
                .observed_at
                .retain(|id, at| *at >= before.as_millisecond() || items.contains(id));
            if state.passive_items.len() != original || state.observed_at.len() != count {
                state.save(&tx, &key)?;
            }
        }
    }
    tx.commit()?;
    Ok(changed)
}
