//! 范围带柱状图的指标切换链路（ui.md §4.1、§4.2 第 1 条）：界面序号 → 状态 → 属性与柱数据。

mod common;

use std::rc::Rc;

use app::bridge::main_window::range_chart::{
    ChartMetric, apply_chart_metric, build_chart, sync_chart,
};
use app::bridge::main_window::ui::MainWindow;
use app::bridge::main_window::{RangeRulerState, RangeSeries, range_model::RangeSelection};
use app::settings::Money;
use jiff::{civil::date, tz::TimeZone};
use model::{Currency, TokenCounts};
use slint::Model;
use slint::platform::{
    Platform, PlatformError, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use store::{CurrencyTotals, DailySeriesPoint, DateRange, UsageTotals};

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn point(
    day: jiff::civil::Date,
    requests: u64,
    unpriced_requests: u64,
    input: u64,
    cache_read: u64,
    output: u64,
    usd_nano: i64,
) -> DailySeriesPoint {
    DailySeriesPoint {
        day,
        totals: UsageTotals {
            requests,
            tokens: TokenCounts {
                input,
                cache_read,
                cache_write_5m: 0,
                cache_write_1h: 0,
                output,
                reasoning: 0,
            },
            cost: CurrencyTotals {
                usd_nano,
                cny_nano: 0,
            },
        },
        unpriced_requests,
    }
}

#[test]
fn chart_metric_selection_switches_metric_property_and_bars() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(adapter))).unwrap();
    let window = MainWindow::new().unwrap();

    let today = date(2026, 12, 7);
    let mut state = RangeRulerState::new(RangeSelection::Last7Days, &Money::default());
    let resolved = RangeSelection::Last7Days
        .resolve(
            "2026-12-07T12:00:00Z".parse().unwrap(),
            &TimeZone::UTC,
            None,
        )
        .unwrap();
    let points = vec![
        point(
            date(2026, 12, 5),
            1,
            0,
            10_000,
            2_000,
            2_000,
            12_000_000_000,
        ),
        point(today, 2, 0, 20_000, 5_000, 3_000, 60_000_000_000),
        point(date(2026, 12, 6), 1, 1, 0, 0, 0, 0),
    ];
    state.apply_series(RangeSeries { resolved, points });

    // 缺省指标为折算金额
    sync_chart(&window, &state);
    assert_eq!(window.get_chart_metric(), 0);
    assert_eq!(state.chart_metric(), ChartMetric::Cost);
    let bars = window.get_chart_bars();
    assert_eq!(bars.row_count(), 7);
    assert_eq!(bars.row_data(0).unwrap().day_label, "12/07");
    assert_eq!(bars.row_data(0).unwrap().value_text, "$60.00");
    assert_eq!(bars.row_data(1).unwrap().value_text, "—");
    assert_eq!(bars.row_data(2).unwrap().value_text, "$12.00");

    // 概览读数点击后切到 Token 用量：属性与柱数据一起更新
    assert!(apply_chart_metric(&window, &mut state, 1));
    assert_eq!(window.get_chart_metric(), 1);
    assert_eq!(state.chart_metric(), ChartMetric::Tokens);
    let bars = window.get_chart_bars();
    assert_eq!(bars.row_data(0).unwrap().value_text, "28.0K");
    assert_eq!(window.get_chart_axis_max(), "28.0K");

    // 百分比指标的纵坐标固定为 0、50%、100%
    assert!(apply_chart_metric(&window, &mut state, 3));
    assert_eq!(window.get_chart_metric(), 3);
    assert_eq!(window.get_chart_axis_half(), "50%");
    assert_eq!(window.get_chart_axis_max(), "100%");
    assert_eq!(
        window.get_chart_bars().row_data(0).unwrap().value_text,
        "20%"
    );

    // 约定之外的序号不改动指标与柱数据
    assert!(!apply_chart_metric(&window, &mut state, 9));
    assert_eq!(window.get_chart_metric(), 3);
    assert_eq!(state.chart_metric(), ChartMetric::CacheHitRate);
}

/// 美元兑人民币的固定汇率（纳元）。
const RATE: i128 = 7_200_000_000;

/// 超过 92 天的范围：按月聚合一根柱（ui.md §4.2）。
fn long_range() -> DateRange {
    DateRange {
        start: date(2026, 9, 1),
        end: date(2026, 12, 2),
    }
}

