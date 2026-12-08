//! 范围带柱状图的指标切换链路（ui.md §4.1、§4.2 第 1 条）：界面序号 → 状态 → 属性与柱数据。

mod common;

use std::rc::Rc;

use app::bridge::main_window::range_chart::{ChartMetric, apply_chart_metric, sync_chart};
use app::bridge::main_window::ui::MainWindow;
use app::bridge::main_window::{QuickRange, RangeRulerState};
use app::settings::Money;
use jiff::civil::date;
use model::TokenCounts;
use slint::Model;
use slint::platform::{
    Platform, PlatformError, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use store::{CurrencyTotals, DailySeriesPoint, UsageTotals};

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
    let mut state = RangeRulerState::new(today, &Money::default());
    assert_eq!(state.active_preset(), QuickRange::Last7Days);
    state.apply_series(vec![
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
    ]);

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
