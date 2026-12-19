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
use store::{CurrencyTotals, DailySeriesPoint, DateRange, UsageTotals};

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
// 逐月推算展示范围内的月初及其相对首列的周偏移。
fn expected_heatmap_months(
    first: jiff::civil::Date,
    end: jiff::civil::Date,
) -> Vec<(i32, i32, String)> {
    let pad_start = first.checked_sub((156 * 7).days()).unwrap();
    let mut month = pad_start.first_of_month();
    if month < pad_start {
        month = month.checked_add(1.months()).unwrap();
    }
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

/// “全部”范围改画热力图、切回其他范围恢复柱状图（ui.md §4.2 热力图）。
#[test]
fn all_range_shows_the_heatmap_and_other_ranges_restore_the_bars() {
    common::init_resources();
    let (window, _) = offscreen_window();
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
    // 首列从 11-29 起，标签覆盖其前 156 周至终点所在月。
    let months = heatmap.get_months();
    let actual: Vec<_> = (0..months.row_count())
        .map(|index| {
            let month = months.row_data(index).unwrap();
            (month.week, month.index, month.label.to_string())
        })
        .collect();
    assert_eq!(
        actual,
        expected_heatmap_months(date(2026, 11, 29), date(2026, 12, 7))
    );
    assert!(actual.iter().any(|month| month.0 < 0));
    assert_eq!(actual.last().unwrap(), &(0, 0, "12月".to_string()));
    assert!(
        actual
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 == pair[1].1 + 1)
    );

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
    let (window, _) = offscreen_window();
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
    assert_eq!(
        months,
        expected_heatmap_months(date(2025, 11, 30), date(2026, 12, 7))
    );
    verify_many_weeks_rendering(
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
            width: root.chart_width;
            height: 200px;
            chart := RangeChart {
                bars: root.bars;
                width: 100%;
                height: 100%;
            }
        }
    }
}

/// 在独立离屏窗口中渲染多周热力图，核对补位列颜色与最新周列位置，并按需输出截图。
fn verify_many_weeks_rendering(
    cells: Vec<(i32, i32, bool, i32, String, String)>,
    months: Vec<(i32, i32, String)>,
    shots: Option<PathBuf>,
) {
    std::thread::spawn(move || {
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(Rc::clone(&adapter))))
            .expect("安装热力图离屏软件渲染平台");
        let probe = range_chart_probe::RangeChartProbe::new().unwrap();
        let size = PhysicalSize::new(1200, 200);
        adapter.set_size(size);
        probe.set_chart_width(size.width as f32);
        probe.show().unwrap();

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
        // 静态坐标及颜色断言比较最终画面；中间帧在可步进时钟用例中验证。
        theme.set_reduce_motion(true);
        for (mode, suffix) in [
            (range_chart_probe::ThemeMode::Light, "light"),
            (range_chart_probe::ThemeMode::Dark, "dark"),
        ] {
            theme.set_mode(mode);
            let pixels = render_pixels(&adapter, size);
            assert_many_weeks_layout(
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
                heatmap.get_cells().row_count(),
            );
            if let Some(dir) = &shots {
                write_png(
                    &pixels,
                    size,
                    &dir.join(format!("heatmap-many-weeks-{suffix}.png")),
                );
            }
        }
    })
    .join()
    .unwrap();
}

