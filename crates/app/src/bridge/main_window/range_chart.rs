//! 范围带柱状图的指标、柱数据与窗口同步（ui.md §4.1「范围带与柱状图」、§4.2 第 1 条）。
//!
//! 柱高比例、纵坐标三档与标签文字都在这里算好，Slint 只负责绘制（dev-ui.md §1.2）。

use std::collections::BTreeMap;

use jiff::civil::Date;
use model::Currency;
use slint::{ModelRc, VecModel};
use store::{DailySeriesPoint, DateRange};

use super::{
    RangeRulerState, converted_nano, days_between, format_nano_money, format_tokens_short,
    subtract_days, sum_tokens,
    ui::{MainWindow, RangeBar},
};
use crate::bridge::panel::{PANEL_EMPTY_VALUE, format_count};

/// 柱状图指标（ui.md §4.1、§4.2 第 1 条）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChartMetric {
    /// 折算金额（缺省）。
    Cost,
    /// Token 用量。
    Tokens,
    /// 请求数。
    Requests,
    /// 缓存命中率。
    CacheHitRate,
    /// 输出占比。
    OutputShare,
}

impl ChartMetric {
    /// 与界面约定的序号：0 金额、1 Token、2 请求数、3 命中率、4 输出占比。
    pub const fn index(self) -> i32 {
        match self {
            Self::Cost => 0,
            Self::Tokens => 1,
            Self::Requests => 2,
            Self::CacheHitRate => 3,
            Self::OutputShare => 4,
        }
    }

    pub const fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Cost),
            1 => Some(Self::Tokens),
            2 => Some(Self::Requests),
            3 => Some(Self::CacheHitRate),
            4 => Some(Self::OutputShare),
            _ => None,
        }
    }

    /// 纵坐标是否固定为 0、50%、100%。
    const fn is_share(self) -> bool {
        matches!(self, Self::CacheHitRate | Self::OutputShare)
    }
}

/// 单根柱的绘制数据。
#[derive(Debug, Clone, PartialEq)]
pub struct ChartBarData {
    /// 柱下日期标签，月/日两位数（`04/09`）。
    pub day_label: String,
    /// 悬停标签里的日期。
    pub tooltip_date: String,
    /// 悬停标签里的数值。
    pub value_text: String,
    /// 柱高比例（0..=1）；0 表示不画柱。
    pub ratio: f32,
}

/// 柱状图的柱数据与纵坐标三档。
#[derive(Debug, Clone, PartialEq)]
pub struct ChartData {
    pub metric: ChartMetric,
    pub bars: Vec<ChartBarData>,
    pub axis_zero: String,
    pub axis_half: String,
    pub axis_max: String,
}

/// 单日取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DayValue {
    /// 金额未知或分母为零：柱不画高度，标签显示 `—`。
    Unknown,
    /// 折算金额（纳元）。
    Money(i128),
    /// token 总量或请求数。
    Count(u64),
    /// 比例的分子与分母，分母不为零。
    Share(u64, u64),
}

/// 超过该天数时柱状图按月聚合一根（ui.md §4.2）。
const MONTHLY_AGGREGATE_DAYS: usize = 92;

/// 一根柱的原始数据：柱下标签、悬停标签里的日期与取值。
struct Bucket {
    /// 柱下标签：每日为月/日（`04/09`），按月聚合为年/月（`26/09`）。
    label: String,
    /// 悬停标签里的日期。
    tooltip: String,
    /// 柱的取值。
    value: DayValue,
}

