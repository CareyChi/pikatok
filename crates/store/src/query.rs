//! 界面所需的只读查询（K07）。
//!
//! 所有查询走 `daily_rollup` 主键范围或 `usage_events` / `files` 既有索引，不做全表扫描；
//! 金额按币种分开以整数纳元累计，不使用浮点数。

use std::collections::{BTreeMap, BTreeSet};

use jiff::{Span, Timestamp, civil::Date, tz::TimeZone};
use model::{
    Currency, Granularity, ModelError, Money, Priced, PricingStatus, ServiceTier, TokenCounts,
};
use rusqlite::{
    Connection, OptionalExtension, Row, params, params_from_iter, types::Value as SqlValue,
};

use crate::{OverviewReport, OverviewUnpriced, StoreError};

#[path = "ledger_model_groups.rs"]
mod ledger_model_groups;
pub use ledger_model_groups::ModelIdentity;
pub(crate) use ledger_model_groups::model_usage_rows;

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

const ROLLUP_COLUMNS: &str = "day, plugin_id, model, project_id, status, tier, currency, requests, \
     input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, \
     timed_output, timed_duration_ms, timed_first_token_ms, first_token_requests";

/// 汇总类查询的时间范围，即半开区间 `[start, end)`：其中的整日读 `daily_rollup`，首尾不足
/// 整日的部分按请求时间读 `usage_events`。[`DateRange`] 可直接转换为整日范围。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UsageRange {
    days: Option<DateRange>,
    partial: [Option<PartialDay>; 2],
}

/// 某个本地日期内的部分时段 `[start, end)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PartialDay {
    day: Date,
    start: Timestamp,
    end: Timestamp,
}

impl From<DateRange> for UsageRange {
    fn from(range: DateRange) -> Self {
        Self {
            days: Some(range).filter(|range| range.start <= range.end),
            partial: [None; 2],
        }
    }
}

impl UsageRange {
    /// `tz` 须为日汇总所用时区。`start >= end` 时为空范围。
    pub fn between(start: Timestamp, end: Timestamp, tz: &TimeZone) -> Result<Self, StoreError> {
        if start >= end {
            return Ok(Self::default());
        }
        let midnight = |day: Date| day.to_zoned(tz.clone()).map(|zoned| zoned.timestamp());
        let first = start.to_zoned(tz.clone()).date();
        let last = end.to_zoned(tz.clone()).date();
        let mut full_start = first;
        let mut head = None;
        if start > midnight(first)? {
            full_start = first.tomorrow()?;
            head = Some(PartialDay {
                day: first,
                start,
                end: end.min(midnight(full_start)?),
            });
        }
        let mut days = None;
        let mut tail = None;
        if full_start <= last {
            if full_start < last {
                days = Some(DateRange {
                    start: full_start,
                    end: last.yesterday()?,
                });
            }
            let last_start = midnight(last)?;
            if end > last_start {
                tail = Some(PartialDay {
                    day: last,
                    start: last_start,
                    end,
                });
            }
        }
        Ok(Self {
            days,
            partial: [head, tail],
        })
    }

    /// 范围的 UTC 半开区间，用于 [`LedgerFilter`]；空范围返回相等的两端。
    pub fn bounds(&self, tz: &TimeZone) -> Result<(Timestamp, Timestamp), StoreError> {
        let days = self
            .days
            .map(|days| local_date_range_bounds(days, tz))
            .transpose()?;
        Ok(self
            .partial
            .iter()
            .flatten()
            .map(|part| (part.start, part.end))
            .chain(days)
            .reduce(|(start, end), (other_start, other_end)| {
                (start.min(other_start), end.max(other_end))
            })
            .unwrap_or((Timestamp::UNIX_EPOCH, Timestamp::UNIX_EPOCH)))
    }

