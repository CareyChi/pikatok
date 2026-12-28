mod common;
mod font_support;
#[path = "font_support/glyphs.rs"]
mod glyph_capability;

use std::{
    cell::Cell,
    fs,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use app::bridge::main_window::range_chart::ChartMetric;
use app::bridge::main_window::{
    DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, DailySeriesLoader, LogicalDimensions,
    MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, RangeRulerState, RangeSeries, WindowGeometry,
    clamp_window_size, effective_min_window_size, range_model::RangeSelection,
    work_area_logical_size,
};
use app::settings::{Money, WindowSettings};
use crossbeam_channel::bounded;
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{DuplicatePolicy, FileState, Granularity, ServiceTier, TokenCounts, UsageRecord};
use slint::platform::{
    Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, VecModel};

use app::bridge::main_window::ui::{MainView, MainWindow, RangeBar, RangePreset, Theme, ThemeMode};

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("pikatok-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn daily_series_loader_sync_and_background_query_real_sqlite() {
    common::init_resources();
    let dir = TempDir::new("u04-loader");
    let db = dir.path().join("pikatok.db");
    let mut write_conn = store::open(&db).unwrap();
    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));

    let ts_dec7 = Timestamp::from_second(1_796_644_800).unwrap(); // 2026-12-07T12:00:00Z
    let ts_dec5 = Timestamp::from_second(1_796_472_000).unwrap(); // 2026-12-05T12:00:00Z

    let file = FileState {
        plugin_id: "synthetic-plugin".into(),
        stream_id: "main".into(),
        path: dir.path().join("synthetic.jsonl"),
        file_key: "key-1".into(),
        size: 128,
        mtime: ts_dec7,
        offset: 128,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: ts_dec7,
    };
    let records = vec![
        (
            UsageRecord {
                plugin_id: "synthetic-plugin".into(),
                stream_id: "main".into(),
                dedup: [1; 32],
                dedup_parts: Vec::new(),
                ts: ts_dec5,
                model: "synthetic-model".into(),
                provider: None,
                service_tier: ServiceTier::Standard,
                session: Some("s1".into()),
                session_title: None,
                effort: None,
                cwd: Some("/synthetic/proj".into()),
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 10_000,
                    cache_read: 0,
                    cache_write_5m: 0,
                    cache_write_1h: 0,
                    output: 2_000,
                    reasoning: 0,
                },
                reported_cost: None,
                duration_ms: None,
                first_token_ms: None,
            },
            DuplicatePolicy::Ignore,
        ),
        (
            UsageRecord {
                plugin_id: "synthetic-plugin".into(),
                stream_id: "main".into(),
                dedup: [2; 32],
                dedup_parts: Vec::new(),
                ts: ts_dec7,
                model: "synthetic-model".into(),
                provider: None,
                service_tier: ServiceTier::Standard,
                session: Some("s2".into()),
                session_title: None,
                effort: None,
                cwd: Some("/synthetic/proj".into()),
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 20_000,
                    cache_read: 5_000,
                    cache_write_5m: 0,
                    cache_write_1h: 0,
                    output: 3_000,
                    reasoning: 0,
                },
                reported_cost: None,
                duration_ms: None,
                first_token_ms: None,
            },
            DuplicatePolicy::Ignore,
        ),
    ];
    store::rebuild_rollup(&mut write_conn, None, &TimeZone::UTC).unwrap();
    store::write_usage(
        &mut write_conn,
        &records,
        store::UsageFile::State(&file),
        &pricer,
        &TimeZone::UTC,
    )
    .unwrap();
    drop(write_conn);

    let read_conn = store::open_read_only(&db).unwrap();
    // 固定的自定义范围，结果不随运行日期变化
    let selection = RangeSelection::Custom {
        start: date(2026, 12, 1).at(0, 0, 0, 0),
        end: Some(date(2026, 12, 8).at(0, 0, 0, 0)),
    };
    let mut state = RangeRulerState::new(selection, &Money::default());
    let mut loader = DailySeriesLoader::new(Some(db.clone()));

    let resolved = selection.resolve(ts_dec7, &TimeZone::UTC, None).unwrap();
    let (points, _elapsed) = loader
        .query_sync(|| store::query_daily_series(&read_conn, resolved.range, None))
        .unwrap();
    assert_eq!(points.len(), 2);
    state.apply_series(RangeSeries {
        resolved,
        points: points.into(),
    });

    // 所选范围内每天一根柱，最近的日期在最左
    let chart = state.chart();
    assert_eq!(chart.bars.len(), 7);
    assert_eq!(chart.bars[0].day_label, "12/07");
    assert_eq!(chart.bars[2].day_label, "12/05");
    state.set_chart_metric(ChartMetric::Tokens);
    assert_eq!(state.chart().bars[0].value_text, "28.0K");
    assert_eq!(state.chart().bars[2].value_text, "12.0K");

    // 验证后台线程查询路径与请求序号匹配
    let (tx, rx) = bounded(1);
    let req_id = loader
        .spawn_background(state.selection(), None, move |id, res| {
            let _ = tx.send((id, res));
        })
        .unwrap();
    let (done_id, bg_series) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(done_id, req_id);
    assert_eq!(bg_series.unwrap().points.len(), 2);

    // 按软件取数：只返回该插件的日序列
    let (tx, rx) = bounded(1);
    let req_id = loader
        .spawn_background(
            state.selection(),
            Some("synthetic-plugin".into()),
            move |id, res| {
                let _ = tx.send((id, res));
            },
        )
        .unwrap();
    let (done_id, bg_series) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(done_id, req_id);
    assert_eq!(bg_series.unwrap().points.len(), 2);

    let (tx, rx) = bounded(1);
    loader
        .spawn_background(
            state.selection(),
            Some("synthetic-other".into()),
            move |id, res| {
                let _ = tx.send((id, res));
            },
        )
        .unwrap();
    let (_, other_series) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(other_series.unwrap().points.is_empty());

    // 中午切到“今天”：从本地零点到十二点共 13 根，新近小时在左。
    assert!(state.select(RangeSelection::Today));
    let resolved = RangeSelection::Today
        .resolve(ts_dec7, &TimeZone::UTC, None)
        .unwrap();
    let hours = resolved.hours.as_ref().unwrap();
    let points =
        store::query_hourly_series(&read_conn, hours.start, hours.end, hours.count, None).unwrap();
    state.apply_series(RangeSeries::hourly(resolved, points, TimeZone::UTC));
    let today_chart = state.chart();
    assert_eq!(today_chart.bars.len(), 13);
    assert_eq!(today_chart.bars[0].day_label, "12:00");
    assert_eq!(today_chart.bars[0].value_text, "28.0K");
    assert_eq!(today_chart.bars[12].day_label, "00:00");
    assert!(today_chart.bars.iter().skip(1).all(|bar| bar.ratio == 0.0));
}

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn main_window_view_switch_stays_under_50ms() {
    // 离屏平台：只测属性切换耗时，不依赖显示环境。
    font_support::install();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(adapter))).unwrap();
    let win = MainWindow::new().unwrap();
    let bars: Vec<RangeBar> = (0..7)
        .map(|i| RangeBar {
            day_label: format!("12/{:02}", 7 - i).into(),
            tooltip_date: String::new().into(),
            value_text: String::new().into(),
            ratio: (i as f32) / 7.0,
        })
        .collect();
    win.set_chart_bars(ModelRc::new(VecModel::from(bars)));
    win.set_chart_axis_zero("$0.00".into());
    win.set_chart_axis_half("$42.05".into());
    win.set_chart_axis_max("$84.10".into());

    let views = [
        MainView::Pricing,
        MainView::Overview,
        MainView::Pricing,
        MainView::Overview,
    ];
    let mut max_switch = Duration::ZERO;
    for view in views {
        let start = Instant::now();
        win.set_active_view(view);
        win.set_settings_open(false);
        let elapsed = start.elapsed();
        if elapsed > max_switch {
            max_switch = elapsed;
        }
    }
    let start_settings = Instant::now();
    win.set_settings_open(true);
    let settings_elapsed = start_settings.elapsed();
    if settings_elapsed > max_switch {
        max_switch = settings_elapsed;
    }

    println!("U04 view switch max={max_switch:?} (settings_open={settings_elapsed:?})");
    assert!(
        max_switch <= Duration::from_millis(50),
        "视图切换耗时 {max_switch:?} 超过 50 ms 上限"
    );

    // U27：默认最小尺寸为 1085 × 732，可在小工作区下动态下调，且不破坏更新卡片模式
    assert_eq!(win.get_window_min_width(), DEFAULT_WINDOW_WIDTH as f32);
    assert_eq!(win.get_window_min_height(), DEFAULT_WINDOW_HEIGHT as f32);
    win.set_window_min_width(910.0);
    win.set_window_min_height(485.0);
    assert_eq!(win.get_window_min_width(), 910.0);
    assert_eq!(win.get_window_min_height(), 485.0);
    win.set_update_card_mode(true);
    assert!(win.get_update_card_mode());
    win.set_update_card_mode(false);
    assert!(!win.get_update_card_mode());
}

