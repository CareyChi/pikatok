//! 界面所需的只读查询（K07）。
//!
//! 所有查询走 `daily_rollup` 主键范围或 `usage_events` / `files` 既有索引，不做全表扫描；
//! 金额按币种分开以整数纳元累计，不使用浮点数。

use std::collections::BTreeMap;

use jiff::{Span, Timestamp, civil::Date, tz::TimeZone};
use model::{
    Currency, Granularity, ModelError, Money, Priced, PricingStatus, ServiceTier, TokenCounts,
};
use rusqlite::{Connection, Row, params, params_from_iter, types::Value as SqlValue};

use crate::StoreError;

const ZERO_TOKENS: TokenCounts = TokenCounts {
    input: 0,
    cache_read: 0,
    cache_write_5m: 0,
    cache_write_1h: 0,
    output: 0,
    reasoning: 0,
};

/// 闭区间本地日期范围 `[start, end]`。`start > end` 时查询返回空结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateRange {
    pub start: Date,
    pub end: Date,
}

/// 按币种分开累计的金额（纳元）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CurrencyTotals {
    pub usd_nano: i64,
    pub cny_nano: i64,
}

impl CurrencyTotals {
    pub(crate) fn add_currency(&mut self, currency: Currency, nano: i64) -> Result<(), StoreError> {
        let slot = match currency {
            Currency::Usd => &mut self.usd_nano,
            Currency::Cny => &mut self.cny_nano,
        };
        *slot = slot.checked_add(nano).ok_or(ModelError::Overflow)?;
        Ok(())
    }

    fn add_rollup(&mut self, currency: &str, cost: i64) -> Result<(), StoreError> {
        match currency {
            "" => {
                if cost != 0 {
                    return Err(StoreError::InvalidStoredValue("cost / currency"));
                }
                Ok(())
            }
            "USD" => self.add_currency(Currency::Usd, cost),
            "CNY" => self.add_currency(Currency::Cny, cost),
            _ => Err(StoreError::InvalidStoredValue("currency")),
        }
    }

    fn add_assign(&mut self, other: Self) -> Result<(), StoreError> {
        self.usd_nano = self
            .usd_nano
            .checked_add(other.usd_nano)
            .ok_or(ModelError::Overflow)?;
        self.cny_nano = self
            .cny_nano
            .checked_add(other.cny_nano)
            .ok_or(ModelError::Overflow)?;
        Ok(())
    }

    fn div_round_nearest(self, divisor: i64) -> Self {
        let half = divisor / 2;
        let round = |value: i64| {
            if value >= 0 {
                (i128::from(value) + i128::from(half)) / i128::from(divisor)
            } else {
                (i128::from(value) - i128::from(half)) / i128::from(divisor)
            }
        };
        Self {
            usd_nano: round(self.usd_nano) as i64,
            cny_nano: round(self.cny_nano) as i64,
        }
    }
}

/// 请求数、token 与分币种金额的聚合读数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageTotals {
    pub requests: u64,
    pub tokens: TokenCounts,
    pub cost: CurrencyTotals,
}

impl Default for UsageTotals {
    fn default() -> Self {
        Self {
            requests: 0,
            tokens: ZERO_TOKENS,
            cost: CurrencyTotals::default(),
        }
    }
}

impl UsageTotals {
    fn add_rollup_row(
        &mut self,
        requests: u64,
        tokens: &TokenCounts,
        currency: &str,
        cost: i64,
    ) -> Result<(), StoreError> {
        self.requests = self
            .requests
            .checked_add(requests)
            .ok_or(ModelError::Overflow)?;
        add_tokens(&mut self.tokens, tokens)?;
        self.cost.add_rollup(currency, cost)
    }
}

/// 范围尺日序列中的单日数据点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailySeriesPoint {
    pub day: Date,
    pub totals: UsageTotals,
    /// 当日未计价请求数。`totals.cost` 只含已计价请求；本值等于 `totals.requests` 时
    /// 当日金额未知，不能当作 0。
    pub unpriced_requests: u64,
}

/// 概览页按客户端（插件）的分布项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginBreakdown {
    pub plugin_id: String,
    pub totals: UsageTotals,
}

/// 概览页按模型的分布项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelBreakdown {
    pub model: String,
    pub totals: UsageTotals,
}

/// 概览页按项目的分布项。`project_id` 为 `None` 表示未关联工作目录的请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBreakdown {
    pub project_id: Option<i64>,
    pub path: Option<String>,
    pub totals: UsageTotals,
}

/// 高档位统计（档位序号 ≥ 1，即第 2 档及以上）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HighTierStats {
    pub total: UsageTotals,
    pub high_tier: UsageTotals,
}

/// 概览页单次查询结果：总读数、高档位统计、未计价请求数及三类分布。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewSummary {
    pub totals: UsageTotals,
    pub high_tier: UsageTotals,
    pub unpriced_requests: u64,
    pub by_plugin: Vec<PluginBreakdown>,
    pub by_model: Vec<ModelBreakdown>,
    pub by_project: Vec<ProjectBreakdown>,
}

/// 账本状态筛选。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LedgerStatusFilter {
    #[default]
    All,
    /// 仅高档位（`tier >= 1`）。
    HighTier,
    /// 仅未计价（`status <> 0`）。
    Unpriced,
}

/// 账本与会话列表的筛选条件。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerFilter {
    /// 半开时间区间 `[start, end)`。
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
    pub plugin_id: Option<String>,
    pub model: Option<String>,
    /// 模型原名属于其中任一个（一个展示名称对应多个日志原名）；空列表不匹配任何请求。
    pub models: Option<Vec<String>>,
    /// `Some(Some(id))` 筛选指定项目；`Some(None)` 筛选无项目；`None` 不限。
    pub project_id: Option<Option<i64>>,
    /// 按会话筛选（用于会话行展开其请求）。
    pub session: Option<String>,
    pub status: LedgerStatusFilter,
}

