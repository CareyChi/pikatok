//! 范围带柱状图的指标切换链路（ui.md §4.1、§4.2 第 1 条）：界面序号 → 状态 → 属性与柱数据。

mod common;

use std::{
    fs,
    path::{Path, PathBuf},
    rc::Rc,
};

use app::bridge::main_window::range_chart::{
    ChartMetric, apply_chart_metric, build_chart, sync_chart,
};
use app::bridge::main_window::ui::{HeatmapData, MainWindow, Theme, ThemeMode};
use app::bridge::main_window::{RangeRulerState, RangeSeries, range_model::RangeSelection};
use app::settings::{Currency, Money};
use jiff::{ToSpan, civil::date, tz::TimeZone};
use model::TokenCounts;
use slint::platform::{
    Platform, PlatformError, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize};
use std::time::{Duration, Instant};
use store::{CurrencyTotals, DailySeriesPoint, DateRange, HourlySeriesPoint, UsageTotals};

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// 离屏平台按线程设置（Slint 的平台是线程局部的），每个用例在自己的线程里各装一次。
fn offscreen_window() -> (MainWindow, Rc<MinimalSoftwareWindow>) {
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(Rc::clone(&adapter))))
        .expect("安装离屏软件渲染平台");
    (MainWindow::new().unwrap(), adapter)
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
    let (window, _) = offscreen_window();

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
    state.apply_series(RangeSeries {
        resolved,
        points: points.into(),
    });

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

    // 缓存命中率的纵坐标固定为 0、50%、100%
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
    assert_eq!(output.axis_max, "26%");
    assert_eq!(output.axis_half, "13%");
    assert!((output.bars[0].ratio - 25.0 / 26.0).abs() < 1e-6);
}
// 逐月推算固定 13 个月展示范围内的月初及其相对首列的周偏移。
fn expected_heatmap_months(end: jiff::civil::Date) -> Vec<(i32, i32, String)> {
    let display_start = date(end.year() - 1, end.month(), 1);
    let sunday_offset = match display_start.weekday() {
        jiff::civil::Weekday::Sunday => 0,
        jiff::civil::Weekday::Monday => 1,
        jiff::civil::Weekday::Tuesday => 2,
        jiff::civil::Weekday::Wednesday => 3,
        jiff::civil::Weekday::Thursday => 4,
        jiff::civil::Weekday::Friday => 5,
        jiff::civil::Weekday::Saturday => 6,
    };
    let first = display_start.checked_sub(sunday_offset.days()).unwrap();
    let mut month = display_start;
    let mut expected = Vec::new();
    while month <= end {
        let days = first.until(month).unwrap().get_days();
        expected.push((days.div_euclid(7), 0, format!("{}月", month.month())));
        month = month.checked_add(1.months()).unwrap();
    }
    let count = expected.len();
    for (index, entry) in expected.iter_mut().enumerate() {
        entry.1 = (count - index - 1) as i32;
    }
    expected
}

/// “全部”范围改画固定 13 个月热力图、切回其他范围恢复柱状图（ui.md §4.2 热力图）。
#[test]
fn all_range_shows_the_heatmap_and_other_ranges_restore_the_bars() {
    common::init_resources();
    let (window, _) = offscreen_window();
    let heatmap = window.global::<HeatmapData>();

    let mut state = RangeRulerState::new(RangeSelection::All, &Money::default());
    // 首次读取前没有日序列：热力图模式为假
    sync_chart(&window, &state);
    assert!(!heatmap.get_active());

    // 终点 2026-12-07：固定显示 2025-12-01 起 13 个月，首列自 2025-11-30（周日）起，共 54 列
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
        ]
        .into(),
    });
    sync_chart(&window, &state);

    let first = date(2025, 11, 30);
    let offset = |d: jiff::civil::Date| first.until(d).unwrap().get_days() as usize;
    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(cells.row_count(), 54 * 7);
    // 首列周日 2025-11-30 早于 2025-12-01，不显示数据
    assert!(!cells.row_data(0).unwrap().in_range);
    // 2025-12-01 在显示范围内但无数据，按无数据底色画
    assert!(cells.row_data(1).unwrap().in_range);
    assert_eq!(cells.row_data(1).unwrap().level, 0);
    // 12-02 在第 52 列周三：最大值，第 4 档
    let dec2 = cells.row_data(offset(date(2026, 12, 2))).unwrap();
    assert_eq!((dec2.week, dec2.weekday, dec2.level), (52, 3, 4));
    assert_eq!(dec2.tooltip_date, "2026年12月2日");
    assert_eq!(dec2.value_text, "$20.00");
    // 12-07 在末列周一：最大值的一半，第 2 档
    let dec7 = cells.row_data(offset(date(2026, 12, 7))).unwrap();
    assert_eq!((dec7.week, dec7.weekday, dec7.level), (53, 1, 2));
    assert_eq!(dec7.value_text, "$10.00");
    // 月份固定 13 个月，无负周列，最近月份 index 为 0
    let months = heatmap.get_months();
    let actual: Vec<_> = (0..months.row_count())
        .map(|index| {
            let month = months.row_data(index).unwrap();
            (month.week, month.index, month.label.to_string())
        })
        .collect();
    assert_eq!(actual.len(), 13);
    assert_eq!(actual, expected_heatmap_months(date(2026, 12, 7)));
    assert!(actual.iter().all(|month| month.0 >= 0));
    assert_eq!(actual[0], (0, 12, "12月".to_string()));
    assert_eq!(actual.last().unwrap(), &(52, 0, "12月".to_string()));
    assert!(
        actual
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 == pair[1].1 + 1)
    );

    // 读数行的指标选择对热力图同样有效
    assert!(apply_chart_metric(&window, &mut state, 1));
    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(
        cells
            .row_data(offset(date(2026, 12, 2)))
            .unwrap()
            .value_text,
        "10.0K"
    );
    assert_eq!(cells.row_data(offset(date(2026, 12, 2))).unwrap().level, 4);
    assert_eq!(cells.row_data(offset(date(2026, 12, 7))).unwrap().level, 2);

    // 切到近 7 天：热力图模式置假，图表位置画回柱状图
    assert!(state.select(RangeSelection::Last7Days));
    sync_chart(&window, &state);
    assert!(!heatmap.get_active());
    assert_eq!(window.get_chart_bars().row_count(), 7);
}