/// 按所选范围生成柱数据：最近的日期在最左，没有记录的日期补零位（ui.md §4.1）。
/// 所选范围超过 92 天时按月聚合一根（ui.md §4.2）。
pub fn build_chart(
    series: &[DailySeriesPoint],
    range: DateRange,
    metric: ChartMetric,
    display: Currency,
    usd_cny_nano: i128,
) -> ChartData {
    let by_day: BTreeMap<Date, &DailySeriesPoint> =
        series.iter().map(|point| (point.day, point)).collect();
    let days = days_between(range.start, range.end).max(0) as usize + 1;

    let buckets = if days > MONTHLY_AGGREGATE_DAYS {
        monthly_buckets(&by_day, range, metric, display, usd_cny_nano)
    } else {
        daily_buckets(&by_day, range, metric, display, usd_cny_nano)
    };

    let max_value = buckets
        .iter()
        .filter_map(|bucket| match bucket.value {
            DayValue::Money(nano) => Some(nano),
            DayValue::Count(count) => Some(i128::from(count)),
            DayValue::Unknown | DayValue::Share(..) => None,
        })
        .max()
        .unwrap_or(0);

    let bars = buckets
        .into_iter()
        .map(|bucket| ChartBarData {
            day_label: bucket.label,
            tooltip_date: bucket.tooltip,
            value_text: value_text(&bucket.value, metric, display),
            ratio: ratio(&bucket.value, max_value),
        })
        .collect();

    let axis = |value: i128| axis_text(value, metric, display);
    let (axis_zero, axis_half, axis_max) = if metric.is_share() {
        ("0".to_string(), "50%".to_string(), "100%".to_string())
    } else {
        (axis(0), axis((max_value + 1) / 2), axis(max_value))
    };

    ChartData {
        metric,
        bars,
        axis_zero,
        axis_half,
        axis_max,
    }
}

/// 每天一根柱：日期由近到远，没有记录的日期补零位（ui.md §4.1）。
fn daily_buckets(
    by_day: &BTreeMap<Date, &DailySeriesPoint>,
    range: DateRange,
    metric: ChartMetric,
    display: Currency,
    usd_cny_nano: i128,
) -> Vec<Bucket> {
    let days = days_between(range.start, range.end).max(0) as usize + 1;
    (0..days)
        .map(|offset| {
            let day = subtract_days(range.end, offset as i64);
            Bucket {
                label: format!("{:02}/{:02}", day.month(), day.day()),
                tooltip: crate::tr!("{}年{}月{}日", day.year(), day.month(), day.day()),
                value: day_bucket_value(by_day, day, metric, display, usd_cny_nano),
            }
        })
        .collect()
}

/// 按自然月聚合一根柱：最近的月份在最左（ui.md §4.2）。
fn monthly_buckets(
    by_day: &BTreeMap<Date, &DailySeriesPoint>,
    range: DateRange,
    metric: ChartMetric,
    display: Currency,
    usd_cny_nano: i128,
) -> Vec<Bucket> {
    let days = days_between(range.start, range.end).max(0) as usize + 1;
    let mut buckets: Vec<Bucket> = Vec::new();
    let mut current: Option<MonthAccum> = None;
    for offset in 0..days {
        let day = subtract_days(range.end, offset as i64);
        let value = day_bucket_value(by_day, day, metric, display, usd_cny_nano);
        let same_month = current
            .as_ref()
            .is_some_and(|accum| accum.year == day.year() && accum.month == day.month());
        if same_month {
            if let Some(accum) = current.as_mut() {
                accum.agg.add_day(value);
            }
        } else {
            if let Some(accum) = current.take() {
                buckets.push(accum.into_bucket(metric));
            }
            let mut agg = Agg::default();
            agg.add_day(value);
            current = Some(MonthAccum {
                year: day.year(),
                month: day.month(),
                agg,
            });
        }
    }
    if let Some(accum) = current {
        buckets.push(accum.into_bucket(metric));
    }
    buckets
}

/// 某一天的取值：有记录按指标算，没有记录补零位（比例指标分母为零时没有值）。
fn day_bucket_value(
    by_day: &BTreeMap<Date, &DailySeriesPoint>,
    day: Date,
    metric: ChartMetric,
    display: Currency,
    usd_cny_nano: i128,
) -> DayValue {
    match by_day.get(&day) {
        Some(point) => day_value(point, metric, display, usd_cny_nano),
        None => missing_value(metric),
    }
}