/// 账本键集分页游标，按 `(ts DESC, id DESC)` 续页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerCursor {
    pub ts: Timestamp,
    pub id: i64,
}

/// 账本请求行（包含详情抽屉所需全部字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerRow {
    pub id: i64,
    pub plugin_id: String,
    pub stream_id: String,
    pub ts: Timestamp,
    pub model: String,
    pub provider: Option<String>,
    pub service_tier: ServiceTier,
    pub session: Option<String>,
    pub project_id: Option<i64>,
    pub project_path: Option<String>,
    pub subagent: bool,
    pub granularity: Granularity,
    pub tokens: TokenCounts,
    pub reported_cost: Option<Money>,
    pub priced: Priced,
}

/// 账本分页结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerPage {
    pub rows: Vec<LedgerRow>,
    pub next_cursor: Option<LedgerCursor>,
}

/// 会话分组键集分页游标，按 `(started_at DESC, plugin_id ASC, session ASC)` 续页。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCursor {
    pub started_at: Timestamp,
    pub plugin_id: String,
    pub session: String,
}

/// 会话分组行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub plugin_id: String,
    pub session: String,
    pub started_at: Timestamp,
    pub ended_at: Timestamp,
    pub project_id: Option<i64>,
    pub project_path: Option<String>,
    pub totals: UsageTotals,
    pub high_tier_requests: u64,
    pub unpriced_requests: u64,
}

/// 会话分组分页结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionPage {
    pub rows: Vec<SessionSummary>,
    pub next_cursor: Option<SessionCursor>,
}

/// 未计价计数汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnpricedSummary {
    pub total: u64,
    pub by_status: Vec<(PricingStatus, u64)>,
}

/// 价格页“未定价”分组中的模型及其请求数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpricedModelCount {
    pub model: String,
    pub requests: u64,
}

/// 电量面板读数：今日按小时费用与前 7 个完整日日均比较。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelSummary {
    pub today: Date,
    pub today_requests: u64,
    pub today_cost: CurrencyTotals,
    /// 本地 0..24 时每小时费用。
    pub hourly_cost: [CurrencyTotals; 24],
    /// 前 7 个完整日 `[today - 7d, today - 1d]` 的合计费用。
    pub prev_7d_total_cost: CurrencyTotals,
    /// 前 7 个完整日的日均费用（按 7 天四舍五入至最近纳元）。
    pub prev_7d_daily_avg_cost: CurrencyTotals,
    /// 前 7 个完整日中有请求的天数（0..=7）。
    pub prev_7d_active_days: u8,
}

/// 插件设置页的数据流统计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamStats {
    pub plugin_id: String,
    pub stream_id: String,
    pub file_count: u64,
    pub request_count: u64,
    pub bad_records: u64,
    pub last_error: Option<String>,
    pub inapplicable: bool,
    pub last_read_at: Option<Timestamp>,
}

/// 将本地日期闭区间 `[start, end]` 换算为 UTC 半开时间戳区间 `[start_ts, end_ts)`。
pub fn local_date_range_bounds(
    range: DateRange,
    tz: &TimeZone,
) -> Result<(Timestamp, Timestamp), StoreError> {
    let start = range.start.to_zoned(tz.clone())?.timestamp();
    let end = range.end.tomorrow()?.to_zoned(tz.clone())?.timestamp();
    Ok((start, end))
}