/// 热力图在无数据与多种宽度下的固定 13 个月列数、月份与列距（ui.md §4.2 热力图）。
#[test]
fn heatmap_covers_no_data_single_day_and_many_weeks() {
    common::init_resources();
    let (window, _) = offscreen_window();
    let heatmap = window.global::<HeatmapData>();
    let now = "2026-12-07T12:00:00Z".parse().unwrap();

    // 无数据：仍固定 13 个月（54 列），今天在显示范围内且为无数据档
    let mut state = RangeRulerState::new(RangeSelection::All, &Money::default());
    let resolved = RangeSelection::All
        .resolve(now, &TimeZone::UTC, None)
        .unwrap();
    state.apply_series(RangeSeries {
        resolved,
        points: Vec::<DailySeriesPoint>::new().into(),
    });
    sync_chart(&window, &state);
    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(cells.row_count(), 54 * 7);
    let today_idx = date(2025, 11, 30)
        .until(date(2026, 12, 7))
        .unwrap()
        .get_days() as usize;
    let today = cells.row_data(today_idx).unwrap();
    assert!(today.in_range);
    assert_eq!(today.level, 0);
    assert_eq!(today.value_text, "$0.00");
    assert_eq!(cells.row_data(0).unwrap().level, 0);
    assert!(!cells.row_data(0).unwrap().in_range);

    // 有数据时：块覆盖固定 13 个月，最右一列含终点，更早数据不显示
    let mut state = RangeRulerState::new(RangeSelection::All, &Money::default());
    let resolved = RangeSelection::All
        .resolve(now, &TimeZone::UTC, Some(date(2024, 1, 1)))
        .unwrap();
    state.apply_series(RangeSeries {
        resolved,
        points: vec![
            point(date(2025, 1, 1), 1, 0, 0, 0, 0, 999_000_000_000),
            point(date(2026, 12, 7), 1, 0, 0, 0, 0, 10_000_000_000),
        ]
        .into(),
    });
    sync_chart(&window, &state);
    assert!(heatmap.get_active());
    let cells = heatmap.get_cells();
    assert_eq!(cells.row_count(), 54 * 7);
    // 末列周一即终点 2026-12-07：显示范围内唯一有记录的一天，最大值档
    let last = cells.row_data(cells.row_count() - 6).unwrap();
    assert_eq!(last.tooltip_date, "2026年12月7日");
    assert_eq!(last.value_text, "$10.00");
    assert_eq!(last.level, 4);
    let cells: Vec<_> = (0..cells.row_count())
        .map(|index| {
            let cell = cells.row_data(index).unwrap();
            (
                cell.week,
                cell.weekday,
                cell.in_range,
                cell.level,
                cell.tooltip_date.to_string(),
                cell.value_text.to_string(),
            )
        })
        .collect();
    let months = heatmap.get_months();
    let months: Vec<_> = (0..months.row_count())
        .map(|index| {
            let month = months.row_data(index).unwrap();
            (month.week, month.index, month.label.to_string())
        })
        .collect();
    assert_eq!(months, expected_heatmap_months(date(2026, 12, 7)));
    verify_three_widths_rendering(
        cells,
        months,
        std::env::var_os("PIKATOK_SHOT_DIR").map(PathBuf::from),
    );
}

// 单独编译范围图，验证切到热力图时清除柱状图的悬停（ui.md §4.2）。
mod range_chart_probe {
    slint::slint! {
        #[edition = "1.19"]
        import { RangeBar, RangeChart } from "../ui/widgets/range_chart.slint";
        import { HeatCell, HeatmapData, HeatMonth } from "../ui/widgets/heatmap.slint";
        import { Theme, ThemeMode } from "../ui/theme.slint";
        export { HeatCell, HeatmapData, HeatMonth, RangeBar, Theme, ThemeMode }
        export component RangeChartProbe inherits Window {
            in property <[RangeBar]> bars: [];
            in property <length> chart_width: 600px;
            in property <length> chart_top: 0px;
            out property <string> hovered-date: chart.hovered-date;
            width: root.chart_width;
            height: 200px;
            chart := RangeChart {
                bars: root.bars;
                y: root.chart_top;
                width: 100%;
                height: root.height - root.chart_top;
            }
        }
    }
}

/// 在三种宽度下渲染热力图：列数与首末月份相同，间距恒定、格宽随宽度递增，首末列贴边，首列画满整周，
/// 指针在每列中心时命中该列的日期。
fn verify_three_widths_rendering(
    cells: Vec<(i32, i32, bool, i32, String, String)>,
    months: Vec<(i32, i32, String)>,
    shots: Option<PathBuf>,
) {
    let expected_weeks = cells.len() / 7;
    let expected_first_month = months.first().unwrap().2.clone();
    let expected_last_month = months.last().unwrap().2.clone();
    std::thread::spawn(move || {
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(Rc::clone(&adapter))))
            .expect("安装热力图离屏软件渲染平台");
        let probe = range_chart_probe::RangeChartProbe::new().unwrap();
        let heatmap = probe.global::<range_chart_probe::HeatmapData>();
        let cells = cells
            .into_iter()
            .map(
                |(week, weekday, in_range, level, tooltip_date, value_text)| {
                    range_chart_probe::HeatCell {
                        week,
                        weekday,
                        in_range,
                        level,
                        tooltip_date: tooltip_date.into(),
                        value_text: value_text.into(),
                    }
                },
            )
            .collect::<Vec<_>>();
        let months = months
            .into_iter()
            .map(|(week, index, label)| range_chart_probe::HeatMonth {
                week,
                index,
                label: label.into(),
            })
            .collect::<Vec<_>>();
        heatmap.set_cells(slint::ModelRc::new(slint::VecModel::from(cells)));
        heatmap.set_months(slint::ModelRc::new(slint::VecModel::from(months)));
        heatmap.set_active(true);

        let theme = probe.global::<range_chart_probe::Theme>();
        theme.set_reduce_motion(true);
        probe.show().unwrap();

        let mut cell_widths = Vec::new();
        for width in [600u32, 900, 1200] {
            let size = PhysicalSize::new(width, 200);
            adapter.set_size(size);
            probe.set_chart_width(size.width as f32);
            assert_eq!(heatmap.get_cells().row_count() / 7, expected_weeks);
            let model_months = heatmap.get_months();
            assert_eq!(
                model_months.row_data(0).unwrap().label.as_str(),
                expected_first_month
            );
            assert_eq!(
                model_months
                    .row_data(model_months.row_count() - 1)
                    .unwrap()
                    .label
                    .as_str(),
                expected_last_month
            );
            for (mode, suffix) in [
                (range_chart_probe::ThemeMode::Light, "light"),
                (range_chart_probe::ThemeMode::Dark, "dark"),
            ] {
                theme.set_mode(mode);
                let pixels = render_pixels(&adapter, size);
                let grid = assert_fixed_columns_layout(
                    &pixels,
                    size,
                    color_rgb(theme.get_charge_off()),
                    [
                        color_rgb(theme.get_heat_1()),
                        color_rgb(theme.get_heat_2()),
                        color_rgb(theme.get_heat_3()),
                        color_rgb(theme.get_heat_4()),
                    ],
                    theme.get_space_4(),
                    expected_weeks,
                );
                if mode == range_chart_probe::ThemeMode::Light {
                    let total: usize = grid.columns.iter().map(|(x0, x1)| x1 - x0 + 1).sum();
                    cell_widths.push(total as f32 / expected_weeks as f32);
                    // 周一一行在范围内，逐列命中其中心。
                    for (week, (x0, x1)) in grid.columns.iter().enumerate() {
                        probe.window().dispatch_event(WindowEvent::PointerMoved {
                            position: LogicalPosition::new(
                                (x0 + x1 + 1) as f32 / 2.0,
                                grid.monday_y as f32,
                            ),
                        });
                        let expected = heatmap.get_cells().row_data(week * 7 + 1).unwrap();
                        assert_eq!(
                            probe.get_hovered_date(),
                            expected.tooltip_date,
                            "宽度 {width} 下第 {week} 列命中错误"
                        );
                    }
                    probe.window().dispatch_event(WindowEvent::PointerExited);
                }
                if width == 1200
                    && let Some(dir) = &shots
                {
                    write_png(
                        &pixels,
                        size,
                        &dir.join(format!("heatmap-many-weeks-{suffix}.png")),
                    );
                }
            }
        }
        assert!(
            cell_widths.windows(2).all(|pair| pair[0] < pair[1]),
            "窗口变宽时格宽应严格增大: {cell_widths:?}"
        );
        // 模拟概览约 100 逻辑像素高的图表和半物理像素父原点，逐道数七行之间的空白。
        for scale in [1.25, 1.75] {
            probe
                .window()
                .dispatch_event(WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
            let size = PhysicalSize::new((1200.0 * scale) as u32, (200.0 * scale) as u32);
            adapter.set_size(size);
            probe.set_chart_top(100.0 + 0.5 / scale);
            let pixels = render_pixels(&adapter, size);
            let empty = color_rgb(theme.get_charge_off());
            let w = size.width as usize;
            // 中段的格子全部无数据：沿这段扫描避开文字、圆角以及列间空白。
            let rows = runs(pixels.chunks_exact(w).map(|row| {
                row[w / 4..w / 2]
                    .iter()
                    .any(|p| [p.red, p.green, p.blue] == empty)
            }));
            let gap = (theme.get_space_4() * scale / 2.0).round() as usize;
            assert_eq!(rows.len(), 7, "{scale}× 下应绘制七行");
            for pair in rows.windows(2) {
                assert_eq!(pair[1].0 - pair[0].1 - 1, gap, "{scale}× 行间距不均");
            }
        }
    })
    .join()
    .unwrap();
}