/// 按月聚合时的累计值。
struct MonthAccum {
    year: i16,
    month: i8,
    /// 该月的合计值。
    agg: Agg,
}

impl MonthAccum {
    /// 转成柱数据：柱下标签写年/月（`26/09`），悬停标签写“YYYY年M月”。
    fn into_bucket(self, metric: ChartMetric) -> Bucket {
        Bucket {
            label: format!("{:02}/{:02}", self.year.rem_euclid(100), self.month),
            tooltip: crate::tr!("{}年{}月", self.year, self.month),
            value: self.agg.into_value(metric),
        }
    }
}

/// 按月聚合的合计值：金额、计数与比例各自累计（ui.md §4.2）。
#[derive(Default)]
struct Agg {
    /// 金额合计（纳元）。
    money: i128,
    /// 计数合计。
    count: u64,
    /// 比例的分子合计。
    share_part: u64,
    /// 比例的分母合计。
    share_whole: u64,
    /// 该月有没有已知的取值。
    known: bool,
}

impl Agg {
    /// 并入一天的取值：未知的取值不参与合计。
    fn add_day(&mut self, value: DayValue) {
        match value {
            DayValue::Unknown => {}
            DayValue::Money(nano) => {
                self.money = self.money.saturating_add(nano);
                self.known = true;
            }
            DayValue::Count(count) => {
                self.count = self.count.saturating_add(count);
                self.known = true;
            }
            DayValue::Share(part, whole) => {
                self.share_part = self.share_part.saturating_add(part);
                self.share_whole = self.share_whole.saturating_add(whole);
                self.known = true;
            }
        }
    }

    /// 转成柱的取值：该月没有已知取值时为未知。
    fn into_value(self, metric: ChartMetric) -> DayValue {
        if !self.known {
            return DayValue::Unknown;
        }
        match metric {
            ChartMetric::Cost => DayValue::Money(self.money),
            ChartMetric::Tokens | ChartMetric::Requests => DayValue::Count(self.count),
            ChartMetric::CacheHitRate | ChartMetric::OutputShare => {
                DayValue::Share(self.share_part, self.share_whole)
            }
        }
    }
}

/// 把当前指标的柱数据与纵坐标写入窗口。
pub fn sync_chart(window: &MainWindow, state: &RangeRulerState) {
    let chart = state.chart();
    let bars: Vec<RangeBar> = chart
        .bars
        .into_iter()
        .map(|bar| RangeBar {
            day_label: bar.day_label.into(),
            tooltip_date: bar.tooltip_date.into(),
            value_text: bar.value_text.into(),
            ratio: bar.ratio,
        })
        .collect();
    window.set_chart_metric(chart.metric.index());
    window.set_chart_bars(ModelRc::new(VecModel::from(bars)));
    window.set_chart_axis_zero(chart.axis_zero.into());
    window.set_chart_axis_half(chart.axis_half.into());
    window.set_chart_axis_max(chart.axis_max.into());
}

/// 处理界面发出的 `chart-metric-selected`：切换指标并把指标、柱数据与纵坐标写回窗口。
/// 序号不在约定范围内时不做改动，返回 `false`。
pub fn apply_chart_metric(window: &MainWindow, state: &mut RangeRulerState, metric: i32) -> bool {
    let Some(metric) = ChartMetric::from_index(metric) else {
        return false;
    };
    state.set_chart_metric(metric);
    sync_chart(window, state);
    true
}