/// 范围尺日序列：按本地日期返回每日请求数、token、分币种费用与未计价请求数。
///
/// 只返回有记录的日期（升序），其余日期由调用方按零请求补齐。`plugin_id` 为 `None` 时统计全部插件。
/// 走 `daily_rollup` 主键 `(day, ...)` 范围扫描，插件条件在范围内逐行过滤；输出行数不超过所选天数。
pub fn query_daily_series(
    connection: &Connection,
    range: DateRange,
    plugin_id: Option<&str>,
) -> Result<Vec<DailySeriesPoint>, StoreError> {
    if range.start > range.end {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(
        "SELECT day, currency,
                SUM(requests), SUM(input), SUM(cache_read), SUM(cache_write_5m),
                SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(cost),
                SUM(CASE WHEN status <> 0 THEN requests ELSE 0 END)
         FROM daily_rollup
         WHERE day >= ?1 AND day <= ?2 AND (?3 IS NULL OR plugin_id = ?3)
         GROUP BY day, currency
         ORDER BY day ASC",
    )?;
    let mut rows = statement.query(params![
        range.start.to_string(),
        range.end.to_string(),
        plugin_id
    ])?;
    let mut series: Vec<DailySeriesPoint> = Vec::new();
    while let Some(row) = rows.next()? {
        let day: Date = row
            .get::<_, String>(0)?
            .parse()
            .map_err(|_| StoreError::InvalidStoredValue("day"))?;
        let currency: String = row.get(1)?;
        let requests = non_negative_u64(row.get(2)?, "requests")?;
        let tokens = read_tokens(row, 3)?;
        let cost: i64 = row.get(9)?;
        let unpriced = non_negative_u64(row.get(10)?, "requests")?;
        if let Some(last) = series.last_mut()
            && last.day == day
        {
            last.totals
                .add_rollup_row(requests, &tokens, &currency, cost)?;
            // 不超过上一行刚做过溢出检查的请求总数。
            last.unpriced_requests += unpriced;
        } else {
            let mut totals = UsageTotals::default();
            totals.add_rollup_row(requests, &tokens, &currency, cost)?;
            series.push(DailySeriesPoint {
                day,
                totals,
                unpriced_requests: unpriced,
            });
        }
    }
    Ok(series)
}

/// 日期范围内的聚合读数（可用于概览页与上一等长范围对比）。
///
/// `plugin_id` 为 `None` 时统计全部插件。走 `daily_rollup` 主键 `(day, ...)` 范围扫描，
/// 插件条件在范围内逐行过滤。
pub fn query_usage_totals(
    connection: &Connection,
    range: DateRange,
    plugin_id: Option<&str>,
) -> Result<UsageTotals, StoreError> {
    if range.start > range.end {
        return Ok(UsageTotals::default());
    }
    let mut statement = connection.prepare_cached(
        "SELECT currency,
                SUM(requests), SUM(input), SUM(cache_read), SUM(cache_write_5m),
                SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(cost)
         FROM daily_rollup
         WHERE day >= ?1 AND day <= ?2 AND (?3 IS NULL OR plugin_id = ?3)
         GROUP BY currency",
    )?;
    let mut rows = statement.query(params![
        range.start.to_string(),
        range.end.to_string(),
        plugin_id
    ])?;
    let mut totals = UsageTotals::default();
    while let Some(row) = rows.next()? {
        let currency: String = row.get(0)?;
        let requests = non_negative_u64(row.get(1)?, "requests")?;
        let tokens = read_tokens(row, 2)?;
        let cost: i64 = row.get(8)?;
        totals.add_rollup_row(requests, &tokens, &currency, cost)?;
    }
    Ok(totals)
}

/// 概览页汇总：读数、高档位统计（`tier >= 1`）、未计价请求数与按客户端/模型/项目分布。
///
/// `plugin_id` 为 `None` 时统计全部插件。走 `daily_rollup` 主键 `(day, ...)` 范围扫描
/// （插件条件在范围内逐行过滤）并按 `projects.id` 主键关联项目路径。
pub fn query_overview(
    connection: &Connection,
    range: DateRange,
    plugin_id: Option<&str>,
) -> Result<OverviewSummary, StoreError> {
    if range.start > range.end {
        return Ok(OverviewSummary::default());
    }
    let mut statement = connection.prepare_cached(
        "SELECT r.plugin_id, r.model, r.project_id, p.path,
                (r.status <> 0) AS unpriced,
                (r.tier >= 1) AS high_tier,
                r.currency,
                SUM(r.requests), SUM(r.input), SUM(r.cache_read), SUM(r.cache_write_5m),
                SUM(r.cache_write_1h), SUM(r.output), SUM(r.reasoning), SUM(r.cost)
         FROM daily_rollup r
         LEFT JOIN projects p ON p.id = r.project_id
         WHERE r.day >= ?1 AND r.day <= ?2 AND (?3 IS NULL OR r.plugin_id = ?3)
         GROUP BY r.plugin_id, r.model, r.project_id, (r.status <> 0), (r.tier >= 1), r.currency",
    )?;
    let mut rows = statement.query(params![
        range.start.to_string(),
        range.end.to_string(),
        plugin_id
    ])?;
    let mut summary = OverviewSummary::default();
    let mut plugins: BTreeMap<String, UsageTotals> = BTreeMap::new();
    let mut models: BTreeMap<String, UsageTotals> = BTreeMap::new();
    let mut projects: BTreeMap<Option<i64>, (Option<String>, UsageTotals)> = BTreeMap::new();

    while let Some(row) = rows.next()? {
        let plugin_id: String = row.get(0)?;
        let model: String = row.get(1)?;
        let raw_project_id: i64 = row.get(2)?;
        let project_id = if raw_project_id == 0 {
            None
        } else if raw_project_id > 0 {
            Some(raw_project_id)
        } else {
            return Err(StoreError::InvalidStoredValue("project_id"));
        };
        let project_path: Option<String> = row.get(3)?;
        let unpriced: bool = row.get(4)?;
        let high_tier: bool = row.get(5)?;
        let currency: String = row.get(6)?;
        let requests = non_negative_u64(row.get(7)?, "requests")?;
        let tokens = read_tokens(row, 8)?;
        let cost: i64 = row.get(14)?;

        summary
            .totals
            .add_rollup_row(requests, &tokens, &currency, cost)?;
        if high_tier {
            summary
                .high_tier
                .add_rollup_row(requests, &tokens, &currency, cost)?;
        }
        if unpriced {
            summary.unpriced_requests = summary
                .unpriced_requests
                .checked_add(requests)
                .ok_or(ModelError::Overflow)?;
        }
        plugins
            .entry(plugin_id)
            .or_default()
            .add_rollup_row(requests, &tokens, &currency, cost)?;
        models
            .entry(model)
            .or_default()
            .add_rollup_row(requests, &tokens, &currency, cost)?;
        let project_entry = projects
            .entry(project_id)
            .or_insert_with(|| (project_path, UsageTotals::default()));
        project_entry
            .1
            .add_rollup_row(requests, &tokens, &currency, cost)?;
    }

    summary.by_plugin = plugins
        .into_iter()
        .map(|(plugin_id, totals)| PluginBreakdown { plugin_id, totals })
        .collect();
    summary.by_plugin.sort_by(|left, right| {
        right
            .totals
            .requests
            .cmp(&left.totals.requests)
            .then_with(|| left.plugin_id.cmp(&right.plugin_id))
    });

    summary.by_model = models
        .into_iter()
        .map(|(model, totals)| ModelBreakdown { model, totals })
        .collect();
    summary.by_model.sort_by(|left, right| {
        right
            .totals
            .requests
            .cmp(&left.totals.requests)
            .then_with(|| left.model.cmp(&right.model))
    });

    summary.by_project = projects
        .into_iter()
        .map(|(project_id, (path, totals))| ProjectBreakdown {
            project_id,
            path,
            totals,
        })
        .collect();
    summary.by_project.sort_by(|left, right| {
        right
            .totals
            .requests
            .cmp(&left.totals.requests)
            .then_with(|| left.project_id.cmp(&right.project_id))
    });

    Ok(summary)
}

/// 高档位统计（`tier >= 1`）及同范围总计。
///
/// `plugin_id` 为 `None` 时统计全部插件。走 `daily_rollup` 主键 `(day, ...)` 范围扫描，
/// 插件条件在范围内逐行过滤。
pub fn query_high_tier_stats(
    connection: &Connection,
    range: DateRange,
    plugin_id: Option<&str>,
) -> Result<HighTierStats, StoreError> {
    if range.start > range.end {
        return Ok(HighTierStats::default());
    }
    let mut statement = connection.prepare_cached(
        "SELECT (tier >= 1) AS high_tier, currency,
                SUM(requests), SUM(input), SUM(cache_read), SUM(cache_write_5m),
                SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(cost)
         FROM daily_rollup
         WHERE day >= ?1 AND day <= ?2 AND (?3 IS NULL OR plugin_id = ?3)
         GROUP BY (tier >= 1), currency",
    )?;
    let mut rows = statement.query(params![
        range.start.to_string(),
        range.end.to_string(),
        plugin_id
    ])?;
    let mut stats = HighTierStats::default();
    while let Some(row) = rows.next()? {
        let high_tier: bool = row.get(0)?;
        let currency: String = row.get(1)?;
        let requests = non_negative_u64(row.get(2)?, "requests")?;
        let tokens = read_tokens(row, 3)?;
        let cost: i64 = row.get(9)?;
        stats
            .total
            .add_rollup_row(requests, &tokens, &currency, cost)?;
        if high_tier {
            stats
                .high_tier
                .add_rollup_row(requests, &tokens, &currency, cost)?;
        }
    }
    Ok(stats)
}

/// 有用量记录（任意时间）的插件标识，按标识升序。
///
/// 在以 `plugin_id` 打头的索引上逐个插件跳读（每个插件一次定位），不遍历 `usage_events` 的记录；
/// 批量导入删去二级索引期间走 `(plugin_id, dedup)` 唯一索引。
pub fn query_usage_plugin_ids(connection: &Connection) -> Result<Vec<String>, StoreError> {
    let mut statement = connection.prepare_cached(
        "WITH RECURSIVE ids(plugin_id) AS (
             SELECT MIN(plugin_id) FROM usage_events
             UNION ALL
             SELECT (SELECT MIN(plugin_id) FROM usage_events WHERE plugin_id > ids.plugin_id)
             FROM ids WHERE ids.plugin_id IS NOT NULL
         )
         SELECT plugin_id FROM ids WHERE plugin_id IS NOT NULL ORDER BY plugin_id",
    )?;
    let ids = statement
        .query_map([], |row| row.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(ids)
}

/// 账本键集分页查询，按 `(ts DESC, id DESC)` 排序，不使用 `OFFSET`。
///
/// 依筛选条件走 `usage_events_session_ts`、`usage_events_plugin_ts`、`usage_events_model_ts`、
/// `usage_events_project_ts`、`usage_events_high_tier`、`usage_events_unpriced` 或
/// `usage_events_ts` 索引，单页最多返回 `limit` 行。
pub fn query_ledger_page(
    connection: &Connection,
    filter: &LedgerFilter,
    cursor: Option<LedgerCursor>,
    limit: usize,
) -> Result<LedgerPage, StoreError> {
    if limit == 0 {
        return Ok(LedgerPage::default());
    }
    if let (Some(start), Some(end)) = (filter.start, filter.end)
        && start >= end
    {
        return Ok(LedgerPage::default());
    }
    let fetch_limit = i64::try_from(limit.saturating_add(1)).map_err(|_| ModelError::Overflow)?;
    let mut sql = String::from(
        "SELECT u.id, u.plugin_id, f.stream_id, u.ts, u.model, u.provider, u.service_tier,
                u.session, u.project_id, p.path, u.subagent, u.granularity,
                u.input, u.cache_read, u.cache_write_5m, u.cache_write_1h, u.output, u.reasoning,
                u.reported_cost, u.reported_currency,
                u.status, u.price_model, u.price_from, u.tier, u.currency, u.cost
         FROM usage_events u
         JOIN files f ON f.id = u.file_id
         LEFT JOIN projects p ON p.id = u.project_id",
    );
    let mut conditions = Vec::new();
    let mut values = Vec::new();
    // 多个模型原名时逐名取一页再合并：每个分支按 (model, ts) 索引顺序读取，
    // 避免 `IN` 对全部命中行排序。
    let per_model = filter.models.as_ref().filter(|models| models.len() > 1);
    if per_model.is_some() {
        let rest = LedgerFilter {
            models: None,
            ..filter.clone()
        };
        append_ledger_filters(&rest, &mut conditions, &mut values);
    } else {
        append_ledger_filters(filter, &mut conditions, &mut values);
    }
    if let Some(cursor) = cursor {
        let ts_param = push_param(&mut values, SqlValue::Integer(cursor.ts.as_millisecond()));
        let id_param = push_param(&mut values, SqlValue::Integer(cursor.id));
        conditions.push(format!("(u.ts, u.id) < ({ts_param}, {id_param})"));
    }
    let limit_param = push_param(&mut values, SqlValue::Integer(fetch_limit));
    let mut order = "u.ts DESC, u.id DESC";
    if let Some(models) = per_model {
        let branches: Vec<_> = models
            .iter()
            .map(|model| {
                let param = push_param(&mut values, SqlValue::Text(model.clone()));
                let mut branch = conditions.clone();
                branch.push(format!("u.model = {param}"));
                format!(
                    "SELECT id FROM (SELECT u.id FROM usage_events u WHERE {}
                     ORDER BY u.ts DESC, u.id DESC LIMIT {limit_param})",
                    branch.join(" AND ")
                )
            })
            .collect();
        conditions = vec![format!("u.id IN ({})", branches.join(" UNION ALL "))];
        // 外层只按分支选出的 id 取行，不改走时间索引。
        order = "+u.ts DESC, u.id DESC";
    }
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(&format!(" ORDER BY {order} LIMIT {limit_param}"));

    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement
        .query_and_then(params_from_iter(values), read_ledger_row)?
        .collect::<Result<Vec<_>, StoreError>>()?;
    let next_cursor = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|row| LedgerCursor {
            ts: row.ts,
            id: row.id,
        })
    } else {
        None
    };
    Ok(LedgerPage { rows, next_cursor })
}