struct HeatGrid {
    /// 各列格子左右两缘的像素坐标（含端点）。
    columns: Vec<(usize, usize)>,
    /// 周一一行的纵向中点。
    monday_y: usize,
}

/// 一条扫描线上格子色的连续段；不足 3 px 的零星同色像素（文字抗锯齿）不计。
fn runs(filled: impl Iterator<Item = bool>) -> Vec<(usize, usize)> {
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut start = None;
    for (at, filled) in filled.chain([false]).enumerate() {
        match (filled, start) {
            (true, None) => start = Some(at),
            (false, Some(first)) => {
                if at - first >= 3 {
                    runs.push((first, at - 1));
                }
                start = None;
            }
            _ => {}
        }
    }
    runs
}

fn assert_fixed_columns_layout(
    pixels: &[PremultipliedRgbaColor],
    size: PhysicalSize,
    charge_off: [u8; 3],
    heat_colors: [[u8; 3]; 4],
    space_4: f32,
    weeks: usize,
) -> HeatGrid {
    let width = size.width as usize;
    let height = size.height as usize;
    let palette = [
        charge_off,
        heat_colors[0],
        heat_colors[1],
        heat_colors[2],
        heat_colors[3],
    ];
    let color = |x: usize, y: usize| {
        let pixel = pixels[y * width + x];
        [pixel.red, pixel.green, pixel.blue]
    };
    // 最新一天是末列周一的 heat_4 格子，取它的纵向中点作横向扫描线。
    let newest: Vec<_> = (0..height)
        .filter(|&y| (0..width).any(|x| color(x, y) == heat_colors[3]))
        .collect();
    assert!(!newest.is_empty(), "最新一天应绘出 heat_4 格子");
    let monday_y = (newest[0] + newest[newest.len() - 1]) / 2;
    let columns = runs((0..width).map(|x| palette.contains(&color(x, monday_y))));
    assert_eq!(columns.len(), weeks, "宽度 {width} 下应画出全部列");

    let gap = (space_4 / 2.0).round() as usize;
    for pair in columns.windows(2) {
        assert_eq!(
            pair[1].0 - pair[0].1 - 1,
            gap,
            "宽度 {width} 下列间距应恒定"
        );
    }
    let widths: Vec<_> = columns.iter().map(|(x0, x1)| x1 - x0 + 1).collect();
    let spread = widths.iter().max().unwrap() - widths.iter().min().unwrap();
    assert!(spread <= 1, "宽度 {width} 下各列应同宽：{widths:?}");
    let right = columns[columns.len() - 1].1 + 1;
    assert!(width - right <= 1, "宽度 {width} 下末列应贴右缘");

    // 首列画满整周，行间距与列间距相等。
    let first_x = (columns[0].0 + columns[0].1) / 2;
    let rows = runs((0..height).map(|y| color(first_x, y) == charge_off));
    assert_eq!(rows.len(), 7, "宽度 {width} 下首列应画满 7 行");
    for pair in rows.windows(2) {
        assert_eq!(
            pair[1].0 - pair[0].1 - 1,
            gap,
            "宽度 {width} 下行间距应恒定"
        );
    }

    HeatGrid { columns, monday_y }
}

fn render_pixels(
    adapter: &Rc<MinimalSoftwareWindow>,
    size: PhysicalSize,
) -> Vec<PremultipliedRgbaColor> {
    let mut pixels = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
    for _ in 0..2 {
        slint::platform::update_timers_and_animations();
        adapter.request_redraw();
        adapter.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, size.width as usize);
        });
    }
    pixels
}

fn color_rgb(color: slint::Color) -> [u8; 3] {
    let color = color.to_argb_u8();
    [color.red, color.green, color.blue]
}

/// 像素转为可比较的 [red, green, blue, alpha]：PremultipliedRgbaColor 未实现 PartialEq。
fn rgba(pixels: &[PremultipliedRgbaColor]) -> Vec<[u8; 4]> {
    pixels
        .iter()
        .map(|p| [p.red, p.green, p.blue, p.alpha])
        .collect()
}

fn write_png(pixels: &[PremultipliedRgbaColor], size: PhysicalSize, path: &Path) {
    let mut rgb = Vec::with_capacity(pixels.len() * 3);
    for pixel in pixels {
        rgb.extend_from_slice(&[pixel.red, pixel.green, pixel.blue]);
    }
    let png = encode_png(size.width, size.height, &rgb);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, png).unwrap();
}

fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let stride = width as usize * 3;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in 0..height as usize {
        raw.push(0);
        raw.extend_from_slice(&rgb[row * stride..(row + 1) * stride]);
    }
    let zlib = zlib_store(&raw);
    let mut out = Vec::new();
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &zlib);
    push_chunk(&mut out, b"IEND", &[]);
    out
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(4 + data.len());
    crc_buf.extend_from_slice(kind);
    crc_buf.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
}

fn zlib_store(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65_535 * 5 + 16);
    out.extend_from_slice(&[0x78, 0x01]);
    let mut chunks = data.chunks(65_535).peekable();
    if chunks.peek().is_none() {
        out.push(1);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(!0u16).to_le_bytes());
    } else {
        while let Some(chunk) = chunks.next() {
            let last = chunks.peek().is_none();
            out.push(u8::from(last));
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD;
        b = (b + a) % MOD;
    }
    (b << 16) | a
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

    // 单独验证旧悬停不残留；模式互换的逐帧行为由下方虚拟时钟用例验证。
    probe
        .global::<range_chart_probe::Theme>()
        .set_reduce_motion(true);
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

struct Clock(Rc<MinimalSoftwareWindow>, Rc<std::cell::Cell<u64>>);
impl Platform for Clock {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.1.get())
    }
}

