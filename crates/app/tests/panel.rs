mod common;

use std::{
    cell::Cell,
    collections::BTreeSet,
    fs,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use app::bridge::panel::{
    PANEL_EMPTY_VALUE, PanelController, PanelData, PanelSignal, PanelState, format_count,
    load_panel_data, panel_error_text,
};
use app::rates::ExchangeRates;
use app::settings::{Currency, Money};
use ingest::ScanProgress;
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{DuplicatePolicy, FileState, Granularity, ServiceTier, TokenCounts, UsageRecord};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, ModelRc, VecModel};
use store::{ChangeSignal, CurrencyTotals, PanelSummary};

slint::slint! {
    #[edition = "1.19"]
    import { PanelWindow } from "../ui/panel.slint";
    export { PanelWindow }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("pikatok-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn usd(nano: i64) -> CurrencyTotals {
    CurrencyTotals {
        usd_nano: nano,
        cny_nano: 0,
    }
}

fn data(today_cost: CurrencyTotals, total_requests: u64) -> PanelData {
    PanelData {
        summary: PanelSummary {
            today: date(2026, 12, 7),
            today_requests: 12,
            today_cost,
            hourly_cost: [CurrencyTotals::default(); 24],
            prev_7d_total_cost: CurrencyTotals::default(),
            prev_7d_daily_avg_cost: CurrencyTotals::default(),
            prev_7d_active_days: 0,
        },
        unpriced_count: 3,
        total_requests,
    }
}

fn loaded(data: PanelData) -> PanelState {
    let mut state = PanelState::new(&Money::default());
    state.apply_data(data);
    state
}

fn progress(files_total: u64, files_done: u64, bytes_total: u64, bytes_done: u64) -> ScanProgress {
    let progress = ScanProgress::default();
    progress.files_total.store(files_total, Ordering::Relaxed);
    progress.files_done.store(files_done, Ordering::Relaxed);
    progress.bytes_total.store(bytes_total, Ordering::Relaxed);
    progress.bytes_done.store(bytes_done, Ordering::Relaxed);
    progress
}

#[test]
fn readout_shows_today_cost_and_current_hour() {
    let state = loaded(data(usd(12_480_000_000), 128));

    let frame = state.frame(14);
    assert_eq!(frame.today_value, "$12.48");
    assert_eq!(frame.highlight_hour, 14);
    assert!(frame.error_text.is_empty());
}

fn sample_rates() -> Option<ExchangeRates> {
    Some(
        ExchangeRates::from_usd_rates(
            Timestamp::from_millisecond(1_765_326_600_000).unwrap(),
            &[
                (Currency::Cny, 7_200_000_000),
                (Currency::Eur, 950_000_000),
                (Currency::Jpy, 150_000_000_000),
                (Currency::Gbp, 780_000_000),
                (Currency::Hkd, 7_800_000_000),
                (Currency::Twd, 32_000_000_000),
                (Currency::Krw, 1_400_000_000_000),
                (Currency::Sgd, 1_340_000_000),
            ],
        )
        .unwrap(),
    )
}

#[test]
fn changing_currency_reformats_existing_data_without_reloading() {
    let mut state = loaded(data(
        CurrencyTotals {
            usd_nano: 1_000_000_000,
            cny_nano: 7_200_000_000,
        },
        12,
    ));
    let money = Money {
        display: Currency::Cny,
    };
    state.update_money_settings(&money);
    state.set_rates(sample_rates());
    assert_eq!(state.frame(14).today_value, "¥14.40");
}

#[test]
fn amount_is_a_placeholder_only_when_every_request_today_is_unpriced() {
    let mut input = data(usd(0), 128);
    input.unpriced_count = input.summary.today_requests;
    let frame = loaded(input.clone()).frame(9);
    assert_eq!(frame.today_value, PANEL_EMPTY_VALUE);
    assert_eq!(frame.hourly_ratios.len(), 24);

    // 有一条可计价（金额可以为 0）就显示金额。
    input.unpriced_count -= 1;
    assert_eq!(loaded(input.clone()).frame(9).today_value, "$0.00");

    // 今日没有请求时仍显示 0。
    input.summary.today_requests = 0;
    input.unpriced_count = 0;
    assert_eq!(loaded(input).frame(9).today_value, "$0.00");
}

#[test]
fn multi_currency_totals_are_converted_without_approx_marker() {
    let mut state = loaded(data(
        CurrencyTotals {
            usd_nano: 10_000_000_000,
            cny_nano: 7_200_000_000,
        },
        9,
    ));
    state.set_rates(sample_rates());
    assert_eq!(state.frame(9).today_value, "$11.00");
}

#[test]
fn hourly_bars_scale_against_the_busiest_hour() {
    let mut input = data(usd(5_000_000_000), 5);
    input.summary.hourly_cost[3] = usd(1_000_000_000);
    input.summary.hourly_cost[9] = usd(4_000_000_000);

    let ratios = loaded(input).frame(9).hourly_ratios;
    assert_eq!(ratios.len(), 24);
    assert_eq!((ratios[0], ratios[3], ratios[9]), (0.0, 0.25, 1.0));
}

#[test]
fn hourly_bars_without_rates_keep_original_amounts_instead_of_zero() {
    let mut input = data(usd(0), 5);
    input.summary.hourly_cost[4] = usd(1);
    input.summary.hourly_cost[15] = usd(2);

    let mut state = loaded(input);
    state.update_money_settings(&Money {
        display: Currency::Cny,
    });
    state.set_rates(None);

    for (hour, &ratio) in state.frame(9).hourly_ratios.iter().enumerate() {
        let expected = match hour {
            4 => 0.5,
            15 => 1.0,
            _ => 0.0,
        };
        assert_eq!(ratio, expected, "第 {hour} 小时");
    }
}

#[test]
fn placeholder_when_no_plugin_found_data() {
    let frame = loaded(data(usd(0), 0)).frame(9);
    assert_eq!(frame.today_value, PANEL_EMPTY_VALUE);
    assert!(frame.hourly_ratios.is_empty());
}

#[test]
fn only_the_startup_scan_shows_import_progress() {
    let mut state = loaded(data(usd(1_000_000_000), 12_345));

    state.set_scan(false, &progress(4, 1, 200, 50));
    let frame = state.frame(9);
    assert!(frame.importing);
    assert_eq!(frame.import_ratio, 0.25);
    assert_eq!(frame.imported_requests, "12,345");

    state.set_scan(true, &progress(4, 1, 200, 50));
    assert!(!state.frame(9).importing);
}

#[test]
fn read_failure_keeps_the_last_readout() {
    let mut state = loaded(data(usd(12_480_000_000), 1));
    state.apply_error();

    let frame = state.frame(9);
    assert_eq!(frame.error_text, panel_error_text());
    assert_eq!(frame.today_value, "$12.48");
}

#[test]
fn change_signals_reload_only_when_the_readout_can_change() {
    let today = date(2026, 12, 7);
    let usage = |day| {
        PanelSignal::from_change(&ChangeSignal::Usage {
            plugin_id: "synthetic-plugin".into(),
            days: BTreeSet::from([day]),
        })
        .unwrap()
    };
    let current = usage(today);
    let old = usage(date(2026, 12, 6));
    assert_eq!(
        PanelSignal::from_change(&ChangeSignal::Repriced),
        Some(PanelSignal::Full)
    );
    assert_eq!(
        PanelSignal::from_change(&ChangeSignal::SnapshotsPruned),
        None
    );

    let mut state = loaded(data(usd(1), 1));
    assert!(state.needs_reload(&current, today));
    assert!(!state.needs_reload(&old, today));
    assert!(state.needs_reload(&PanelSignal::Full, today));

    // 导入历史时写入的旧日期会改变已导入请求数。
    state.set_scan(false, &progress(1, 0, 1, 0));
    assert!(state.needs_reload(&old, today));

    // 尚无数据时，任何日期的首批写入都要读出来。
    let empty = loaded(data(usd(0), 0));
    assert!(empty.needs_reload(&old, today));
}

#[test]
fn slow_queries_move_to_background_and_coalesce_requests() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let (notified, notifications) = std::sync::mpsc::channel();
    let mut controller = PanelController::new(&Money::default(), move || {
        let call = counter.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        thread::sleep(Duration::from_millis(30));
        Ok(data(usd(1_000_000_000), call))
    })
    .with_notify(move || notified.send(()).unwrap());
    let frame = |controller: &PanelController| controller.state.frame(0);

    // 首次在调用线程读取。
    controller.reload();
    assert_eq!(frame(&controller).imported_requests, "1");

    // 超过 16 ms 后改走后台：保留旧读数，期间的请求合并成一次。
    controller.reload();
    controller.reload();
    controller.reload();
    assert_eq!(frame(&controller).imported_requests, "1");

    // 每次通知时结果已可取走：第一次回填并发出合并后的查询，第二次回填后者。
    for _ in 0..2 {
        notifications.recv_timeout(Duration::from_secs(5)).unwrap();
        controller.poll();
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(frame(&controller).imported_requests, "3");
}

#[test]
fn loads_panel_data_from_sqlite_and_counts_unpriced_requests() {
    common::init_resources();
    let dir = TempDir::new("u03-panel");
    let db = dir.0.join("pikatok.db");
    let mut write_conn = store::open(&db).unwrap();
    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));

    let ts_today = Timestamp::from_second(1_796_644_800).unwrap(); // 2026-12-07T12:00Z
    let ts_older = Timestamp::from_second(1_796_472_000).unwrap(); // 2026-12-05T12:00Z
    let file = FileState {
        plugin_id: "synthetic-plugin".into(),
        stream_id: "main".into(),
        path: dir.0.join("synthetic.jsonl"),
        file_key: "key-1".into(),
        size: 128,
        mtime: ts_today,
        offset: 128,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: ts_today,
    };
    let record = |dedup, ts| {
        (
            UsageRecord {
                plugin_id: "synthetic-plugin".into(),
                stream_id: "main".into(),
                dedup: [dedup; 32],
                dedup_parts: Vec::new(),
                ts,
                model: "synthetic-model".into(),
                provider: None,
                service_tier: ServiceTier::Standard,
                session: None,
                session_title: None,
                effort: None,
                cwd: None,
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 20_000,
                    cache_read: 0,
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
        )
    };
    store::write_usage(
        &mut write_conn,
        &[record(1, ts_today), record(2, ts_older)],
        store::UsageFile::State(&file),
        &pricer,
        &TimeZone::UTC,
    )
    .unwrap();
    drop(write_conn);

    let loaded = load_panel_data(&db, date(2026, 12, 7), &TimeZone::UTC).unwrap();
    assert_eq!(loaded.total_requests, 2);
    assert_eq!(loaded.summary.today_requests, 1);
    // 合成模型不在价格表里，只计今日的一条未计价。
    assert_eq!(loaded.unpriced_count, 1);
}

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// 离屏平台按线程设置，不创建系统窗口。
fn offscreen_panel() -> (PanelWindow, Rc<MinimalSoftwareWindow>) {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();
    let panel = PanelWindow::new().unwrap();
    panel.set_tab_focus_enabled(true);
    panel.set_today_value("$12.48".into());
    panel.set_hourly_ratios(ModelRc::new(VecModel::from(vec![0.5_f32; 24])));
    panel.show().unwrap();
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    (panel, window)
}

