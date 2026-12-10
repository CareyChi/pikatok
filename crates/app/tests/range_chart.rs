//! 范围带柱状图的指标切换链路（ui.md §4.1、§4.2 第 1 条）：界面序号 → 状态 → 属性与柱数据。

mod common;

use std::rc::Rc;

use app::bridge::main_window::range_chart::{
    ChartMetric, apply_chart_metric, build_chart, sync_chart,
};
use app::bridge::main_window::ui::{HeatmapData, MainWindow};
use app::bridge::main_window::{RangeRulerState, RangeSeries, range_model::RangeSelection};
use app::settings::{Currency, Money};
use jiff::{civil::date, tz::TimeZone};
use model::TokenCounts;
use slint::platform::{
    Platform, PlatformError, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize};
use std::time::{Duration, Instant};
use store::{CurrencyTotals, DailySeriesPoint, DateRange, UsageTotals};

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// 离屏平台按线程设置（Slint 的平台是线程局部的），每个用例在自己的线程里各装一次。
fn offscreen_window() -> MainWindow {
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(adapter))).expect("安装离屏软件渲染平台");
    MainWindow::new().unwrap()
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
    let window = offscreen_window();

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
        None,
    );
    assert_eq!(daily.bars.len(), 92);
    assert_eq!(daily.bars[0].day_label, "12/01");
    assert_eq!(daily.bars[91].day_label, "09/01");

    // 93 天（至 2026-12-02）：每个自然月一根柱，最近的月份在最左
    let monthly = build_chart(&[], long_range(), ChartMetric::Cost, Currency::Usd, None);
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
        None,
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
        None,
    );
    assert_eq!(cost.bars[0].day_label, "26/12");
    assert_eq!(cost.bars[0].value_text, "$30.00");
    assert!((cost.bars[0].ratio - 1.0).abs() < 1e-6);

    let requests = build_chart(
        &series,
        long_range(),
        ChartMetric::Requests,
        Currency::Usd,
        None,
    );
    assert_eq!(requests.bars[0].value_text, "5");

    let tokens = build_chart(
        &series,
        long_range(),
        ChartMetric::Tokens,
        Currency::Usd,
        None,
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
        None,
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
        None,
    );
    assert_eq!(output.bars[0].value_text, "25%");
    assert!((output.bars[0].ratio - 100.0 / 400.0).abs() < 1e-6);
}
/// “全部”范围改画热力图、切回其他范围恢复柱状图（ui.md §4.2 热力图）。
#[test]
fn all_range_shows_the_heatmap_and_other_ranges_restore_the_bars() {
    common::init_resources();
    let window = offscreen_window();
    let heatmap = window.global::<HeatmapData>();

    let mut state = RangeRulerState::new(RangeSelection::All, &Money::default());
    // 首次读取前没有日序列：热力图模式为假
    sync_chart(&window, &state);
    assert!(!heatmap.get_active());

    // 2026-12-01（周二）到 2026-12-07（周一）：首列自 11-29（周日）起，共两列
    let resolved = RangeSelection::All
        .resolve(
            "2026-12-07T12:00:00Z".parse().unwrap(),
            &TimeZone::UTC,
            Some(date(2026, 12, 1)),
        )
        .unwrap();
    state.apply_series(RangeSeries {
        resolved,
        points: vec![
            point(date(2026, 12, 2), 2, 0, 10_000, 0, 0, 20_000_000_000),
            point(date(2026, 12, 7), 1, 0, 5_000, 0, 0, 10_000_000_000),
        ],
    });
    sync_chart(&window, &state);

    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(cells.row_count(), 14);
    // 首列周日 11-29 在范围外，不画
    assert!(!cells.row_data(0).unwrap().in_range);
    // 12-02 在首列周三：最大值，第 4 档
    let dec2 = cells.row_data(3).unwrap();
    assert_eq!((dec2.week, dec2.weekday, dec2.level), (0, 3, 4));
    assert_eq!(dec2.tooltip_date, "2026年12月2日");
    assert_eq!(dec2.value_text, "$20.00");
    // 12-07 在次列周一：最大值的一半，第 2 档
    let dec7 = cells.row_data(8).unwrap();
    assert_eq!((dec7.week, dec7.weekday, dec7.level), (1, 1, 2));
    assert_eq!(dec7.value_text, "$10.00");
    // 含 12 月 1 日的周列标月份
    let months = heatmap.get_months();
    assert_eq!(months.row_count(), 1);
    assert_eq!(months.row_data(0).unwrap().week, 0);
    assert_eq!(months.row_data(0).unwrap().label, "12月");

    // 读数行的指标选择对热力图同样有效
    assert!(apply_chart_metric(&window, &mut state, 1));
    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(cells.row_data(3).unwrap().value_text, "10.0K");
    assert_eq!(cells.row_data(3).unwrap().level, 4);
    assert_eq!(cells.row_data(8).unwrap().level, 2);

    // 切到近 7 天：热力图模式置假，图表位置画回柱状图
    assert!(state.select(RangeSelection::Last7Days));
    sync_chart(&window, &state);
    assert!(!heatmap.get_active());
    assert_eq!(window.get_chart_bars().row_count(), 7);
}