/// 同节拍对比日期字形本身：旧日期退场、中段全空和新日期入场均不能在重定目标时闪回。
#[test]
fn interrupted_date_labels_preserve_the_exact_visible_pixels() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(std::cell::Cell::new(10));
    slint::platform::set_platform(Box::new(Clock(adapter.clone(), clock.clone()))).unwrap();
    let window = MainWindow::new().unwrap();
    let theme = window.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    let mut state = RangeRulerState::new(RangeSelection::Last7Days, &Money::default());
    let dates = |state: &mut RangeRulerState, selection: RangeSelection, end: i8| {
        state.select(selection);
        let day = date(2026, 12, end);
        let resolved = selection
            .resolve(
                day.at(12, 0, 0, 0)
                    .to_zoned(TimeZone::UTC)
                    .unwrap()
                    .timestamp(),
                &TimeZone::UTC,
                None,
            )
            .unwrap();
        let points: Vec<_> = (0..30)
            .map(|i| point(day - i.days(), 1, 0, 2 + i as u64, 0, 0, 1_000_000_000))
            .collect();
        state.apply_series(RangeSeries {
            resolved,
            points: points.into(),
        });
        sync_chart(&window, state);
    };
    dates(&mut state, RangeSelection::Last7Days, 7);
    window.show().unwrap();
    let size = PhysicalSize::new(1080, 720);
    adapter.set_size(size);
    let frame = || render_pixels(&adapter, size);
    let initial = frame();
    let width = size.width as usize;
    let tone = color_rgb(theme.get_chart_bar());
    let bar_bottom = initial
        .chunks_exact(width)
        .rposition(|row| row.iter().any(|p| [p.red, p.green, p.blue] == tone))
        .unwrap();
    let date_band = |image: &[PremultipliedRgbaColor]| {
        image
            .chunks_exact(width)
            .skip(bar_bottom + 3)
            .take(22)
            .flat_map(|row| {
                row[100..width * 3 / 5]
                    .iter()
                    .map(|p| [p.red, p.green, p.blue])
            })
            .collect::<Vec<_>>()
    };
    let first = date_band(&initial);
    let mut base = 1000;
    // 7→7 无交集和 7→30 有交集：后者使标签跨过不同的间隔与槽位。
    for (selection, until) in [
        (RangeSelection::Last7Days, 28),
        (RangeSelection::Last30Days, 28),
    ] {
        for dt in [12, 66, 197] {
            clock.set(base);
            theme.set_reduce_motion(true);
            apply_chart_metric(&window, &mut state, 0);
            dates(&mut state, RangeSelection::Last7Days, 7);
            frame();
            theme.set_reduce_motion(false);
            dates(&mut state, selection, until);
            frame();
            clock.set(base + dt);
            let before = date_band(&frame());
            if selection == RangeSelection::Last7Days && dt == 66 {
                assert!(before != first, "裁剪区域必须真的含有正在退场的日期");
                assert!(
                    before.iter().all(|p| *p == before[0]),
                    "不重叠日期的中段应为空白"
                );
            }
            assert!(apply_chart_metric(&window, &mut state, 1));
            let after = date_band(&frame());
            let changed = before.iter().zip(after).filter(|(a, b)| **a != *b).count();
            assert_eq!(changed, 0, "{selection:?}，{dt}ms 中断首帧的日期字形变了");
            base += 1000;
        }
    }
}

/// 用真正的主窗口、日序列桥接器与可步进的离屏时钟检验过渡，无需改变系统动画设置。
#[test]
fn chart_motion_tracks_time_scatter_interruption_and_endpoints() {
    use std::cell::Cell;
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(10));
    slint::platform::set_platform(Box::new(Clock(adapter.clone(), clock.clone()))).unwrap();
    let window = MainWindow::new().unwrap();
    let heat = window.global::<HeatmapData>();
    let theme = window.global::<Theme>();
    let scatter: Vec<_> = (0..70).map(|i| heat.invoke_scatter(i)).collect();
    assert_eq!(scatter[7], heat.invoke_scatter(7));
    assert!(scatter.iter().all(|x| (0.0..=1.0).contains(x)));
    assert!(
        scatter
            .windows(2)
            .filter(|pair| (pair[0] - pair[1]).abs() > 0.25)
            .count()
            > 25
    );
    let shots = std::env::var_os("PIKATOK_U63_CHART_SHOTS").map(PathBuf::from);
    let themes = [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")];
    let now = "2026-12-18T12:00:00Z".parse().unwrap();
    let mut state = RangeRulerState::new(RangeSelection::Last7Days, &Money::default());
    let update = |s: &mut RangeRulerState, selection: RangeSelection| {
        s.select(selection);
        let resolved = selection
            .resolve(now, &TimeZone::UTC, Some(date(2026, 12, 1)))
            .unwrap();
        let points: Vec<_> = (1..=18)
            .map(|i| {
                point(
                    date(2026, 12, i),
                    i as u64,
                    0,
                    (19 - i as u64) * 4000,
                    0,
                    0,
                    i64::from(i) * 100_000_000,
                )
            })
            .collect();
        s.apply_series(RangeSeries {
            resolved,
            points: points.into(),
        });
        sync_chart(&window, s);
    };
    update(&mut state, RangeSelection::Last7Days);
    window.show().unwrap();
    let size = PhysicalSize::new(1080, 720);
    adapter.set_size(size);
    theme.set_mode(ThemeMode::Light);
    let initial = render_pixels(&adapter, size);
    // 按实际绘制的柱定位图表区，输出时只裁掉图表外的界面。
    let tone = color_rgb(theme.get_chart_bar());
    let ys: Vec<_> = initial
        .iter()
        .enumerate()
        .filter(|(_, p)| [p.red, p.green, p.blue] == tone)
        .map(|(i, _)| i / size.width as usize)
        .collect();
    assert!(!ys.is_empty(), "真实概览应显示柱");
    let top = ys[0].saturating_sub(12);
    let bottom = (ys[ys.len() - 1] + 36).min(size.height as usize);
    let frame = |time: u64, name: &str| {
        clock.set(time);
        let pixels = render_pixels(&adapter, size);
        let width = size.width as usize;
        let cropped: Vec<_> = pixels
            .chunks_exact(width)
            .skip(top)
            .take(bottom - top)
            .flat_map(|row| row[..width * 2 / 3].iter().copied())
            .collect();
        if let Some(dir) = shots.as_ref().filter(|_| !name.is_empty()) {
            write_png(
                &cropped,
                PhysicalSize::new((width * 2 / 3) as u32, (bottom - top) as u32),
                &dir.join(format!("chart-{name}.png")),
            );
        }
        cropped
            .iter()
            .map(|p| [p.red, p.green, p.blue])
            .collect::<Vec<_>>()
    };
    let initial = frame(20, "initial");
    update(&mut state, RangeSelection::ThisMonth);
    let start = frame(20, "morph-start");
    for dt in [40, 100, 180, 265] {
        let mid = frame(20 + dt, &format!("morph-{dt}"));
        assert!(mid != start, "柱应随过渡进度改变");
    }
    let bars = frame(350, "morph-end");
    assert!(bars != initial);
    let swap_ms = theme.get_motion_chart_swap() as u64;
    let swap_at = |num: u64| num * swap_ms / 360;
    let swap_start = 350;
    update(&mut state, RangeSelection::All);
    frame(swap_start, "swap-start");
    let guard_early = swap_at(60);
    let guard_late = swap_at(240);
    for dt in [
        guard_early,
        swap_at(120),
        swap_at(180),
        guard_late,
        swap_at(300),
    ] {
        let scene = frame(swap_start + dt, &format!("swap-{dt}"));
        if dt == guard_early || dt == guard_late {
            window.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(260.0, top as f32 + 38.0),
            });
            assert!(
                frame(swap_start + dt, "") == scene,
                "互换中指针不得改变柱或热力图"
            );
            window.window().dispatch_event(WindowEvent::PointerExited);
        }
    }
    // 同一个进度倒放，中途换回柱状图的第一帧不得跳回端点。
    let turn_t = swap_start + swap_at(300);
    let before = frame(turn_t, "turn-before");
    update(&mut state, RangeSelection::ThisMonth);
    assert!(frame(turn_t, "turn-after") == before, "反向第一帧不得跳变");
    for dt in [swap_at(60), swap_at(120), swap_at(180), swap_at(240)] {
        frame(turn_t + dt, &format!("reverse-{dt}"));
    }
    let reverse_end = turn_t + swap_ms + 30;
    assert!(
        frame(reverse_end, "reverse-end") == bars,
        "反向应精确回到原画面"
    );
    update(&mut state, RangeSelection::All);
    frame(reverse_end, "heat-start");
    let heat_end_t = reverse_end + swap_ms + 20;
    let heat_end = frame(heat_end_t, "heat-end");
    assert!(heat_end != bars);
    assert!(apply_chart_metric(&window, &mut state, 1));
    frame(heat_end_t, "color-start");
    for dt in [45, 110, 185, 255] {
        frame(heat_end_t + dt, &format!("color-{dt}"));
    }
    assert!(frame(heat_end_t + 330, "color-end") != heat_end);
    // 减少动画应立即抵达；两种主题及三个缩放验收截图不依赖真实屏幕。
    theme.set_reduce_motion(true);
    update(&mut state, RangeSelection::Last7Days);
    for (mode, suffix) in themes {
        theme.set_mode(mode);
        for (percent, scale) in [(100, 1.0), (150, 1.5), (175, 1.75)] {
            window
                .window()
                .dispatch_event(WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
            let scaled = PhysicalSize::new((1080. * scale) as u32, (720. * scale) as u32);
            adapter.set_size(scaled);
            let image = render_pixels(&adapter, scaled);
            if let Some(dir) = &shots {
                let w = scaled.width as usize;
                let chart: Vec<_> = image
                    .chunks_exact(w)
                    .skip((top as f32 * scale) as usize)
                    .take(((bottom - top) as f32 * scale) as usize)
                    .flat_map(|row| row[..w * 2 / 3].iter().copied())
                    .collect();
                write_png(
                    &chart,
                    PhysicalSize::new((w * 2 / 3) as u32, (chart.len() / (w * 2 / 3)) as u32),
                    &dir.join(format!("chart-{suffix}-{percent}.png")),
                );
            }
        }
    }
}