#[test]
fn window_size_defaults_and_work_area_constraints() {
    assert_eq!(DEFAULT_WINDOW_WIDTH, 1085);
    assert_eq!(DEFAULT_WINDOW_HEIGHT, 732);
    assert_eq!(MIN_WINDOW_WIDTH, 1085);
    assert_eq!(MIN_WINDOW_HEIGHT, 732);

    // 100% 缩放，工作区充足（1920 × 1040 扣任务栏）
    let work_100 = work_area_logical_size(1920, 1040, 1.0);
    assert_eq!(
        work_100,
        Some(LogicalDimensions {
            width: 1920,
            height: 1040,
        })
    );
    assert_eq!(
        effective_min_window_size(work_100),
        LogicalDimensions {
            width: 1085,
            height: 732,
        }
    );
    let default_geo =
        WindowGeometry::from_settings_in_work_area(&WindowSettings::default(), work_100);
    assert_eq!(default_geo.width, 1085);
    assert_eq!(default_geo.height, 732);

    // 150% 缩放，工作区 1920 × 1040 -> 逻辑 1280 × 693（高度小于 732，最小高度收束到 693）
    let work_150_large = work_area_logical_size(1920, 1040, 1.5);
    assert_eq!(
        work_150_large,
        Some(LogicalDimensions {
            width: 1280,
            height: 693,
        })
    );
    assert_eq!(
        effective_min_window_size(work_150_large),
        LogicalDimensions {
            width: 1085,
            height: 693,
        }
    );

    // 150% 缩放，小屏工作区 1366 × 728 -> 逻辑 910 × 485（双轴小于 1085 × 732）
    let work_150_small = work_area_logical_size(1366, 728, 1.5);
    assert_eq!(
        work_150_small,
        Some(LogicalDimensions {
            width: 910,
            height: 485,
        })
    );
    assert_eq!(
        effective_min_window_size(work_150_small),
        LogicalDimensions {
            width: 910,
            height: 485,
        }
    );
    let small_default =
        WindowGeometry::from_settings_in_work_area(&WindowSettings::default(), work_150_small);
    assert_eq!(small_default.width, 910);
    assert_eq!(small_default.height, 485);

    // 单轴小于默认值（1920 × 1040 @ 175% -> 逻辑 1097 × 594）
    let work_175 = work_area_logical_size(1920, 1040, 1.75);
    assert_eq!(
        work_175,
        Some(LogicalDimensions {
            width: 1097,
            height: 594,
        })
    );
    assert_eq!(
        effective_min_window_size(work_175),
        LogicalDimensions {
            width: 1085,
            height: 594,
        }
    );

    // 记住的尺寸小于最小值（例如旧版本记住的 986 × 616）-> 读取时抬升到 1085 × 732
    let too_small = WindowGeometry::from_settings_in_work_area(
        &WindowSettings {
            width: Some(986),
            height: Some(616),
            x: Some(100),
            y: Some(80),
            maximized: false,
        },
        work_100,
    );
    assert_eq!(too_small.width, 1085);
    assert_eq!(too_small.height, 732);

    // 记住的尺寸大于工作区（如从 2K 屏切到 1080p @ 150% 逻辑 1280 × 693）-> 收束到工作区
    let too_large = WindowGeometry::from_settings_in_work_area(
        &WindowSettings {
            width: Some(1600),
            height: Some(900),
            x: Some(-1200),
            y: Some(40),
            maximized: true,
        },
        work_150_large,
    );
    assert_eq!(too_large.width, 1280);
    assert_eq!(too_large.height, 693);
    assert_eq!(too_large.x, Some(-1200));
    assert_eq!(too_large.y, Some(40));
    assert!(too_large.maximized);

    // 多显示器与 DPI 变化：从 100% 大屏移到 150% 小屏再移回 100% 大屏
    let on_small_monitor = too_large.clamped_for_work_area(work_150_small);
    assert_eq!(on_small_monitor.width, 910);
    assert_eq!(on_small_monitor.height, 485);
    let back_to_large = on_small_monitor.clamped_for_work_area(work_100);
    assert_eq!(back_to_large.width, 1085);
    assert_eq!(back_to_large.height, 732);

    // 无效工作区输入返回 None，回退到标准最小尺寸
    assert_eq!(work_area_logical_size(0, 1080, 1.0), None);
    assert_eq!(
        clamp_window_size(800, 500, None),
        LogicalDimensions {
            width: 1085,
            height: 732,
        }
    );
}