/// 账本按会话分组并键集分页，排除 `session IS NULL` 的记录。
///
/// 按 `(started_at DESC, plugin_id ASC, session ASC)` 排序；筛选走 `usage_events` 时间或维度索引。
pub fn query_sessions_page(
    connection: &Connection,
    filter: &LedgerFilter,
    cursor: Option<&SessionCursor>,
    limit: usize,
) -> Result<SessionPage, StoreError> {
    if limit == 0 {
        return Ok(SessionPage::default());
    }
    if let (Some(start), Some(end)) = (filter.start, filter.end)
        && start >= end
    {
        return Ok(SessionPage::default());
    }
    let fetch_limit = i64::try_from(limit.saturating_add(1)).map_err(|_| ModelError::Overflow)?;
    let mut conditions = Vec::new();
    let mut values = Vec::new();
    if filter.session.is_none() {
        conditions.push(String::from("u.session IS NOT NULL"));
    }
    append_ledger_filters(filter, &mut conditions, &mut values);

    let mut inner = String::from(
        "SELECT u.plugin_id,
                u.session,
                MIN(u.ts) AS started_at,
                MAX(u.ts) AS ended_at,
                MIN(u.project_id) AS project_id,
                COUNT(*) AS requests,
                SUM(u.input) AS input,
                SUM(u.cache_read) AS cache_read,
                SUM(u.cache_write_5m) AS cache_write_5m,
                SUM(u.cache_write_1h) AS cache_write_1h,
                SUM(u.output) AS output,
                SUM(u.reasoning) AS reasoning,
                COALESCE(SUM(CASE WHEN u.currency = 'USD' THEN u.cost ELSE 0 END), 0) AS usd_nano,
                COALESCE(SUM(CASE WHEN u.currency = 'CNY' THEN u.cost ELSE 0 END), 0) AS cny_nano,
                SUM(CASE WHEN (u.currency IS NOT NULL AND u.currency NOT IN ('USD', 'CNY'))
                              OR (u.currency IS NULL AND u.cost IS NOT NULL)
                              OR (u.currency IS NOT NULL AND u.cost IS NULL)
                         THEN 1 ELSE 0 END) AS bad_currency,
                SUM(CASE WHEN u.tier >= 1 THEN 1 ELSE 0 END) AS high_tier_requests,
                SUM(CASE WHEN u.status <> 0 THEN 1 ELSE 0 END) AS unpriced_requests
         FROM usage_events u",
    );
    if !conditions.is_empty() {
        inner.push_str(" WHERE ");
        inner.push_str(&conditions.join(" AND "));
    }
    inner.push_str(" GROUP BY u.plugin_id, u.session");
    if let Some(cursor) = cursor {
        let ts_param = push_param(
            &mut values,
            SqlValue::Integer(cursor.started_at.as_millisecond()),
        );
        let plugin_param = push_param(&mut values, SqlValue::Text(cursor.plugin_id.clone()));
        let session_param = push_param(&mut values, SqlValue::Text(cursor.session.clone()));
        inner.push_str(&format!(
            " HAVING (MIN(u.ts) < {ts_param}
                      OR (MIN(u.ts) = {ts_param} AND (u.plugin_id > {plugin_param}
                          OR (u.plugin_id = {plugin_param} AND u.session > {session_param}))))"
        ));
    }
    let limit_param = push_param(&mut values, SqlValue::Integer(fetch_limit));
    inner.push_str(&format!(
        " ORDER BY started_at DESC, u.plugin_id ASC, u.session ASC LIMIT {limit_param}"
    ));

    let sql = format!(
        "SELECT s.plugin_id, s.session, s.started_at, s.ended_at, s.project_id, p.path,
                s.requests, s.input, s.cache_read, s.cache_write_5m, s.cache_write_1h,
                s.output, s.reasoning, s.usd_nano, s.cny_nano, s.bad_currency,
                s.high_tier_requests, s.unpriced_requests
         FROM ({inner}) s
         LEFT JOIN projects p ON p.id = s.project_id"
    );

    let mut statement = connection.prepare(&sql)?;
    let mut rows = statement
        .query_and_then(params_from_iter(values), read_session_row)?
        .collect::<Result<Vec<_>, StoreError>>()?;
    let next_cursor = if rows.len() > limit {
        rows.truncate(limit);
        rows.last().map(|row| SessionCursor {
            started_at: row.started_at,
            plugin_id: row.plugin_id.clone(),
            session: row.session.clone(),
        })
    } else {
        None
    };
    Ok(SessionPage { rows, next_cursor })
}