/// 柱图与热力图切换总长 360 ms：1/3（120 ms）处下一种开始出现、上一种还剩一半；反向对称。
#[test]
fn swap_overlap_starts_incoming_at_one_third_and_outgoing_is_half() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(std::cell::Cell::new(10));
    slint::platform::set_platform(Box::new(Clock(adapter.clone(), clock.clone()))).unwrap();
    let window = MainWindow::new().unwrap();
    let theme = window.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    let bar_rgb = color_rgb(theme.get_chart_bar());

    let now = "2026-12-18T12:00:00Z".parse().unwrap();
    let mut state = RangeRulerState::new(RangeSelection::ThisMonth, &Money::default());
    let apply_range = |s: &mut RangeRulerState, selection: RangeSelection| {
        s.select(selection);
        let resolved = selection
            .resolve(now, &TimeZone::UTC, Some(date(2026, 12, 1)))
            .unwrap();
        let points: Vec<_> = (1..=18)
            .map(|i| {
                point(
                    date(2026, 12, i),
                    i as u64,
                    0,
                    (19 - i as u64) * 4000,
                    0,
                    0,
                    i64::from(i) * 100_000_000,
                )
            })
            .collect();
        s.apply_series(RangeSeries {
            resolved,
            points: points.into(),
        });
        sync_chart(&window, s);
    };

    apply_range(&mut state, RangeSelection::ThisMonth);
    window.show().unwrap();
    let size = PhysicalSize::new(1080, 720);
    adapter.set_size(size);
    let width = size.width as usize;
    let initial = render_pixels(&adapter, size);
    let bar_bottom = initial
        .chunks_exact(width)
        .rposition(|row| row.iter().any(|p| [p.red, p.green, p.blue] == bar_rgb))
        .expect("初始画面应显示柱状图");
    let chart_top = bar_bottom.saturating_sub(96);
    let chart_bottom = (bar_bottom + 24).min(size.height as usize);
    let bar_x = (0..width)
        .rfind(|&x| {
            let p = initial[(bar_bottom - 4) * width + x];
            [p.red, p.green, p.blue] == bar_rgb
        })
        .expect("应找到最右侧柱")
        .saturating_sub(4);
    let bar_height_of = |pixels: &[PremultipliedRgbaColor]| -> usize {
        (chart_top..=bar_bottom)
            .find(|&y| {
                let p = pixels[y * width + bar_x];
                [p.red, p.green, p.blue] == bar_rgb
            })
            .map_or(0, |top_y| bar_bottom - top_y + 1)
    };
    let has_green_heat = |pixels: &[PremultipliedRgbaColor]| -> bool {
        pixels
            .chunks_exact(width)
            .skip(chart_top)
            .take(chart_bottom - chart_top)
            .any(|row| {
                row[..width * 2 / 3]
                    .iter()
                    .any(|p| p.green > p.red.saturating_add(2))
            })
    };

    let initial_h = bar_height_of(&initial);
    assert!(initial_h >= 40, "起始柱高应足够大以便测量");
    assert!(!has_green_heat(&initial));

    // 正向：柱图 → 热力图
    clock.set(100);
    apply_range(&mut state, RangeSelection::All);
    render_pixels(&adapter, size);

    // 120 ms（1/3）：柱高剩一半，热力图刚开始出现（尚未绘出绿色格子）
    clock.set(220);
    let fwd_third = render_pixels(&adapter, size);
    let h_third = bar_height_of(&fwd_third);
    assert!(
        (h_third as i32 - (initial_h / 2) as i32).abs() <= 2,
        "正向 1/3 处柱高 ({h_third}) 应约为初始高度 ({initial_h}) 的一半"
    );
    assert!(!has_green_heat(&fwd_third), "正向 1/3 处热力图不应提前出现");

    // 180 ms（1/2）：柱仍在消失且热力图已出现，二者重叠
    clock.set(280);
    let fwd_mid = render_pixels(&adapter, size);
    assert!(bar_height_of(&fwd_mid) > 0, "正向 1/2 处柱图应尚未完全消失");
    assert!(has_green_heat(&fwd_mid), "正向 1/2 处热力图应已开始出现");

    // 240 ms（2/3）：柱图完全消失
    clock.set(340);
    let fwd_two_thirds = render_pixels(&adapter, size);
    assert_eq!(
        bar_height_of(&fwd_two_thirds),
        0,
        "正向 2/3 处柱图应完全消失"
    );
    assert!(has_green_heat(&fwd_two_thirds));

    // 360 ms（1）：热力图完成
    clock.set(460);
    let heat_done = render_pixels(&adapter, size);
    assert_eq!(bar_height_of(&heat_done), 0);
    assert!(has_green_heat(&heat_done));

    // 反向：热力图 → 柱图
    apply_range(&mut state, RangeSelection::ThisMonth);
    render_pixels(&adapter, size);

    // 120 ms（swap = 2/3）：热力图尚在，柱图刚开始出现（高度为 0）
    clock.set(580);
    let rev_third = render_pixels(&adapter, size);
    assert!(has_green_heat(&rev_third), "反向 1/3 处热力图应仍可见");
    assert_eq!(bar_height_of(&rev_third), 0, "反向 1/3 处柱图不应提前出现");

    // 180 ms（swap = 1/2）：二者重叠
    clock.set(640);
    let rev_mid = render_pixels(&adapter, size);
    assert!(has_green_heat(&rev_mid), "反向 1/2 处热力图应尚未完全消失");
    assert!(bar_height_of(&rev_mid) > 0, "反向 1/2 处柱图应已开始出现");

    // 240 ms（swap = 1/3）：柱图恢复到一半高度
    clock.set(700);
    let rev_two_thirds = render_pixels(&adapter, size);
    let h_rev = bar_height_of(&rev_two_thirds);
    assert!(
        (h_rev as i32 - (initial_h / 2) as i32).abs() <= 2,
        "反向 2/3 处柱高 ({h_rev}) 应约为初始高度 ({initial_h}) 的一半"
    );

    // 360 ms（swap = 0）：精确回到初始柱高
    clock.set(820);
    let rev_done = render_pixels(&adapter, size);
    assert_eq!(bar_height_of(&rev_done), initial_h);
    assert!(!has_green_heat(&rev_done));
}