#[derive(Clone)]
struct ClockRig {
    win: Rc<MinimalSoftwareWindow>,
    time_ms: Rc<Cell<u64>>,
}

impl Platform for ClockRig {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.win.clone())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.time_ms.get())
    }
}

impl ClockRig {
    fn new(width: u32, height: u32) -> Self {
        font_support::install();
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        win.set_size(PhysicalSize::new(width, height));
        let rig = Self {
            win,
            time_ms: Rc::new(Cell::new(0)),
        };
        slint::platform::set_platform(Box::new(rig.clone())).unwrap();
        rig
    }

    fn draw(&self) -> (u32, u32, Vec<[u8; 3]>) {
        slint::platform::update_timers_and_animations();
        let size = self.win.size();
        let stride = size.width as usize;
        let mut buffer = vec![PremultipliedRgbaColor::default(); stride * size.height as usize];
        self.win.request_redraw();
        self.win.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, stride);
        });
        let pixels = buffer
            .into_iter()
            .map(|p| [p.red, p.green, p.blue])
            .collect();
        (size.width, size.height, pixels)
    }

    fn advance(&self, ms: u64) {
        let end = self.time_ms.get() + ms;
        while self.time_ms.get() < end {
            self.time_ms.set((self.time_ms.get() + 8).min(end));
            slint::platform::update_timers_and_animations();
        }
    }
}

fn color_rgb(c: slint::Color) -> [u8; 3] {
    [c.red(), c.green(), c.blue()]
}

fn rgb_dist(a: [u8; 3], b: [u8; 3]) -> u32 {
    u32::from(a[0].abs_diff(b[0])) + u32::from(a[1].abs_diff(b[1])) + u32::from(a[2].abs_diff(b[2]))
}