/// 未计价计数。`range` 为 `None` 时走 `usage_events_unpriced` 覆盖部分索引；
/// 指定范围时走 `daily_rollup` 主键范围扫描。
pub fn query_unpriced_summary(
    connection: &Connection,
    range: Option<DateRange>,
) -> Result<UnpricedSummary, StoreError> {
    let mut by_status = Vec::new();
    let mut total: u64 = 0;

    if let Some(range) = range {
        if range.start > range.end {
            return Ok(UnpricedSummary::default());
        }
        let mut statement = connection.prepare_cached(
            "SELECT status, SUM(requests)
             FROM daily_rollup
             WHERE day >= ?1 AND day <= ?2 AND status <> 0
             GROUP BY status
             ORDER BY status ASC",
        )?;
        let mut rows = statement.query(params![range.start.to_string(), range.end.to_string()])?;
        while let Some(row) = rows.next()? {
            let status = PricingStatus::try_from(row.get::<_, i64>(0)?)?;
            let count = non_negative_u64(row.get(1)?, "requests")?;
            total = total.checked_add(count).ok_or(ModelError::Overflow)?;
            by_status.push((status, count));
        }
    } else {
        let mut statement = connection.prepare_cached(
            "SELECT status, COUNT(*)
             FROM usage_events
             WHERE status <> 0
             GROUP BY status
             ORDER BY status ASC",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let status = PricingStatus::try_from(row.get::<_, i64>(0)?)?;
            let count = non_negative_u64(row.get(1)?, "requests")?;
            total = total.checked_add(count).ok_or(ModelError::Overflow)?;
            by_status.push((status, count));
        }
    }

    Ok(UnpricedSummary { total, by_status })
}