/// 被移除的柱用 100 ms、保留但数值归零的柱用 200 ms 连续缩短，不淡出透明度，不留残影。
#[test]
fn removed_bars_clear_by_100ms_while_zero_value_bars_keep_200ms() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(std::cell::Cell::new(10));
    slint::platform::set_platform(Box::new(Clock(adapter.clone(), clock.clone()))).unwrap();
    let window = MainWindow::new().unwrap();
    let theme = window.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    let bar_rgb = color_rgb(theme.get_chart_bar());

    let now = "2026-12-18T12:00:00Z".parse().unwrap();
    let end_day = date(2026, 12, 18);
    let mut state = RangeRulerState::new(RangeSelection::Last30Days, &Money::default());
    let apply_range = |s: &mut RangeRulerState, selection: RangeSelection, zero_end: bool| {
        s.select(selection);
        let resolved = selection
            .resolve(now, &TimeZone::UTC, Some(end_day - 29.days()))
            .unwrap();
        let points: Vec<_> = (0..30)
            .map(|i| {
                let cost = if zero_end && i == 0 {
                    0
                } else {
                    10_000_000_000
                };
                point(end_day - i.days(), 1, 0, 100, 0, 0, cost)
            })
            .collect();
        s.apply_series(RangeSeries {
            resolved,
            points: points.into(),
        });
        sync_chart(&window, s);
    };

    apply_range(&mut state, RangeSelection::Last30Days, false);
    window.show().unwrap();
    let size = PhysicalSize::new(1080, 720);
    adapter.set_size(size);
    let width = size.width as usize;
    let rgb = |pixels: &[PremultipliedRgbaColor], x: usize, y: usize| {
        let p = pixels[y * width + x];
        [p.red, p.green, p.blue]
    };

    let initial = render_pixels(&adapter, size);
    let bar_bottom = initial
        .chunks_exact(width)
        .rposition(|row| row.iter().any(|p| [p.red, p.green, p.blue] == bar_rgb))
        .expect("初始画面应显示柱状图");
    let mid_y = bar_bottom - 20;
    let left_x = (0..width)
        .find(|&x| rgb(&initial, x, mid_y) == bar_rgb)
        .expect("应找到最左侧被移除柱");
    let right_x = (left_x..width)
        .take_while(|&x| rgb(&initial, x, mid_y) == bar_rgb)
        .last()
        .unwrap();
    let removed_x = (left_x + right_x) / 2;
    let bg_rgb = rgb(&initial, right_x + 2, mid_y);
    let initial_top = (0..=bar_bottom)
        .find(|&y| rgb(&initial, removed_x, y) == bar_rgb)
        .expect("应找到最左侧柱顶");
    let initial_height = bar_bottom - initial_top + 1;
    assert!(initial_height >= 40, "起始柱高应足够大以便测量");

    // 切换为更少柱数（30 → 7），最左侧柱进入移除动画。
    clock.set(20);
    apply_range(&mut state, RangeSelection::Last7Days, false);
    render_pixels(&adapter, size);

    let mut heights = Vec::new();
    for dt in [0u64, 30, 60, 85, 97] {
        clock.set(20 + dt);
        let pixels = render_pixels(&adapter, size);
        let h = (initial_top..=bar_bottom)
            .find(|&y| rgb(&pixels, removed_x, y) != bg_rgb)
            .map_or(0, |top_y| bar_bottom - top_y + 1);
        heights.push(h);
        if dt == 60 {
            assert_eq!(
                rgb(&pixels, removed_x, bar_bottom - 4),
                bar_rgb,
                "移除中的柱不应单独淡出透明度"
            );
        }
    }
    assert!(
        heights.windows(2).all(|pair| pair[0] > pair[1]),
        "被移除柱高度应在多个时刻严格递减: {heights:?}"
    );

    // 105 ms：移除动画已完成（100 ms），原位置无任何柱色残留。
    clock.set(125);
    let at_105 = render_pixels(&adapter, size);
    let residual = (initial_top..=bar_bottom)
        .filter(|&y| rgb(&at_105, removed_x, y) != bg_rgb)
        .count();
    assert_eq!(residual, 0, "105 ms 时被移除柱所在位置不应有柱色像素残留");

    // 等待上一段 30 → 7 的 320 ms 形态过渡彻底完成后，再定位今日柱。
    clock.set(360);
    let settled = render_pixels(&adapter, size);
    let zero_right = (0..width)
        .rfind(|&x| rgb(&settled, x, mid_y) == bar_rgb)
        .expect("应找到最右侧今日柱");
    let zero_left = (0..=zero_right)
        .rev()
        .take_while(|&x| rgb(&settled, x, mid_y) == bar_rgb)
        .last()
        .unwrap();
    let zero_x = (zero_left + zero_right) / 2;

    clock.set(360);
    apply_range(&mut state, RangeSelection::Last7Days, true);
    render_pixels(&adapter, size);

    let mut zero_heights = Vec::new();
    for dt in [0u64, 60, 120, 170, 195] {
        clock.set(360 + dt);
        let pixels = render_pixels(&adapter, size);
        let h = (initial_top..=bar_bottom)
            .find(|&y| rgb(&pixels, zero_x, y) != bg_rgb)
            .map_or(0, |top_y| bar_bottom - top_y + 1);
        zero_heights.push(h);
        if dt == 120 {
            assert_eq!(
                rgb(&pixels, zero_x, bar_bottom - 4),
                bar_rgb,
                "归零中的柱不应单独淡出透明度"
            );
        }
    }
    assert!(
        zero_heights.windows(2).all(|pair| pair[0] > pair[1]),
        "数值变为 0 的柱高度应在多个时刻严格递减: {zero_heights:?}"
    );

    clock.set(565);
    let zero_done = render_pixels(&adapter, size);
    let zero_residual = (initial_top..=bar_bottom)
        .filter(|&y| rgb(&zero_done, zero_x, y) != bg_rgb)
        .count();
    assert_eq!(zero_residual, 0, "205 ms 时数值变为 0 的柱不应有像素残留");
}