#[test]
fn page_switch_transition_fades_in_and_settles_at_240ms() {
    let rig = ClockRig::new(1085, 732);
    let win = MainWindow::new().unwrap();
    let theme = win.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    win.show().unwrap();

    let bg = color_rgb(theme.get_bg());
    let surface = color_rgb(theme.get_surface());
    let _ = rig.draw();
    rig.advance(200);

    // 切换到设置页：y = 40..80 为设置页顶部 surface 色条。
    win.set_settings_open(true);
    let _ = rig.draw();

    // 120 ms 中间时刻：透明度应严格介于 0 与 1。
    rig.advance(120);
    let (w, _, mid_pixels) = rig.draw();
    let mid = mid_pixels[60 * w as usize + 100];
    assert!(
        rgb_dist(mid, bg) > 0 && rgb_dist(mid, surface) > 0,
        "120 ms 时内容区透明度应介于 0 与 1：bg={bg:?}, mid={mid:?}, surface={surface:?}"
    );

    // 再过 120 ms（共 240 ms）：应完全到位为 surface 色。
    rig.advance(120);
    let (w, _, end_pixels) = rig.draw();
    let end = end_pixels[60 * w as usize + 100];
    assert_eq!(end, surface, "240 ms 后内容区应完全不透明并到位");
    win.hide().unwrap();
}

#[test]
fn page_switch_transition_interrupt_does_not_drop_opacity() {
    let rig = ClockRig::new(1085, 732);
    let win = MainWindow::new().unwrap();
    let theme = win.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    win.show().unwrap();

    let bg = color_rgb(theme.get_bg());
    let surface = color_rgb(theme.get_surface());
    let _ = rig.draw();
    rig.advance(200);

    // 切换到设置页并推进到过渡中段（60 ms）。
    win.set_settings_open(true);
    let _ = rig.draw();
    rig.advance(60);
    let (w, _, mid_pixels) = rig.draw();
    let mid = mid_pixels[60 * w as usize + 100];
    let mid_dist = rgb_dist(mid, bg);
    assert!(
        mid_dist > 0 && rgb_dist(mid, surface) > 0,
        "60 ms 时内容区透明度应介于 0 与 1：bg={bg:?}, mid={mid:?}, surface={surface:?}"
    );

    // 过渡未结束时连续切换页面（不推进时钟）：不透明度不得回落到当前值以下。
    win.set_settings_open(false);
    let _ = rig.draw();
    win.set_settings_open(true);
    let (w, _, after_pixels) = rig.draw();
    let after = after_pixels[60 * w as usize + 100];
    let after_dist = rgb_dist(after, bg);
    assert!(
        after_dist >= mid_dist,
        "过渡中再次切换后不透明度不得下降：mid={mid:?} (dist={mid_dist}), after={after:?} (dist={after_dist})"
    );

    // 再过 240 ms 应完全到位为 surface 色。
    rig.advance(240);
    let (w, _, end_pixels) = rig.draw();
    let end = end_pixels[60 * w as usize + 100];
    assert_eq!(end, surface, "连续切换完成 240 ms 后内容区应完全到位");
    win.hide().unwrap();
}

fn measure_chip_spans(
    pixels: &[[u8; 3]],
    width: u32,
    y_mid: usize,
    hairline: [u8; 3],
    yellow: [u8; 3],
) -> Vec<(usize, usize)> {
    // 沿按钮两侧竖直直线边框取样（preset_height 24 - 2*radius_control 4 = 16 px），
    // 避开四角圆角内缩与文字笔画误判。
    let is_border = |x: usize| {
        (y_mid.saturating_sub(7)..=y_mid + 7).all(|y| {
            let px = pixels[y * width as usize + x];
            rgb_dist(px, hairline) <= 24 || rgb_dist(px, yellow) <= 24
        })
    };
    let mut edges: Vec<(usize, usize)> = Vec::new();
    let mut x = 0;
    while x < width as usize {
        if is_border(x) {
            let start = x;
            while x + 1 < width as usize && is_border(x + 1) {
                x += 1;
            }
            edges.push((start, x));
        }
        x += 1;
    }
    edges
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[left, right]| (left.0, right.1))
        .collect()
}

fn measure_chip_text_x_bounds(
    pixels: &[[u8; 3]],
    width: u32,
    span: (usize, usize),
    y_mid: usize,
    border: [u8; 3],
    text_color: [u8; 3],
) -> Option<(usize, usize)> {
    let (left, right) = span;
    let chip_bg = pixels[y_mid * width as usize + left + 4];
    let line_len2 = (0..3)
        .map(|i| (i32::from(text_color[i]) - i32::from(chip_bg[i])).pow(2))
        .sum::<i32>();
    let border_t = (0..3)
        .map(|i| {
            (i32::from(border[i]) - i32::from(chip_bg[i]))
                * (i32::from(text_color[i]) - i32::from(chip_bg[i]))
        })
        .sum::<i32>() as f32
        / line_len2 as f32;
    let mut min_x = None;
    let mut max_x = None;
    for y in y_mid.saturating_sub(9)..=y_mid + 9 {
        for x in left + 1..right {
            let px = pixels[y * width as usize + x];
            let t = (0..3)
                .map(|i| {
                    (i32::from(px[i]) - i32::from(chip_bg[i]))
                        * (i32::from(text_color[i]) - i32::from(chip_bg[i]))
                })
                .sum::<i32>() as f32
                / line_len2 as f32;
            // 仅取落在底色→文字色线段上且明显超过边框色的像素，避免把圆角边框、底色或选中框当成文字。
            let proj_dist = (0..3)
                .map(|i| {
                    let expected = f32::from(chip_bg[i])
                        + t * (f32::from(text_color[i]) - f32::from(chip_bg[i]));
                    (f32::from(px[i]) - expected).abs()
                })
                .sum::<f32>();
            if t > border_t + 0.02 && t <= 1.05 && proj_dist <= 12.0 {
                min_x = Some(min_x.map_or(x, |m: usize| m.min(x)));
                max_x = Some(max_x.map_or(x, |m: usize| m.max(x)));
            }
        }
    }
    min_x.zip(max_x)
}

