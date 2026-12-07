//! 按配置倍率的账本读数（pricing.md §7）。
//!
//! 倍率不写入请求表：查询时按请求发生时刻归属的配置取当前倍率换算，因此修改倍率后历史金额随之变化。
//! 未计价的请求与归属未知配置（未切换、外部修改、已删除）的请求没有倍率金额，不以官方等价金额替代。

use jiff::Timestamp;
use model::{ModelError, Money};
use rusqlite::{Connection, params_from_iter, types::Value as SqlValue};

use crate::StoreError;
use crate::profiles::ProfileAttribution;
use crate::query::{
    CurrencyTotals, LedgerCursor, LedgerFilter, LedgerRow, SessionCursor, SessionSummary,
    append_ledger_filters, push_param, query_ledger_page, query_sessions_page, read_optional_money,
};

const PPM: i128 = 1_000_000;

/// 账本请求行及其按配置倍率的金额。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipliedLedgerRow {
    pub row: LedgerRow,
    /// 按配置倍率的金额（纳元，与官方等价同币种）。`None` 表示未计价，或请求时刻无归属配置。
    pub multiplied: Option<Money>,
}

/// 账本请求分页结果，游标与筛选语义同 [`query_ledger_page`]。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultipliedLedgerPage {
    pub rows: Vec<MultipliedLedgerRow>,
    pub next_cursor: Option<LedgerCursor>,
}

/// 会话汇总及其按配置倍率的合计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultipliedSessionSummary {
    pub summary: SessionSummary,
    /// 有倍率金额的请求逐条换算后按币种求和。
    pub multiplied: CurrencyTotals,
    /// 没有倍率金额的请求数（未计价，或归属未知配置）。
    pub without_multiplier: u64,
}

/// 会话分组分页结果，游标与筛选语义同 [`query_sessions_page`]。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultipliedSessionPage {
    pub rows: Vec<MultipliedSessionSummary>,
    pub next_cursor: Option<SessionCursor>,
}

/// 账本请求分页，每条附按配置倍率金额。
pub fn query_ledger_page_with_multiplier(
    connection: &Connection,
    filter: &LedgerFilter,
    cursor: Option<LedgerCursor>,
    limit: usize,
    attribution: &ProfileAttribution,
) -> Result<MultipliedLedgerPage, StoreError> {
    let page = query_ledger_page(connection, filter, cursor, limit)?;
    let rows = page
        .rows
        .into_iter()
        .map(|row| {
            let multiplied = multiplied_cost(&row.plugin_id, row.ts, row.priced.cost, attribution)?;
            Ok(MultipliedLedgerRow { row, multiplied })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(MultipliedLedgerPage {
        rows,
        next_cursor: page.next_cursor,
    })
}

/// 会话分组分页，每个会话附按配置倍率的合计及没有倍率金额的请求数。
pub fn query_sessions_page_with_multiplier(
    connection: &Connection,
    filter: &LedgerFilter,
    cursor: Option<&SessionCursor>,
    limit: usize,
    attribution: &ProfileAttribution,
) -> Result<MultipliedSessionPage, StoreError> {
    let page = query_sessions_page(connection, filter, cursor, limit)?;
    let rows = page
        .rows
        .into_iter()
        .map(|summary| {
            let (multiplied, without_multiplier) = session_multiplied(
                connection,
                filter,
                &summary.plugin_id,
                &summary.session,
                attribution,
            )?;
            Ok(MultipliedSessionSummary {
                summary,
                multiplied,
                without_multiplier,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(MultipliedSessionPage {
        rows,
        next_cursor: page.next_cursor,
    })
}

/// 会话内请求逐条换算后的合计与没有倍率金额的请求数。筛选条件与会话分组一致。
fn session_multiplied(
    connection: &Connection,
    filter: &LedgerFilter,
    plugin_id: &str,
    session: &str,
    attribution: &ProfileAttribution,
) -> Result<(CurrencyTotals, u64), StoreError> {
    let mut conditions = Vec::new();
    let mut values = Vec::new();
    append_ledger_filters(filter, &mut conditions, &mut values);
    let plugin_param = push_param(&mut values, SqlValue::Text(plugin_id.to_owned()));
    conditions.push(format!("u.plugin_id = {plugin_param}"));
    let session_param = push_param(&mut values, SqlValue::Text(session.to_owned()));
    conditions.push(format!("u.session = {session_param}"));
    let sql = format!(
        "SELECT u.ts, u.cost, u.currency FROM usage_events u WHERE {}",
        conditions.join(" AND ")
    );

    let mut statement = connection.prepare_cached(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut totals = CurrencyTotals::default();
    let mut without_multiplier: u64 = 0;
    while let Some(row) = rows.next()? {
        let ts = Timestamp::from_millisecond(row.get::<_, i64>(0)?)?;
        let cost = read_optional_money(
            row.get(1)?,
            row.get::<_, Option<String>>(2)?.as_deref(),
            "cost / currency",
        )?;
        match multiplied_cost(plugin_id, ts, cost, attribution)? {
            Some(money) => totals.add_currency(money.currency, money.nano)?,
            None => {
                without_multiplier = without_multiplier
                    .checked_add(1)
                    .ok_or(ModelError::Overflow)?;
            }
        }
    }
    Ok((totals, without_multiplier))
}

/// 按请求时刻归属的配置倍率换算官方等价金额；未计价或无归属配置时为 `None`。
fn multiplied_cost(
    plugin_id: &str,
    ts: Timestamp,
    cost: Option<Money>,
    attribution: &ProfileAttribution,
) -> Result<Option<Money>, StoreError> {
    let (Some(cost), Some(profile)) = (cost, attribution.profile_at(plugin_id, ts)) else {
        return Ok(None);
    };
    Ok(Some(Money {
        nano: scale_nano(cost.nano, profile.multiplier_ppm)?,
        currency: cost.currency,
    }))
}

/// 按百万分比（1 000 000 为原价）换算纳元金额。结果四舍六入五成双，与逐项计价的取整规则一致；
/// 对负值按绝对值取整后保留符号。
pub(crate) fn scale_nano(nano: i64, multiplier_ppm: u32) -> Result<i64, StoreError> {
    let product = i128::from(nano) * i128::from(multiplier_ppm);
    let quotient = product / PPM;
    let half = PPM / 2;
    let remainder = (product % PPM).abs();
    let away = remainder > half || (remainder == half && quotient % 2 != 0);
    let rounded = if away {
        quotient + product.signum()
    } else {
        quotient
    };
    i64::try_from(rounded).map_err(|_| StoreError::from(ModelError::Overflow))
}