/// 热力图最右一周列有月份标签时，结束位置贴在右缘内侧、字形不被裁切。
#[test]
fn heatmap_last_column_month_label_clamped_within_right_edge() {
    common::init_resources();
    let (window, _) = offscreen_window();

    // 2027-01-02 为周六，1 月 1 日（周五）与其在同一末周列，故“1月”落在最后一周列。
    let mut state = RangeRulerState::new(RangeSelection::All, &Money::default());
    let resolved = RangeSelection::All
        .resolve(
            "2027-01-02T12:00:00Z".parse().unwrap(),
            &TimeZone::UTC,
            Some(date(2026, 1, 1)),
        )
        .unwrap();
    state.apply_series(RangeSeries {
        resolved,
        points: vec![point(date(2027, 1, 2), 1, 0, 1000, 0, 500, 1_000_000_000)].into(),
    });
    sync_chart(&window, &state);
    let heatmap_data = window.global::<HeatmapData>();
    let months = heatmap_data.get_months();
    let last = months.row_data(months.row_count() - 1).unwrap();
    let weeks = heatmap_data.get_cells().row_count() / 7;
    assert_eq!(last.week as usize, weeks - 1);

    // 在独立线程的 RangeChartProbe 上对比“12月”置于中间列与末列的实绘字形宽度，确保末列零裁切。
    std::thread::spawn(move || {
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(Rc::clone(&adapter))))
            .expect("安装热力图月份标签离屏软件渲染平台");
        let probe = range_chart_probe::RangeChartProbe::new().unwrap();
        let heatmap = probe.global::<range_chart_probe::HeatmapData>();
        let theme = probe.global::<range_chart_probe::Theme>();
        theme.set_mode(range_chart_probe::ThemeMode::Light);
        theme.set_reduce_motion(true);

        let cells: Vec<_> = (0..weeks * 7)
            .map(|idx| range_chart_probe::HeatCell {
                week: (idx / 7) as i32,
                weekday: (idx % 7) as i32,
                in_range: true,
                level: 1,
                tooltip_date: "2027年1月2日".into(),
                value_text: "$1.00".into(),
            })
            .collect();
        heatmap.set_cells(slint::ModelRc::new(slint::VecModel::from(cells)));
        heatmap.set_active(true);

        let size = PhysicalSize::new(600, 200);
        adapter.set_size(size);
        probe.set_chart_width(size.width as f32);
        probe.show().unwrap();

        let width = size.width as usize;
        let glyph_bounds = |base: &[[u8; 4]], img: &[[u8; 4]]| {
            let mut min_x = usize::MAX;
            let mut max_x = 0usize;
            for y in 0..30usize {
                for x in 0..width {
                    let i = y * width + x;
                    if base[i] != img[i] {
                        min_x = min_x.min(x);
                        max_x = max_x.max(x);
                    }
                }
            }
            assert_ne!(min_x, usize::MAX, "月份标签区域应有可见字形像素");
            (min_x, max_x)
        };

        heatmap.set_months(slint::ModelRc::new(slint::VecModel::from(Vec::<
            range_chart_probe::HeatMonth,
        >::new())));
        let empty = rgba(&render_pixels(&adapter, size));

        heatmap.set_months(slint::ModelRc::new(slint::VecModel::from(vec![
            range_chart_probe::HeatMonth {
                week: (weeks / 2) as i32,
                index: 0,
                label: "12月".into(),
            },
        ])));
        let mid_img = rgba(&render_pixels(&adapter, size));
        let (mid_min, mid_max) = glyph_bounds(&empty, &mid_img);

        heatmap.set_months(slint::ModelRc::new(slint::VecModel::from(vec![
            range_chart_probe::HeatMonth {
                week: (weeks - 1) as i32,
                index: 0,
                label: "12月".into(),
            },
        ])));
        let last_img = rgba(&render_pixels(&adapter, size));
        let (last_min, last_max) = glyph_bounds(&empty, &last_img);

        assert!(last_max < width, "最右月份标签不应超出图表右缘");
        assert_eq!(
            last_max - last_min,
            mid_max - mid_min,
            "最右月份标签字形宽度应与未贴边列一致（不被裁切）"
        );
    })
    .join()
    .unwrap();
}

/// 悬停标签尚未显示时在热力图格子间移动会重新计时 100 ms；已显示后移到第三格不隐藏、不重新等待。
#[test]
fn chart_tip_timer_restarts_on_cell_change_before_shown() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(std::cell::Cell::new(100));
    slint::platform::set_platform(Box::new(Clock(adapter.clone(), clock.clone()))).unwrap();

    let probe = range_chart_probe::RangeChartProbe::new().unwrap();
    let heatmap = probe.global::<range_chart_probe::HeatmapData>();
    let theme = probe.global::<range_chart_probe::Theme>();
    theme.set_mode(range_chart_probe::ThemeMode::Light);
    theme.set_reduce_motion(true);

    let weeks = 10usize;
    let cells: Vec<_> = (0..weeks * 7)
        .map(|idx| range_chart_probe::HeatCell {
            week: (idx / 7) as i32,
            weekday: (idx % 7) as i32,
            in_range: true,
            level: (idx % 4 + 1) as i32,
            tooltip_date: format!("2026年12月{}日", idx % 28 + 1).into(),
            value_text: "$10.00".into(),
        })
        .collect();
    heatmap.set_cells(slint::ModelRc::new(slint::VecModel::from(cells)));
    heatmap.set_active(true);

    let size = PhysicalSize::new(600, 200);
    adapter.set_size(size);
    probe.set_chart_width(size.width as f32);
    probe.show().unwrap();

    let idle = rgba(&render_pixels(&adapter, size));

    // 进入格子 A（等待 60 ms，未满 100 ms）
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(180.0, 70.0),
    });
    clock.set(160);
    assert!(
        rgba(&render_pixels(&adapter, size)) == idle,
        "进入 A 格 60 ms 时悬停标签不应显示"
    );

    // 移到格子 B：重新计时 100 ms；再过 60 ms（距进入 A 已 120 ms，距进入 B 仅 60 ms）仍未显示
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(400.0, 70.0),
    });
    clock.set(220);
    assert!(
        rgba(&render_pixels(&adapter, size)) == idle,
        "移至 B 格后应重新计时，距 B 格 60 ms 时标签仍不应显示"
    );

    // 距进入 B 格 110 ms：标签显示
    clock.set(270);
    assert!(
        rgba(&render_pixels(&adapter, size)) != idle,
        "距 B 格 110 ms 时悬停标签应已显示"
    );

    // 已显示后移到格子 C：仅过 10 ms 仍保持显示，不重新等待
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(520.0, 70.0),
    });
    clock.set(280);
    assert!(
        rgba(&render_pixels(&adapter, size)) != idle,
        "标签已显示后移至 C 格不应隐藏重新计时"
    );
}

