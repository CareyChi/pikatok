mod common;

use std::{
    fs,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use app::bridge::main_window::{DailySeriesLoader, QuickRange, RangeRulerState, RulerSpan};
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
    import { MainWindow, MainView, RangePreset, RulerBar, Theme, ThemeMode } from "../ui/main.slint";
    export { MainWindow, MainView, RangePreset, RulerBar, Theme, ThemeMode }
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

    let today = date(2026, 12, 7);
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
    let mut state = RangeRulerState::new(today, &Money::default());
    let mut loader = DailySeriesLoader::new(Some(db.clone()));

    let range = state.window_range();
    let (series, _elapsed) = loader
        .query_sync(|| store::query_daily_series(&read_conn, range))
        .unwrap();
    assert_eq!(series.len(), 2);
    state.apply_series(series);
    assert!(state.summary_text().contains("40.0K"));

    // 验证后台线程查询路径与请求序号匹配
    let (tx, rx) = bounded(1);
    let req_id = loader
        .spawn_background(state.window_range(), move |id, res| {
            let _ = tx.send((id, res));
        })
        .unwrap();
    let (done_id, bg_series) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(done_id, req_id);
    assert_eq!(bg_series.unwrap().len(), 2);

    // 验证跨度缩放与快捷范围联动
    assert!(state.zoom(-1));
    assert_eq!(state.span(), RulerSpan::Days30);
    assert!(!state.select_preset(QuickRange::Today));
    assert!(state.summary_text().contains("28.0K"));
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
    let bars: Vec<RulerBar> = (0..90)
        .map(|i| RulerBar {
            height_ratio: (i as f32) / 90.0,
            selected: i >= 83,
        })
        .collect();
    win.set_ruler_bars(ModelRc::new(VecModel::from(bars)));
    win.set_selection_start_idx(83);
    win.set_selection_end_idx(89);
    win.set_range_summary("12月1日 – 12月7日 · $84.10 · 1.2M".into());

    let views = [
        MainView::Ledger,
        MainView::Pricing,
        MainView::Overview,
        MainView::Ledger,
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