#[test]
fn date_range_buttons_have_equal_width_in_zh_and_en() {
    common::init_resources();
    let rig = ClockRig::new(1085, 732);
    let has_simplified = glyph_capability::has_simplified_glyphs();
    rig.win.set_size(PhysicalSize::new(1085, 732));
    let win = MainWindow::new().unwrap();
    let theme = win.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    win.show().unwrap();

    let hairline = color_rgb(theme.get_date_idle_border());
    let yellow = color_rgb(theme.get_charge());
    let min_w = theme.get_preset_min_width().round() as usize;
    let range_mid_y = (theme.get_titlebar_height()
        + theme.get_client_bar_height()
        + theme.get_range_row_height() / 2.0)
        .round() as usize;

    let zh_width = has_simplified.then(|| {
        let (w, _, zh_pixels) = rig.draw();
        let zh_spans = measure_chip_spans(&zh_pixels, w, range_mid_y, hairline, yellow);
        assert_eq!(zh_spans.len(), 7, "中文下应测到 7 个日期按钮：{zh_spans:?}");
        let widths: Vec<usize> = zh_spans.iter().map(|(l, r)| r - l + 1).collect();
        assert!(
            widths.iter().all(|&cw| cw == widths[0]),
            "中文下七个日期按钮宽度应相等：{widths:?}"
        );
        assert!(
            widths[0] >= min_w,
            "中文下日期按钮宽度 {} 应不小于 preset_min_width ({min_w})",
            widths[0]
        );
        widths[0]
    });
    if !has_simplified {
        eprintln!(
            "缺少简体字形，省略中文日期标签及其与英文的宽度比较；英文七个日期标签仍须全部通过。"
        );
    }

    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    assert_eq!(english.messages["24 小时"], "24 hours");
    app::i18n::apply(Some(english.messages));
    let _ = rig.draw();
    rig.advance(100);
    let (w, _, en_pixels) = rig.draw();
    let en_spans = measure_chip_spans(&en_pixels, w, range_mid_y, hairline, yellow);
    assert_eq!(en_spans.len(), 7, "英文下应测到 7 个日期按钮：{en_spans:?}");
    let en_widths: Vec<usize> = en_spans.iter().map(|(l, r)| r - l + 1).collect();
    assert!(
        en_widths.iter().all(|&cw| cw == en_widths[0]),
        "英文下七个日期按钮宽度应相等：{en_widths:?}"
    );
    assert!(
        en_widths[0] >= min_w,
        "英文下日期按钮宽度 {} 应不小于 min_w ({min_w})",
        en_widths[0]
    );
    if let Some(zh_width) = zh_width {
        assert!(
            en_widths[0] > zh_width,
            "英文下日期按钮宽度 {} 应严格大于中文宽度 ({zh_width})",
            en_widths[0]
        );
    }
    let pad = theme.get_space_8().round() as usize;
    let (longest_left, longest_right) = en_spans[3];
    let text_color = color_rgb(theme.get_date_idle_text());
    let (ink_left, ink_right) = measure_chip_text_x_bounds(
        &en_pixels,
        w,
        en_spans[3],
        range_mid_y,
        hairline,
        text_color,
    )
    .expect("英文最长日期按钮应有可见文字像素");
    let ink_width = ink_right - ink_left + 1;
    assert!(
        ink_left - longest_left >= pad && longest_right - ink_right >= pad,
        "英文最长标签左右应至少各留 {pad}：span=({longest_left}, {longest_right}), ink=({ink_left}, {ink_right})"
    );
    assert!(
        ink_width > min_w - 2 * pad,
        "英文最长标签像素宽度 {ink_width} 应大于下限可容纳宽度 {}",
        min_w - 2 * pad
    );
    assert!(
        en_spans[6].1 < w as usize,
        "英文下最右侧日期按钮应仍在窗口内：{en_spans:?}"
    );

    let selected = Rc::new(Cell::new(None));
    let observed = selected.clone();
    win.on_preset_selected(move |preset| observed.set(Some(preset)));
    for (index, expected) in [
        RangePreset::Today,
        RangePreset::Last24h,
        RangePreset::Last7d,
    ]
    .into_iter()
    .enumerate()
    {
        let (left, right) = en_spans[index];
        let position = LogicalPosition::new((left + right) as f32 / 2.0, range_mid_y as f32);
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            win.window().dispatch_event(event);
        }
        assert_eq!(selected.take(), Some(expected));
    }
    app::i18n::apply(None);
    win.hide().unwrap();
}