/// 24 根小时柱在窄宽与常规宽度下横轴标签互不重叠、最右标签不越界，且第 0 根为窄数字时不压窄其余标签。
#[test]
fn hourly_24_bars_labels_do_not_overlap_or_overflow_right_edge() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(Rc::clone(&adapter))))
        .expect("安装小时柱标签离屏软件渲染平台");

    let probe = range_chart_probe::RangeChartProbe::new().unwrap();
    let heatmap = probe.global::<range_chart_probe::HeatmapData>();
    let theme = probe.global::<range_chart_probe::Theme>();
    theme.set_mode(range_chart_probe::ThemeMode::Light);
    theme.set_reduce_motion(true);

    // 第 0 根故意用最窄数字 "01:11"，其余包含较宽数字 "08:08" 等，验证标签宽度不依赖第 0 根。
    let bars: Vec<_> = (0..24)
        .map(|i| {
            let label = if i == 0 {
                "01:11".to_string()
            } else {
                format!("{:02}:08", (24 - i) % 24)
            };
            range_chart_probe::RangeBar {
                day_label: label.into(),
                tooltip_date: "2026年12月20日".into(),
                value_text: "$1.00".into(),
                ratio: (i as f32 + 1.0) / 24.0,
            }
        })
        .collect();
    probe.set_bars(slint::ModelRc::new(slint::VecModel::from(bars)));
    heatmap.set_active(false);
    probe.show().unwrap();

    for width in [420u32, 720u32] {
        let size = PhysicalSize::new(width, 200);
        adapter.set_size(size);
        probe.set_chart_width(width as f32);
        let pixels = rgba(&render_pixels(&adapter, size));

        let plot_w = heatmap.get_date_plot_width();
        let date_w = heatmap.get_date_label_width();
        let plot_x = width as f32 - plot_w;
        let date_max_x = (plot_w - date_w).max(0.0);
        let space_4 = theme.get_space_4();

        let mut visible_boxes: Vec<(f32, f32)> = (0..24)
            .filter_map(|slot| {
                let center = 1.0 - (slot as f32 + 0.5) / 24.0;
                let span = 1.0 / 24.0;
                (heatmap.invoke_date_slot_alpha(center, span) > 0.5).then(|| {
                    let x = plot_x + (center * plot_w - date_w / 2.0).clamp(0.0, date_max_x);
                    (x, x + date_w)
                })
            })
            .collect();
        visible_boxes.sort_by(|a, b| a.0.total_cmp(&b.0));

        assert!(
            visible_boxes.len() >= 2,
            "宽度 {width} 下应至少显示 2 个小时标签"
        );
        for pair in visible_boxes.windows(2) {
            assert!(
                pair[0].1 + space_4 <= pair[1].0 + 0.01,
                "宽度 {width} 下相邻小时标签重叠或间距不足: {pair:?}, space_4={space_4}"
            );
        }
        let rightmost = visible_boxes.last().unwrap();
        assert!(
            rightmost.1 <= width as f32 + 0.01,
            "宽度 {width} 下最右小时标签越界: {rightmost:?}"
        );

        // 实绘校验：底部标签带中存在非背景字形像素
        let w = width as usize;
        let h = size.height as usize;
        let bg = pixels[(h - 1) * w];
        let label_ink = (h - 22..h).any(|y| {
            let rx_start = rightmost.0.max(0.0) as usize;
            let rx_end = (rightmost.1.ceil() as usize).min(w);
            (rx_start..rx_end).any(|x| pixels[y * w + x] != bg)
        });
        assert!(label_ink, "宽度 {width} 下最右小时标签区域应有实绘字形");
    }
}

/// “近 24 小时”原位刷新时，全部 HH:mm 标签变化但不淡出淡入，中间帧标签始终完全可见。
#[test]
fn rolling_refresh_keeps_labels_fully_visible_mid_transition() {
    common::init_resources();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(std::cell::Cell::new(10));
    slint::platform::set_platform(Box::new(Clock(adapter.clone(), clock.clone()))).unwrap();

    let window = MainWindow::new().unwrap();
    let theme = window.global::<Theme>();
    let heatmap = window.global::<HeatmapData>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);

    let mut state = RangeRulerState::new(RangeSelection::Last24Hours, &Money::default());
    let apply_rolling = |state: &mut RangeRulerState, at: &str, scale: i64| {
        let resolved = RangeSelection::Last24Hours
            .resolve(at.parse().unwrap(), &TimeZone::UTC, None)
            .unwrap();
        let points: Vec<_> = (0..24)
            .map(|bucket| HourlySeriesPoint {
                bucket,
                totals: UsageTotals {
                    requests: 1,
                    tokens: TokenCounts {
                        input: 1000,
                        cache_read: 0,
                        cache_write_5m: 0,
                        cache_write_1h: 0,
                        output: 200,
                        reasoning: 0,
                    },
                    cost: CurrencyTotals {
                        usd_nano: (bucket as i64 + 1) * scale * 100_000_000,
                        cny_nano: 0,
                    },
                },
                unpriced_requests: 0,
            })
            .collect();
        state.apply_series(RangeSeries::hourly(resolved, points, TimeZone::UTC));
        sync_chart(&window, state);
    };

    apply_rolling(&mut state, "2026-12-20T10:25:30Z", 1);
    window.show().unwrap();
    let size = PhysicalSize::new(1080, 720);
    adapter.set_size(size);
    let width = size.width as usize;
    let tone = color_rgb(theme.get_chart_bar());

    let initial = render_pixels(&adapter, size);
    let bar_bottom = initial
        .chunks_exact(width)
        .rposition(|row| row.iter().any(|p| [p.red, p.green, p.blue] == tone))
        .expect("初始画面应显示 24 小时柱");
    let date_band = |image: &[PremultipliedRgbaColor]| {
        image
            .chunks_exact(width)
            .skip(bar_bottom + 3)
            .take(22)
            .flat_map(|row| {
                row[100..width * 3 / 5]
                    .iter()
                    .map(|p| [p.red, p.green, p.blue])
            })
            .collect::<Vec<_>>()
    };

    // 推进一分钟触发原位刷新：24 个 HH:mm 标签全部由 *:25 变为 *:26
    clock.set(1000);
    apply_rolling(&mut state, "2026-12-20T10:26:00Z", 2);

    let dates = heatmap.get_dates();
    assert_eq!(dates.row_count(), 24, "原位刷新不应新增退场旧标签轨道");
    for i in 0..dates.row_count() {
        let track = dates.row_data(i).unwrap();
        assert!(track.index >= 0);
        if heatmap.invoke_date_slot_alpha(track.end.center, track.end.span) > 0.5 {
            assert_eq!(track.start.alpha, 1.0);
            assert_eq!(track.end.alpha, 1.0);
        }
    }

    let mut frames = Vec::new();
    for dt in [0u64, 60, 120, 180, 240, 320] {
        clock.set(1000 + dt);
        let band = date_band(&render_pixels(&adapter, size));
        assert!(
            band.iter().any(|p| *p != band[0]),
            "原位刷新 {dt} ms 帧的横轴标签不应消失"
        );
        frames.push((dt, band));
    }
    let settled = &frames.last().unwrap().1;
    for (dt, band) in &frames[..frames.len() - 1] {
        let changed = band.iter().zip(settled).filter(|(a, b)| a != b).count();
        assert_eq!(
            changed, 0,
            "原位刷新 {dt} ms 帧的标签字形应与结束帧完全一致（直接换字、不透明度保持 1）"
        );
    }
}
