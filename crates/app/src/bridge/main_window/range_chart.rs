//! 范围带柱状图的指标、柱数据与窗口同步（ui.md §4.1「范围带与柱状图」、§4.2 第 1 条）。
//!
//! 柱高比例、纵坐标三档与标签文字都在这里算好，Slint 只负责绘制（dev-ui.md §1.2）。

use std::collections::BTreeMap;

use super::range_model::HourRange;
use jiff::{
    SignedDuration, ToSpan,
    civil::{Date, Weekday},
    tz::TimeZone,
};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use store::{DailySeriesPoint, DateRange, HourlySeriesPoint};

use super::{
    RangeRulerState, converted_nano, days_between, format_nano_money, format_tokens_short,
    subtract_days, sum_tokens,
    ui::{
        AxisTrack, BarPose, BarTrack, HeatCell, HeatMonth, HeatmapData as HeatmapGlobal,
        MainWindow, RangeBar,
    },
};
use crate::{
    bridge::panel::{PANEL_EMPTY_VALUE, format_count},
    rates::ExchangeRates,
    settings::Currency as SettingsCurrency,
};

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
}

/// 单根柱的绘制数据。
#[derive(Debug, Clone, PartialEq)]
pub struct ChartBarData {
    /// 与显示文字无关的小时标识；日、月沿用完整日期。
    key: Option<String>,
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
    key: Option<String>,
    /// 柱下标签：每日为月/日（`04/09`），按月聚合为年/月（`26/09`）。
    label: String,
    /// 悬停标签里的日期。
    tooltip: String,
    /// 柱的取值。
    value: DayValue,
}