#[test]
fn selected_date_range_button_hover_keeps_background() {
    common::init_resources();
    let rig = ClockRig::new(1085, 732);
    let win = MainWindow::new().unwrap();
    let theme = win.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    win.set_active_preset(RangePreset::Today);
    win.show().unwrap();

    let hairline = color_rgb(theme.get_date_idle_border());
    let yellow = color_rgb(theme.get_charge());
    let range_mid_y = (theme.get_titlebar_height()
        + theme.get_client_bar_height()
        + theme.get_range_row_height() / 2.0)
        .round() as usize;

    rig.advance(250);
    let (w, _, before_pixels) = rig.draw();
    let spans = measure_chip_spans(&before_pixels, w, range_mid_y, hairline, yellow);
    assert_eq!(spans.len(), 7, "应测到 7 个日期按钮：{spans:?}");

    let sample_bg =
        |pixels: &[[u8; 3]], span: (usize, usize)| pixels[range_mid_y * w as usize + span.0 + 4];

    // 悬停已选中的 PresetChip（今天）：底色不得变化。
    let selected_before = sample_bg(&before_pixels, spans[0]);
    assert_eq!(
        selected_before,
        color_rgb(theme.get_select_soft()),
        "浅色已选中的 PresetChip 应使用柔和强调色底"
    );
    let selected_pos =
        LogicalPosition::new((spans[0].0 + spans[0].1) as f32 / 2.0, range_mid_y as f32);
    win.window().dispatch_event(WindowEvent::PointerMoved {
        position: selected_pos,
    });
    rig.advance(200);
    let (_, _, hover_sel_pixels) = rig.draw();
    assert_eq!(
        sample_bg(&hover_sel_pixels, spans[0]),
        selected_before,
        "已选中的 PresetChip 悬停后底色不应变化"
    );

    // 悬停未选中的 PresetChip（近 7 天）：底色应正常变为悬停色。
    let unselected_before = sample_bg(&before_pixels, spans[2]);
    let unselected_pos =
        LogicalPosition::new((spans[2].0 + spans[2].1) as f32 / 2.0, range_mid_y as f32);
    win.window().dispatch_event(WindowEvent::PointerMoved {
        position: unselected_pos,
    });
    rig.advance(200);
    let (_, _, hover_unsel_pixels) = rig.draw();
    assert_ne!(
        sample_bg(&hover_unsel_pixels, spans[2]),
        unselected_before,
        "未选中的 PresetChip 悬停后底色应变化"
    );

    // 选中并悬停 CustomRangeButton（RangeChip）：底色不得变化。
    win.set_active_preset(RangePreset::Custom);
    win.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(1.0, 1.0),
    });
    rig.advance(250);
    let (_, _, custom_before_pixels) = rig.draw();
    let custom_before = sample_bg(&custom_before_pixels, spans[6]);
    assert_eq!(
        custom_before,
        color_rgb(theme.get_select_soft()),
        "浅色已选中的 CustomRangeButton 应使用柔和强调色底"
    );
    let custom_pos =
        LogicalPosition::new((spans[6].0 + spans[6].1) as f32 / 2.0, range_mid_y as f32);
    win.window().dispatch_event(WindowEvent::PointerMoved {
        position: custom_pos,
    });
    rig.advance(200);
    let (_, _, custom_hover_pixels) = rig.draw();
    assert_eq!(
        sample_bg(&custom_hover_pixels, spans[6]),
        custom_before,
        "已选中的 CustomRangeButton 悬停后底色不应变化"
    );

    win.hide().unwrap();
}

fn press_key(win: &MainWindow, key: Key) {
    let text = slint::SharedString::from(key);
    win.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    win.window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

#[test]
fn settings_nav_button_keeps_settings_open_when_clicked_again() {
    common::init_resources();
    let rig = ClockRig::new(1085, 732);
    let win = MainWindow::new().unwrap();
    win.show().unwrap();
    win.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    win.set_tab_focus_enabled(true);
    let toggles = Rc::new(Cell::new(0_u32));
    let counter = Rc::clone(&toggles);
    win.on_settings_toggled(move |_| counter.set(counter.get() + 1));
    let _ = rig.draw();

    // 标题栏按钮依次为概览、定价、设置：Tab 三次聚焦到“设置”，回车打开设置
    for _ in 0..3 {
        press_key(&win, Key::Tab);
    }
    press_key(&win, Key::Return);
    assert!(win.get_settings_open());
    assert_eq!(toggles.get(), 1);

    // 已在设置页：再次点击“设置”仍停留在设置页，不切页、不再发出回调。
    // 打开设置时焦点交回快捷键层，再 Tab 三次聚焦到“设置”后回车。
    for _ in 0..3 {
        press_key(&win, Key::Tab);
    }
    press_key(&win, Key::Return);
    assert!(win.get_settings_open());
    assert!(matches!(win.get_active_view(), MainView::Overview));
    assert_eq!(toggles.get(), 1);
    win.hide().unwrap();
}

fn measure_title_ink_x_bounds(
    pixels: &[[u8; 3]],
    width: u32,
    x_range: std::ops::Range<usize>,
    y_range: std::ops::Range<usize>,
    surface: [u8; 3],
) -> Option<(usize, usize)> {
    let mut left = None;
    let mut right = None;
    for y in y_range {
        for x in x_range.clone() {
            if rgb_dist(pixels[y * width as usize + x], surface) > 16 {
                left = Some(left.map_or(x, |m: usize| m.min(x)));
                right = Some(right.map_or(x, |m: usize| m.max(x)));
            }
        }
    }
    left.zip(right)
}

/// 从实际按钮边界取标题可用空间，不依赖导航译文长度或预估的按钮宽度。
fn titlebar_gap(win: &MainWindow, title_h: f32) -> (f32, f32) {
    use i_slint_core::{
        accessibility::AccessibleStringProperty,
        items::{AccessibleRole, ItemRc},
        window::WindowInner,
    };
    let settings = app::i18n::translate("设置", &[]);
    let toggle = app::i18n::translate("切换深浅色", &[]);
    let mut left = None;
    let mut right = None;
    let mut stack = vec![ItemRc::new_root(
        WindowInner::from_pub(win.window()).component(),
    )];
    while let Some(item) = stack.pop() {
        let mut child = item.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            stack.push(next);
        }
        if item.accessible_role() != AccessibleRole::Button || !item.is_visible() {
            continue;
        }
        let rect = item.geometry();
        let pos = item.map_to_window(rect.origin);
        if !(0.0..title_h).contains(&(pos.y + rect.height() / 2.0)) {
            continue;
        }
        if let Some(label) = item.accessible_string_property(AccessibleStringProperty::Label) {
            if label.as_str() == settings {
                left = Some(pos.x + rect.width());
            } else if label.as_str() == toggle {
                right = Some(pos.x);
            }
        }
    }
    (
        left.expect("找不到设置按钮"),
        right.expect("找不到主题按钮"),
    )
}