/// 价格页“未定价”分组：返回所有 `UnpricedModel`（`status = 1`）模型及其请求数。
///
/// 走 `daily_rollup` 聚合，避免对大量未定价记录回表扫描 `usage_events`。
pub fn query_unpriced_models(
    connection: &Connection,
) -> Result<Vec<UnpricedModelCount>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT model, SUM(requests)
         FROM daily_rollup
         WHERE status = ?1
         GROUP BY model
         ORDER BY SUM(requests) DESC, model ASC",
    )?;
    let mut rows = statement.query([i64::from(PricingStatus::UnpricedModel)])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        result.push(UnpricedModelCount {
            model: row.get(0)?,
            requests: non_negative_u64(row.get(1)?, "requests")?,
        });
    }
    Ok(result)
}

/// 电量面板读数：今日按小时费用（本地 0..24 时）与前 7 个完整日日均的比较。
///
/// 走 `daily_rollup` 主键 8 天范围扫描与 `usage_events_ts` 单日范围扫描。
pub fn query_panel_summary(
    connection: &Connection,
    today: Date,
    tz: &TimeZone,
) -> Result<PanelSummary, StoreError> {
    let start_7d = today.checked_sub(Span::new().days(7))?;
    let mut today_requests: u64 = 0;
    let mut today_cost = CurrencyTotals::default();
    let mut prev_7d_total_cost = CurrencyTotals::default();
    let mut prev_7d_active_days: u8 = 0;
    let mut last_active_day: Option<Date> = None;

    {
        let mut statement = connection.prepare_cached(
            "SELECT day, currency, SUM(requests), SUM(cost)
             FROM daily_rollup
             WHERE day >= ?1 AND day <= ?2
             GROUP BY day, currency
             ORDER BY day ASC",
        )?;
        let mut rows = statement.query(params![start_7d.to_string(), today.to_string()])?;
        while let Some(row) = rows.next()? {
            let day: Date = row
                .get::<_, String>(0)?
                .parse()
                .map_err(|_| StoreError::InvalidStoredValue("day"))?;
            let currency: String = row.get(1)?;
            let requests = non_negative_u64(row.get(2)?, "requests")?;
            let cost: i64 = row.get(3)?;
            if day == today {
                today_requests = today_requests
                    .checked_add(requests)
                    .ok_or(ModelError::Overflow)?;
                today_cost.add_rollup(&currency, cost)?;
            } else {
                prev_7d_total_cost.add_rollup(&currency, cost)?;
                if requests > 0 && last_active_day != Some(day) {
                    prev_7d_active_days += 1;
                    last_active_day = Some(day);
                }
            }
        }
    }

    let (day_start, day_end) = local_date_range_bounds(
        DateRange {
            start: today,
            end: today,
        },
        tz,
    )?;
    let mut hourly_cost = [CurrencyTotals::default(); 24];
    {
        let mut statement = connection.prepare_cached(
            "SELECT ts, currency, cost
             FROM usage_events
             WHERE ts >= ?1 AND ts < ?2 AND cost IS NOT NULL",
        )?;
        let mut rows = statement.query(params![
            day_start.as_millisecond(),
            day_end.as_millisecond()
        ])?;
        while let Some(row) = rows.next()? {
            let ts = Timestamp::from_millisecond(row.get(0)?)?;
            let currency: Option<String> = row.get(1)?;
            let cost: i64 = row.get(2)?;
            let currency = parse_currency(currency.as_deref())?;
            let hour = usize::try_from(ts.to_zoned(tz.clone()).hour())
                .map_err(|_| StoreError::InvalidStoredValue("ts"))?;
            hourly_cost[hour].add_currency(currency, cost)?;
        }
    }

    let prev_7d_daily_avg_cost = prev_7d_total_cost.div_round_nearest(7);
    Ok(PanelSummary {
        today,
        today_requests,
        today_cost,
        hourly_cost,
        prev_7d_total_cost,
        prev_7d_daily_avg_cost,
        prev_7d_active_days,
    })
}