fn assert_many_weeks_layout(
    pixels: &[PremultipliedRgbaColor],
    size: PhysicalSize,
    charge_off: [u8; 3],
    heat_colors: [[u8; 3]; 4],
    space_4: f32,
    cell_count: usize,
) {
    let width = size.width as usize;
    let height = size.height as usize;
    let palette = [
        charge_off,
        heat_colors[0],
        heat_colors[1],
        heat_colors[2],
        heat_colors[3],
    ];
    let heat_4 = heat_colors[3];
    let mut grid_x = usize::MAX;
    let mut heat_4_bounds = (usize::MAX, usize::MAX, 0, 0);
    for (index, pixel) in pixels.iter().enumerate() {
        let rgb = [pixel.red, pixel.green, pixel.blue];
        let x = index % width;
        let y = index / width;
        if palette.contains(&rgb) {
            grid_x = grid_x.min(x);
        }
        if rgb == heat_4 {
            heat_4_bounds.0 = heat_4_bounds.0.min(x);
            heat_4_bounds.1 = heat_4_bounds.1.min(y);
            heat_4_bounds.2 = heat_4_bounds.2.max(x);
            heat_4_bounds.3 = heat_4_bounds.3.max(y);
        }
    }
    assert_ne!(grid_x, usize::MAX, "热力图格子应有可识别的颜色");
    assert_ne!(heat_4_bounds.0, usize::MAX, "最新一天应绘出 heat_4 格子");

    let cell_size = heat_4_bounds.2 - heat_4_bounds.0 + 1;
    let cell_gap = (space_4 / 2.0).round() as usize;
    let pitch = cell_size + cell_gap;
    let grid_y = heat_4_bounds.1 - pitch;
    let grid_width = width - grid_x;
    let space_4 = space_4.round() as usize;
    let weeks = cell_count / 7;
    let max_weeks = ((grid_width + cell_gap) / (space_4 + cell_gap)).max(1);
    let data_weeks = weeks.min(max_weeks);
    let shown_weeks = data_weeks.max((grid_width + cell_gap) / pitch);
    assert!(shown_weeks > weeks, "测试窗口应产生左侧补位列");

    // 第 0 列是全部补位格；每一行都使用 charge_off。
    let first_cell_x = grid_x + cell_size / 2;
    for weekday in 0..7 {
        let y = grid_y + weekday * pitch + cell_size / 2;
        let pixel = pixels[y * width + first_cell_x];
        assert_eq!(
            [pixel.red, pixel.green, pixel.blue],
            charge_off,
            "最左侧补位列第 {weekday} 行应使用 charge_off 色"
        );
    }

    // 12 月 7 日是周一（第 1 行）；它所在的最新周必须是最右侧数据列。
    let latest_week_x = heat_4_bounds.0;
    let rightmost_column_x = grid_x + (shown_weeks - 1) * pitch;
    assert_eq!(latest_week_x, rightmost_column_x, "最新一周应位于最右侧列");
    assert!(
        width - (rightmost_column_x + cell_size) < pitch,
        "最右侧数据列应贴近图表可绘区域右缘"
    );
    assert!(heat_4_bounds.1 >= grid_y + pitch);
    assert!(heat_4_bounds.3 < height);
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
        let points = (0..30)
            .map(|i| point(day - i.days(), 1, 0, 2 + i as u64, 0, 0, 1_000_000_000))
            .collect();
        state.apply_series(RangeSeries { resolved, points });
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
        let points = (1..=18)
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
        s.apply_series(RangeSeries { resolved, points });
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
    let swap_at = |num: u64| num * swap_ms / 900;
    let swap_start = 350;
    update(&mut state, RangeSelection::All);
    frame(swap_start, "swap-start");
    let guard_early = swap_at(105);
    let guard_late = swap_at(615);
    for dt in [
        guard_early,
        swap_at(245),
        swap_at(475),
        guard_late,
        swap_at(755),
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
    let turn_t = swap_start + swap_at(760);
    let before = frame(turn_t, "turn-before");
    update(&mut state, RangeSelection::ThisMonth);
    assert!(frame(turn_t, "turn-after") == before, "反向第一帧不得跳变");
    for dt in [swap_at(130), swap_at(310), swap_at(510), swap_at(710)] {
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

/// 切换为更少柱数时，被移除的柱在 80 ms 内已低于起始高度，170 ms 时其位置无残留柱色像素（ui.md §2.3）。
#[test]
fn removed_bars_shrink_by_80ms_and_clear_by_170ms() {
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
    let apply_range = |s: &mut RangeRulerState, selection: RangeSelection| {
        s.select(selection);
        let resolved = selection
            .resolve(now, &TimeZone::UTC, Some(end_day - 29.days()))
            .unwrap();
        let points = (0..30)
            .map(|i| point(end_day - i.days(), 1, 0, 100, 0, 0, 10_000_000_000))
            .collect();
        s.apply_series(RangeSeries { resolved, points });
        sync_chart(&window, s);
    };

    apply_range(&mut state, RangeSelection::Last30Days);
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
    let bar_x = (left_x + right_x) / 2;
    let bg_rgb = rgb(&initial, right_x + 2, mid_y);
    let initial_top = (0..=bar_bottom)
        .find(|&y| rgb(&initial, bar_x, y) == bar_rgb)
        .expect("应找到最左侧柱顶");
    let initial_height = bar_bottom - initial_top + 1;
    assert!(initial_height >= 40, "起始柱高应足够大以便测量");

    // 切换为更少柱数（30 → 7），最左侧柱进入移除动画。
    clock.set(20);
    apply_range(&mut state, RangeSelection::Last7Days);
    render_pixels(&adapter, size);

    // 80 ms：移除中的柱高度已小于起始高度且仍在淡出收起。
    clock.set(100);
    let at_80 = render_pixels(&adapter, size);
    let top_80 = (initial_top..=bar_bottom)
        .find(|&y| rgb(&at_80, bar_x, y) != bg_rgb)
        .expect("80 ms 时移除中的柱应仍可见");
    let height_80 = bar_bottom - top_80 + 1;
    assert!(
        height_80 < initial_height,
        "80 ms 时移除柱高度 ({height_80}) 应小于起始高度 ({initial_height})"
    );

    // 170 ms：移除动画已完成（160 ms），原位置无任何柱色残留。
    clock.set(190);
    let at_170 = render_pixels(&adapter, size);
    let residual = (initial_top..=bar_bottom)
        .filter(|&y| rgb(&at_170, bar_x, y) != bg_rgb)
        .count();
    assert_eq!(residual, 0, "170 ms 时被移除柱所在位置不应有柱色像素残留");
}