    /// 公共表表达式 `usage_rows`（列同 `daily_rollup`）及其参数；空范围返回 `None`。
    ///
    /// 整日部分走 `daily_rollup` 主键首列 `day` 的范围，部分时段走 `usage_events_ts` 范围，
    /// 后者读取的行数不超过首尾两个本地日的请求数。插件条件在范围内逐行过滤。
    fn rows(&self, plugin_id: Option<&str>) -> Option<(String, Vec<SqlValue>)> {
        let mut values = Vec::new();
        let plugin = push_param(
            &mut values,
            plugin_id.map_or(SqlValue::Null, |id| SqlValue::Text(id.to_owned())),
        );
        let mut branches = Vec::new();
        if let Some(days) = self.days {
            let start = push_param(&mut values, SqlValue::Text(days.start.to_string()));
            let end = push_param(&mut values, SqlValue::Text(days.end.to_string()));
            branches.push(format!(
                "SELECT {ROLLUP_COLUMNS} FROM daily_rollup
                 WHERE day >= {start} AND day <= {end}
                   AND ({plugin} IS NULL OR plugin_id = {plugin})"
            ));
        }
        for part in self.partial.iter().flatten() {
            let day = push_param(&mut values, SqlValue::Text(part.day.to_string()));
            let start = push_param(&mut values, SqlValue::Integer(part.start.as_millisecond()));
            let end = push_param(&mut values, SqlValue::Integer(part.end.as_millisecond()));
            branches.push(format!(
                "SELECT {day}, plugin_id, model, IFNULL(project_id, 0), status, IFNULL(tier, -1),
                        IFNULL(currency, ''), 1, input, cache_read, cache_write_5m,
                        cache_write_1h, output, reasoning, IFNULL(cost, 0),
                        CASE WHEN duration_ms > 0 THEN output ELSE 0 END,
                        CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END,
                        ifnull(first_token_ms,0), first_token_ms IS NOT NULL
                 FROM usage_events
                 WHERE ts >= {start} AND ts < {end}
                   AND ({plugin} IS NULL OR plugin_id = {plugin})"
            ));
        }
        if branches.is_empty() {
            return None;
        }
        let sql = format!(
            "WITH usage_rows({ROLLUP_COLUMNS}) AS ({})",
            branches.join(" UNION ALL ")
        );
        Some((sql, values))
    }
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

/// 概览页单次查询结果：总读数、未计价请求数及按客户端插件的分布。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewSummary {
    pub totals: UsageTotals,
    pub unpriced_requests: u64,
    pub by_plugin: Vec<PluginBreakdown>,
}

/// 汇总与明细表状态筛选。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LedgerStatusFilter {
    #[default]
    All,
    /// 仅未计价（`status <> 0`）。
    Unpriced,
}

/// 用量汇总的分组维度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageDimension {
    Model,
    Plugin,
    Project,
    Session,
}

/// 用量汇总的分组键。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum UsageGroupKey {
    /// 所属插件、服务商及日志模型原名，供调用方解析展示名称。
    Model(ModelIdentity),
    Plugin(String),
    /// `id` 为 `None` 表示未关联工作目录的请求，此时 `path` 同为 `None`。
    Project {
        id: Option<i64>,
        path: Option<String>,
    },
    /// `None` 表示请求没有会话标识。
    Session(Option<String>),
}

/// 只记录参与首字平均值的来源；缺失不是零，零毫秒本身是有效样本。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FirstTokenStats {
    pub timed_first_token_ms: u64,
    pub first_token_requests: u64,
    pub plugin_ids: BTreeSet<String>,
}

impl FirstTokenStats {
    pub(crate) fn single(ms: u64, count: u64, plugin: &str) -> Self {
        Self {
            timed_first_token_ms: ms,
            first_token_requests: count,
            plugin_ids: if count == 0 {
                BTreeSet::new()
            } else {
                BTreeSet::from([plugin.to_owned()])
            },
        }
    }
}

/// 用量汇总中的一组。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageGroup {
    /// Token totals by plugin, computed in the same indexed model aggregate.
    pub plugin_tokens: BTreeMap<String, u128>,
    pub key: UsageGroupKey,
    pub session_title: Option<String>,
    /// 已知会话按插件划分；未知会话保留原有统计口径。
    pub session_plugin: Option<String>,
    pub session_is_child: bool,
    /// `totals.cost` 只含已计价请求。
    pub totals: UsageTotals,
    /// 本组未计价请求数；等于 `totals.requests` 时本组金额未知，不能当作 0。
    pub unpriced_requests: u64,
    /// 本组符合筛选条件的最近一条请求时间。
    pub last_ts: Timestamp,
    /// 本组有耗时的请求的输出 token 合计；没有有耗时的请求时为 0。
    pub timed_output: u64,
    /// 本组有耗时的请求的耗时毫秒合计；没有有耗时的请求时为 0。
    pub timed_duration_ms: u64,
    pub first_token: FirstTokenStats,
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
    /// 展开账本展示名时的完整来源身份，空列表不匹配。
    pub model_identities: Option<Vec<ModelIdentity>>,
    /// `Some(Some(id))` 筛选指定项目；`Some(None)` 筛选无项目；`None` 不限。
    pub project_id: Option<Option<i64>>,
    /// `Some(Some(value))` 筛选指定会话；`Some(None)` 筛选无会话；`None` 不限。
    pub session_value: Option<Option<String>>,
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
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub service_tier: ServiceTier,
    pub session: Option<String>,
    pub session_title: Option<String>,
    pub session_is_child: bool,
    pub project_id: Option<i64>,
    pub project_path: Option<String>,
    pub subagent: bool,
    pub granularity: Granularity,
    pub tokens: TokenCounts,
    pub reported_cost: Option<Money>,
    pub priced: Priced,
    pub duration_ms: Option<u64>,
    pub first_token_ms: Option<u64>,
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
    pub timed_output: u64,
    pub timed_duration_ms: u64,
    pub first_token: FirstTokenStats,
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
/// 只返回有记录的日期（升序），其余日期由调用方按零请求补齐；首尾不足整日时该日只含范围内的
/// 请求。`plugin_id` 为 `None` 时统计全部插件。读取路径见 [`UsageRange`]；输出行数不超过所选天数。
pub fn query_daily_series(
    connection: &Connection,
    range: impl Into<UsageRange>,
    plugin_id: Option<&str>,
) -> Result<Vec<DailySeriesPoint>, StoreError> {
    let Some((source, values)) = range.into().rows(plugin_id) else {
        return Ok(Vec::new());
    };
    let mut statement = connection.prepare_cached(&format!(
        "{source}
         SELECT day, currency,
                SUM(requests), SUM(input), SUM(cache_read), SUM(cache_write_5m),
                SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(cost),
                SUM(CASE WHEN status <> 0 THEN requests ELSE 0 END)
         FROM usage_rows
         GROUP BY day, currency
         ORDER BY day ASC"
    ))?;
    let mut rows = statement.query(params_from_iter(values))?;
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

/// 与日序列相同的读数，桶号按起点之后实际经过的小时从 0 起算。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HourlySeriesPoint {
    pub bucket: usize,
    pub totals: UsageTotals,
    pub unpriced_requests: u64,
}