/// 插件设置页的各数据流统计（文件数、请求数、解析失败数、最近错误与最近读取时间）。
///
/// `plugin_id` 为 `Some` 时仅扫描该插件文件在 `usage_events_file` 中的覆盖索引项；
/// 为 `None` 时按 `usage_events_file` 覆盖索引单次分组汇总。
pub fn query_stream_stats(
    connection: &Connection,
    plugin_id: Option<&str>,
) -> Result<Vec<StreamStats>, StoreError> {
    let mut grouped: BTreeMap<(String, String), StreamStats> = BTreeMap::new();
    let mut last_error_ts: BTreeMap<(String, String), Timestamp> = BTreeMap::new();

    let mut accumulate = |row: &Row<'_>| -> Result<(), StoreError> {
        let plugin: String = row.get(0)?;
        let stream: String = row.get(1)?;
        let bad_records = non_negative_u64(row.get(2)?, "bad_records")?;
        let last_error: Option<String> = row.get(3)?;
        let inapplicable: bool = row.get(4)?;
        let read_at = Timestamp::from_millisecond(row.get(5)?)?;
        let requests = non_negative_u64(row.get(6)?, "requests")?;

        let key = (plugin.clone(), stream.clone());
        let entry = grouped.entry(key.clone()).or_insert_with(|| StreamStats {
            plugin_id: plugin,
            stream_id: stream,
            file_count: 0,
            request_count: 0,
            bad_records: 0,
            last_error: None,
            inapplicable: false,
            last_read_at: None,
        });
        entry.file_count = entry
            .file_count
            .checked_add(1)
            .ok_or(ModelError::Overflow)?;
        entry.request_count = entry
            .request_count
            .checked_add(requests)
            .ok_or(ModelError::Overflow)?;
        entry.bad_records = entry
            .bad_records
            .checked_add(bad_records)
            .ok_or(ModelError::Overflow)?;
        entry.inapplicable |= inapplicable;
        if entry.last_read_at.is_none_or(|prev| read_at > prev) {
            entry.last_read_at = Some(read_at);
        }
        if let Some(error) = last_error {
            let should_update = last_error_ts
                .get(&key)
                .is_none_or(|prev_ts| read_at >= *prev_ts);
            if should_update {
                last_error_ts.insert(key, read_at);
                entry.last_error = Some(error);
            }
        }
        Ok(())
    };

    if let Some(plugin_id) = plugin_id {
        let mut statement = connection.prepare_cached(
            "SELECT f.plugin_id, f.stream_id, f.bad_records, f.last_error, f.inapplicable,
                    f.read_at,
                    (SELECT COUNT(*) FROM usage_events u WHERE u.file_id = f.id) AS request_count
             FROM files f
             WHERE f.plugin_id = ?1
             ORDER BY f.stream_id ASC, f.read_at ASC, f.id ASC",
        )?;
        let mut rows = statement.query([plugin_id])?;
        while let Some(row) = rows.next()? {
            accumulate(row)?;
        }
    } else {
        let mut statement = connection.prepare_cached(
            "SELECT f.plugin_id, f.stream_id, f.bad_records, f.last_error, f.inapplicable,
                    f.read_at, COALESCE(ec.cnt, 0) AS request_count
             FROM files f
             LEFT JOIN (
                 SELECT file_id, COUNT(*) AS cnt
                 FROM usage_events
                 GROUP BY file_id
             ) ec ON ec.file_id = f.id
             ORDER BY f.plugin_id ASC, f.stream_id ASC, f.read_at ASC, f.id ASC",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            accumulate(row)?;
        }
    }

    Ok(grouped.into_values().collect())
}

pub(crate) fn append_ledger_filters(
    filter: &LedgerFilter,
    conditions: &mut Vec<String>,
    values: &mut Vec<SqlValue>,
) {
    if let Some(start) = filter.start {
        let param = push_param(values, SqlValue::Integer(start.as_millisecond()));
        conditions.push(format!("u.ts >= {param}"));
    }
    if let Some(end) = filter.end {
        let param = push_param(values, SqlValue::Integer(end.as_millisecond()));
        conditions.push(format!("u.ts < {param}"));
    }
    if let Some(plugin_id) = &filter.plugin_id {
        let param = push_param(values, SqlValue::Text(plugin_id.clone()));
        conditions.push(format!("u.plugin_id = {param}"));
    }
    if let Some(model) = &filter.model {
        let param = push_param(values, SqlValue::Text(model.clone()));
        conditions.push(format!("u.model = {param}"));
    }
    if let Some(models) = &filter.models {
        let params: Vec<_> = models
            .iter()
            .map(|model| push_param(values, SqlValue::Text(model.clone())))
            .collect();
        conditions.push(format!("u.model IN ({})", params.join(", ")));
    }
    if let Some(project_id) = filter.project_id {
        match project_id {
            Some(id) => {
                let param = push_param(values, SqlValue::Integer(id));
                conditions.push(format!("u.project_id = {param}"));
            }
            None => conditions.push(String::from("u.project_id IS NULL")),
        }
    }
    if let Some(session) = &filter.session {
        let param = push_param(values, SqlValue::Text(session.clone()));
        conditions.push(format!("u.session = {param}"));
    }
    match filter.status {
        LedgerStatusFilter::All => {}
        LedgerStatusFilter::HighTier => conditions.push(String::from("u.tier >= 1")),
        LedgerStatusFilter::Unpriced => conditions.push(String::from("u.status <> 0")),
    }
}

pub(crate) fn push_param(values: &mut Vec<SqlValue>, value: SqlValue) -> String {
    values.push(value);
    format!("?{}", values.len())
}