fn day_value(
    point: &DailySeriesPoint,
    metric: ChartMetric,
    display: Currency,
    usd_cny_nano: i128,
) -> DayValue {
    let totals = &point.totals;
    let tokens = &totals.tokens;
    match metric {
        ChartMetric::Cost => {
            if totals.requests > 0 && point.unpriced_requests == totals.requests {
                // 当日请求全部未计价：金额未知，不能当作 0。
                DayValue::Unknown
            } else {
                DayValue::Money(converted_nano(totals.cost, display, usd_cny_nano).max(0))
            }
        }
        ChartMetric::Tokens => DayValue::Count(sum_tokens(tokens)),
        ChartMetric::Requests => DayValue::Count(totals.requests),
        ChartMetric::CacheHitRate => {
            let prompt = tokens
                .input
                .saturating_add(tokens.cache_read)
                .saturating_add(tokens.cache_write_5m)
                .saturating_add(tokens.cache_write_1h);
            if prompt == 0 {
                DayValue::Unknown
            } else {
                DayValue::Share(tokens.cache_read, prompt)
            }
        }
        ChartMetric::OutputShare => {
            let total = sum_tokens(tokens);
            if total == 0 {
                DayValue::Unknown
            } else {
                DayValue::Share(tokens.output, total)
            }
        }
    }
}

/// 没有记录的日期：金额与计数为 0，比例指标分母为零没有值。
fn missing_value(metric: ChartMetric) -> DayValue {
    match metric {
        ChartMetric::Cost => DayValue::Money(0),
        ChartMetric::Tokens | ChartMetric::Requests => DayValue::Count(0),
        ChartMetric::CacheHitRate | ChartMetric::OutputShare => DayValue::Unknown,
    }
}

fn ratio(value: &DayValue, max_value: i128) -> f32 {
    match value {
        DayValue::Unknown => 0.0,
        DayValue::Money(nano) => share_of(*nano, max_value),
        DayValue::Count(count) => share_of(i128::from(*count), max_value),
        DayValue::Share(part, whole) => (*part as f64 / *whole as f64) as f32,
    }
}

fn share_of(value: i128, max_value: i128) -> f32 {
    if max_value <= 0 || value <= 0 {
        return 0.0;
    }
    (value as f64 / max_value as f64) as f32
}

fn value_text(value: &DayValue, metric: ChartMetric, display: Currency) -> String {
    match value {
        DayValue::Unknown => PANEL_EMPTY_VALUE.to_string(),
        // 金额不带 `≈`（ui.md §4.1、§4.2 第 1 条）
        DayValue::Money(nano) => format_nano_money(*nano, display, false),
        DayValue::Count(count) => match metric {
            ChartMetric::Tokens => format_tokens_short(*count),
            _ => format_count(*count),
        },
        DayValue::Share(part, whole) => percent_text(*part, *whole),
    }
}

fn axis_text(value: i128, metric: ChartMetric, display: Currency) -> String {
    match metric {
        ChartMetric::Cost => format_nano_money(value, display, false),
        ChartMetric::Tokens => format_tokens_short(value.max(0) as u64),
        _ => format_count(value.max(0) as u64),
    }
}