#[test]
fn monthly_aggregation_starts_after_ninety_two_days() {
    // 92 天（2026-09-01 至 2026-12-01）：每天一根柱
    let daily = build_chart(
        &[],
        DateRange {
            start: date(2026, 9, 1),
            end: date(2026, 12, 1),
        },
        ChartMetric::Cost,
        Currency::Usd,
        RATE,
    );
    assert_eq!(daily.bars.len(), 92);
    assert_eq!(daily.bars[0].day_label, "12/01");
    assert_eq!(daily.bars[91].day_label, "09/01");

    // 93 天（至 2026-12-02）：每个自然月一根柱，最近的月份在最左
    let monthly = build_chart(&[], long_range(), ChartMetric::Cost, Currency::Usd, RATE);
    assert_eq!(monthly.bars.len(), 4);
    assert_eq!(monthly.bars[0].day_label, "26/12");
    assert_eq!(monthly.bars[1].day_label, "26/11");
    assert_eq!(monthly.bars[2].day_label, "26/10");
    assert_eq!(monthly.bars[3].day_label, "26/09");
}

#[test]
fn monthly_aggregation_groups_by_calendar_month_across_years() {
    let chart = build_chart(
        &[],
        DateRange {
            start: date(2025, 10, 1),
            end: date(2026, 1, 15),
        },
        ChartMetric::Cost,
        Currency::Usd,
        RATE,
    );
    assert_eq!(chart.bars.len(), 4);
    assert_eq!(chart.bars[0].day_label, "26/01");
    assert_eq!(chart.bars[0].tooltip_date, "2026年1月");
    assert_eq!(chart.bars[1].day_label, "25/12");
    assert_eq!(chart.bars[1].tooltip_date, "2025年12月");
    assert_eq!(chart.bars[2].day_label, "25/11");
    assert_eq!(chart.bars[3].day_label, "25/10");
}

#[test]
fn monthly_aggregation_sums_amount_and_counts() {
    let series = vec![
        point(date(2026, 12, 1), 2, 0, 100, 0, 0, 10_000_000_000),
        point(date(2026, 12, 2), 3, 0, 200, 0, 0, 20_000_000_000),
    ];
    let cost = build_chart(
        &series,
        long_range(),
        ChartMetric::Cost,
        Currency::Usd,
        RATE,
    );
    assert_eq!(cost.bars[0].day_label, "26/12");
    assert_eq!(cost.bars[0].value_text, "$30.00");
    assert!((cost.bars[0].ratio - 1.0).abs() < 1e-6);

    let requests = build_chart(
        &series,
        long_range(),
        ChartMetric::Requests,
        Currency::Usd,
        RATE,
    );
    assert_eq!(requests.bars[0].value_text, "5");

    let tokens = build_chart(
        &series,
        long_range(),
        ChartMetric::Tokens,
        Currency::Usd,
        RATE,
    );
    assert_eq!(tokens.bars[0].value_text, "300");
}

#[test]
fn monthly_aggregation_pools_ratio_numerator_and_denominator() {
    // 第一天缓存命中率 50%（缓存读 100 / 提示 200），第二天 0%（缓存读 0 / 提示 100）
    let hit_series = vec![
        point(date(2026, 12, 1), 1, 0, 100, 100, 0, 0),
        point(date(2026, 12, 2), 1, 0, 100, 0, 0, 0),
    ];
    let hit = build_chart(
        &hit_series,
        long_range(),
        ChartMetric::CacheHitRate,
        Currency::Usd,
        RATE,
    );
    // 分子分母合计后再算：100 / 300，日比例的平均是 25%
    assert_eq!(hit.bars[0].value_text, "33%");
    assert!((hit.bars[0].ratio - 100.0 / 300.0).abs() < 1e-6);

    // 输出占比同理：第一天 100%（输出 100 / 总量 100），第二天 0%（输出 0 / 总量 300）
    let output_series = vec![
        point(date(2026, 12, 1), 1, 0, 0, 0, 100, 0),
        point(date(2026, 12, 2), 1, 0, 300, 0, 0, 0),
    ];
    let output = build_chart(
        &output_series,
        long_range(),
        ChartMetric::OutputShare,
        Currency::Usd,
        RATE,
    );
    assert_eq!(output.bars[0].value_text, "25%");
    assert!((output.bars[0].ratio - 100.0 / 400.0).abs() < 1e-6);
}