#[test]
fn title_group_is_horizontally_centered_in_normal_and_new_states() {
    common::init_resources();
    let rig = ClockRig::new(1085, 732);
    let win = MainWindow::new().unwrap();
    let theme = win.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    win.set_update_current_version("0.1.1".into());
    win.set_update_new_version("0.1.2".into());
    win.show().unwrap();

    let surface = color_rgb(theme.get_surface());
    let title_h = theme.get_titlebar_height();
    for (has_new, state) in [(false, "普通"), (true, "New")] {
        win.set_update_has_new_version(has_new);
        let (w, _, pixels) = rig.draw();
        let (left, right) = titlebar_gap(&win, title_h);
        let (l, r) = measure_title_ink_x_bounds(
            &pixels,
            w,
            left.ceil() as usize..right.floor() as usize,
            1..title_h.round() as usize - 1,
            surface,
        )
        .expect("标题栏控件之间应有可见墨迹");
        let left_gap = l as f64 - f64::from(left);
        let right_gap = f64::from(right) - (r + 1) as f64;
        assert!(
            (left_gap - right_gap).abs() / 2.0 <= 0.5,
            "{state}态标题未居中于两侧控件之间：左留白={left_gap}, 右留白={right_gap}"
        );
    }

    win.hide().unwrap();
}

fn measure_ink_y_bounds(
    pixels: &[[u8; 3]],
    width: u32,
    x_range: std::ops::Range<usize>,
    y_range: std::ops::Range<usize>,
    bg: [u8; 3],
    threshold: u32,
) -> Option<(usize, usize)> {
    let mut top = None;
    let mut bottom = None;
    for y in y_range {
        for x in x_range.clone() {
            if rgb_dist(pixels[y * width as usize + x], bg) > threshold {
                top = Some(top.map_or(y, |m: usize| m.min(y)));
                bottom = Some(bottom.map_or(y, |m: usize| m.max(y)));
            }
        }
    }
    top.zip(bottom)
}