fn press(window: &MinimalSoftwareWindow, key: impl Into<slint::SharedString>) {
    let text = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

#[test]
fn panel_actions_are_reachable_by_keyboard() {
    let (panel, window) = offscreen_panel();
    panel.set_quota_ready(true);
    let log = Rc::new(Cell::new(Vec::<&str>::new()));
    let record = |name: &'static str| {
        let log = Rc::clone(&log);
        move || {
            let mut entries = log.take();
            entries.push(name);
            log.set(entries);
        }
    };
    panel.on_add_account_requested(record("add"));
    panel.on_close_requested(record("close"));

    press(&window, Key::Tab);
    press(&window, Key::Return);
    press(&window, Key::Escape);

    assert_eq!(log.take(), ["add", "close"]);
}

/// 条件元素在渲染时实例化，渲染后读到的高度才包含它们。
fn rendered_height(panel: &PanelWindow, window: &MinimalSoftwareWindow) -> f32 {
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        let mut buffer = vec![slint::Rgb8Pixel::default(); 360 * 560];
        renderer.render(&mut buffer, 360);
    });
    panel.get_panel_height()
}

#[test]
fn panel_height_follows_content() {
    let (panel, window) = offscreen_panel();
    window.set_size(slint::PhysicalSize::new(360, 560));
    let height = || rendered_height(&panel, &window);
    let readout_only = height();
    assert!(
        readout_only > 0.0 && readout_only < 100.0,
        "高度 {readout_only}"
    );

    // 导入进度行与读取失败短语只在出现时占位。
    panel.set_importing(true);
    panel.set_imported_requests("12,345,678".into());
    let importing = height();
    assert!(importing > readout_only, "{importing} <= {readout_only}");
    panel.set_importing(false);
    panel.set_error_text(panel_error_text().into());
    assert!(height() > readout_only);
    panel.set_error_text("".into());
    assert_eq!(height(), readout_only);

    // 放不下的大金额改用小一档字号，面板高度不变。
    panel.set_today_value("$123456789.12".into());
    assert_eq!(height(), readout_only);

    panel.set_quota_ready(true);
    assert!(height() > readout_only);
}

#[test]
fn counts_use_thousand_separators() {
    assert_eq!(format_count(0), "0");
    assert_eq!(format_count(999), "999");
    assert_eq!(format_count(1_234), "1,234");
    assert_eq!(format_count(1_234_567), "1,234,567");
}