/// 热力图在无数据、只有 1 天与周数很多时的数据（ui.md §4.2 热力图）。
#[test]
fn heatmap_covers_no_data_single_day_and_many_weeks() {
    common::init_resources();
    let window = offscreen_window();
    let heatmap = window.global::<HeatmapData>();
    let now = "2026-12-07T12:00:00Z".parse().unwrap();

    // 无数据：只有今天一列，范围内的一天为无数据档
    let mut state = RangeRulerState::new(RangeSelection::All, &Money::default());
    let resolved = RangeSelection::All
        .resolve(now, &TimeZone::UTC, None)
        .unwrap();
    state.apply_series(RangeSeries {
        resolved,
        points: Vec::new(),
    });
    sync_chart(&window, &state);
    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(cells.row_count(), 7);
    // 2026-12-07 是周一
    let today = cells.row_data(1).unwrap();
    assert!(today.in_range);
    assert_eq!(today.level, 0);
    assert_eq!(today.value_text, "$0.00");
    assert_eq!(cells.row_data(0).unwrap().level, 0);
    assert!(!cells.row_data(0).unwrap().in_range);

    // 周数很多：块覆盖全部周，最右一列含终点，月份逐月标注
    let mut state = RangeRulerState::new(RangeSelection::All, &Money::default());
    let resolved = RangeSelection::All
        .resolve(now, &TimeZone::UTC, Some(date(2025, 12, 1)))
        .unwrap();
    state.apply_series(RangeSeries {
        resolved,
        points: vec![point(date(2026, 12, 7), 1, 0, 0, 0, 0, 10_000_000_000)],
    });
    sync_chart(&window, &state);
    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(cells.row_count() % 7, 0);
    assert!(cells.row_count() >= 53 * 7);
    // 末列周一即终点 2026-12-07：唯一有记录的一天，最大值档
    let last = cells.row_data(cells.row_count() - 6).unwrap();
    assert_eq!(last.tooltip_date, "2026年12月7日");
    assert_eq!(last.value_text, "$10.00");
    assert_eq!(last.level, 4);
    // 2025-12-01 至 2026-12-01 共 13 个月的第一周被标注
    assert_eq!(heatmap.get_months().row_count(), 13);
}

// 单独编译范围图，验证切到热力图时清除柱状图的悬停（ui.md §4.2）。
mod range_chart_probe {
    slint::slint! {
        #[edition = "1.19"]
        import { RangeBar, RangeChart } from "../ui/widgets/range_chart.slint";
        import { HeatCell, HeatmapData } from "../ui/widgets/heatmap.slint";
        export { HeatCell, HeatmapData, RangeBar }
        export component RangeChartProbe inherits Window {
            in property <[RangeBar]> bars: [];
            width: 600px;
            height: 200px;
            chart := RangeChart {
                bars: root.bars;
                width: 100%;
                height: 100%;
            }
        }
    }
}

/// 切到热力图时柱状图的悬停状态与悬停标签一并清除（ui.md §4.2）。
#[test]
fn range_chart_clears_the_bar_hover_tip_when_the_heatmap_appears() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(Rc::clone(&adapter))))
        .expect("安装离屏软件渲染平台");
    let probe = range_chart_probe::RangeChartProbe::new().unwrap();
    probe.show().unwrap();
    let size = PhysicalSize::new(600, 200);
    adapter.set_size(size);
    let heatmap = probe.global::<range_chart_probe::HeatmapData>();
    // 两周的热力图数据：每列 7 块
    let cells: Vec<range_chart_probe::HeatCell> = (0..14)
        .map(|index| range_chart_probe::HeatCell {
            week: index / 7,
            weekday: index % 7,
            in_range: true,
            level: index % 4 + 1,
            tooltip_date: format!("2026年12月{}日", index + 1).into(),
            value_text: "$10.00".into(),
        })
        .collect();
    heatmap.set_cells(slint::ModelRc::new(slint::VecModel::from(cells)));
    let bars: Vec<range_chart_probe::RangeBar> = (0..7)
        .map(|index| range_chart_probe::RangeBar {
            day_label: format!("12/0{}", index + 1).into(),
            tooltip_date: format!("2026年12月{}日", index + 1).into(),
            value_text: "$10.00".into(),
            ratio: 0.5,
        })
        .collect();
    probe.set_bars(slint::ModelRc::new(slint::VecModel::from(bars)));
    // 等待定时器与淡入淡出推进
    let settle = |duration: Duration| {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            slint::platform::update_timers_and_animations();
            std::thread::sleep(Duration::from_millis(10));
        }
        slint::platform::update_timers_and_animations();
    };
    let render = || -> Vec<u8> {
        let mut buffer =
            vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        for _ in 0..2 {
            slint::platform::update_timers_and_animations();
            adapter.request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(&mut buffer, size.width as usize);
            });
        }
        buffer
            .iter()
            .flat_map(|pixel| [pixel.red, pixel.green, pixel.blue])
            .collect()
    };

    // 热力图模式下的基准画面：没有悬停
    heatmap.set_active(true);
    settle(Duration::from_millis(50));
    let heat_only = render();

    // 回到柱状图并悬停最右的一根柱：悬停标签淡入
    heatmap.set_active(false);
    settle(Duration::from_millis(50));
    let idle = render();
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(560.0, 100.0),
    });
    settle(Duration::from_millis(400));
    let hovered = render();
    assert_ne!(hovered, idle, "悬停柱时应显示悬停标签");

    // 切到热力图：悬停状态与标签一并清除，画面回到基准
    heatmap.set_active(true);
    settle(Duration::from_millis(400));
    let after_heat = render();
    assert_eq!(after_heat, heat_only, "切到热力图后应清除柱状图的悬停标签");
}