/// 按所选范围生成柱数据：第 0 项是最近的日期（画在最右），没有记录的日期补零位（ui.md §4.1、§4.2）。
/// 所选范围超过 92 天时按月聚合一根（ui.md §4.2）。
pub fn build_chart(
    series: &[DailySeriesPoint],
    range: DateRange,
    metric: ChartMetric,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> ChartData {
    let by_day: BTreeMap<Date, &DailySeriesPoint> =
        series.iter().map(|point| (point.day, point)).collect();
    let days = days_between(range.start, range.end).max(0) as usize + 1;

    let buckets = if days > MONTHLY_AGGREGATE_DAYS {
        monthly_buckets(&by_day, range, metric, display, rates)
    } else {
        daily_buckets(&by_day, range, metric, display, rates)
    };

    finish_chart(buckets, metric, display)
}

pub fn build_hour_chart(
    points: &[HourlySeriesPoint],
    hours: HourRange,
    tz: &TimeZone,
    metric: ChartMetric,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> ChartData {
    let by_bucket: BTreeMap<_, _> = points.iter().map(|p| (p.bucket, p)).collect();
    let buckets = (0..hours.count)
        .rev()
        .map(|i| {
            let start = hours.start + SignedDuration::from_hours(i as i64);
            // 半小时夏令时切换日的最后一桶可能不满一小时，不能越过本地午夜；
            // 滚动窗末桶仍显示到锚点，而非包含当前分钟的查询上界。
            let end = (start + SignedDuration::from_hours(1)).min(hours.end);
            let from = start.to_zoned(tz.clone());
            let to = end.to_zoned(tz.clone());
            let label = format!("{:02}:{:02}", from.hour(), from.minute());
            let day = crate::tr!("{}年{}月{}日", from.year(), from.month(), from.day());
            let tooltip = format!("{day} {label}–{:02}:{:02}", to.hour(), to.minute());
            let kind = if hours.rolling { "r" } else { "h" };
            let value = by_bucket.get(&i).map_or_else(
                || missing_value(metric),
                |p| usage_value(&p.totals, p.unpriced_requests, metric, display, rates),
            );
            Bucket {
                key: Some(format!("{kind}:{}", start.as_second())),
                label,
                tooltip,
                value,
            }
        })
        .collect();
    finish_chart(buckets, metric, display)
}

fn finish_chart(buckets: Vec<Bucket>, metric: ChartMetric, display: SettingsCurrency) -> ChartData {
    let max_value = match metric {
        ChartMetric::OutputShare => buckets
            .iter()
            .filter_map(|bucket| match bucket.value {
                DayValue::Share(part, whole) => {
                    let steps = (u128::from(part) * 50).div_ceil(u128::from(whole));
                    Some(2 * steps.clamp(1, 50) as i128)
                }
                _ => None,
            })
            .max()
            .unwrap_or(2),
        ChartMetric::CacheHitRate => 100,
        _ => buckets
            .iter()
            .filter_map(|bucket| amount(&bucket.value))
            .max()
            .unwrap_or(0),
    };

    let bars = buckets
        .into_iter()
        .map(|bucket| ChartBarData {
            key: bucket.key,
            day_label: bucket.label,
            tooltip_date: bucket.tooltip,
            value_text: value_text(&bucket.value, metric, display),
            ratio: ratio(&bucket.value, max_value),
        })
        .collect();

    let axis = |value: i128| axis_text(value, metric, display);
    let (axis_zero, axis_half, axis_max) = match metric {
        ChartMetric::OutputShare => (
            "0%".to_string(),
            format!("{}%", max_value / 2),
            format!("{max_value}%"),
        ),
        ChartMetric::CacheHitRate => ("0".to_string(), "50%".to_string(), "100%".to_string()),
        _ => (axis(0), axis((max_value + 1) / 2), axis(max_value)),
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
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> Vec<Bucket> {
    let days = days_between(range.start, range.end).max(0) as usize + 1;
    (0..days)
        .map(|offset| {
            let day = subtract_days(range.end, offset as i64);
            Bucket {
                key: None,
                label: format!("{:02}/{:02}", day.month(), day.day()),
                tooltip: crate::tr!("{}年{}月{}日", day.year(), day.month(), day.day()),
                value: day_bucket_value(by_day, day, metric, display, rates),
            }
        })
        .collect()
}

/// 按自然月聚合一根柱：最近的月份排在最前（ui.md §4.2）。
fn monthly_buckets(
    by_day: &BTreeMap<Date, &DailySeriesPoint>,
    range: DateRange,
    metric: ChartMetric,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> Vec<Bucket> {
    let days = days_between(range.start, range.end).max(0) as usize + 1;
    let mut buckets: Vec<Bucket> = Vec::new();
    let mut current: Option<MonthAccum> = None;
    for offset in 0..days {
        let day = subtract_days(range.end, offset as i64);
        let value = day_bucket_value(by_day, day, metric, display, rates);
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
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> DayValue {
    match by_day.get(&day) {
        Some(point) => day_value(point, metric, display, rates),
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
            key: None,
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

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn bar_height_ratio(ratio: f32, min_ratio: f32) -> f32 {
    if ratio <= 0. {
        0.
    } else {
        ratio.clamp(0., 1.).max(min_ratio)
    }
}

fn pose_at(track: &BarTrack, t: f32, height_t: f32, min_ratio: f32) -> BarPose {
    let (a, b) = (&track.start, &track.end);
    let start_h = if track.sampled_start {
        a.ratio.clamp(0., 1.)
    } else {
        bar_height_ratio(a.ratio, min_ratio)
    };
    let end_h = bar_height_ratio(b.ratio, min_ratio);
    BarPose {
        center: mix(a.center, b.center, t),
        span: mix(a.span, b.span, t),
        ratio: mix(start_h, end_h, height_t),
        alpha: mix(a.alpha, b.alpha, t),
    }
}

/// 最近日期在前。先按完整日/月对应；两批日期完全不交叠时才从右端按序对应。
#[cfg(test)]
fn bar_tracks(
    old: Vec<BarTrack>,
    bars: &[RangeBar],
    t: f32,
    exit_t: f32,
    min_ratio: f32,
    animate: bool,
    date_opacity: Option<&dyn Fn(&BarTrack) -> f32>,
) -> Vec<BarTrack> {
    let keys = bars
        .iter()
        .map(|b| b.tooltip_date.clone())
        .collect::<Vec<_>>();
    keyed_bar_tracks(
        old,
        bars,
        &keys,
        t,
        exit_t,
        min_ratio,
        animate,
        date_opacity,
        exit_t,
    )
}

// 跨预设时按同一小时的绝对时刻匹配；同一滚动范围刷新时按序号原位接续。
#[allow(clippy::too_many_arguments)]
fn keyed_bar_tracks(
    old: Vec<BarTrack>,
    bars: &[RangeBar],
    keys: &[slint::SharedString],
    t: f32,
    exit_t: f32,
    min_ratio: f32,
    animate: bool,
    date_opacity: Option<&dyn Fn(&BarTrack) -> f32>,
    removed_t: f32,
) -> Vec<BarTrack> {
    let count_changed = old.iter().filter(|track| track.index >= 0).count() != bars.len();
    let rolling_refresh = keys.first().is_some_and(|k| k.starts_with("r:"))
        && old.iter().any(|t| t.index >= 0 && t.date.starts_with("r:"));
    let normalize = |key: &slint::SharedString| -> slint::SharedString {
        key.strip_prefix("r:")
            .or_else(|| key.strip_prefix("h:"))
            .map_or_else(|| key.clone(), Into::into)
    };
    let mut remaining: BTreeMap<_, _> = old
        .into_iter()
        .filter_map(|mut track| {
            let exiting = date_opacity.is_none() && track.end.ratio <= 0.;
            let height_t = if exiting && track.quick_exit {
                removed_t
            } else if exiting {
                exit_t
            } else {
                t
            };
            let mut sampled = pose_at(&track, t, height_t, min_ratio);
            if let Some(opacity) = date_opacity {
                sampled.alpha = opacity(&track);
            }
            track.sampled_start = true;
            track.start = sampled;
            (track.index >= 0
                || (track.start.alpha > 0. && (date_opacity.is_some() || track.start.ratio > 0.)))
                .then(|| (normalize(&track.date), track))
        })
        .collect();
    let by_rank = rolling_refresh
        || !keys
            .iter()
            .any(|key| remaining.contains_key(&normalize(key)));
    let ranks: BTreeMap<_, _> = remaining
        .values()
        .filter(|track| track.index >= 0)
        .map(|track| (track.index, normalize(&track.date)))
        .collect();
    let mut result = Vec::with_capacity(bars.len());
    for (i, bar) in bars.iter().enumerate() {
        let end = BarPose {
            center: 1. - (i as f32 + 0.5) / bars.len() as f32,
            span: 1. / bars.len() as f32,
            ratio: bar.ratio,
            alpha: 1.,
        };
        let key = if by_rank {
            ranks.get(&(i as i32)).cloned()
        } else {
            Some(normalize(&keys[i]))
        };
        let old = key.and_then(|key| remaining.remove(&key));
        let start = if !animate {
            end.clone()
        } else if let Some(mut track) = old {
            let mut pose = track.start.clone();
            if !rolling_refresh && date_opacity.is_some() && track.label != bar.day_label {
                // 无共同日期时几何按右起序号接续，但两个不同日期的文字不能瞬间替换。
                // “近 24 小时”原位刷新时直接换字、保持不透明度不变，不整排先淡出再淡入。
                track.end = BarPose {
                    alpha: 0.,
                    ..end.clone()
                };
                track.index = -1;
                result.push(track);
                pose.alpha = 0.;
            }
            pose
        } else {
            BarPose {
                ratio: 0.,
                alpha: if date_opacity.is_some() { 0. } else { 1. },
                ..end.clone()
            }
        };
        result.push(BarTrack {
            date: keys[i].clone(),
            label: bar.day_label.clone(),
            index: i as i32,
            quick_exit: false,
            sampled_start: animate,
            start,
            end,
        });
    }
    if animate {
        for mut track in remaining.into_values() {
            if date_opacity.is_none() && track.start.ratio <= 0. {
                continue;
            }
            track.end = BarPose {
                ratio: 0.,
                alpha: if date_opacity.is_some() { 0. } else { 1. },
                ..track.start.clone()
            };
            track.quick_exit = date_opacity.is_none() && (count_changed || track.quick_exit);
            track.index = -1;
            result.push(track);
        }
    }
    result
}

fn axis_tracks(old: Vec<AxisTrack>, labels: [&str; 3], t: f32, animate: bool) -> Vec<AxisTrack> {
    let mut result = Vec::new();
    for mut track in old {
        track.start = mix(track.start, track.end, t);
        if animate && track.start > 0. && track.label != labels[track.row as usize] {
            track.end = 0.;
            result.push(track);
        } else if track.label == labels[track.row as usize] {
            track.end = 1.;
            result.push(track);
        }
    }
    for (row, label) in labels.into_iter().enumerate() {
        if !result
            .iter()
            .any(|track| track.row == row as i32 && track.end == 1.)
        {
            result.push(AxisTrack {
                row: row as i32,
                label: label.into(),
                start: if animate { 0. } else { 1. },
                end: 1.,
            });
        }
    }
    result
}

/// 把当前指标的柱数据与纵坐标写入窗口；“全部”沿用离场柱的原有数据。
pub fn sync_chart(window: &MainWindow, state: &RangeRulerState) {
    sync_heatmap(window, state);
    window.set_chart_metric(state.chart_metric().index());
    if window.global::<HeatmapGlobal>().get_active() {
        return;
    }
    let chart = state.chart();
    let keys: Vec<slint::SharedString> = chart
        .bars
        .iter()
        .map(|bar| bar.key.as_deref().unwrap_or(&bar.tooltip_date).into())
        .collect();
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
    let motion = window.global::<HeatmapGlobal>();
    if window.get_chart_bars().iter().eq(bars.iter().cloned())
        && motion
            .get_tracks()
            .iter()
            .filter(|t| t.index >= 0)
            .map(|t| t.date)
            .eq(keys.iter().cloned())
        && window.get_chart_axis_zero() == chart.axis_zero.as_str()
        && window.get_chart_axis_half() == chart.axis_half.as_str()
        && window.get_chart_axis_max() == chart.axis_max.as_str()
    {
        return;
    }
    let t = motion.get_blend();
    let exit_t = motion.get_exit_blend();
    let plot_h = motion.get_bar_plot_height();
    let min_bar_h = window
        .global::<super::ui::Theme>()
        .get_ruler_bar_min_height();
    let min_ratio = if plot_h > 0. { min_bar_h / plot_h } else { 0. };
    let old: Vec<_> = motion.get_tracks().iter().collect();
    let animate = !old.is_empty()
        && window.window().is_visible()
        && !window.global::<super::ui::Theme>().get_reduce_motion();
    motion.set_tracks(ModelRc::new(VecModel::from(keyed_bar_tracks(
        old,
        &bars,
        &keys,
        t,
        exit_t,
        min_ratio,
        animate,
        None,
        motion.get_removed_blend(),
    ))));
    motion.set_dates(ModelRc::new(VecModel::from(keyed_bar_tracks(
        motion.get_dates().iter().collect(),
        &bars,
        &keys,
        t,
        t,
        0.,
        animate,
        Some(&|track| motion.invoke_date_opacity(track.clone(), t)),
        t,
    ))));
    motion.set_axis_tracks(ModelRc::from(
        axis_tracks(
            motion.get_axis_tracks().iter().collect(),
            [&chart.axis_zero, &chart.axis_half, &chart.axis_max],
            t,
            animate,
        )
        .as_slice(),
    ));
    motion.invoke_transition(animate);
    window.set_chart_bars(ModelRc::new(VecModel::from(bars)));
    window.set_chart_axis_zero(chart.axis_zero.into());
    window.set_chart_axis_half(chart.axis_half.into());
    window.set_chart_axis_max(chart.axis_max.into());
}

/// 把热力图写入窗口：范围为“全部”时按当前指标生成块与月份标签并把模式置真，
/// 其他范围把模式置假，图表位置画回柱状图（ui.md §4.2）。
fn sync_heatmap(window: &MainWindow, state: &RangeRulerState) {
    let heatmap = window.global::<HeatmapGlobal>();
    heatmap.set_snap_mode(
        !window.window().is_visible()
            || (heatmap.get_tracks().row_count() == 0 && heatmap.get_cells().row_count() == 0),
    );
    let Some(heat) = state.heatmap() else {
        heatmap.set_active(false);
        return;
    };
    let cells: Vec<HeatCell> = heat
        .cells
        .into_iter()
        .map(|cell| HeatCell {
            week: cell.week,
            weekday: cell.weekday,
            in_range: cell.in_range,
            level: cell.level,
            tooltip_date: cell.tooltip_date.into(),
            value_text: cell.value_text.into(),
        })
        .collect();
    let months: Vec<HeatMonth> = heat
        .months
        .into_iter()
        .map(|month| HeatMonth {
            week: month.week,
            index: month.index,
            label: month.label.into(),
        })
        .collect();
    // 保留已有格的组件实例，让档位变化能从屏幕上的当前颜色继续渐变。
    let current = heatmap.get_cells();
    if let Some(model) = current.as_any().downcast_ref::<VecModel<HeatCell>>() {
        super::overview::sync_rows(model, cells);
    } else {
        heatmap.set_cells(ModelRc::new(VecModel::from(cells)));
    }
    heatmap.set_months(ModelRc::new(VecModel::from(months)));
    heatmap.set_active(true);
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

/// 热力图的一格（ui.md §4.2 热力图）。
#[derive(Debug, Clone, PartialEq)]
pub struct HeatCellData {
    /// 所在周列：0 是最远的一周，最右一列含范围的终点。
    pub week: i32,
    /// 星期行：0 是周日，6 是周六。
    pub weekday: i32,
    /// 是否在所选范围内；范围外的格不画。
    pub in_range: bool,
    /// 颜色档：0 无数据，1…4 为 heat_1…heat_4。
    pub level: i32,
    /// 悬停标签里的日期。
    pub tooltip_date: String,
    /// 悬停标签里的数值。
    pub value_text: String,
}

/// 热力图上方的一个月份标签。
#[derive(Debug, Clone, PartialEq)]
pub struct HeatMonthData {
    /// 标月份的周列：该列含某月 1 日。
    pub week: i32,
    /// 距离最近标签的月份数；标签放不下时按间隔取。
    pub index: i32,
    /// 标签文字，如 `12月`。
    pub label: String,
}

/// 热力图的块与月份标签。
#[derive(Debug, Clone, PartialEq)]
pub struct HeatmapData {
    /// 按列排好序，每列 7 块：序号 = 周 * 7 + 星期。
    pub cells: Vec<HeatCellData>,
    pub months: Vec<HeatMonthData>,
}

/// 按固定 13 个月生成热力图：第一列是去年同月 1 日所在周（周日起），
/// 最后一列是范围终点所在周；第一列画满整周（早于去年同月 1 日不显示数据），
/// 末列终点之后的格不画，分档最大值取显示范围内的最大值（ui.md §4.2）。
pub fn build_heatmap(
    series: &[DailySeriesPoint],
    range: DateRange,
    metric: ChartMetric,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> HeatmapData {
    let by_day: BTreeMap<Date, &DailySeriesPoint> =
        series.iter().map(|point| (point.day, point)).collect();
    let display_start = jiff::civil::date(range.end.year() - 1, range.end.month(), 1);
    let first = week_start(display_start);
    let weeks = days_between(first, week_start(range.end)).max(0) as usize / 7 + 1;

    let days: Vec<(Date, bool)> = (0..weeks * 7)
        .map(|offset| {
            let day = add_days(first, offset as i64);
            (day, day >= display_start && day <= range.end)
        })
        .collect();
    let values: Vec<DayValue> = days
        .iter()
        .map(|&(day, in_range)| {
            if in_range {
                day_bucket_value(&by_day, day, metric, display, rates)
            } else {
                DayValue::Unknown
            }
        })
        .collect();
    let max_value = values.iter().filter_map(amount).max().unwrap_or(0);

    let mut cells = Vec::with_capacity(days.len());
    for (offset, (&(day, in_range), value)) in days.iter().zip(&values).enumerate() {
        let week = (offset / 7) as i32;
        cells.push(HeatCellData {
            week,
            weekday: (offset % 7) as i32,
            in_range,
            level: if in_range {
                heat_level(value, max_value)
            } else {
                0
            },
            tooltip_date: if in_range {
                crate::tr!("{}年{}月{}日", day.year(), day.month(), day.day())
            } else {
                String::new()
            },
            value_text: if in_range {
                value_text(value, metric, display)
            } else {
                String::new()
            },
        });
    }

    let mut months = Vec::new();
    for (offset, &(day, in_range)) in days.iter().enumerate() {
        if in_range && day.day() == 1 {
            months.push(HeatMonthData {
                week: (offset / 7) as i32,
                index: 0,
                label: crate::tr!("{}月", day.month()),
            });
        }
    }
    for (index, month) in months.iter_mut().rev().enumerate() {
        month.index = index as i32;
    }

    HeatmapData { cells, months }
}

/// 折算金额或计数；未知与比例没有可比较的量。
fn amount(value: &DayValue) -> Option<i128> {
    match value {
        DayValue::Money(nano) => Some(*nano),
        DayValue::Count(count) => Some(i128::from(*count)),
        DayValue::Unknown | DayValue::Share(..) => None,
    }
}

/// 颜色档（ui.md §4.2）：无数据为 0；金额与计数按相对最大值的四分位取 1…4；
/// 缓存命中率与输出占比按 0–100% 均分四档。
fn heat_level(value: &DayValue, max_value: i128) -> i32 {
    match value {
        DayValue::Unknown => 0,
        DayValue::Share(part, whole) => {
            let quartile = (u128::from(*part) * 4 / u128::from(*whole)) as i32 + 1;
            quartile.min(4)
        }
        DayValue::Money(nano) => quartile_of(*nano, max_value),
        DayValue::Count(count) => quartile_of(i128::from(*count), max_value),
    }
}

/// 相对最大值的四分位：没有值时为 0 档。
fn quartile_of(value: i128, max_value: i128) -> i32 {
    if max_value <= 0 || value <= 0 {
        return 0;
    }
    let scaled = value as f64 / max_value as f64 * 4.0;
    (scaled.ceil() as i32).clamp(1, 4)
}

/// 该日期所在周的周日（热力图每列的第一行是周日，ui.md §4.2）。
fn week_start(date: Date) -> Date {
    let offset = match date.weekday() {
        Weekday::Sunday => 0,
        Weekday::Monday => 1,
        Weekday::Tuesday => 2,
        Weekday::Wednesday => 3,
        Weekday::Thursday => 4,
        Weekday::Friday => 5,
        Weekday::Saturday => 6,
    };
    subtract_days(date, offset)
}

fn add_days(date: Date, days: i64) -> Date {
    date.checked_add(days.days()).unwrap_or(date)
}

fn day_value(
    point: &DailySeriesPoint,
    metric: ChartMetric,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> DayValue {
    usage_value(
        &point.totals,
        point.unpriced_requests,
        metric,
        display,
        rates,
    )
}

fn usage_value(
    totals: &store::UsageTotals,
    unpriced_requests: u64,
    metric: ChartMetric,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> DayValue {
    let tokens = &totals.tokens;
    match metric {
        ChartMetric::Cost => {
            if totals.requests > 0 && unpriced_requests == totals.requests {
                // 当日请求全部未计价：金额未知，不能当作 0。
                DayValue::Unknown
            } else {
                match converted_nano(totals.cost, display, rates) {
                    Some(nano) => DayValue::Money(nano.max(0)),
                    None => DayValue::Unknown,
                }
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
        DayValue::Share(part, whole) => {
            share_of(i128::from(*part) * 100, i128::from(*whole) * max_value)
        }
    }
}

fn share_of(value: i128, max_value: i128) -> f32 {
    if max_value <= 0 || value <= 0 {
        return 0.0;
    }
    (value as f64 / max_value as f64) as f32
}

fn value_text(value: &DayValue, metric: ChartMetric, display: SettingsCurrency) -> String {
    match value {
        DayValue::Unknown => PANEL_EMPTY_VALUE.to_string(),
        DayValue::Money(nano) => format_nano_money(*nano, display),
        DayValue::Count(count) => match metric {
            ChartMetric::Tokens => format_tokens_short(*count),
            _ => format_count(*count),
        },
        DayValue::Share(part, whole) => percent_text(*part, *whole),
    }
}

fn axis_text(value: i128, metric: ChartMetric, display: SettingsCurrency) -> String {
    match metric {
        ChartMetric::Cost => format_nano_money(value, display),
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

    fn sample_rates() -> Option<ExchangeRates> {
        Some(
            ExchangeRates::from_usd_rates(
                jiff::Timestamp::from_millisecond(1_765_326_600_000).unwrap(),
                &[
                    (SettingsCurrency::Cny, 7_200_000_000),
                    (SettingsCurrency::Eur, 950_000_000),
                    (SettingsCurrency::Jpy, 150_000_000_000),
                    (SettingsCurrency::Gbp, 780_000_000),
                    (SettingsCurrency::Hkd, 7_800_000_000),
                    (SettingsCurrency::Twd, 32_000_000_000),
                    (SettingsCurrency::Krw, 1_400_000_000_000),
                    (SettingsCurrency::Sgd, 1_340_000_000),
                ],
            )
            .unwrap(),
        )
    }

    #[test]
    fn rolling_hour_labels_wrap_midnight_and_keep_empty_metric_semantics() {
        let tz = TimeZone::get("Asia/Kolkata").unwrap();
        let at = "2026-12-20T04:55:47Z".parse().unwrap();
        let hours = super::super::range_model::RangeSelection::Last24Hours
            .resolve(at, &tz, None)
            .unwrap()
            .hours
            .unwrap();
        let chart = build_hour_chart(
            &[],
            hours,
            &tz,
            ChartMetric::CacheHitRate,
            SettingsCurrency::Usd,
            None,
        );
        assert_eq!(chart.bars.len(), 24);
        assert_eq!(chart.bars[0].tooltip_date, "2026年12月20日 09:25–10:25");
        assert_eq!(chart.bars[10].tooltip_date, "2026年12月19日 23:25–00:25");
        assert_eq!(chart.bars[23].day_label, "10:25");
        assert_eq!(chart.bars[0].value_text, "—");
        assert_eq!(chart.bars[0].ratio, 0.);
    }

    #[test]
    fn today_partial_hour_on_lord_howe_ends_at_midnight() {
        let tz = TimeZone::get("Australia/Lord_Howe").unwrap();
        let at = "2026-10-04T12:59:00Z".parse().unwrap();
        let hours = super::super::range_model::RangeSelection::Today
            .resolve(at, &tz, None)
            .unwrap()
            .hours
            .unwrap();
        let chart = build_hour_chart(
            &[],
            hours,
            &tz,
            ChartMetric::Requests,
            SettingsCurrency::Usd,
            None,
        );
        assert_eq!(chart.bars.len(), 24);
        assert_eq!(chart.bars[0].tooltip_date, "2026年10月4日 23:30–00:00");
    }

    #[test]
    fn fall_back_keeps_both_occurrences_of_the_local_hour() {
        let tz = TimeZone::get("America/New_York").unwrap();
        let at = "2026-11-01T07:05:00Z".parse().unwrap();
        let hours = super::super::range_model::RangeSelection::Today
            .resolve(at, &tz, None)
            .unwrap()
            .hours
            .unwrap();
        let chart = build_hour_chart(
            &[],
            hours,
            &tz,
            ChartMetric::Requests,
            SettingsCurrency::Usd,
            None,
        );
        assert_eq!(
            chart
                .bars
                .iter()
                .map(|b| b.day_label.as_str())
                .collect::<Vec<_>>(),
            ["02:00", "01:00", "01:00", "00:00"]
        );
        assert_ne!(chart.bars[1].key, chart.bars[2].key);
        assert_eq!(chart.bars[0].tooltip_date, "2026年11月1日 02:00–03:00");
        assert_eq!(chart.bars[0].value_text, "0");
    }

    #[test]
    fn rolling_refresh_keeps_the_height_and_position_of_each_previous_slot() {
        let ts = |s: &str| s.parse().unwrap();
        let bars = |at, offset| {
            let h = super::super::range_model::RangeSelection::Last24Hours
                .resolve(at, &TimeZone::UTC, None)
                .unwrap()
                .hours
                .unwrap();
            let chart = build_hour_chart(
                &[],
                h,
                &TimeZone::UTC,
                ChartMetric::Requests,
                SettingsCurrency::Usd,
                None,
            );
            let keys = chart
                .bars
                .iter()
                .map(|b| b.key.as_deref().unwrap().into())
                .collect::<Vec<_>>();
            let bars = chart
                .bars
                .into_iter()
                .enumerate()
                .map(|(i, b)| RangeBar {
                    day_label: b.day_label.into(),
                    tooltip_date: b.tooltip_date.into(),
                    ratio: (i as f32 + offset) / 50.,
                    ..Default::default()
                })
                .collect::<Vec<_>>();
            (keys, bars)
        };
        let (old_keys, old_bars) = bars(ts("2026-12-20T10:25:30Z"), 1.);
        let first = keyed_bar_tracks(vec![], &old_bars, &old_keys, 1., 1., 0., false, None, 1.);
        for next in ["2026-12-20T10:26:00Z", "2026-12-20T11:25:00Z"] {
            let (keys, current) = bars(ts(next), 5.);
            let tracks =
                keyed_bar_tracks(first.clone(), &current, &keys, 1., 1., 0., true, None, 1.);
            assert_eq!(tracks.len(), 24);
            for (i, track) in tracks.iter().enumerate() {
                assert_eq!(track.start.center, track.end.center);
                assert_eq!(track.start.ratio, old_bars[i].ratio);
                assert_eq!(track.end.ratio, current[i].ratio);
            }
        }
    }

    #[test]
    fn bar_morph_matches_dates_then_right_edge_and_retargets_at_visible_height() {
        let bar = |date: &str, ratio| RangeBar {
            tooltip_date: date.into(),
            day_label: date.into(),
            ratio,
            ..Default::default()
        };
        let initial = bar_tracks(
            vec![],
            &[bar("04/03", 1.), bar("04/02", 0.4)],
            1.,
            1.,
            0.,
            false,
            None,
        );
        let moved = bar_tracks(
            initial,
            &[bar("04/04", 0.8), bar("04/03", 0.6)],
            1.,
            1.,
            0.,
            true,
            None,
        );
        assert_eq!(
            (
                moved[0].start.ratio,
                moved[0].start.alpha,
                moved[0].end.ratio
            ),
            (0., 1., 0.8)
        );
        assert_eq!((moved[1].start.center, moved[1].end.center), (0.75, 0.25));
        assert_eq!(
            (
                moved[2].date.as_str(),
                moved[2].end.ratio,
                moved[2].end.alpha,
                moved[2].index
            ),
            ("04/02", 0., 1., -1)
        );
        // 100 ms / 200 ms：二次 ease-in 的 exit_t = 0.25，透明度不单独淡出。
        let again = bar_tracks(
            moved.clone(),
            &[bar("05/04", 1.), bar("05/03", 0.1)],
            0.5,
            0.25,
            0.,
            true,
            None,
        );
        assert_eq!((again[0].start.center, again[0].start.ratio), (0.75, 0.4));
        assert_eq!((again[1].start.center, again[1].start.ratio), (0.5, 0.8));
        assert_eq!(again[2].date.as_str(), "04/02");
        assert!((again[2].start.ratio - 0.4 * (1. - 0.25)).abs() < 1e-6);
        assert!((again[2].start.alpha - 1.).abs() < 1e-6);
        assert!(again[2].sampled_start);
        assert_eq!(again[2].index, -1);
        let finished = bar_tracks(
            moved,
            &[bar("05/04", 1.), bar("05/03", 0.1)],
            0.53125,
            1.,
            0.,
            true,
            None,
        );
        assert_eq!(finished.len(), 2);
        assert!(finished.iter().all(|track| track.date.as_str() != "04/02"));
    }

    #[test]
    fn value_dropping_to_zero_shrinks_monotonically_without_min_height_pause() {
        let bar = |date: &str, ratio| RangeBar {
            tooltip_date: date.into(),
            day_label: date.into(),
            ratio,
            ..Default::default()
        };
        let min_ratio = 2.0_f32 / 72.0_f32;
        let initial = bar_tracks(
            vec![],
            &[bar("12/07", 0.005)],
            1.,
            1.,
            min_ratio,
            false,
            None,
        );
        let dropping = bar_tracks(initial, &[bar("12/07", 0.)], 1., 1., min_ratio, true, None);
        assert!((dropping[0].start.ratio - min_ratio).abs() < 1e-6);
        assert_eq!(dropping[0].end.ratio, 0.);
        assert!(dropping[0].sampled_start);

        let samples: Vec<f32> = [0.0_f32, 50., 100., 150., 180., 195., 200.]
            .into_iter()
            .map(|ms| {
                let exit_t = (ms / 200.).powi(2);
                let t = 1. - (1. - (ms / 320.).min(1.)).powi(3);
                pose_at(&dropping[0], t, exit_t, min_ratio).ratio
            })
            .collect();
        assert!((samples[0] - min_ratio).abs() < 1e-6);
        assert!(samples.windows(2).all(|pair| pair[0] > pair[1]));
        assert!(samples[4] < min_ratio);
        assert_eq!(*samples.last().unwrap(), 0.);

        // 150 ms 时中断（高度已低于 2 px 下限），继续保持 0 时不弹回 2 px。
        let mid_exit = (150.0_f32 / 200.0_f32).powi(2);
        let mid_t = 1. - (1. - 150.0_f32 / 320.0_f32).powi(3);
        let retargeted = bar_tracks(
            dropping,
            &[bar("12/07", 0.)],
            mid_t,
            mid_exit,
            min_ratio,
            true,
            None,
        );
        assert!(retargeted[0].sampled_start);
        assert!(retargeted[0].start.ratio < min_ratio);
        assert!((retargeted[0].start.ratio - min_ratio * (1. - mid_exit)).abs() < 1e-6);
        assert_eq!(retargeted[0].end.ratio, 0.);
    }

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
        let chart = build_chart(
            &series,
            week(),
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );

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
    fn single_custom_day_has_a_single_bar() {
        let today = date(2026, 12, 7);
        let chart = build_chart(
            &[point(today, 1, 0, tokens(0, 0, 0, 0), 0, 0)],
            DateRange {
                start: today,
                end: today,
            },
            ChartMetric::Requests,
            SettingsCurrency::Usd,
            sample_rates(),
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
            SettingsCurrency::Usd,
            sample_rates(),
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
            SettingsCurrency::Usd,
            sample_rates(),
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
        let empty = build_chart(
            &[],
            single,
            ChartMetric::Requests,
            SettingsCurrency::Usd,
            sample_rates(),
        );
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
        let chart = build_chart(
            &series,
            week(),
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );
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
        let tokens_chart = build_chart(
            &series,
            week(),
            ChartMetric::Tokens,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        // 输入 + 缓存读 + 缓存写 + 输出，reasoning 已含在输出中
        assert_eq!(tokens_chart.bars[0].value_text, "201.5K");
        assert_eq!(tokens_chart.axis_max, "201.5K");

        let requests_chart = build_chart(
            &series,
            week(),
            ChartMetric::Requests,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        assert_eq!(requests_chart.bars[0].value_text, "1,234");
        assert_eq!(requests_chart.axis_half, "617");
    }

    #[test]
    fn cache_hit_axis_stays_fixed_and_share_metrics_need_a_denominator() {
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
            SettingsCurrency::Usd,
            sample_rates(),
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
            SettingsCurrency::Usd,
            sample_rates(),
        );
        assert_eq!(output.bars[0].value_text, "50%");
        assert_eq!(output.bars[1].value_text, "—");
    }

    #[test]
    fn output_share_axis_rounds_visible_max_up_to_even_percent() {
        for (output, midpoint, maximum, height) in [
            (0, "1%", "2%", 0.0),
            (110, "1%", "2%", 0.55),
            (200, "1%", "2%", 1.0),
            (201, "2%", "4%", 0.5025),
            (750, "4%", "8%", 0.9375),
            (10_000, "50%", "100%", 1.0),
        ] {
            let series = [
                point(
                    date(2026, 12, 7),
                    1,
                    0,
                    tokens(10_000 - output, 0, 0, output),
                    0,
                    0,
                ),
                // 范围外的满柱不影响纵轴。
                point(date(2026, 11, 30), 1, 0, tokens(0, 0, 0, 1), 0, 0),
            ];
            let chart = build_chart(
                &series,
                week(),
                ChartMetric::OutputShare,
                SettingsCurrency::Usd,
                None,
            );
            assert_eq!(chart.axis_zero, "0%");
            assert_eq!(chart.axis_half, midpoint);
            assert_eq!(chart.axis_max, maximum);
            assert!((chart.bars[0].ratio - height).abs() < 1e-6);
        }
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

    #[test]
    fn heatmap_puts_each_day_in_its_week_column_and_weekday_row() {
        // 终点 2026-12-07（周一）：显示 2025-12-01 起 13 个月，首列自 2025-11-30（周日）起，共 54 列
        let heat = build_heatmap(
            &[],
            week(),
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        let first = date(2025, 11, 30);
        assert_eq!(heat.cells.len(), 54 * 7);
        assert_eq!((heat.cells[0].week, heat.cells[0].weekday), (0, 0));
        assert!(!heat.cells[0].in_range);
        // 2025-12-01 在首列第 2 行（周一），在显示范围内但无数据
        assert!((heat.cells[1].in_range) && heat.cells[1].level == 0);
        let dec1_offset = days_between(first, date(2026, 12, 1)) as usize;
        let dec7_offset = days_between(first, date(2026, 12, 7)) as usize;
        assert_eq!(
            (
                heat.cells[dec1_offset].week,
                heat.cells[dec1_offset].weekday
            ),
            (52, 2)
        );
        assert_eq!(heat.cells[dec1_offset].tooltip_date, "2026年12月1日");
        assert_eq!(
            (
                heat.cells[dec7_offset].week,
                heat.cells[dec7_offset].weekday
            ),
            (53, 1)
        );
        assert_eq!(heat.cells[dec7_offset].tooltip_date, "2026年12月7日");
        assert!(!heat.cells.last().unwrap().in_range);
        // 范围内没有记录：全部是无数据档
        assert!(
            heat.cells
                .iter()
                .filter(|cell| cell.in_range)
                .all(|cell| cell.level == 0)
        );
    }

    #[test]
    fn heatmap_levels_follow_the_quartiles_of_the_maximum() {
        let series = vec![
            // 早于去年同月 1 日（2025-12-01）的超大值不显示，也不拉高分档最大值。
            point(
                date(2025, 11, 29),
                1,
                0,
                tokens(0, 0, 0, 0),
                999_000_000_000,
                0,
            ),
            point(
                date(2026, 12, 2),
                1,
                0,
                tokens(0, 0, 0, 0),
                10_000_000_000,
                0,
            ),
            point(
                date(2026, 12, 3),
                1,
                0,
                tokens(0, 0, 0, 0),
                20_000_000_000,
                0,
            ),
            point(
                date(2026, 12, 4),
                1,
                0,
                tokens(0, 0, 0, 0),
                30_000_000_000,
                0,
            ),
            point(
                date(2026, 12, 5),
                1,
                0,
                tokens(0, 0, 0, 0),
                40_000_000_000,
                0,
            ),
        ];
        // 2025-12-01 起至 2026-12-05：首列 2025-11-30，末列 2026-11-29，共 53 列
        let heat = build_heatmap(
            &series,
            DateRange {
                start: date(2026, 12, 1),
                end: date(2026, 12, 5),
            },
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        let first = date(2025, 11, 30);
        let idx = |day: Date| days_between(first, day) as usize;
        assert_eq!(heat.cells.len(), 53 * 7);
        assert_eq!(heat.cells[idx(date(2026, 12, 1))].level, 0);
        assert_eq!(heat.cells[idx(date(2026, 12, 2))].level, 1);
        assert_eq!(heat.cells[idx(date(2026, 12, 3))].level, 2);
        assert_eq!(heat.cells[idx(date(2026, 12, 4))].level, 3);
        assert_eq!(heat.cells[idx(date(2026, 12, 5))].level, 4);
        assert_eq!(heat.cells[idx(date(2026, 12, 5))].value_text, "$40.00");
    }

    #[test]
    fn heatmap_share_metrics_split_zero_to_one_hundred_into_four_levels() {
        let series = vec![
            // 缓存读 0 ÷ 提示 100
            point(date(2026, 12, 1), 1, 0, tokens(100, 0, 0, 0), 0, 0),
            // 缓存读 100 ÷ 提示 200
            point(date(2026, 12, 2), 1, 0, tokens(100, 100, 0, 0), 0, 0),
            // 缓存读 100 ÷ 提示 100
            point(date(2026, 12, 3), 1, 0, tokens(0, 100, 0, 0), 0, 0),
        ];
        let heat = build_heatmap(
            &series,
            DateRange {
                start: date(2026, 12, 1),
                end: date(2026, 12, 3),
            },
            ChartMetric::CacheHitRate,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        let first = date(2025, 11, 30);
        let idx = |day: Date| days_between(first, day) as usize;
        assert_eq!(heat.cells[idx(date(2026, 12, 1))].level, 1);
        assert_eq!(heat.cells[idx(date(2026, 12, 2))].level, 3);
        assert_eq!(heat.cells[idx(date(2026, 12, 3))].level, 4);
        assert_eq!(heat.cells[idx(date(2026, 12, 3))].value_text, "100%");
    }

    #[test]
    fn heatmap_treats_unknown_values_as_no_data() {
        // 当日请求全部未计价：金额未知
        let series = vec![point(date(2026, 12, 2), 3, 3, tokens(0, 0, 0, 0), 0, 0)];
        let heat = build_heatmap(
            &series,
            DateRange {
                start: date(2026, 12, 1),
                end: date(2026, 12, 5),
            },
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        let idx = days_between(date(2025, 11, 30), date(2026, 12, 2)) as usize;
        assert_eq!(heat.cells[idx].level, 0);
        assert_eq!(heat.cells[idx].value_text, "—");
    }

    #[test]
    fn heatmap_labels_the_week_that_holds_the_first_of_a_month() {
        // 终点 2026-12-13（周日）：2025-12-01 起共 13 个月，首列 2025-11-30，末列 2026-12-13
        let heat = build_heatmap(
            &[],
            DateRange {
                start: date(2026, 11, 30),
                end: date(2026, 12, 13),
            },
            ChartMetric::Tokens,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        assert_eq!(heat.cells.len(), 55 * 7);
        assert_eq!(heat.months.len(), 13);
        assert_eq!(
            (
                heat.months[0].week,
                heat.months[0].index,
                heat.months[0].label.as_str()
            ),
            (0, 12, "12月")
        );
        let latest = heat.months.last().unwrap();
        assert_eq!(
            (latest.week, latest.index, latest.label.as_str()),
            (52, 0, "12月")
        );
        assert!(heat.months.iter().all(|month| month.week >= 0));
        assert!(
            heat.months
                .windows(2)
                .all(|pair| { pair[0].week < pair[1].week && pair[0].index == pair[1].index + 1 })
        );

        // 终点为 11-30 时，末列中的未来日期 12-01 不得生成标签。
        let before_december = build_heatmap(
            &[],
            DateRange {
                start: date(2026, 11, 30),
                end: date(2026, 11, 30),
            },
            ChartMetric::Tokens,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        assert_eq!(before_december.months.len(), 13);
        assert_eq!(before_december.months[0].label.as_str(), "11月");
        assert_eq!(before_december.months[0].week, 0);
        let latest = before_december.months.last().unwrap();
        assert_eq!((latest.index, latest.label.as_str()), (0, "11月"));
        assert!(before_december.months.iter().all(|month| month.week >= 0));
    }

    #[test]
    fn heatmap_cross_year_and_leap_year_february_start_columns() {
        // 跨年：终点 2026-01-15 → 起点 2025-01-01（周三），首列 2024-12-29（周日），共 55 列
        let cross_year = build_heatmap(
            &[],
            DateRange {
                start: date(2026, 1, 1),
                end: date(2026, 1, 15),
            },
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        assert_eq!(cross_year.cells.len(), 55 * 7);
        assert_eq!(cross_year.months.len(), 13);
        assert_eq!(
            (
                cross_year.months[0].week,
                cross_year.months[0].label.as_str()
            ),
            (0, "1月")
        );
        assert_eq!(
            (
                cross_year.months.last().unwrap().week,
                cross_year.months.last().unwrap().index,
                cross_year.months.last().unwrap().label.as_str()
            ),
            (52, 0, "1月")
        );
        assert!(!cross_year.cells[2].in_range); // 2024-12-31
        assert!(cross_year.cells[3].in_range); // 2025-01-01

        // 闰年 2 月 29 日：起点 2023-02-01（周三），首列 2023-01-29（周日），共 57 列
        let leap_end = build_heatmap(
            &[],
            DateRange {
                start: date(2024, 2, 1),
                end: date(2024, 2, 29),
            },
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        assert_eq!(leap_end.cells.len(), 57 * 7);
        assert_eq!(leap_end.months.len(), 13);
        assert_eq!(
            (leap_end.months[0].week, leap_end.months[0].label.as_str()),
            (0, "2月")
        );
        assert_eq!(
            (
                leap_end.months.last().unwrap().week,
                leap_end.months.last().unwrap().label.as_str()
            ),
            (52, "2月")
        );
        assert!(!leap_end.cells[2].in_range); // 2023-01-31
        assert!(leap_end.cells[3].in_range); // 2023-02-01
        assert_eq!(
            leap_end.cells[days_between(date(2023, 1, 29), date(2024, 2, 29)) as usize]
                .tooltip_date,
            "2024年2月29日"
        );

        // 跨闰年 2 月：终点 2025-02-28 → 起点 2024-02-01（周四），首列 2024-01-28（周日），共 57 列
        let spans_leap = build_heatmap(
            &[],
            DateRange {
                start: date(2025, 2, 1),
                end: date(2025, 2, 28),
            },
            ChartMetric::Cost,
            SettingsCurrency::Usd,
            sample_rates(),
        );
        assert_eq!(spans_leap.cells.len(), 57 * 7);
        assert_eq!(spans_leap.months.len(), 13);
        assert_eq!(
            (
                spans_leap.months[0].week,
                spans_leap.months[0].label.as_str()
            ),
            (0, "2月")
        );
        assert!(!spans_leap.cells[3].in_range); // 2024-01-31
        assert!(spans_leap.cells[4].in_range); // 2024-02-01
        let feb29_idx = days_between(date(2024, 1, 28), date(2024, 2, 29)) as usize;
        assert!(spans_leap.cells[feb29_idx].in_range);
        assert_eq!(spans_leap.cells[feb29_idx].tooltip_date, "2024年2月29日");
    }
}