fn read_ledger_row(row: &Row<'_>) -> Result<LedgerRow, StoreError> {
    let granularity = match row.get::<_, i64>(11)? {
        0 => Granularity::Request,
        1 => Granularity::Aggregate,
        _ => return Err(StoreError::InvalidStoredValue("granularity")),
    };
    let reported_cost = read_optional_money(
        row.get(18)?,
        row.get::<_, Option<String>>(19)?.as_deref(),
        "reported_cost / reported_currency",
    )?;
    let status = PricingStatus::try_from(row.get::<_, i64>(20)?)?;
    let price_model: Option<String> = row.get(21)?;
    let price_from = row
        .get::<_, Option<String>>(22)?
        .map(|text| {
            text.parse()
                .map_err(|_| StoreError::InvalidStoredValue("price_from"))
        })
        .transpose()?;
    let tier = row
        .get::<_, Option<i64>>(23)?
        .map(|value| u8::try_from(value).map_err(|_| StoreError::InvalidStoredValue("tier")))
        .transpose()?;
    let cost = read_optional_money(
        row.get(25)?,
        row.get::<_, Option<String>>(24)?.as_deref(),
        "cost / currency",
    )?;
    if (status == PricingStatus::Priced) != cost.is_some() {
        return Err(StoreError::InvalidPrice);
    }

    Ok(LedgerRow {
        id: row.get(0)?,
        plugin_id: row.get(1)?,
        stream_id: row.get(2)?,
        ts: Timestamp::from_millisecond(row.get(3)?)?,
        model: row.get(4)?,
        provider: row.get(5)?,
        service_tier: row.get::<_, String>(6)?.parse()?,
        session: row.get(7)?,
        project_id: row.get(8)?,
        project_path: row.get(9)?,
        subagent: row.get(10)?,
        granularity,
        tokens: read_tokens(row, 12)?,
        reported_cost,
        priced: Priced {
            status,
            price_model,
            price_from,
            tier,
            cost,
        },
    })
}

fn read_session_row(row: &Row<'_>) -> Result<SessionSummary, StoreError> {
    let bad_currency: i64 = row.get(15)?;
    if bad_currency != 0 {
        return Err(StoreError::InvalidStoredValue("cost / currency"));
    }
    let mut cost = CurrencyTotals::default();
    cost.add_assign(CurrencyTotals {
        usd_nano: row.get(13)?,
        cny_nano: row.get(14)?,
    })?;
    Ok(SessionSummary {
        plugin_id: row.get(0)?,
        session: row.get(1)?,
        started_at: Timestamp::from_millisecond(row.get(2)?)?,
        ended_at: Timestamp::from_millisecond(row.get(3)?)?,
        project_id: row.get(4)?,
        project_path: row.get(5)?,
        totals: UsageTotals {
            requests: non_negative_u64(row.get(6)?, "requests")?,
            tokens: read_tokens(row, 7)?,
            cost,
        },
        high_tier_requests: non_negative_u64(row.get(16)?, "high_tier_requests")?,
        unpriced_requests: non_negative_u64(row.get(17)?, "unpriced_requests")?,
    })
}

fn read_tokens(row: &Row<'_>, start: usize) -> Result<TokenCounts, StoreError> {
    Ok(TokenCounts {
        input: non_negative_u64(row.get(start)?, "input")?,
        cache_read: non_negative_u64(row.get(start + 1)?, "cache_read")?,
        cache_write_5m: non_negative_u64(row.get(start + 2)?, "cache_write_5m")?,
        cache_write_1h: non_negative_u64(row.get(start + 3)?, "cache_write_1h")?,
        output: non_negative_u64(row.get(start + 4)?, "output")?,
        reasoning: non_negative_u64(row.get(start + 5)?, "reasoning")?,
    })
}

fn add_tokens(target: &mut TokenCounts, delta: &TokenCounts) -> Result<(), StoreError> {
    target.input = target
        .input
        .checked_add(delta.input)
        .ok_or(ModelError::Overflow)?;
    target.cache_read = target
        .cache_read
        .checked_add(delta.cache_read)
        .ok_or(ModelError::Overflow)?;
    target.cache_write_5m = target
        .cache_write_5m
        .checked_add(delta.cache_write_5m)
        .ok_or(ModelError::Overflow)?;
    target.cache_write_1h = target
        .cache_write_1h
        .checked_add(delta.cache_write_1h)
        .ok_or(ModelError::Overflow)?;
    target.output = target
        .output
        .checked_add(delta.output)
        .ok_or(ModelError::Overflow)?;
    target.reasoning = target
        .reasoning
        .checked_add(delta.reasoning)
        .ok_or(ModelError::Overflow)?;
    Ok(())
}

fn non_negative_u64(value: i64, field: &'static str) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::InvalidStoredValue(field))
}

fn parse_currency(value: Option<&str>) -> Result<Currency, StoreError> {
    match value {
        Some("USD") => Ok(Currency::Usd),
        Some("CNY") => Ok(Currency::Cny),
        _ => Err(StoreError::InvalidStoredValue("currency")),
    }
}

pub(crate) fn read_optional_money(
    nano: Option<i64>,
    currency: Option<&str>,
    field: &'static str,
) -> Result<Option<Money>, StoreError> {
    match (nano, currency) {
        (None, None) => Ok(None),
        (Some(nano), Some("USD")) => Ok(Some(Money {
            nano,
            currency: Currency::Usd,
        })),
        (Some(nano), Some("CNY")) => Ok(Some(Money {
            nano,
            currency: Currency::Cny,
        })),
        _ => Err(StoreError::InvalidStoredValue(field)),
    }
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