#[test]
fn new_badge_spacing_and_vertical_alignment_across_scales() {
    common::init_resources();
    let rig = ClockRig::new(1085, 732);
    let win = MainWindow::new().unwrap();
    let theme = win.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    win.set_update_current_version("0.1.1".into());
    win.set_update_has_new_version(true);
    win.set_update_new_version("0.1.2".into());
    win.show().unwrap();

    let surface = color_rgb(theme.get_surface());
    let badge_bg = color_rgb(theme.get_badge_new());
    let title_h_logical = theme.get_titlebar_height() - theme.get_border_width();
    let logical_w = 1085.0_f32;
    let logical_h = 732.0_f32;

    for (scale, sample) in [1.0_f32, 1.25, 1.5, 1.75, 2.0]
        .into_iter()
        .flat_map(|scale| [(scale, "New"), (scale, "H")])
    {
        app::i18n::apply((sample != "New").then(|| [("New".into(), sample.into())].into()));
        win.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        rig.win.set_size(PhysicalSize::new(
            (logical_w * scale).round() as u32,
            (logical_h * scale).round() as u32,
        ));
        let (w, _, pixels) = rig.draw();
        let px = |x: usize, y: usize| pixels[y * w as usize + x];
        let title_h = (title_h_logical * scale).round() as usize;
        let scan_x_start = (logical_w * 0.3 * scale).round() as usize;
        let scan_x_end = (logical_w * 0.8 * scale).round() as usize;

        // 定位 New 标签矩形的粗略范围
        let mut bl_raw = None;
        let mut br_raw = None;
        let mut bt_raw = None;
        let mut bb_raw = None;
        for y in 1..title_h - 1 {
            for x in scan_x_start..scan_x_end {
                if rgb_dist(px(x, y), badge_bg) <= 24 {
                    bl_raw = Some(bl_raw.map_or(x, |m: usize| m.min(x)));
                    br_raw = Some(br_raw.map_or(x, |m: usize| m.max(x)));
                    bt_raw = Some(bt_raw.map_or(y, |m: usize| m.min(y)));
                    bb_raw = Some(bb_raw.map_or(y, |m: usize| m.max(y)));
                }
            }
        }
        let (bl_raw, br_raw, bt_raw, bb_raw) = (
            bl_raw.expect("应找到 New 标签左边界"),
            br_raw.expect("应找到 New 标签右边界"),
            bt_raw.expect("应找到 New 标签上边界"),
            bb_raw.expect("应找到 New 标签下边界"),
        );

        // 在直边处按与底色/标签色的距离确定抗锯齿后的精确边界
        let is_badge = |c: [u8; 3]| rgb_dist(c, badge_bg) <= rgb_dist(c, surface);
        let y_mid = (bt_raw + bb_raw) / 2;
        let x_mid = (bl_raw + br_raw) / 2;
        let badge_l = (bl_raw.saturating_sub(3)..=bl_raw + 3)
            .find(|&x| is_badge(px(x, y_mid)))
            .expect("应测到 New 标签精确左缘");
        let badge_r = (br_raw.saturating_sub(3)..=br_raw + 3)
            .rfind(|&x| is_badge(px(x, y_mid)))
            .expect("应测到 New 标签精确右缘");
        let badge_t = (bt_raw.saturating_sub(3)..=bt_raw + 3)
            .find(|&y| is_badge(px(x_mid, y)))
            .expect("应测到 New 标签精确上缘");
        let badge_b = (bb_raw.saturating_sub(3)..=bb_raw + 3)
            .rfind(|&y| is_badge(px(x_mid, y)))
            .expect("应测到 New 标签精确下缘");

        // 在标签内部按列收集可见墨迹，最左连续段为箭头，其余为 "New"
        // 白字和外侧 surface 同色；排除圆角覆盖区，只比较矩形平直区域中的前景墨迹。
        let radius = (theme.get_radius_control() * scale).ceil() as usize;
        let column_has_ink = |x: usize| {
            (badge_t + 1..badge_b).any(|y| {
                (x - badge_l >= radius && badge_r - x >= radius
                    || y - badge_t >= radius && badge_b - y >= radius)
                    && rgb_dist(px(x, y), badge_bg) > 32
            })
        };
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut x = badge_l + 1;
        while x < badge_r {
            let has_ink = column_has_ink(x);
            if has_ink {
                let start = x;
                while x + 1 < badge_r && column_has_ink(x + 1) {
                    x += 1;
                }
                runs.push((start, x));
            }
            x += 1;
        }
        assert!(
            runs.len() >= 2,
            "缩放 {scale} 下 New 标签内应分别测到箭头与文字：{runs:?}"
        );
        let (arrow_l, arrow_r) = runs[0];
        let text_l = runs[1].0;
        let text_r = runs.last().unwrap().1;

        let s = f64::from(scale);
        let gap = (text_l - arrow_r - 1) as f64 / s;
        let left_pad = (arrow_l - badge_l) as f64 / s;
        let right_pad = (badge_r - text_r) as f64 / s;
        let badge_cy = (badge_t + badge_b + 1) as f64 / 2.0 / s;
        let title_center = f64::from(title_h_logical) / 2.0;
        assert!(
            (badge_cy - title_center).abs() <= 1.0,
            "缩放 {scale} 下标签与标题行中心偏差超过 1 逻辑 px：{badge_cy:.2}/{title_center:.2}"
        );
        if sample == "H" {
            let (top, bottom) = measure_ink_y_bounds(
                &pixels,
                w,
                text_l..text_r + 1,
                badge_t + 1..badge_b,
                badge_bg,
                32,
            )
            .expect("应绘出标签基准字 H");
            let center = (top + bottom + 1) as f64 / (2.0 * s);
            assert!(
                (center - badge_cy).abs() <= 1.0,
                "缩放 {scale} 下 H 与标签中心偏差超过 1 逻辑 px：{center:.2}/{badge_cy:.2}"
            );
            continue;
        }
        let (arrow_t, arrow_b) = measure_ink_y_bounds(
            &pixels,
            w,
            arrow_l..arrow_r + 1,
            badge_t + 1..badge_b,
            badge_bg,
            32,
        )
        .expect("应测到箭头垂直墨迹");
        let arrow_cy = (arrow_t + arrow_b + 1) as f64 / 2.0 / s;
        assert!(
            (gap - 3.0).abs() <= 1.0,
            "缩放 {scale} 下箭头与文字可见间距应为 3 ± 1 逻辑 px：实测 {gap:.2}"
        );
        assert!(
            (left_pad - right_pad).abs() <= 1.0,
            "缩放 {scale} 下 New 标签左右可见留白差应 ≤ 1 逻辑 px：left={left_pad:.2}, right={right_pad:.2}"
        );
        assert!(
            (left_pad - 5.0).abs() <= 1.0 && (right_pad - 5.0).abs() <= 1.0,
            "缩放 {scale} 下 New 标签两侧应各留 5 逻辑 px：left={left_pad:.2}, right={right_pad:.2}"
        );
        assert!(
            (arrow_cy - badge_cy).abs() <= 1.0,
            "缩放 {scale} 下箭头与标签垂直中心差应 ≤ 1 逻辑 px：arrow={arrow_cy:.2}, badge={badge_cy:.2}"
        );
    }

    app::i18n::apply(None);
    win.hide().unwrap();
}
