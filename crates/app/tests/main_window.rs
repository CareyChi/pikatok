mod common;

use std::{
    fs,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use app::bridge::main_window::range_chart::ChartMetric;
use app::bridge::main_window::{
    DailySeriesLoader, RangeRulerState, RangeSeries, range_model::RangeSelection,
};
use app::settings::Money;
use crossbeam_channel::bounded;
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{DuplicatePolicy, FileState, Granularity, ServiceTier, TokenCounts, UsageRecord};
use slint::platform::{
    Platform, PlatformError, WindowAdapter,
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
};
use slint::{ModelRc, VecModel};

slint::slint! {
    #[edition = "1.19"]
    import { MainWindow, MainView, RangeBar, RangePreset, Theme, ThemeMode } from "../ui/main.slint";
    export { MainWindow, MainView, RangeBar, RangePreset, Theme, ThemeMode }
}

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
    state.apply_series(RangeSeries { resolved, points });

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

    // 时间范围只由按钮决定：收窄到“今天”后只剩一根柱
    assert!(state.select(RangeSelection::Today));
    let resolved = RangeSelection::Today
        .resolve(ts_dec7, &TimeZone::UTC, None)
        .unwrap();
    let points = store::query_daily_series(&read_conn, resolved.range, None).unwrap();
    state.apply_series(RangeSeries { resolved, points });
    let today_chart = state.chart();
    assert_eq!(today_chart.bars.len(), 1);
    assert_eq!(today_chart.bars[0].value_text, "28.0K");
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
}