/// 百分比整数，四舍五入。
fn percent_text(part: u64, whole: u64) -> String {
    let scaled = (u128::from(part) * 100 + u128::from(whole) / 2) / u128::from(whole);
    format!("{scaled}%")
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use model::TokenCounts;
    use store::UsageTotals;

    use super::*;

    const RATE: i128 = 7_200_000_000;

    fn point(
        day: Date,
        requests: u64,
        unpriced_requests: u64,
        tokens: TokenCounts,
        usd_nano: i64,
        cny_nano: i64,
    ) -> DailySeriesPoint {
        DailySeriesPoint {
            day,
            totals: UsageTotals {
                requests,
                tokens,
                cost: store::CurrencyTotals { usd_nano, cny_nano },
            },
            unpriced_requests,
        }
    }

    fn tokens(input: u64, cache_read: u64, cache_write: u64, output: u64) -> TokenCounts {
        TokenCounts {
            input,
            cache_read,
            cache_write_5m: cache_write,
            cache_write_1h: 0,
            output,
            reasoning: 0,
        }
    }

    fn week() -> DateRange {
        DateRange {
            start: date(2026, 12, 1),
            end: date(2026, 12, 7),
        }
    }

    #[test]
    fn bars_run_from_the_latest_day_leftwards_and_missing_days_stay_zero() {
        let series = vec![
            point(
                date(2026, 12, 1),
                1,
                0,
                tokens(0, 0, 0, 0),
                10_000_000_000,
                0,
            ),
            point(
                date(2026, 12, 7),
                2,
                0,
                tokens(0, 0, 0, 0),
                60_000_000_000,
                0,
            ),
        ];
        let chart = build_chart(&series, week(), ChartMetric::Cost, Currency::Usd, RATE);

        assert_eq!(chart.bars.len(), 7);
        assert_eq!(chart.bars[0].day_label, "12/07");
        assert_eq!(chart.bars[0].tooltip_date, "2026年12月7日");
        assert_eq!(chart.bars[0].value_text, "$60.00");
        assert!((chart.bars[0].ratio - 1.0).abs() < 1e-6);
        // 12/06 没有记录：槽位保留、柱高为零
        assert_eq!(chart.bars[1].day_label, "12/06");
        assert_eq!(chart.bars[1].value_text, "$0.00");
        assert_eq!(chart.bars[1].ratio, 0.0);
        assert_eq!(chart.bars[6].day_label, "12/01");
        assert!((chart.bars[6].ratio - 1.0 / 6.0).abs() < 1e-6);
        // 金额不带 ≈
        assert!(chart.bars.iter().all(|bar| !bar.value_text.contains('≈')));
        assert_eq!(
            (
                chart.axis_zero.as_str(),
                chart.axis_half.as_str(),
                chart.axis_max.as_str()
            ),
            ("$0.00", "$30.00", "$60.00")
        );
    }

    #[test]
    fn today_has_a_single_bar() {
        let today = date(2026, 12, 7);
        let chart = build_chart(
            &[point(today, 1, 0, tokens(0, 0, 0, 0), 0, 0)],
            DateRange {
                start: today,
                end: today,
            },
            ChartMetric::Requests,
            Currency::Usd,
            RATE,
        );
        assert_eq!(chart.bars.len(), 1);
        assert_eq!(chart.bars[0].value_text, "1");
        assert_eq!(
            (
                chart.axis_zero.as_str(),
                chart.axis_half.as_str(),
                chart.axis_max.as_str()
            ),
            ("0", "1", "1")
        );
    }

    #[test]
    fn axis_half_rounds_up_for_odd_and_minimal_values() {
        let today = date(2026, 12, 7);
        let single = DateRange {
            start: today,
            end: today,
        };
        // 计数 max_value = 1 时三档为 0 / 1 / 1，而非 0 / 0 / 1
        let tokens_one = build_chart(
            &[point(today, 1, 0, tokens(1, 0, 0, 0), 0, 0)],
            single,
            ChartMetric::Tokens,
            Currency::Usd,
            RATE,
        );
        assert_eq!(
            (
                tokens_one.axis_zero.as_str(),
                tokens_one.axis_half.as_str(),
                tokens_one.axis_max.as_str()
            ),
            ("0", "1", "1")
        );

        // 金额指标使用整数向上取整：(30_000_000 + 1) / 2 = 15_000_000（$0.03 -> $0.02）
        let odd_cents = build_chart(
            &[point(today, 1, 0, tokens(0, 0, 0, 0), 30_000_000, 0)],
            single,
            ChartMetric::Cost,
            Currency::Usd,
            RATE,
        );
        assert_eq!(
            (
                odd_cents.axis_zero.as_str(),
                odd_cents.axis_half.as_str(),
                odd_cents.axis_max.as_str()
            ),
            ("$0.00", "$0.02", "$0.03")
        );

        // max_value = 0 时中间档仍为 0
        let empty = build_chart(&[], single, ChartMetric::Requests, Currency::Usd, RATE);
        assert_eq!(
            (
                empty.axis_zero.as_str(),
                empty.axis_half.as_str(),
                empty.axis_max.as_str()
            ),
            ("0", "0", "0")
        );
    }

    #[test]
    fn unknown_money_draws_no_bar_and_shows_a_dash() {
        let series = vec![
            point(date(2026, 12, 7), 3, 3, tokens(0, 0, 0, 0), 0, 0),
            point(
                date(2026, 12, 6),
                1,
                0,
                tokens(0, 0, 0, 0),
                20_000_000_000,
                0,
            ),
        ];
        let chart = build_chart(&series, week(), ChartMetric::Cost, Currency::Usd, RATE);
        assert_eq!(chart.bars[0].value_text, "—");
        assert_eq!(chart.bars[0].ratio, 0.0);
        assert_eq!(chart.bars[1].value_text, "$20.00");
        assert!((chart.bars[1].ratio - 1.0).abs() < 1e-6);
    }

    #[test]
    fn token_and_request_metrics_use_short_and_grouped_numbers() {
        let series = vec![point(
            date(2026, 12, 7),
            1_234,
            0,
            tokens(1_000, 200_000, 100, 400),
            0,
            0,
        )];
        let tokens_chart = build_chart(&series, week(), ChartMetric::Tokens, Currency::Usd, RATE);
        // 输入 + 缓存读 + 缓存写 + 输出，reasoning 已含在输出中
        assert_eq!(tokens_chart.bars[0].value_text, "201.5K");
        assert_eq!(tokens_chart.axis_max, "201.5K");

        let requests_chart =
            build_chart(&series, week(), ChartMetric::Requests, Currency::Usd, RATE);
        assert_eq!(requests_chart.bars[0].value_text, "1,234");
        assert_eq!(requests_chart.axis_half, "617");
    }

    #[test]
    fn share_metrics_keep_a_fixed_axis_and_have_no_value_without_a_denominator() {
        let series = vec![
            point(
                date(2026, 12, 7),
                2,
                0,
                tokens(1_000, 2_000, 1_000, 4_000),
                0,
                0,
            ),
            point(date(2026, 12, 6), 1, 0, tokens(0, 0, 0, 0), 0, 0),
        ];

        let hit = build_chart(
            &series,
            week(),
            ChartMetric::CacheHitRate,
            Currency::Usd,
            RATE,
        );
        assert_eq!(
            (
                hit.axis_zero.as_str(),
                hit.axis_half.as_str(),
                hit.axis_max.as_str()
            ),
            ("0", "50%", "100%")
        );
        // 缓存读 ÷（输入 + 缓存读 + 缓存写）
        assert_eq!(hit.bars[0].value_text, "50%");
        assert!((hit.bars[0].ratio - 0.5).abs() < 1e-6);
        assert_eq!(hit.bars[1].value_text, "—");
        assert_eq!(hit.bars[1].ratio, 0.0);

        let output = build_chart(
            &series,
            week(),
            ChartMetric::OutputShare,
            Currency::Usd,
            RATE,
        );
        assert_eq!(output.bars[0].value_text, "50%");
        assert_eq!(output.bars[1].value_text, "—");
    }

    #[test]
    fn metric_index_round_trips_and_rejects_unknown_values() {
        for metric in [
            ChartMetric::Cost,
            ChartMetric::Tokens,
            ChartMetric::Requests,
            ChartMetric::CacheHitRate,
            ChartMetric::OutputShare,
        ] {
            assert_eq!(ChartMetric::from_index(metric.index()), Some(metric));
        }
        assert_eq!(ChartMetric::from_index(-1), None);
        assert_eq!(ChartMetric::from_index(5), None);
    }
}