const HOURLY_SERIES_SQL: &str = "SELECT MIN((ts - ?1) / 3600000, ?3) AS bucket,
        IFNULL(currency, ''), COUNT(*), SUM(input), SUM(cache_read), SUM(cache_write_5m),
        SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(IFNULL(cost, 0)), SUM(status <> 0)
     FROM usage_events WHERE ts >= ?1 AND ts < ?2 AND (?4 IS NULL OR plugin_id = ?4)
     GROUP BY 1, 2 ORDER BY 1, 2";

/// 在半开区间内一次按时间索引读取小时序列，仅返回非空桶。滚动窗口末尾包含的
/// 锚点一分钟并入末桶。起止时刻与桶数须取自同一范围；夏令时按实际经过的小时分桶。
pub fn query_hourly_series(
    connection: &Connection,
    start: Timestamp,
    end: Timestamp,
    bucket_count: usize,
    plugin_id: Option<&str>,
) -> Result<Vec<HourlySeriesPoint>, StoreError> {
    if bucket_count == 0 || end <= start {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(HOURLY_SERIES_SQL)?;
    let mut rows = statement.query(params![
        start.as_millisecond(),
        end.as_millisecond(),
        bucket_count - 1,
        plugin_id,
    ])?;
    let mut series: Vec<HourlySeriesPoint> = Vec::new();
    while let Some(row) = rows.next()? {
        let bucket: usize = row.get(0)?;
        let point = match series.last_mut() {
            Some(last) if last.bucket == bucket => last,
            _ => {
                series.push(HourlySeriesPoint {
                    bucket,
                    totals: UsageTotals::default(),
                    unpriced_requests: 0,
                });
                series.last_mut().expect("已添加小时桶")
            }
        };
        let currency: String = row.get(1)?;
        point.totals.add_rollup_row(
            non_negative_u64(row.get(2)?, "requests")?,
            &read_tokens(row, 3)?,
            &currency,
            row.get(9)?,
        )?;
        point.unpriced_requests += non_negative_u64(row.get(10)?, "requests")?;
    }
    Ok(series)
}

/// 范围内的聚合读数（可用于概览页与上一等长范围对比）。
///
/// `plugin_id` 为 `None` 时统计全部插件。读取路径见 [`UsageRange`]。
pub fn query_usage_totals(
    connection: &Connection,
    range: impl Into<UsageRange>,
    plugin_id: Option<&str>,
) -> Result<UsageTotals, StoreError> {
    let Some((source, values)) = range.into().rows(plugin_id) else {
        return Ok(UsageTotals::default());
    };
    let mut statement = connection.prepare_cached(&format!(
        "{source}
         SELECT currency,
                SUM(requests), SUM(input), SUM(cache_read), SUM(cache_write_5m),
                SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(cost)
         FROM usage_rows
         GROUP BY currency"
    ))?;
    let mut rows = statement.query(params_from_iter(values))?;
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

/// 概览页汇总：总读数、未计价请求数与按客户端插件的分布（见 [`OverviewSummary`]）。
///
/// `plugin_id` 为 `None` 时统计全部插件。读取路径见 [`UsageRange`]。
pub fn query_overview(
    connection: &Connection,
    range: impl Into<UsageRange>,
    plugin_id: Option<&str>,
) -> Result<OverviewSummary, StoreError> {
    Ok(overview_with_unpriced(connection, range.into(), plugin_id)?.0)
}

/// 在同一个读事务内读取概览所需数据，导入进行中各项读数仍来自同一时刻。
///
/// `plugin_id` 为 `None` 时统计全部插件，否则两个范围都只统计该插件。
/// `previous` 为 `None` 表示没有可比较的范围，两个上期读数为零，调用方不应显示增减。
pub fn query_overview_range_report(
    connection: &Connection,
    range: UsageRange,
    previous: Option<UsageRange>,
    plugin_id: Option<&str>,
) -> Result<OverviewReport, StoreError> {
    let transaction = connection.unchecked_transaction()?;
    let (summary, unpriced) = overview_with_unpriced(&transaction, range, plugin_id)?;
    let (before, before_unpriced) =
        overview_with_unpriced(&transaction, previous.unwrap_or_default(), plugin_id)?;
    Ok(OverviewReport {
        summary,
        unpriced,
        previous: before.totals,
        previous_unpriced: before_unpriced.total,
    })
}

fn overview_with_unpriced(
    connection: &Connection,
    range: UsageRange,
    plugin_id: Option<&str>,
) -> Result<(OverviewSummary, OverviewUnpriced), StoreError> {
    let Some((source, values)) = range.rows(plugin_id) else {
        return Ok(Default::default());
    };
    let mut statement = connection.prepare_cached(&format!(
        "{source}
         SELECT r.plugin_id,
                (r.status <> 0) AS unpriced,
                r.currency,
                SUM(r.requests), SUM(r.input), SUM(r.cache_read), SUM(r.cache_write_5m),
                SUM(r.cache_write_1h), SUM(r.output), SUM(r.reasoning), SUM(r.cost)
         FROM usage_rows r
         GROUP BY r.plugin_id, (r.status <> 0), r.currency"
    ))?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut summary = OverviewSummary::default();
    let mut breakdown = OverviewUnpriced::default();
    let mut plugins: BTreeMap<String, UsageTotals> = BTreeMap::new();

    while let Some(row) = rows.next()? {
        let plugin_id: String = row.get(0)?;
        let unpriced: bool = row.get(1)?;
        let currency: String = row.get(2)?;
        let requests = non_negative_u64(row.get(3)?, "requests")?;
        let tokens = read_tokens(row, 4)?;
        let cost: i64 = row.get(10)?;

        summary
            .totals
            .add_rollup_row(requests, &tokens, &currency, cost)?;
        if unpriced {
            summary.unpriced_requests = summary
                .unpriced_requests
                .checked_add(requests)
                .ok_or(ModelError::Overflow)?;
            // 分项之和不超过刚做过溢出检查的总数。
            breakdown.total += requests;
            *breakdown.by_plugin.entry(plugin_id.clone()).or_default() += requests;
        }
        plugins
            .entry(plugin_id)
            .or_default()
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

    Ok((summary, breakdown))
}

/// 按模型、客户端插件、项目或会话分组的用量汇总，按分组键升序；展示名合并、排序与换算由调用方完成。
///
/// `tz` 须为日汇总所用时区。时间范围、插件与状态的含义同账本明细：把 [`UsageRange::bounds`]
/// 连同分组键填入 [`LedgerFilter`] 即得各组的请求。
///
/// 模型维度保留服务商，完整小时读 model_hours，首尾不足一小时读明细；其他维度的计数与金额读取路径见 [`UsageRange`]；最近请求时间按组在 `usage_events` 上沿分组键与
/// 时间倒序取第一条。两步在同一个读事务内。
pub fn query_usage_groups(
    connection: &Connection,
    dimension: UsageDimension,
    range: impl Into<UsageRange>,
    tz: &TimeZone,
    plugin_id: Option<&str>,
    status: LedgerStatusFilter,
) -> Result<Vec<UsageGroup>, StoreError> {
    let range: UsageRange = range.into();
    if dimension == UsageDimension::Model {
        return ledger_model_groups::query_model_groups(connection, range, tz, plugin_id, status);
    }
    let Some((source, values)) = range.rows(plugin_id) else {
        return Ok(Vec::new());
    };
    let (key_column, path_column) = match dimension {
        UsageDimension::Model => unreachable!("模型维度在上方已提前返回"),
        UsageDimension::Plugin => ("r.plugin_id", "NULL"),
        UsageDimension::Project => ("r.project_id", "p.path"),
        UsageDimension::Session => {
            return query_session_usage_groups(connection, range, tz, plugin_id, status);
        }
    };
    let status_condition = match status {
        LedgerStatusFilter::All => "",
        LedgerStatusFilter::Unpriced => "WHERE r.status <> 0",
    };
    // 账本将分组与列占比放在同一快照中；单独调用时由这里建立快照。
    let _snapshot = connection
        .is_autocommit()
        .then(|| connection.unchecked_transaction())
        .transpose()?;
    let mut statement = connection.prepare_cached(&format!(
        "{source}
         SELECT {key_column}, {path_column}, (r.status <> 0), r.currency,
                SUM(r.requests), SUM(r.input), SUM(r.cache_read), SUM(r.cache_write_5m),
                SUM(r.cache_write_1h), SUM(r.output), SUM(r.reasoning), SUM(r.cost),
                SUM(r.timed_output), SUM(r.timed_duration_ms),
                SUM(r.timed_first_token_ms), SUM(r.first_token_requests), r.plugin_id
         FROM usage_rows r
         LEFT JOIN projects p ON p.id = r.project_id
         {status_condition}
         GROUP BY {key_column}, (r.status <> 0), r.currency, r.plugin_id"
    ))?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut groups: BTreeMap<UsageGroupKey, (UsageTotals, u64, u64, u64, FirstTokenStats)> =
        BTreeMap::new();
    while let Some(row) = rows.next()? {
        let key = match dimension {
            UsageDimension::Model => unreachable!("模型维度在上方已提前返回"),
            UsageDimension::Plugin => UsageGroupKey::Plugin(row.get(0)?),
            UsageDimension::Project => {
                // `daily_rollup.project_id` 用 0 表示没有项目。
                let id: i64 = row.get(0)?;
                UsageGroupKey::Project {
                    id: Some(id).filter(|&id| id != 0),
                    path: row.get(1)?,
                }
            }
            UsageDimension::Session => unreachable!("会话维度在上方已提前返回"),
        };
        let unpriced: bool = row.get(2)?;
        let currency: String = row.get(3)?;
        let requests = non_negative_u64(row.get(4)?, "requests")?;
        let tokens = read_tokens(row, 5)?;
        let cost: i64 = row.get(11)?;
        let timed_output = non_negative_u64(row.get(12)?, "timed_output")?;
        let timed_duration_ms = non_negative_u64(row.get(13)?, "timed_duration_ms")?;
        let (totals, unpriced_requests, group_timed_output, group_timed_duration_ms, first) =
            groups.entry(key).or_default();
        totals.add_rollup_row(requests, &tokens, &currency, cost)?;
        *group_timed_output = group_timed_output
            .checked_add(timed_output)
            .ok_or(ModelError::Overflow)?;
        *group_timed_duration_ms = group_timed_duration_ms
            .checked_add(timed_duration_ms)
            .ok_or(ModelError::Overflow)?;
        let ms = non_negative_u64(row.get(14)?, "timed_first_token_ms")?;
        let count = non_negative_u64(row.get(15)?, "first_token_requests")?;
        first.timed_first_token_ms = first
            .timed_first_token_ms
            .checked_add(ms)
            .ok_or(ModelError::Overflow)?;
        first.first_token_requests = first
            .first_token_requests
            .checked_add(count)
            .ok_or(ModelError::Overflow)?;
        if count != 0 {
            first.plugin_ids.insert(row.get(16)?);
        }
        if unpriced {
            // 不超过刚做过溢出检查的请求总数。
            *unpriced_requests += requests;
        }
    }

    let (start, end) = range.bounds(tz)?;
    groups
        .into_iter()
        .map(
            |(key, (totals, unpriced_requests, timed_output, timed_duration_ms, first_token))| {
                let mut filter = LedgerFilter {
                    start: Some(start),
                    end: Some(end),
                    status,
                    ..LedgerFilter::default()
                };
                match &key {
                    UsageGroupKey::Model(_) => unreachable!("模型维度在上方已提前返回"),
                    UsageGroupKey::Plugin(id) => filter.plugin_id = Some(id.clone()),
                    UsageGroupKey::Project { id, .. } => filter.project_id = Some(*id),
                    UsageGroupKey::Session(session) => filter.session_value = Some(session.clone()),
                }
                let mut conditions = Vec::new();
                let mut values = Vec::new();
                append_ledger_filters(&filter, &mut conditions, &mut values);
                if dimension != UsageDimension::Plugin
                    && let Some(plugin_id) = plugin_id
                {
                    let param = push_param(&mut values, SqlValue::Text(plugin_id.to_owned()));
                    // 一元加号使插件条件不参与选索引，仍按分组键的索引读取。
                    conditions.push(format!("+u.plugin_id = {param}"));
                }
                let last_ts = connection
                    .prepare_cached(&format!(
                        "SELECT u.ts FROM usage_events u WHERE {} ORDER BY u.ts DESC LIMIT 1",
                        conditions.join(" AND ")
                    ))?
                    .query_row(params_from_iter(values), |row| row.get::<_, i64>(0))
                    .optional()?
                    .ok_or(StoreError::InconsistentRollup)?;
                Ok(UsageGroup {
                    plugin_tokens: BTreeMap::new(),
                    key,
                    session_title: None,
                    session_plugin: None,
                    session_is_child: false,
                    totals,
                    unpriced_requests,
                    last_ts: Timestamp::from_millisecond(last_ts)?,
                    timed_output,
                    timed_duration_ms,
                    first_token,
                })
            },
        )
        .collect()
}

/// 完整 UTC 小时、左边缘、右边缘；三个半开区间不相交。无完整小时只读一次明细。
fn hour_ranges(start: i64, end: i64) -> [std::ops::Range<i64>; 3] {
    const HOUR: i64 = 3_600_000;
    let lo = start + (HOUR - start.rem_euclid(HOUR)) % HOUR;
    let hi = end - end.rem_euclid(HOUR);
    if lo < hi {
        [lo..hi, start..lo, hi..end]
    } else {
        [0..0, start..end, 0..0]
    }
}

/// 完整 UTC 小时走汇总，最多两个小时边界读原表；半开区间、空会话与未计价口径一致。
pub(crate) fn session_usage_rows(
    start: i64,
    end: i64,
    plugin: Option<&str>,
    status: LedgerStatusFilter,
) -> (String, Vec<SqlValue>) {
    let [full, left, right] = hour_ranges(start, end);
    let mut values = Vec::new();
    let plugin = plugin.map(|id| push_param(&mut values, SqlValue::Text(id.to_owned())));
    let extra = |priced: &str| {
        let mut condition = String::new();
        if let Some(p) = &plugin {
            condition.push_str(&format!(" AND plugin_id = {p}"));
        }
        if status == LedgerStatusFilter::Unpriced {
            condition.push_str(priced);
        }
        condition
    };
    let mut branches = Vec::new();
    if !full.is_empty() {
        let a = push_param(&mut values, full.start.into());
        let b = push_param(&mut values, full.end.into());
        branches.push(format!("SELECT CASE known WHEN 1 THEN plugin_id END, CASE known WHEN 1 THEN session END, model, unpriced, currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost, last_ts, timed_output, timed_duration_ms, timed_first_token_ms, first_token_requests, plugin_id FROM session_hours WHERE bucket >= {a} AND bucket < {b}{}", extra(" AND unpriced = 1")));
    }
    for edge in [left, right].into_iter().filter(|r| !r.is_empty()) {
        let a = push_param(&mut values, edge.start.into());
        let b = push_param(&mut values, edge.end.into());
        branches.push(format!("SELECT CASE WHEN session IS NOT NULL THEN plugin_id END, session, model, status <> 0, IFNULL(currency,''), 1, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, IFNULL(cost,0), ts, CASE WHEN duration_ms > 0 THEN output ELSE 0 END, CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END, ifnull(first_token_ms,0), first_token_ms IS NOT NULL, plugin_id FROM usage_events WHERE ts >= {a} AND ts < {b}{}", extra(" AND status <> 0")));
    }
    if branches.is_empty() {
        branches.push("SELECT NULL,NULL,'',0,'',0,0,0,0,0,0,0,0,0,0,0,0,0,NULL WHERE 0".into());
    }
    (
        format!(
            "WITH RECURSIVE session_rows(plugin_id,session,model,unpriced,currency,requests,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,cost,last_ts,timed_output,timed_duration_ms,timed_first_token_ms,first_token_requests,source_plugin) AS ({})",
            branches.join(" UNION ALL ")
        ),
        values,
    )
}

fn query_session_usage_groups(
    connection: &Connection,
    range: UsageRange,
    tz: &TimeZone,
    plugin_id: Option<&str>,
    status: LedgerStatusFilter,
) -> Result<Vec<UsageGroup>, StoreError> {
    let (start, end) = range.bounds(tz)?;
    if start >= end {
        return Ok(Vec::new());
    }
    let (source, values) = session_usage_rows(
        start.as_millisecond(),
        end.as_millisecond(),
        plugin_id,
        status,
    );
    // 先按账本口径聚合，再仅沿这些会话的父链寻找名称；UNION 去重也终止环。
    // session_info 的复合主键与已有用量标题的部分索引各按 (plugin_id,session) 定位。
    let sql = format!(
        "{source}, groups AS MATERIALIZED (
           SELECT plugin_id,session,SUM(requests) n,SUM(input) i,SUM(cache_read) cr,
                  SUM(cache_write_5m) cw5,SUM(cache_write_1h) cw1,SUM(output) o,SUM(reasoning) r,
                  SUM(CASE WHEN currency='USD' THEN cost ELSE 0 END) usd,
                  SUM(CASE WHEN currency='CNY' THEN cost ELSE 0 END) cny,
                  SUM(CASE WHEN unpriced THEN requests ELSE 0 END) unp,MAX(last_ts) ts,
                  MAX(currency NOT IN ('','USD','CNY') OR (currency='' AND cost<>0)) bad,
                  SUM(timed_output) timed,SUM(timed_duration_ms) duration,
                  SUM(timed_first_token_ms) first_ms,SUM(first_token_requests) first_n,
                  json_group_array(DISTINCT source_plugin) FILTER (WHERE first_token_requests > 0) first_sources
           FROM session_rows GROUP BY plugin_id,session
         ), needed(plugin_id,session) AS (
           SELECT plugin_id,session FROM groups UNION
           {parent_edges}
         )
         SELECT k.session,g.n,g.i,g.cr,g.cw5,g.cw1,g.o,g.r,g.usd,g.cny,g.unp,g.ts,g.bad,
                {best_title},
                g.timed,g.duration,k.plugin_id,i.prompt,i.parent,g.first_ms,g.first_n,g.first_sources
         FROM needed k LEFT JOIN groups g ON g.plugin_id IS k.plugin_id AND g.session IS k.session
         {name_joins}
         ORDER BY k.session,k.plugin_id",
        parent_edges = crate::session_names::PARENT_EDGES,
        best_title = crate::session_names::BEST_TITLE,
        name_joins = crate::session_names::NAME_JOINS
    );
    let mut stmt = connection.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut groups = Vec::new();
    let mut names = crate::session_names::Names::default();
    while let Some(r) = rows.next()? {
        let session: Option<String> = r.get(0)?;
        let plugin: Option<String> = r.get(16)?;
        if let (Some(p), Some(s)) = (&plugin, &session) {
            names.add(p, s, r.get(13)?, r.get(17)?, r.get(18)?);
        }
        if r.get::<_, Option<i64>>(1)?.is_none() {
            continue;
        } // 只为命名而加载的祖先，不另建统计行。
        if r.get::<_, bool>(12)? {
            return Err(StoreError::InvalidStoredValue("cost / currency"));
        }
        groups.push(UsageGroup {
            plugin_tokens: BTreeMap::new(),
            key: UsageGroupKey::Session(session),
            session_plugin: plugin,
            session_title: None,
            session_is_child: false,
            totals: UsageTotals {
                requests: non_negative_u64(r.get(1)?, "requests")?,
                tokens: read_tokens(r, 2)?,
                cost: CurrencyTotals {
                    usd_nano: r.get(8)?,
                    cny_nano: r.get(9)?,
                },
            },
            unpriced_requests: non_negative_u64(r.get(10)?, "requests")?,
            last_ts: Timestamp::from_millisecond(r.get(11)?)?,
            timed_output: non_negative_u64(r.get(14)?, "timed_output")?,
            timed_duration_ms: non_negative_u64(r.get(15)?, "timed_duration_ms")?,
            first_token: FirstTokenStats {
                timed_first_token_ms: r.get(19)?,
                first_token_requests: r.get(20)?,
                plugin_ids: serde_json::from_str(&r.get::<_, String>(21)?)?,
            },
        });
    }
    for g in &mut groups {
        if let (Some(p), UsageGroupKey::Session(Some(s))) = (&g.session_plugin, &g.key) {
            (g.session_title, g.session_is_child) = names.resolve(p, s);
        }
    }
    Ok(groups)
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

/// 设置页的“有数据”标记：按日汇总去重，不查插件安装状态或请求明细。
pub fn query_rollup_plugin_ids(connection: &Connection) -> Result<Vec<String>, StoreError> {
    let mut statement = connection
        .prepare_cached("SELECT DISTINCT plugin_id FROM daily_rollup ORDER BY plugin_id")?;
    Ok(statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// 最早一条用量记录的本地日期；没有记录时为 `None`。取 `daily_rollup` 主键首列的最小值，
/// 一次定位。
pub fn query_first_usage_day(connection: &Connection) -> Result<Option<Date>, StoreError> {
    let day: Option<String> = connection
        .prepare_cached("SELECT MIN(day) FROM daily_rollup")?
        .query_row([], |row| row.get(0))?;
    day.map(|day| {
        day.parse()
            .map_err(|_| StoreError::InvalidStoredValue("day"))
    })
    .transpose()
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
    let (sql, values) = ledger_page_query(filter, cursor, fetch_limit);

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
    let mut names = crate::session_names::Names::for_page(connection, &rows)?;
    for row in &mut rows {
        if let Some(id) = &row.session {
            (row.session_title, row.session_is_child) = names.resolve(&row.plugin_id, id);
        }
    }
    Ok(LedgerPage { rows, next_cursor })
}

/// 小型别名组走独立索引分页。上限控制复合 SQL 的参数、分支数及外层候选量。
const EXACT_MODEL_PAGE_BRANCH_CAP: usize = 32;

fn ledger_page_query(
    filter: &LedgerFilter,
    cursor: Option<LedgerCursor>,
    fetch_limit: i64,
) -> (String, Vec<SqlValue>) {
    let mut sql = String::from(
        "SELECT u.id, u.plugin_id, f.stream_id, u.ts, u.model, u.provider, u.service_tier,
                u.session, u.project_id, p.path, u.subagent, u.granularity,
                u.input, u.cache_read, u.cache_write_5m, u.cache_write_1h, u.output, u.reasoning,
                u.reported_cost, u.reported_currency,
                u.status, u.price_model, u.price_from, u.tier, u.currency, u.cost, u.effort,
                u.duration_ms, u.first_token_ms
         FROM usage_events u
         JOIN files f ON f.id = u.file_id
         LEFT JOIN projects p ON p.id = u.project_id",
    );
    let mut conditions = Vec::new();
    let mut values = Vec::new();
    // 多个模型原名时逐名取一页再合并：每个分支按 (model, ts) 索引顺序读取，
    // 避免 `IN` 对全部命中行排序。
    let per_identity = filter.model_identities.as_deref().and_then(|ids| {
        let mut unique = BTreeSet::new();
        for id in ids {
            unique.insert(id);
            if unique.len() > EXACT_MODEL_PAGE_BRANCH_CAP {
                return None;
            }
        }
        (!unique.is_empty()).then_some(unique)
    });
    let per_model = match &per_identity {
        Some(_) => None,
        None => filter.models.as_deref().filter(|models| models.len() > 1),
    };
    if per_identity.is_some() || per_model.is_some() {
        let mut rest = filter.clone();
        if per_identity.is_some() {
            rest.model_identities = None;
            // 分支中已按共同的客户端筛掉不相容的身份；不让该条件改变时间索引选择。
            rest.plugin_id = None;
        }
        if per_model.is_some() {
            rest.models = None;
        }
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
    let subquery = |branch: &[String]| {
        format!(
            "SELECT id FROM (SELECT u.id FROM usage_events u WHERE {}
             ORDER BY u.ts DESC, u.id DESC LIMIT {limit_param})",
            branch.join(" AND ")
        )
    };
    let split_query = per_identity.is_some() || per_model.is_some();
    let branches: Vec<_> = if let Some(ids) = per_identity {
        ids.into_iter()
            .filter(|id| {
                filter
                    .plugin_id
                    .as_ref()
                    .is_none_or(|plugin| plugin == &id.plugin_id)
            })
            .map(|id| {
                let mut branch = conditions.clone();
                branch.push(ledger_model_groups::identity_predicate(id, &mut values));
                subquery(&branch)
            })
            .collect()
    } else if let Some(models) = per_model {
        models
            .iter()
            .map(|model| {
                let param = push_param(&mut values, SqlValue::Text(model.clone()));
                let mut branch = conditions.clone();
                branch.push(format!("u.model = {param}"));
                subquery(&branch)
            })
            .collect()
    } else {
        Vec::new()
    };
    if !branches.is_empty() {
        conditions = vec![format!("u.id IN ({})", branches.join(" UNION ALL "))];
        // 外层只按分支选出的 id 取行，不改走时间索引。
        order = "+u.ts DESC, u.id DESC";
    } else if split_query {
        conditions.push("0".into());
    }
    if !conditions.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&conditions.join(" AND "));
    }
    sql.push_str(&format!(" ORDER BY {order} LIMIT {limit_param}"));

    (sql, values)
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
                SUM(CASE WHEN u.status <> 0 THEN 1 ELSE 0 END) AS unpriced_requests,
                SUM(CASE WHEN u.duration_ms > 0 THEN u.output ELSE 0 END) AS timed_output,
                SUM(CASE WHEN u.duration_ms > 0 THEN u.duration_ms ELSE 0 END) AS timed_duration_ms,
                SUM(ifnull(u.first_token_ms,0)) AS first_ms,COUNT(u.first_token_ms) AS first_n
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
                s.high_tier_requests, s.unpriced_requests, s.timed_output, s.timed_duration_ms, s.first_ms, s.first_n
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
    if let Some(ids) = &filter.model_identities {
        ledger_model_groups::append_identities(ids, conditions, values);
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
    if let Some(session) = &filter.session_value {
        match session {
            Some(value) => {
                let param = push_param(values, SqlValue::Text(value.clone()));
                conditions.push(format!("u.session = {param}"));
            }
            None => conditions.push(String::from("u.session IS NULL")),
        }
    }
    if let Some(session) = &filter.session {
        let param = push_param(values, SqlValue::Text(session.clone()));
        conditions.push(format!("u.session = {param}"));
    }
    match filter.status {
        LedgerStatusFilter::All => {}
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
        effort: row.get(26)?,
        provider: row.get(5)?,
        service_tier: row.get::<_, String>(6)?.parse()?,
        session: row.get(7)?,
        session_title: None,
        session_is_child: false,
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
        duration_ms: row
            .get::<_, Option<i64>>(27)?
            .map(|value| non_negative_u64(value, "duration_ms"))
            .transpose()?,
        first_token_ms: row
            .get::<_, Option<i64>>(28)?
            .map(|value| non_negative_u64(value, "first_token_ms"))
            .transpose()?,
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
        timed_output: non_negative_u64(row.get(18)?, "timed_output")?,
        timed_duration_ms: non_negative_u64(row.get(19)?, "timed_duration_ms")?,
        first_token: FirstTokenStats::single(row.get(20)?, row.get(21)?, &row.get::<_, String>(0)?),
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

pub fn query_update_notice(connection: &Connection) -> Result<Option<String>, StoreError> {
    Ok(connection
        .query_row(
            "SELECT value FROM app_state WHERE key = 'update_notice_version'",
            [],
            |row| row.get(0),
        )
        .optional()?)
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
