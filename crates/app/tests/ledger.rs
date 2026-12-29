//! U23 汇总与明细表的模块级测试与离屏渲染截图（ui.md §4.2、§4.3、§6）。
//!
//! 环境变量 `PIKATOK_SHOT_DIR`：把各状态的浅色、深色画面写入该目录。

mod common;
mod font_support;

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use app::{
    bridge::{
        Bridge,
        main_window::{
            RangeRulerState,
            ledger::ledger_error_text,
            range_model::RangeSelection,
            ui::{
                ClientBarData, LedgerData, MainWindow, OverviewData, PluginsData, Theme, ThemeMode,
            },
            views::{MainViews, Page, SharedSettings, ViewEnv},
        },
    },
    rates::{ExchangeRates, RatesSnapshot},
    settings::{Currency as SettingsCurrency, Settings},
    usage::{UsageConfig, spawn_usage},
};
use crossbeam_channel::unbounded;
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, ServiceTier, TokenCounts, UsageRecord,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, ModelRc, VecModel,
    platform::{
        EventLoopProxy, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};
use store::ChangeSignal;

// 单独编译表格组件，模拟父级提供上半区与覆盖式延伸（ui.md §4.2）。
mod probe {
    slint::slint! {
        #[edition = "1.19"]
        import { LedgerColumns, LedgerData, LedgerDimension, LedgerRequestItem, LedgerView } from "../ui/views/ledger.slint";
        import { SessionData } from "../ui/views/session.slint";
        import { DetailDrawer } from "../ui/views/request_drawer.slint";
        import { Theme, ThemeMode } from "../ui/theme.slint";
        export { LedgerColumns, LedgerData, LedgerDimension, LedgerRequestItem, SessionData, Theme, ThemeMode }
        export component DrawerProbe inherits Window {
            out property <string> visible-tip: drawer.visible-tip;
            drawer := DetailDrawer {}
        }
        export component CollapseProbe inherits Window {
            in property <float> reveal: 0;
            out property <length> collapsed: view.collapsed;
            out property <length> offset: view.scroll_offset;
            out property <length> upper-height: upper.height;
            out property <length> view-y: view.y;
            out property <LedgerColumns> columns: view.columns;
            out property <length> side: view.side;
            out property <length> dim_group_w: view.dim_group_w;

            upper := Rectangle {
                y: 0px;
                height: 201px;
            }
            view := LedgerView {
                y: 201px - self.collapsed;
                width: 100%;
                height: root.height - self.y;
                collapse_range: 201px;
                reveal: root.reveal;
            }
        }
    }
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

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

type EventQueue = Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>;

struct OffscreenProxy(EventQueue);

impl EventLoopProxy for OffscreenProxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), EventLoopError> {
        self.0
            .lock()
            .map_err(|_| EventLoopError::EventLoopTerminated)?
            .push_back(event);
        Ok(())
    }
}

struct OffscreenPlatform {
    window: Rc<MinimalSoftwareWindow>,
    events: EventQueue,
}

// 截取同一实际查询的不同帧时冻结平台时钟；其余测试继续使用实时时钟。
thread_local! {
    static RENDER_CLOCK: Cell<Option<(Duration, Option<Instant>)>> = const { Cell::new(None) };
    static CLOCK_OFFSET: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}
fn render_time() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    match RENDER_CLOCK.with(Cell::get) {
        Some((base, tick)) => base + tick.map_or(Duration::ZERO, |t| t.elapsed()),
        None => START.get_or_init(Instant::now).elapsed() + CLOCK_OFFSET.with(Cell::get),
    }
}
/// 解除冻结并补齐偏移，防止平台时钟倒退影响 Slint 动画与定时器。
fn unfreeze_render_clock() {
    let Some((base, tick)) = RENDER_CLOCK.with(|c| c.replace(None)) else {
        return;
    };
    let virtual_end = base + tick.map_or(Duration::ZERO, |t| t.elapsed());
    let real_now = render_time();
    if virtual_end > real_now {
        CLOCK_OFFSET.with(|o| o.set(o.get() + (virtual_end - real_now)));
    }
}
impl Platform for OffscreenPlatform {
    fn duration_since_start(&self) -> Duration {
        render_time()
    }
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(OffscreenProxy(Arc::clone(&self.events))))
    }
}

static OFFSCREEN_EVENTS: OnceLock<EventQueue> = OnceLock::new();

fn offscreen_events() -> &'static EventQueue {
    OFFSCREEN_EVENTS.get_or_init(|| Arc::new(Mutex::new(VecDeque::new())))
}

thread_local! {
    static OFFSCREEN_WINDOW: RefCellSlot = const { RefCellSlot::new() };
}

struct RefCellSlot(std::cell::RefCell<Option<Rc<MinimalSoftwareWindow>>>);

impl RefCellSlot {
    const fn new() -> Self {
        Self(std::cell::RefCell::new(None))
    }
}

fn ensure_offscreen_platform() -> Rc<MinimalSoftwareWindow> {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    OFFSCREEN_WINDOW.with(|slot| {
        if let Some(win) = slot.0.borrow().as_ref() {
            return Rc::clone(win);
        }
        font_support::install();
        let win = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        win.set_size(LogicalSize::new(1160.0, 640.0));
        let events = Arc::clone(offscreen_events());
        INSTALLED.get_or_init(|| {
            slint::platform::set_platform(Box::new(OffscreenPlatform {
                window: Rc::clone(&win),
                events,
            }))
            .expect("安装离屏软件渲染平台");
        });
        *slot.0.borrow_mut() = Some(Rc::clone(&win));
        win
    })
}

fn drain_offscreen_events() {
    let pending: Vec<_> = offscreen_events().lock().unwrap().drain(..).collect();
    for event in pending {
        event();
    }
}

#[track_caller]
fn pump_until(mut predicate: impl FnMut() -> bool, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        drain_offscreen_events();
        slint::platform::update_timers_and_animations();
        if predicate() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    drain_offscreen_events();
    slint::platform::update_timers_and_animations();
    assert!(predicate(), "等待异步界面更新超时");
}

fn render_png(win: &Rc<MinimalSoftwareWindow>, path: &Path) {
    let (width, height, buffer) = render_frame(win);
    write_png(&buffer, width, height, path);
}

fn render_frame(win: &Rc<MinimalSoftwareWindow>) -> (usize, usize, Vec<PremultipliedRgbaColor>) {
    let size = win.size();
    let width = size.width as usize;
    let height = size.height as usize;
    let mut buffer = vec![PremultipliedRgbaColor::default(); width * height];
    for _ in 0..2 {
        slint::platform::update_timers_and_animations();
        win.request_redraw();
        win.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, width);
        });
    }
    (width, height, buffer)
}

fn write_png(buffer: &[PremultipliedRgbaColor], width: usize, height: usize, path: &Path) {
    let mut rgb = Vec::with_capacity(width * height * 3);
    for px in buffer {
        rgb.extend_from_slice(&[px.red, px.green, px.blue]);
    }
    let png = encode_png(width as u32, height as u32, &rgb);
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
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 16);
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

fn write_test_price_override(data_dir: &Path) {
    let table = r#"
{"models": [
  {
   "id": "example-sonnet-4",
   "name": "Example Sonnet 4",
   "provider": "example",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["example-sonnet-4", "example-sonnet-4-very-long-model-identifier-for-elide-test"],
   "source_url": "https://example.com/pricing",
   "checked": "2026-12-07",
   "prices": [
    {"from": "2025-01-01", "service_tier": "standard", "prompt_max": 200000, "input": "3.00", "output": "15.00", "cache_read": "0.30", "cache_write_5m": "3.75", "cache_write_1h": "6.00"},
    {"from": "2025-01-01", "service_tier": "standard", "input": "6.00", "output": "22.50", "cache_read": "0.60", "cache_write_5m": "7.50", "cache_write_1h": "12.00"}
   ]
  }
]}
"#;
    fs::write(data_dir.join(pricing::OVERRIDES_FILE), table).unwrap();
}

/// 覆盖种子数据的固定范围，结果不随运行日期变化。
fn seed_range() -> RangeSelection {
    RangeSelection::Custom {
        start: date(2026, 12, 1).at(0, 0, 0, 0),
        end: Some(date(2026, 12, 8).at(0, 0, 0, 0)),
    }
}

/// 种子数据的基准时刻：本地 2026-12-07 14:30。
fn base_ts() -> Timestamp {
    date(2026, 12, 7)
        .at(14, 30, 0, 0)
        .to_zoned(TimeZone::system())
        .unwrap()
        .timestamp()
}

/// 相对基准时刻 `offset` 秒的虚构请求。
fn record(
    id: u32,
    offset: i64,
    model: &str,
    cwd: Option<&str>,
    [input, cache_read, cache_write_5m, output]: [u64; 4],
) -> UsageRecord {
    let mut dedup = [0u8; 32];
    dedup[..4].copy_from_slice(&id.to_be_bytes());
    UsageRecord {
        plugin_id: "example-alpha".into(),
        stream_id: "main".into(),
        dedup,
        dedup_parts: Vec::new(),
        ts: Timestamp::from_second(base_ts().as_second() + offset).unwrap(),
        model: model.into(),
        provider: Some("example".into()),
        service_tier: ServiceTier::Standard,
        session: Some("sess-alpha-01".into()),
        session_title: None,
        effort: None,
        cwd: cwd.map(str::to_owned),
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input,
            cache_read,
            cache_write_5m,
            cache_write_1h: 0,
            output,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

fn write_records(db_path: &Path, data_dir: &Path, records: Vec<UsageRecord>) {
    let mut conn = store::open(db_path).unwrap();
    let tz = TimeZone::system();
    let overrides = pricing::load_overrides(data_dir.join(pricing::OVERRIDES_FILE))
        .unwrap()
        .unwrap();
    let merged = pricing::merge_overrides(app::resources::builtin_prices(), &overrides).unwrap();
    let pricer = pricing::make_pricer(Arc::new(merged));
    let mut files = BTreeMap::<_, Vec<_>>::new();
    for record in records {
        files
            .entry((record.plugin_id.clone(), record.stream_id.clone()))
            .or_default()
            .push((record, DuplicatePolicy::Ignore));
    }
    for ((plugin_id, stream_id), batch) in files {
        let name = plugin_id.strip_prefix("example-").unwrap_or(&plugin_id);
        let stem = if stream_id == "main" {
            name.to_owned()
        } else {
            format!("{name}-{stream_id}")
        };
        let file = FileState {
            plugin_id,
            stream_id,
            path: data_dir.join(format!("{stem}.jsonl")),
            file_key: format!("{stem}-1"),
            size: 1024,
            mtime: base_ts(),
            offset: 1024,
            cursor: None,
            context: Default::default(),
            bad_records: 0,
            last_error: None,
            inapplicable: false,
            read_at: base_ts(),
        };
        store::write_usage(
            &mut conn,
            &batch,
            store::UsageFile::State(&file),
            &pricer,
            &tz,
        )
        .unwrap();
    }
}

/// 215 条请求：`Example Sonnet 4` 214 条（两个日志原名）、未定价模型 1 条。
fn seed_ledger_db(db_path: &Path, data_dir: &Path) {
    let mut conn = store::open(db_path).unwrap();
    store::rebuild_rollup(&mut conn, None, &TimeZone::system()).unwrap();
    drop(conn);

    let team_a = Some("/workspace/team-a/service-core");
    // 高档位 + 自报费用对照
    let mut high_tier = record(
        1,
        0,
        "example-sonnet-4",
        team_a,
        [1_200, 230_000, 7_212, 2_000],
    );
    high_tier.reported_cost = Some(Money {
        nano: 240_000_000,
        currency: Currency::Usd,
    });
    let mut records = vec![
        high_tier,
        record(
            2,
            -120,
            "example-unknown-preview-202612",
            team_a,
            [4_500, 12_000, 0, 1_300],
        ),
        // 长模型名 + 同名不同上级目录项目 + 大数值
        record(
            3,
            -900,
            "example-sonnet-4-very-long-model-identifier-for-elide-test",
            Some("/workspace/team-b/service-core"),
            [12_345_678, 98_765_432, 0, 654_321],
        ),
        // 超长项目名
        record(
            4,
            -3_600,
            "example-sonnet-4",
            Some(
                "/workspace/example-organization/super-long-project-repository-name-for-truncation",
            ),
            [8_400, 42_000, 3_100, 1_850],
        ),
        // 没有工作目录
        record(5, -60, "example-sonnet-4", None, [1_000, 0, 0, 100]),
    ];
    records.extend((0u32..210).map(|i| {
        record(
            100 + i,
            -4_000 - i64::from(i) * 10,
            "example-sonnet-4",
            team_a,
            [1_000 + u64::from(i), 5_000, 0, 500],
        )
    }));
    write_records(db_path, data_dir, records);
}

fn names(data: &LedgerData) -> Vec<String> {
    data.get_requests()
        .iter()
        .map(|row| row.name_text.to_string())
        .collect()
}

fn wait_rows(data: &LedgerData, count: usize) {
    pump_until(
        || {
            !data.get_loading()
                && !data.get_revealing()
                && !data.get_loading_more()
                && data.get_requests().row_count() == count
        },
        Duration::from_secs(5),
    );
}

/// 等窗口显示时概览、客户端按钮与插件列表发起的后台读取结束。
/// 这些读取各开一条 `pikatok.db` 的只读连接，Windows 上连接未关时该文件不能移动；
/// 读取结果回到界面线程时连接已关闭。
fn wait_view_reads_settled(window: &MainWindow) {
    let overview = window.global::<OverviewData>();
    let client_bar = window.global::<ClientBarData>();
    let plugins = window.global::<PluginsData>();
    let unsettled = || {
        let mut names = Vec::new();
        if !(overview.get_loaded() || overview.get_failed()) {
            names.push("概览读数");
        }
        if !(overview.get_quota_loaded() || overview.get_quota_failed()) {
            names.push("概览订阅额度");
        }
        if client_bar.get_items().row_count() == 0 {
            names.push("客户端按钮");
        }
        if plugins.get_loading() {
            names.push("插件列表");
        }
        names
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        drain_offscreen_events();
        slint::platform::update_timers_and_animations();
        let names = unsettled();
        if names.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "后台读取未在 5 秒内结束，只读连接可能仍占用数据库：{names:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 查询在途时维持上一次的快照；从未成功读取时才显示加载提示。
fn assert_loading_before_results(data: &LedgerData, prior_rows: usize) {
    assert!(data.get_loading());
    assert_eq!(data.get_requests().row_count(), prior_rows);
    assert_eq!(data.get_has_snapshot(), prior_rows > 0);
    assert!(data.get_error_text().is_empty());
}

/// 重置离屏平台与线程局部时钟，避免前一段的队列事件、缩放比例或冻结时钟影响后一段。
fn reset_offscreen_state(sw_win: &Rc<MinimalSoftwareWindow>) {
    unfreeze_render_clock();
    offscreen_events().lock().unwrap().clear();
    sw_win.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    sw_win.set_size(LogicalSize::new(1160.0, 640.0));
}

#[test]
fn ledger_view_end_to_end_and_offscreen_screenshots() {
    common::init_resources();
    let sw_win = ensure_offscreen_platform();
    let shots = std::env::var_os("PIKATOK_MOTION_SHOTS")
        .map(PathBuf::from)
        .and_then(|p| p.parent().map(|dir| dir.join("ledger")))
        .or_else(|| std::env::var_os("PIKATOK_SHOT_DIR").map(PathBuf::from));
    println!("[ledger] start: ledger_view_end_to_end_and_offscreen_screenshots");
    verify_summary_and_details(&sw_win, shots.as_deref());
    verify_drawer_elided_hover(&sw_win);
    reset_offscreen_state(&sw_win);
    verify_request_price_navigation();
    verify_request_dimension(&sw_win, shots.as_deref());
    verify_load_more_failure_preserves_rows();
    verify_error_state_when_database_missing();
    verify_session_dimension(&sw_win, shots.as_deref());
    verify_scroll_collapse(&sw_win, shots.as_deref());
    let new_scenarios = Instant::now();
    println!("[ledger] start: verify_reload_keeps_position");
    reset_offscreen_state(&sw_win);
    verify_reload_keeps_position(&sw_win);
    println!(
        "[ledger] reload_keeps_position: {:?}",
        new_scenarios.elapsed()
    );
    println!("[ledger] start: verify_plugin_columns_and_right_close");
    reset_offscreen_state(&sw_win);
    verify_plugin_columns_and_right_close(&sw_win);
    println!(
        "[ledger] reload/columns/right-close total: {:?}",
        new_scenarios.elapsed()
    );
    println!("[ledger] start: verify_resume_overview_position");
    reset_offscreen_state(&sw_win);
    verify_resume_overview_position(&sw_win);
    println!("[ledger] start: effort_column_content_dimensions_and_screenshots");
    reset_offscreen_state(&sw_win);
    effort_column_content_dimensions_and_screenshots(&sw_win);
    println!("[ledger] start: speed_and_first_token_column_and_drawer");
    reset_offscreen_state(&sw_win);
    speed_and_first_token_column_and_drawer(&sw_win, shots.as_deref());
    println!("[ledger] start: verify_columns_alignment_transitions_and_sidebar");
    reset_offscreen_state(&sw_win);
    verify_columns_alignment_transitions_and_sidebar(&sw_win);
}

/// 在实际抽屉客户端名上发送指针事件，覆盖等待、原文、请求切换及未省略的短值。
fn verify_drawer_elided_hover(sw: &Rc<MinimalSoftwareWindow>) {
    reset_offscreen_state(sw);
    let window = probe::DrawerProbe::new().unwrap();
    let data = window.global::<probe::LedgerData>();
    let mut detail = data.get_detail();
    let full_name = "example-client-".repeat(18);
    detail.plugin_name = full_name.as_str().into();
    data.set_detail(detail.clone());
    data.set_selected_request_id(1);
    data.set_drawer_open(true);
    window.show().unwrap();
    sw.set_size(LogicalSize::new(360.0, 460.0));
    settle(sw);
    let mut now = render_time();
    let hover = |x, y| {
        window.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
    };
    hover(48.0, 55.0);
    advance_ledger_probe(sw, &mut now, 70);
    assert!(window.get_visible_tip().is_empty());
    advance_ledger_probe(sw, &mut now, 60);
    assert_eq!(window.get_visible_tip().as_str(), full_name);

    data.set_selected_request_id(2);
    detail.plugin_name = "短".into();
    data.set_detail(detail);
    hover(2.0, 2.0);
    advance_ledger_probe(sw, &mut now, 8);
    hover(48.0, 55.0);
    advance_ledger_probe(sw, &mut now, 160);
    assert!(window.get_visible_tip().is_empty(), "未省略的短值没有提示");
    window.hide().unwrap();
    unfreeze_render_clock();
}

fn verify_summary_and_details(sw_win: &Rc<MinimalSoftwareWindow>, shots: Option<&Path>) {
    let dir = TempDir::new("u23-ledger");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path());

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    window.show().unwrap();
    views.window_shown();
    assert_eq!(views.page(), Some(Page::Overview));

    // 1. 模型维度汇总：不同日志 id 分开，按实际消耗降序，全未计价组显示 —
    let data = window.global::<LedgerData>();
    wait_rows(&data, 3);
    assert_eq!(
        names(&data),
        [
            "example-sonnet-4-very-long-model-identifier-for-elide-test",
            "example-sonnet-4",
            "example-unknown-preview-202612"
        ]
    );
    let sonnet = data.get_requests().row_data(1).unwrap();
    assert_eq!(sonnet.date_text.as_str(), "12-07 14:30");
    assert_eq!(sonnet.cost_text.as_str(), "$2.91");
    assert_eq!(sonnet.input_text.as_str(), "242.55K");
    let unknown = data.get_requests().row_data(2).unwrap();
    assert_eq!(unknown.cost_text.as_str(), "—");
    assert_eq!(data.get_unpriced_count().as_str(), "1");
    shoot(&window, sw_win, shots, "ledger-groups-model");

    // 价格覆盖变更后即使没有重算信号，也只在下次查询重读元信息。
    let file = dir.path().join(pricing::OVERRIDES_FILE);
    let original = fs::read_to_string(&file).unwrap();
    views.window_hidden();
    fs::write(
        &file,
        original.replace("Example Sonnet 4", "Example Revised"),
    )
    .unwrap();
    views.invalidate_ledger_metadata();
    assert_eq!(names(&data)[1], "example-sonnet-4");
    views.window_shown();
    pump_until(
        || !data.get_loading() && names(&data).get(1).is_some_and(|s| s == "example-sonnet-4"),
        Duration::from_secs(5),
    );
    wait_rows(&data, 3);
    assert_eq!(names(&data)[1], "example-sonnet-4");

    // 设置页读完语言插件也应标脏，不依赖用户切换语言。
    fs::write(file, original).unwrap();
    window.set_settings_open(true);
    window.invoke_settings_toggled(true);
    let appearance = window.global::<app::bridge::main_window::ui::AppearanceData>();
    pump_until(
        || appearance.get_language_options().row_count() > 1,
        Duration::from_secs(10),
    );
    window.set_settings_open(false);
    window.invoke_settings_toggled(false);
    pump_until(
        || !data.get_loading() && names(&data).get(1).is_some_and(|s| s == "example-sonnet-4"),
        Duration::from_secs(5),
    );
    wait_rows(&data, 3);
    assert_eq!(names(&data)[1], "example-sonnet-4");

    // 2. 展开：汇总行、200 条明细、加载行、下一个汇总行
    data.invoke_group_toggled(sonnet.group_key.clone());
    wait_rows(&data, 204);
    assert!(data.get_has_more());
    assert_eq!(data.get_load_more_row(), 202);
    let first = data.get_requests().row_data(2).unwrap();
    assert_eq!(first.row_kind, 1);
    assert_eq!(first.date_text.as_str(), "12-07 14:30");
    assert_eq!(first.name_text.as_str(), "example-sonnet-4");
    assert_eq!(first.cost_text.as_str(), "$0.24");
    assert_eq!(first.cache_write_text.as_str(), "7,212");
    shoot(&window, sw_win, shots, "ledger-expanded");

    // 3. 详情抽屉：日期、档位、算式与自报费用
    data.invoke_request_selected(first.row_id);
    assert!(data.get_drawer_open());
    let detail = data.get_detail();
    assert_eq!(detail.date_text.as_str(), "12-07 14:30");
    assert_eq!(detail.tier_text.as_str(), "第 2 档");
    assert_eq!(detail.model_text.as_str(), "example-sonnet-4");
    assert_eq!(detail.price_model_text.as_str(), "");
    assert!(detail.has_reported_cost);
    assert_eq!(detail.reported_cost_text.as_str(), "$0.240000");
    assert_eq!(detail.total_text.as_str(), "$0.244290");
    // 展示币种与价格表币种相同：不出现折合行（ui.md §4.3）
    assert_eq!(detail.converted_line.as_str(), "");
    assert_eq!(
        detail.tier_line.as_str(),
        "238,412 > 200,000 → 整单按第 2 档计价"
    );
    assert_eq!(data.get_formula_lines().row_count(), 4);
    shoot(&window, sw_win, shots, "ledger-drawer-priced");

    // 展示币种与账单币种不同且汇率已知：抽屉显示折算金额与汇率文字（ui.md §4.3）
    {
        struct RatesGuard(RatesSnapshot);
        impl Drop for RatesGuard {
            fn drop(&mut self) {
                app::rates::set_current_snapshot(self.0);
            }
        }
        let rates_guard = RatesGuard(app::rates::current_snapshot());
        let rates = ExchangeRates::from_usd_rates(
            base_ts(),
            &[
                (SettingsCurrency::Cny, 7_000_000_000),
                (SettingsCurrency::Eur, 950_000_000),
                (SettingsCurrency::Jpy, 150_000_000_000),
                (SettingsCurrency::Gbp, 780_000_000),
                (SettingsCurrency::Hkd, 7_800_000_000),
                (SettingsCurrency::Twd, 32_000_000_000),
                (SettingsCurrency::Krw, 1_400_000_000_000),
                (SettingsCurrency::Sgd, 1_340_000_000),
            ],
        )
        .unwrap();
        app::rates::set_current_snapshot(RatesSnapshot {
            rates: Some(rates),
            last_failed: false,
        });
        settings
            .update(|s| s.money.display = SettingsCurrency::Cny)
            .unwrap();
        let converted = data.get_detail().converted_line;
        assert!(!converted.is_empty());
        assert!(
            converted.contains("¥1.710030"),
            "折合行应包含折算金额：{converted}"
        );
        assert!(
            converted.contains("1 USD = 7.00 CNY"),
            "折合行应包含汇率文字：{converted}"
        );
        // 先恢复汇率快照，再改回展示币种
        drop(rates_guard);
        settings
            .update(|s| s.money.display = SettingsCurrency::Usd)
            .unwrap();
        assert_eq!(data.get_detail().converted_line.as_str(), "");
    }

    // 再次点击已选中且抽屉打开的明细行：收起并清除选中；再点可重新打开
    data.invoke_request_selected(first.row_id);
    assert!(!data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), -1);
    data.invoke_request_selected(first.row_id);
    assert!(data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), first.row_id);

    // 4. 数据变更原地刷新：保留展开组与抽屉，表格不复位
    let position = (data.get_list_collapsed(), data.get_list_offset());
    write_records(
        &db_path,
        dir.path(),
        vec![record(
            6,
            60,
            "example-sonnet-4",
            Some("/workspace/team-a/service-core"),
            [1_000, 0, 0, 100],
        )],
    );
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(
        || {
            !data.get_loading_more()
                && data
                    .get_requests()
                    .row_data(2)
                    .is_some_and(|row| row.date_text.as_str() == "12-07 14:31")
        },
        Duration::from_secs(5),
    );
    assert_eq!(data.get_requests().row_count(), 204);
    assert!(data.get_requests().row_data(1).unwrap().expanded);
    assert!(data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), first.row_id);
    assert_eq!(
        (data.get_list_collapsed(), data.get_list_offset()),
        position
    );

    // 5. 键盘移动选中与 Esc
    data.invoke_step_selected_row(1);
    assert_eq!(data.get_detail().date_text.as_str(), "12-07 14:29");
    assert!(data.invoke_handle_escape());
    assert!(!data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), -1);
    assert!(!data.invoke_handle_escape());

    // 6. 键集分页取下一页
    data.invoke_load_more_requested();
    wait_rows(&data, 217);
    assert!(!data.get_has_more());
    assert_eq!(data.get_load_more_row(), -1);

    // 7. 同时只展开一组；未计价明细显示状态短语
    data.invoke_group_toggled(unknown.group_key.clone());
    wait_rows(&data, 4);
    assert!(!data.get_requests().row_data(1).unwrap().expanded);
    let unpriced = data.get_requests().row_data(3).unwrap();
    assert_eq!(unpriced.cost_text.as_str(), "未定价");
    assert!(unpriced.unpriced);
    data.invoke_request_selected(unpriced.row_id);
    assert!(!data.get_detail().is_priced);
    assert!(data.get_detail().can_add_price);
    shoot(&window, sw_win, shots, "ledger-drawer-unpriced");

    // 再点收起
    data.invoke_group_toggled(unknown.group_key);
    assert_eq!(data.get_requests().row_count(), 3);
    assert!(!data.get_drawer_open());

    // 8. 项目维度：展开并滚动收起后切维度，切换瞬间进入加载态，结果返回前不显示“无记录”
    data.invoke_group_toggled(sonnet.group_key.clone());
    wait_rows(&data, 204);
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, 500.0),
            delta_x: 0.0,
            delta_y: -300.0,
        });
    settle(sw_win);
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Project);
    assert_loading_before_results(&data, 204);
    shoot(&window, sw_win, shots, "ledger-project-loading-scrolled");
    wait_rows(&data, 4);

    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Model);
    assert_loading_before_results(&data, 4);
    wait_rows(&data, 3);

    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Project);
    assert_loading_before_results(&data, 3);
    shoot(&window, sw_win, shots, "ledger-project-loading");
    wait_rows(&data, 4);
    assert_eq!(
        names(&data),
        [
            "team-b/service-core",
            "team-a/service-core",
            "super-long-project-repository-name-for-truncation",
            "未知项目",
        ]
    );
    data.invoke_group_toggled(data.get_requests().row_data(3).unwrap().group_key);
    wait_rows(&data, 5);
    shoot(&window, sw_win, shots, "ledger-groups-project");

    // 9. 状态切换：“查看”未计价在概览内生效
    use app::bridge::main_window::ui::LedgerStatusFilter;
    data.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
    assert_loading_before_results(&data, 5);
    pump_until(
        || data.get_status_filter() == LedgerStatusFilter::Unpriced,
        Duration::from_secs(5),
    );
    wait_rows(&data, 1);
    // 同名项目不在当前列表时只显示末级目录名
    assert_eq!(names(&data), ["service-core"]);
    assert_eq!(
        data.get_requests().row_data(0).unwrap().cost_text.as_str(),
        "—"
    );
    shoot(&window, sw_win, shots, "ledger-unpriced");

    data.invoke_status_filter_changed(LedgerStatusFilter::All);
    wait_rows(&data, 4);
    data.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
    wait_rows(&data, 1);

    // 10. 未计价详情“为该模型添加价格”跳到价格视图
    data.invoke_group_toggled(data.get_requests().row_data(0).unwrap().group_key);
    wait_rows(&data, 2);
    data.invoke_request_selected(data.get_requests().row_data(1).unwrap().row_id);
    data.invoke_add_price_for_selected();
    pump_until(
        || views.page() == Some(Page::Pricing),
        Duration::from_secs(5),
    );

    // 从账本到达未定价行后，切换模型再提交旧选择器，不应产生落盘任务。
    let prices = window.global::<app::bridge::main_window::ui::PricingData>();
    pump_until(|| prices.get_editing(), Duration::from_secs(5));
    prices.invoke_cancel_edit();
    prices.invoke_select_unpriced(0);
    prices.invoke_follow_start();
    assert_eq!(
        prices.get_follow_source().as_str(),
        "example-unknown-preview-202612"
    );
    prices.invoke_follow_select(0);
    assert!(prices.get_follow_can_save());
    assert_eq!(prices.get_follow_selected_index(), 0);
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    let before = fs::read(&path).unwrap();
    prices.invoke_select_model(0);
    assert!(!prices.get_follow_open());
    assert!(prices.get_follow_source().is_empty());
    assert_eq!(prices.get_follow_selected_index(), -1);
    prices.invoke_follow_confirm();
    assert!(!prices.get_saving());

    views.window_hidden();
    drop(views);
    assert_eq!(fs::read(path).unwrap(), before);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// 用同一原名的两条真实入账记录区分历史入账与按请求时刻映射；未知原名才新建。
fn verify_request_price_navigation() {
    use app::bridge::main_window::ui::{LedgerDimension, MainView, PricingData};

    let dir = TempDir::new("ledger-price-navigation");
    let db_path = dir.path().join("pikatok.db");
    let path = dir.path().join(pricing::OVERRIDES_FILE);
    write_test_price_override(dir.path());
    let base = pricing::load_overrides(&path).unwrap().unwrap();
    let mut old = base.clone();
    old.models[0].matches.push("nav-internal".into());
    pricing::save_overrides(&path, &old).unwrap();
    let mut no_tier = record(2, 60, "nav-internal", None, [100, 0, 0, 10]);
    no_tier.service_tier = ServiceTier::Priority;
    write_records(
        &db_path,
        dir.path(),
        vec![
            record(1, 120, "nav-internal", None, [100, 0, 0, 10]),
            no_tier,
            record(3, 0, "navigation-unknown", None, [100, 0, 0, 10]),
        ],
    );
    // 打开时旧入账项仍在，但原名现在只能通过对应插件在请求时刻的映射解析。
    let mut current = base;
    let mut actual = current.models[0].clone();
    actual.id = "nav-actual".into();
    actual.matches = vec![actual.id.clone()];
    actual.name = "Navigation Actual".into();
    current.models.push(actual);
    pricing::save_overrides(&path, &current).unwrap();
    install_agent_plugins_with_rules(
        &db_path,
        dir.path(),
        &["example-alpha"],
        r#"
[[pricing.model_map]]
name = "nav-internal"
model = "nav-actual"
[[pricing.model_map]]
name = "nav-internal"
model = "example-sonnet-4"
from = "2026-12-09"
"#,
    );

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    window.show().unwrap();
    views.window_shown();
    let ledger = window.global::<LedgerData>();
    let prices = window.global::<PricingData>();
    ledger.invoke_dimension_changed(LedgerDimension::Request);
    for (idx, target) in [Some("example-sonnet-4"), Some("nav-actual"), None]
        .into_iter()
        .enumerate()
    {
        wait_rows(&ledger, 3);
        let row = ledger.get_requests().row_data(idx).unwrap();
        ledger.invoke_request_selected(row.row_id);
        assert_eq!(ledger.get_detail().is_priced, idx == 0);
        assert_eq!(
            ledger.get_detail().model_text.as_str(),
            if idx == 2 {
                "navigation-unknown"
            } else {
                "nav-internal"
            }
        );
        ledger.invoke_add_price_for_selected();
        pump_until(
            || {
                views.page() == Some(Page::Pricing)
                    && match target {
                        Some(id) => {
                            prices.get_has_selected_model()
                                && prices
                                    .get_models()
                                    .iter()
                                    .any(|m| m.selected && m.id.as_str() == id)
                        }
                        None => {
                            prices.get_editing()
                                && prices.get_edit_is_new()
                                && prices.get_edit_id() == "navigation-unknown"
                        }
                    }
            },
            Duration::from_secs(5),
        );
        if target.is_some() {
            assert!(!prices.get_editing());
            window.invoke_switch_view(MainView::Overview);
        }
    }
    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

fn shoot(window: &MainWindow, sw: &Rc<MinimalSoftwareWindow>, dir: Option<&Path>, name: &str) {
    let Some(dir) = dir else {
        return;
    };
    let theme = window.global::<Theme>();
    let original_mode = theme.get_mode();
    let original_motion = theme.get_reduce_motion();
    let size = sw.size();
    let original_scale = window.window().scale_factor();
    let motion = std::env::var_os("PIKATOK_MOTION_SHOTS").is_some();
    let scales: &[f32] = if motion && !name.contains("loading") {
        &[1., 1.5, 1.75]
    } else {
        &[1.]
    };
    let base = render_time();
    RENDER_CLOCK.with(|c| c.set(Some((base, None))));
    // 同一新增行只触发一次，推进真实动效到已显现、红底仍保持的时刻；
    // 所有主题和 DPI 固定在同一帧，不让 PNG 编码耗时消耗动画。
    if name == "ledger-new-kmb" {
        render_frame(sw);
        for dt in (8..=224).step_by(8) {
            RENDER_CLOCK.with(|c| c.set(Some((base + Duration::from_millis(dt), None))));
            slint::platform::update_timers_and_animations();
        }
    }
    // 冻结时间保证同一行状态可复现；静帧切主题时禁止背景从上一主题颜色缓动。
    // 扫描的 row_new 已经显现且保持，不属于这里的悬停/主题过渡。
    theme.set_reduce_motion(true);
    for (mode, suffix) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
        theme.set_mode(mode);
        render_frame(sw);
        let settle = render_time() + Duration::from_millis(125);
        RENDER_CLOCK.with(|c| c.set(Some((settle, None))));
        slint::platform::update_timers_and_animations();
        for &scale in scales {
            window
                .window()
                .dispatch_event(WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
            sw.set_size(slint::PhysicalSize::new(
                (size.width as f32 / original_scale * scale).round() as u32,
                (size.height as f32 / original_scale * scale).round() as u32,
            ));
            let dpi = if motion {
                format!("-{}", (scale * 100.) as u32)
            } else {
                String::new()
            };
            render_png(sw, &dir.join(format!("{name}-{suffix}{dpi}.png")));
        }
    }
    theme.set_mode(original_mode);
    theme.set_reduce_motion(original_motion);
    window
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: original_scale,
        });
    sw.set_size(size);
    let current = render_time();
    RENDER_CLOCK.with(|c| c.set(Some((current, Some(Instant::now())))));
}

/// 翻页加载失败只把哨兵行置为失败态，不写全局错误，保留已加载明细与展开态，点击可重试。
fn verify_load_more_failure_preserves_rows() {
    let dir = TempDir::new("u23-ledger-page-err");
    let usage_db = dir.path().join("usage.db");
    drop(store::open(&usage_db).unwrap());
    let db_path = dir.path().join("pikatok.db");
    let moved_db = dir.path().join("pikatok.db.away");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path());

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: usage_db,
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();

    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    window.show().unwrap();
    views.window_shown();

    let data = window.global::<LedgerData>();
    wait_rows(&data, 3);
    let sonnet = data.get_requests().row_data(1).unwrap();
    data.invoke_group_toggled(sonnet.group_key);
    wait_rows(&data, 204);
    assert!(data.get_has_more());
    assert!(!data.get_load_more_failed());
    assert_eq!(data.get_load_more_row(), 202);

    // 移走数据库，触发下一页加载失败；先等其他视图的只读连接关闭
    wait_view_reads_settled(&window);
    fs::rename(&db_path, &moved_db).unwrap();
    data.invoke_load_more_requested();
    pump_until(
        || !data.get_loading_more() && data.get_load_more_failed(),
        Duration::from_secs(5),
    );
    assert!(data.get_error_text().is_empty());
    assert_eq!(data.get_requests().row_count(), 204);
    assert!(data.get_requests().row_data(1).unwrap().expanded);
    assert!(data.get_has_more());
    assert_eq!(data.get_load_more_row(), 202);

    // 放回数据库，重试加载下一页成功
    fs::rename(&moved_db, &db_path).unwrap();
    data.invoke_load_more_requested();
    wait_rows(&data, 216);
    assert!(!data.get_load_more_failed());
    assert!(!data.get_has_more());
    assert_eq!(data.get_load_more_row(), -1);
    assert!(data.get_error_text().is_empty());

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// “请求”维度：每次请求一行、按时间从新到旧、分页加载、点行开抽屉；扫描新增行带新增标记（ui.md §4.3）。
fn capture_switch_frames(win: &MainWindow, sw: &Rc<MinimalSoftwareWindow>) {
    use app::bridge::main_window::ui::LedgerDimension;
    let data = win.global::<LedgerData>();
    let dir = std::env::var_os("PIKATOK_MOTION_SHOTS").map(PathBuf::from);
    let configs: &[(f32, ThemeMode, &str)] = if dir.is_some() {
        &[
            (1., ThemeMode::Light, "light"),
            (1.5, ThemeMode::Light, "light"),
            (1.75, ThemeMode::Light, "light"),
            (1., ThemeMode::Dark, "dark"),
            (1.5, ThemeMode::Dark, "dark"),
            (1.75, ThemeMode::Dark, "dark"),
        ]
    } else {
        &[(1., ThemeMode::Light, "light")]
    };
    let original_size = sw.size();
    for &(scale, mode, tag) in configs {
        win.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        sw.set_size(slint::PhysicalSize::new(
            (1160. * scale) as u32,
            (720. * scale) as u32,
        ));
        win.global::<Theme>().set_mode(mode);
        settle(sw);
        let before = names(&data);
        let base = render_time();
        RENDER_CLOCK.with(|v| v.set(Some((base, None))));
        data.invoke_dimension_changed(LedgerDimension::Request);
        assert_eq!(names(&data), before, "查询在途时不清空或替换现有画面");
        pump_until(|| !data.get_loading(), Duration::from_secs(5));
        assert!(data.get_revealing(), "已读取首批，视口其余数据等待下一拍");
        assert!(data.get_requests().row_data(0).unwrap().highlighted);
        assert_eq!(
            data.get_wave_final_rows(),
            201,
            "首行更新时已发布整页及加载行"
        );
        assert_eq!(
            data.get_requests().row_data(1).unwrap().name_text.as_str(),
            before[1]
        );
        if let Some(dir) = &dir {
            fs::create_dir_all(dir).unwrap();
            let mut elapsed = 0;
            for ms in [28, 86, 231, 760] {
                while elapsed < ms {
                    elapsed = (elapsed + 8).min(ms);
                    RENDER_CLOCK
                        .with(|v| v.set(Some((base + Duration::from_millis(elapsed), None))));
                    slint::platform::update_timers_and_animations();
                }
                let (width, _, pixels) = render_frame(sw);
                let (x, y, w, h) = (
                    0,
                    (400. * scale) as usize,
                    (940. * scale) as usize,
                    (230. * scale) as usize,
                );
                let crop: Vec<_> = (y..y + h)
                    .flat_map(|row| pixels[row * width + x..row * width + x + w].iter().copied())
                    .collect();
                write_png(
                    &crop,
                    w,
                    h,
                    &dir.join(format!(
                        "U73-switch-{tag}-{}-{ms:03}ms.png",
                        (scale * 100.) as u32
                    )),
                );
            }
        }
        // 再次切换会取消全部尚未提交的旧行与底色定时器。
        data.invoke_dimension_changed(LedgerDimension::Model);
        let resume = render_time();
        RENDER_CLOCK.with(|v| v.set(Some((resume, Some(Instant::now())))));
        wait_rows(&data, 3);
        assert_eq!(names(&data), before);
    }
    win.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });
    sw.set_size(original_size);
}

/// 在真实查询的两批行之间广播设置；虚拟时钟控制行到期与底色保持，不靠睡眠猜帧。
fn verify_settings_during_wave(
    win: &MainWindow,
    sw: &Rc<MinimalSoftwareWindow>,
    settings: &SharedSettings,
) {
    use app::bridge::main_window::ui::LedgerDimension;
    let data = win.global::<LedgerData>();
    let old_rates = app::rates::current_snapshot();
    let quotes: Vec<_> = SettingsCurrency::ALL
        .into_iter()
        .filter(|&c| c != SettingsCurrency::Usd)
        .map(|c| (c, 7_000_000_000))
        .collect();
    let rates = ExchangeRates::from_usd_rates(base_ts(), &quotes).unwrap();
    app::rates::set_current_snapshot(RatesSnapshot {
        rates: Some(rates),
        last_failed: false,
    });
    settings
        .update(|s| s.money.display = SettingsCurrency::Usd)
        .unwrap();
    settle(sw);
    let start = render_time();
    let tick = |ms| {
        RENDER_CLOCK.with(|v| v.set(Some((start + Duration::from_millis(ms), None))));
        slint::platform::update_timers_and_animations();
    };
    tick(0);
    data.invoke_dimension_changed(LedgerDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    let row = |i| data.get_requests().row_data(i).unwrap();
    assert!(data.get_revealing() && row(0).highlighted);
    let next = row(1);
    assert_eq!(next.row_kind, 0);
    tick(9);
    settings
        .update(|s| s.plugins.order = vec!["example-beta".into(), "example-alpha".into()])
        .unwrap();
    assert!(data.get_revealing(), "软件顺序广播不得结束逐行更新");
    assert!(row(0).highlighted, "已经亮起的行不得被无关设置熄灭");
    tick(11);
    assert_eq!(row(1), next, "第二行尚未到原定的 12ms");
    tick(13);
    assert!(row(1).row_kind == 1 && row(1).highlighted);
    let second = row(1);
    let third = row(2);
    let position = (data.get_list_collapsed(), data.get_list_offset());
    tick(18);
    settings
        .update(|s| s.money.display = SettingsCurrency::Cny)
        .unwrap();
    assert_eq!(
        (data.get_list_collapsed(), data.get_list_offset()),
        position,
        "金额重排不移动视口"
    );
    assert!(row(0).cost_text.starts_with('¥') && row(0).highlighted);
    assert!(
        row(0).icon_replacement,
        "已替换的第一行改金额不能截断图标过渡"
    );
    assert_eq!(row(1), second, "从当前第二行转向新金额，不能一次替换整表");
    assert_eq!(row(2), third);
    tick(29);
    assert_eq!(row(1), second);
    tick(31);
    assert!(row(1).cost_text.starts_with('¥') && row(1).highlighted);
    assert!(
        row(1).icon_replacement,
        "已替换的第二行到达新金额那一拍仍须保留过渡"
    );
    tick(40);
    settings
        .update(|s| s.money.display = SettingsCurrency::Usd)
        .unwrap();
    assert!(row(0).cost_text.starts_with('$'));
    assert!(row(1).cost_text.starts_with('¥'));
    tick(53);
    assert!(row(1).cost_text.starts_with('$'));
    assert_eq!(row(2), third, "尚未轮到第三行");
    tick(65);
    assert_eq!(row(2).row_kind, 1);
    assert!(
        row(2).icon_replacement,
        "两次金额重建不能丢失第三行待执行的切换标记"
    );
    // 旧批次在 170ms 左右到期（120ms 淡入 + 50ms 保持），不得熄灭后来才更新的同一个位置。
    tick(199);
    assert!(row(0).highlighted && row(1).highlighted);
    tick(1000);
    assert!(!data.get_revealing() && !row(0).highlighted && !row(1).highlighted);
    // 后台汇率信号不修改任何设置；无关币种不能截断已经排好的下一拍。
    settings
        .update(|s| s.money.display = SettingsCurrency::Cny)
        .unwrap();
    tick(1020);
    let old_first = row(0).cost_text;
    let old_second = row(1);
    let mut changed = quotes;
    let mut notify = |currency, rate| {
        changed.iter_mut().find(|(c, _)| *c == currency).unwrap().1 = rate;
        app::rates::set_current_snapshot(RatesSnapshot {
            rates: ExchangeRates::from_usd_rates(base_ts(), &changed),
            last_failed: false,
        });
        data.invoke_refresh_money();
    };
    notify(SettingsCurrency::Cny, 8_000_000_000);
    assert_ne!(row(0).cost_text, old_first);
    assert_eq!(row(1), old_second);
    tick(1031);
    notify(SettingsCurrency::Jpy, 151_000_000_000);
    assert_eq!(row(1), old_second);
    tick(1033);
    assert_ne!(row(1).cost_text, old_second.cost_text);
    app::rates::set_current_snapshot(old_rates);
    settings
        .update(|s| s.money.display = SettingsCurrency::Usd)
        .unwrap();
    data.invoke_dimension_changed(LedgerDimension::Model);
    RENDER_CLOCK.with(|v| v.set(Some((render_time(), Some(Instant::now())))));
    wait_rows(&data, 3);
}

fn verify_request_dimension(sw_win: &Rc<MinimalSoftwareWindow>, shots: Option<&Path>) {
    let dir = TempDir::new("u38-ledger-request");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path());

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    window.show().unwrap();
    views.window_shown();

    let data = window.global::<LedgerData>();
    wait_rows(&data, 3);

    capture_switch_frames(&window, sw_win);
    verify_settings_during_wave(&window, sw_win, &settings);
    // 切换维度：进入加载态；首次载入不标记新增行
    let insert_seq = data.get_insert_seq();
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Request);
    assert_loading_before_results(&data, 3);

    // 1. 第一页 200 条加加载行；按时间从新到旧，名称列为模型名
    wait_rows(&data, 201);
    let first = data.get_requests().row_data(0).unwrap();
    assert_eq!(first.row_kind, 1);
    assert_eq!(first.date_text.as_str(), "12-07 14:30");
    assert_eq!(first.name_text.as_str(), "example-sonnet-4");
    assert_eq!(first.cost_text.as_str(), "$0.24");
    assert!(!first.new_row);
    assert_eq!(first.shift_rows, 0);
    // 第 2 行是 14:29 的已计价请求；未计价请求（14:28）排第 3 行，显示状态短语
    let second = data.get_requests().row_data(1).unwrap();
    assert_eq!(second.date_text.as_str(), "12-07 14:29");
    assert_eq!(second.cost_text.as_str(), "$0.0045");
    assert!(!second.unpriced);
    let unpriced = data.get_requests().row_data(2).unwrap();
    assert_eq!(unpriced.cost_text.as_str(), "未定价");
    assert!(unpriced.unpriced);
    assert!(data.get_has_more());
    assert_eq!(data.get_load_more_row(), 200);
    assert_eq!(data.get_unpriced_count().as_str(), "1");
    assert_eq!(data.get_insert_seq(), insert_seq);
    shoot(&window, sw_win, shots, "ledger-requests");

    // 2. 点行直接打开详情抽屉；再次点击同一行收起并清除选中，再点可重新打开
    data.invoke_request_selected(first.row_id);
    assert!(data.get_drawer_open());
    assert_eq!(data.get_detail().model_text.as_str(), "example-sonnet-4");
    data.invoke_request_selected(first.row_id);
    assert!(!data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), -1);
    data.invoke_request_selected(first.row_id);
    assert!(data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), first.row_id);
    assert!(data.invoke_handle_escape());
    assert!(!data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), -1);

    // 3. 滚到底继续加载；分页到底后没有加载行
    data.invoke_load_more_requested();
    wait_rows(&data, 215);
    assert!(!data.get_has_more());
    assert_eq!(data.get_load_more_row(), -1);

    // 4. 扫描新增 1 条：新增行带标记，已有行下移 1 行，表格不复位
    let position = (data.get_list_collapsed(), data.get_list_offset());
    write_records(
        &db_path,
        dir.path(),
        vec![record(
            6,
            60,
            "example-sonnet-4",
            Some("/workspace/team-a/service-core"),
            [1_234_567_890, 12_345_678, 0, 123_456],
        )],
    );
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(
        || data.get_insert_seq() == insert_seq + 1,
        Duration::from_secs(5),
    );
    wait_rows(&data, 216);
    let newest = data.get_requests().row_data(0).unwrap();
    assert_eq!(newest.date_text.as_str(), "12-07 14:31");
    assert!(newest.new_row);
    assert_eq!(newest.shift_rows, 0);
    let moved = data.get_requests().row_data(1).unwrap();
    assert_eq!(moved.row_id, first.row_id);
    assert!(!moved.new_row);
    assert_eq!(moved.shift_rows, 1);
    assert_eq!(data.get_insert_new_rows(), 1);
    assert_eq!(
        (data.get_list_collapsed(), data.get_list_offset()),
        position
    );

    assert!(
        newest.input_text.ends_with('B')
            && newest.cache_read_text.ends_with('M')
            && newest.output_text.ends_with('K')
    );
    shoot(&window, sw_win, shots, "ledger-new-kmb");

    // 5. 扫描后的分页守卫：加载下一页不标新增行（ui.md §4.3）
    assert!(data.get_has_more());
    let load_more_seq = data.get_insert_seq();
    data.invoke_load_more_requested();
    pump_until(
        || !data.get_loading_more() && !data.get_has_more(),
        Duration::from_secs(5),
    );
    assert_eq!(data.get_insert_seq(), load_more_seq);
    assert!(!data.get_requests().row_data(1).unwrap().new_row);

    // 6. 一次新增 31 条：新增行数超过 30，界面直接显示
    let records: Vec<_> = (0u32..31)
        .map(|i| {
            record(
                500 + i,
                120 + i64::from(i),
                "example-sonnet-4",
                Some("/workspace/team-a/service-core"),
                [1_000, 0, 0, 100],
            )
        })
        .collect();
    write_records(&db_path, dir.path(), records);
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(|| data.get_insert_new_rows() == 31, Duration::from_secs(5));
    assert_eq!(data.get_insert_seq(), insert_seq + 2);
    assert!(data.get_requests().row_data(0).unwrap().new_row);
    assert_eq!(data.get_requests().row_data(31).unwrap().shift_rows, 31);

    let old_count = data.get_requests().row_count();
    // 7. 切回汇总维度：整表重读，不标记新增行
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Model);
    assert_loading_before_results(&data, old_count);
    wait_rows(&data, 3);
    assert_eq!(data.get_insert_seq(), insert_seq + 2);

    // 8. 切换波次结束后 200 ms 内发生非切换刷新：同一行且图标未变时保留 icon_replacement，顺序变化时置为 false
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Project);
    wait_rows(&data, 4);
    let wave_start = render_time();
    let tick = |ms| {
        RENDER_CLOCK.with(|v| v.set(Some((wave_start + Duration::from_millis(ms), None))));
        slint::platform::update_timers_and_animations();
    };
    tick(0);
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Model);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    let mut elapsed = 0;
    while data.get_revealing() && elapsed < 200 {
        elapsed += 12;
        tick(elapsed);
    }
    assert!(!data.get_revealing(), "切换波次应在 200 ms 内结束");
    let row = |i| data.get_requests().row_data(i).unwrap();
    assert!(
        row(0).icon_replacement && row(1).icon_replacement && row(2).icon_replacement,
        "切换波次结束后各行应标记 icon_replacement"
    );
    let old_row0_cost = row(0).cost_text;
    let old_row0_name = row(0).name_text;
    let old_row1_name = row(1).name_text;
    write_records(
        &db_path,
        dir.path(),
        vec![record(
            600,
            200,
            "example-sonnet-4",
            Some("/workspace/team-a/service-core"),
            [100_000_000, 0, 0, 0],
        )],
    );
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(
        || {
            data.get_requests()
                .row_data(0)
                .is_some_and(|r| r.cost_text != old_row0_cost)
        },
        Duration::from_secs(5),
    );
    assert!(
        row(0).icon_replacement,
        "同一行金额变化但图标未变时应保留 icon_replacement = true"
    );
    assert!(
        row(1).icon_replacement,
        "内容未变化的行应保留 icon_replacement = true"
    );
    assert!(
        row(2).icon_replacement,
        "内容未变化的行应保留 icon_replacement = true"
    );
    write_records(
        &db_path,
        dir.path(),
        vec![record(
            601,
            260,
            "example-sonnet-4-very-long-model-identifier-for-elide-test",
            Some("/workspace/team-b/service-core"),
            [2_000_000_000, 0, 0, 0],
        )],
    );
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(
        || {
            data.get_requests()
                .row_data(0)
                .is_some_and(|r| r.name_text == old_row1_name)
        },
        Duration::from_secs(5),
    );
    assert_eq!(row(1).name_text, old_row0_name);
    assert!(
        !row(0).icon_replacement,
        "顺序变化的行应写入 icon_replacement = false"
    );
    assert!(
        !row(1).icon_replacement,
        "顺序变化的行应写入 icon_replacement = false"
    );
    assert!(
        row(2).icon_replacement,
        "位置与图标未变化的行应保留 icon_replacement = true"
    );

    // 同一模型、同一可见槽位；两个贡献插件的 token 排名改变，不能当作排序搬入。
    let keys = || {
        data.get_requests()
            .iter()
            .map(|r| r.group_key)
            .collect::<Vec<_>>()
    };
    let keys_before = keys();
    let old_plugins = row(0).model_plugins;
    let mut beta = record(602, 261, old_row1_name.as_str(), None, [1, 0, 0, 0]);
    beta.plugin_id = "example-beta".into();
    let mut leader = record(
        603,
        262,
        old_row1_name.as_str(),
        None,
        [3_000_000_000, 0, 0, 0],
    );
    leader.plugin_id = beta.plugin_id.clone();
    let refresh_beta = |entry| {
        write_records(&db_path, dir.path(), vec![entry]);
        signals_tx
            .send(ChangeSignal::Usage {
                plugin_id: "example-beta".into(),
                days: BTreeSet::from([date(2026, 12, 7)]),
            })
            .unwrap();
    };
    refresh_beta(beta);
    pump_until(
        || row(0).model_plugins != old_plugins,
        Duration::from_secs(5),
    );
    assert_eq!(keys(), keys_before);
    assert_eq!(row(0).model_plugin_id.as_str(), "example-alpha");
    assert!(!row(0).icon_replacement, "首位未变，不启动过渡");
    refresh_beta(leader);
    pump_until(
        || row(0).model_plugin_id == "example-beta",
        Duration::from_secs(5),
    );
    assert_eq!(keys(), keys_before, "切换首位贡献插件不移动模型行");
    assert!(
        row(0).icon_replacement,
        "同一可见模型换来源须进入 200ms 交叉渐变"
    );
    RENDER_CLOCK.with(|v| v.set(Some((render_time(), Some(Instant::now())))));

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// 真实只读 SQLite 数据源；清单、路径、授权与所有消息均由本测试临时产生。
fn seed_sqlite_transcript(dir: &Path, usage_db: &Path) -> store::Connection {
    let logs = dir.join("fictional-logs");
    let plugin_dir = dir.join("plugins").join("example-alpha");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(&plugin_dir).unwrap();
    let file = logs.join("fictional.sqlite");
    let db = store::Connection::open(&file).unwrap();
    db.execute_batch(
        "CREATE TABLE chat(id INTEGER PRIMARY KEY, session TEXT, role TEXT, body TEXT);",
    )
    .unwrap();
    for i in 0..45 {
        for (role, body) in [
            ("user", format!("Fictional question {i}")),
            ("assistant", format!("Fictional reply {i}")),
        ] {
            db.execute(
                "INSERT INTO chat(session,role,body)VALUES('sess-alpha-01',?1,?2)",
                (role, body),
            )
            .unwrap();
        }
    }
    let root = serde_json::to_string(&logs).unwrap();
    let mut manifest = format!(
        r#"[plugin]
api_version=1
id="example-alpha"
name="Example Alpha"
version="1.0.0"
kind="agent"
homepage="https://example.com"
[[root]]
path={root}
[[stream]]
id="main"
format="sqlite"
globs=["*.sqlite"]
query="SELECT id FROM chat WHERE id > :cursor ORDER BY id"
cursor="id"
[[stream.rule]]
[stream.rule.emit]
timestamp={{const=1700000000,time="unix_s"}}
model={{const="fictional-model"}}
dedup=[{{path="/id"}}]
input={{const=1}}
output={{const=1}}
"#
    );
    for role in ["user", "assistant"] {
        // 一条带会话参数的只读查询供这个流的所有消息映射共用。
        let query = if role == "user" {
            "query=\"SELECT id,role,body FROM chat WHERE session=:session ORDER BY id\""
        } else {
            ""
        };
        manifest.push_str(&format!(
            r#"[[transcript]]
stream="main"
kind="{role}"
{query}
when=[{{path="/role",eq="{role}"}}]
text={{path="/body"}}
"#
        ));
    }
    fs::write(plugin_dir.join("plugin.toml"), manifest).unwrap();
    let (loaded, _) =
        app::usage::load_plugin_registry(usage_db, &[], &dir.join("plugins")).unwrap();
    let entry = loaded.iter().find(|p| p.id == "example-alpha").unwrap();
    let digest = &entry
        .digests
        .as_ref()
        .unwrap_or_else(|| panic!("虚构会话清单须通过校验：{:?}", entry.errors))
        .access;
    let usage = store::open(usage_db).unwrap();
    usage.execute("INSERT INTO plugins(id,enabled,approved_digest,extra_roots)VALUES('example-alpha',1,?1,'[]') ON CONFLICT(id) DO UPDATE SET enabled=1,approved_digest=excluded.approved_digest",[digest]).unwrap();
    usage
        .execute(
            "UPDATE files SET path=?1 WHERE plugin_id='example-alpha'",
            [file.to_str().unwrap()],
        )
        .unwrap();
    db
}

/// “会话”维度：有会话 id 的请求按 id 分组，无会话 id 的请求显示为“未知会话”。
fn verify_session_dimension(sw_win: &Rc<MinimalSoftwareWindow>, shots: Option<&Path>) {
    let dir = TempDir::new("u51t-ledger-session");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path());
    let mut no_session = record(
        900,
        60,
        "example-sonnet-4",
        Some("/workspace/team-a/service-core"),
        [1_000, 0, 0, 100],
    );
    no_session.session = None;
    write_records(&db_path, dir.path(), vec![no_session]);

    let transcript_db = seed_sqlite_transcript(dir.path(), &db_path);
    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        // 此用例测按需阅读，不启动用量扫描；没有写线程的测试不得挂起 I08 的导入 fence。
        // Reader 仍通过 ViewEnv.data_dir/plugins 载入上面的授权虚构清单。
        user_plugin_dir: dir.path().join("no-usage-plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    window.show().unwrap();
    views.window_shown();
    let data = window.global::<LedgerData>();
    wait_rows(&data, 3);
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Session);
    assert_loading_before_results(&data, 3);
    wait_rows(&data, 2);

    let session_names = names(&data);
    assert!(
        session_names.iter().any(|name| name == "未知会话"),
        "没有会话 id 的分组应显示“未知会话”：{session_names:?}"
    );
    assert!(
        session_names.iter().any(|name| name == "sess-alpha-01"),
        "有会话 id 的分组应显示 id：{session_names:?}"
    );
    shoot(&window, sw_win, shots, "ledger-groups-session");

    // 同一个真实账本绑定打开、重选、按键切换与带结果/无结果的筛选。
    let detail = window.global::<app::bridge::main_window::ui::SessionData>();
    let named = data
        .get_requests()
        .iter()
        .find(|r| r.name_text == "sess-alpha-01")
        .unwrap();
    let unknown = data
        .get_requests()
        .iter()
        .find(|r| r.name_text == "未知会话")
        .unwrap();
    assert!(!named.suppress_model_icon);
    assert_eq!(named.model_plugin_id, "example-alpha");
    assert_eq!(named.model_plugin_badge, "EA");
    assert_eq!(named.model_plugins, "Example Alpha");
    assert!(unknown.model_plugin_id.is_empty());
    assert!(unknown.model_plugins.is_empty());
    data.invoke_group_toggled(named.group_key.clone());
    assert!(detail.get_opened());
    let transition = detail.get_transition();
    data.invoke_group_toggled(named.group_key.clone());
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Session);
    assert_eq!(detail.get_transition(), transition);
    assert!(detail.get_opened());
    pump_until(
        || {
            detail
                .get_model_rows()
                .iter()
                .any(|r| r.label.contains("example-sonnet-4"))
                && detail.get_side_models().row_count() == 2
        },
        Duration::from_secs(5),
    );
    assert!(detail.get_model_label().contains('+'));
    assert!(!detail.get_tokens().contains('('));
    assert_eq!(detail.get_cost(), named.cost_text);
    // SQLite 增量重读期间旧列表一直可见，停在历史中间时不可被清空或卷回头尾。
    pump_until(
        || {
            render_frame(sw_win);
            detail.get_progress() > 0.999
                && detail
                    .get_rows()
                    .iter()
                    .any(|r| r.text == "Fictional reply 44")
        },
        Duration::from_secs(8),
    );
    detail.invoke_jump_turn(14);
    pump_until(
        || {
            render_frame(sw_win);
            detail.get_stream_offset() > 20. && !detail.get_follow_tail()
        },
        Duration::from_secs(5),
    );
    let before_count = detail.get_rows().row_count();
    let before_offset = detail.get_stream_offset();
    transcript_db.execute("INSERT INTO chat(session,role,body)VALUES('sess-alpha-01','user','Fictional live addition')",[]).unwrap();
    pump_until(
        || {
            render_frame(sw_win);
            assert!(
                detail.get_rows().row_count() >= before_count,
                "SQLite 追读不得先清空模型"
            );
            assert!(
                (detail.get_stream_offset() - before_offset).abs() <= 1.0,
                "SQLite 追加时不可移动历史视口"
            );
            detail
                .get_rows()
                .iter()
                .any(|r| r.text == "Fictional live addition")
        },
        Duration::from_secs(8),
    );
    let index = detail.get_selected_index();
    detail.invoke_step_session(if index == 0 { 1 } else { -1 });
    assert_eq!(detail.get_selected_key(), unknown.group_key);
    pump_until(
        || !detail.get_loading() && detail.get_rows().row_count() > 0,
        Duration::from_secs(5),
    );
    assert!(detail.get_rows().iter().any(|r| r.text.contains("Token")));
    data.invoke_group_toggled(named.group_key.clone());
    // 14:31 只有那条没有会话标识的请求；旧会话被过滤掉时必须改选首项。
    ruler.select(RangeSelection::Custom {
        start: date(2026, 12, 7).at(14, 31, 0, 0),
        end: Some(date(2026, 12, 7).at(14, 32, 0, 0)),
    });
    pump_until(
        || !data.get_loading() && detail.get_selected_key() == unknown.group_key,
        Duration::from_secs(5),
    );
    assert!(detail.get_opened());
    ruler.select(RangeSelection::Custom {
        start: date(2026, 12, 7).at(3, 0, 0, 0),
        end: Some(date(2026, 12, 7).at(3, 1, 0, 0)),
    });
    pump_until(
        || {
            !data.get_loading()
                && !data.get_revealing()
                && data.get_requests().row_count() == 0
                && !detail.get_opened()
        },
        Duration::from_secs(5),
    );

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

fn verify_error_state_when_database_missing() {
    let dir = TempDir::new("u23-ledger-err");
    let usage_db = dir.path().join("usage.db");
    drop(store::open(&usage_db).unwrap());
    let missing_db = dir.path().join("does-not-exist.db");

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: usage_db,
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();

    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: missing_db,
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    views.window_shown();

    let data = window.global::<LedgerData>();
    pump_until(
        || !data.get_loading() && data.get_error_text() == ledger_error_text(),
        Duration::from_secs(5),
    );

    // “请求”维度读取失败同样显示错误与重试
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Request);
    assert_loading_before_results(&data, 0);
    pump_until(
        || !data.get_loading() && data.get_error_text() == ledger_error_text(),
        Duration::from_secs(5),
    );

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// 执行挂起的变更回调并按新状态布局一帧。
fn settle(sw: &Rc<MinimalSoftwareWindow>) {
    let size = sw.size();
    let mut buffer =
        vec![PremultipliedRgbaColor::default(); size.width as usize * size.height as usize];
    for _ in 0..2 {
        slint::platform::update_timers_and_animations();
        sw.request_redraw();
        sw.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, size.width as usize);
        });
    }
}

/// 滚轮、覆盖式延伸、平滑滚动与回到顶部动画（ui.md §4.2、§4.3）。
fn verify_scroll_collapse(sw: &Rc<MinimalSoftwareWindow>, shots: Option<&Path>) {
    sw.set_size(LogicalSize::new(960.0, 500.0));
    let window = probe::CollapseProbe::new().unwrap();
    window.show().unwrap();
    let data = window.global::<probe::LedgerData>();
    let set_rows = |count: usize| {
        data.set_requests(ModelRc::new(VecModel::from(vec![
            Default::default();
            count
        ])));
        settle(sw);
    };
    let mut now = render_time();
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    let advance = |now: &mut Duration, ms: u64| {
        let steps = ms.div_ceil(8).max(1);
        for i in 1..=steps {
            let dt = (ms as f64 * i as f64 / steps as f64).round() as u64;
            RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
            settle(sw);
        }
        *now += Duration::from_millis(ms);
    };
    // 负值向后翻。位置落在表格的行上（未延伸时表体从 y = 279px 开始）。
    let dispatch_wheel = |delta_y: f32| {
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(400.0, 340.0),
                delta_x: 0.0,
                delta_y,
            });
    };
    let wheel = |now: &mut Duration, delta_y: f32| {
        RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
        dispatch_wheel(delta_y);
        settle(sw);
        advance(now, 150);
        assert_eq!(window.get_upper_height(), 201.0);
        assert_eq!(window.get_view_y(), 201.0 - window.get_collapsed());
        (window.get_collapsed(), window.get_offset())
    };
    let loads = Rc::new(Cell::new(0));
    let counter = Rc::clone(&loads);
    data.on_load_more_requested(move || counter.set(counter.get() + 1));

    // 内容放得下时不延伸
    set_rows(5);
    assert_eq!(wheel(&mut now, -60.0), (0.0, 0.0));

    // 先覆盖式延伸到 201px，再滚动表格；向回翻先滚内容再收回延伸
    set_rows(40);
    data.set_has_more(true);
    data.set_load_more_row(39);
    assert_eq!(wheel(&mut now, -60.0), (60.0, 0.0));
    assert_eq!(wheel(&mut now, -180.0), (201.0, 39.0));
    assert_eq!(wheel(&mut now, -60.0), (201.0, 99.0));
    assert_eq!(loads.get(), 0);
    assert_eq!(wheel(&mut now, 60.0), (201.0, 39.0));
    assert_eq!(wheel(&mut now, 60.0), (180.0, 0.0));
    assert_eq!(wheel(&mut now, 180.0), (0.0, 0.0));

    // 连续两次滚动在动画中途接续，最终位置等于位移之和
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    dispatch_wheel(-50.0);
    settle(sw);
    advance(&mut now, 40);
    let mid = window.get_collapsed() + window.get_offset();
    assert!(
        mid > 0.0 && mid < 50.0,
        "第一次滚动中途位置应在 (0, 50) 之间：{mid}"
    );
    dispatch_wheel(-70.0);
    settle(sw);
    advance(&mut now, 150);
    assert_eq!((window.get_collapsed(), window.get_offset()), (120.0, 0.0));
    assert_eq!(window.get_upper_height(), 201.0);
    assert_eq!(window.get_view_y(), 81.0);

    // 滚到加载行时取下一页（40*34 - (500 - 44 - 34) = 938）
    assert_eq!(wheel(&mut now, -10_000.0), (201.0, 938.0));
    assert!(loads.get() > 0);

    // 内容变少到放得下时延伸距离保持，表内偏移夹到 0；上限停在当前位置
    set_rows(5);
    assert_eq!((window.get_collapsed(), window.get_offset()), (201.0, 0.0));
    assert_eq!(window.get_view_y(), 0.0);
    assert_eq!(wheel(&mut now, -60.0), (201.0, 0.0));
    // 上限随向回滚实时下降，之后不能再滚回
    assert_eq!(wheel(&mut now, 60.0), (141.0, 0.0));
    assert_eq!(wheel(&mut now, -60.0), (141.0, 0.0));
    // 空列表同样保持
    set_rows(0);
    assert_eq!((window.get_collapsed(), window.get_offset()), (141.0, 0.0));
    assert_eq!(wheel(&mut now, -60.0), (141.0, 0.0));
    assert_eq!(wheel(&mut now, 41.0), (100.0, 0.0));
    assert_eq!(wheel(&mut now, -60.0), (100.0, 0.0));
    // 数据重新变长后位置不动，自然上限恢复正常计算
    set_rows(40);
    assert_eq!((window.get_collapsed(), window.get_offset()), (100.0, 0.0));
    assert_eq!(wheel(&mut now, -200.0), (201.0, 99.0));
    // 仍可滚动但短到原偏移会露出空白时夹到新的末尾：14*34 - (500 - 44 - 34) = 54
    set_rows(14);
    assert_eq!((window.get_collapsed(), window.get_offset()), (201.0, 54.0));
    // 保持在自然上限以内时列表换长不改变位置
    set_rows(40);
    assert_eq!((window.get_collapsed(), window.get_offset()), (201.0, 54.0));
    scroll_home(&window, sw);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));

    // 滚动位置不在顶部时插入新行：滚动位置按视口上方插入的行数直接补偿，不播放动画
    assert_eq!(wheel(&mut now, -300.0), (201.0, 99.0));
    let before = window.get_offset();
    assert!(before > 0.0);
    data.set_insert_new_rows(2);
    data.set_insert_compensation_rows(2);
    data.set_insert_seq(data.get_insert_seq() + 1);
    settle(sw);
    assert_eq!(window.get_offset(), before + 68.0);

    // 滚动位置在顶部时插入新行：滚动位置不动
    scroll_home(&window, sw);
    data.set_insert_new_rows(1);
    data.set_insert_compensation_rows(1);
    data.set_insert_seq(data.get_insert_seq() + 1);
    settle(sw);
    assert_eq!(window.get_offset(), 0.0);

    // 表格滚动后回到顶部按钮出现；等出现过渡（160 ms）完成后再断言文字并截图
    assert_eq!(wheel(&mut now, -350.0), (201.0, 149.0));
    advance(&mut now, 200);
    shoot_back_to_top(&window, sw, shots);

    let theme = window.global::<probe::Theme>();
    let button = PointerEventButton::Left;
    let click_back_top = |now: &mut Duration| {
        RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
        // The toolbar moves with the ledger when the chart is only partially collapsed.
        let position = LogicalPosition::new(
            sw.size().width as f32 / 2.0,
            window.get_view_y() + (theme.get_control_height() + theme.get_space_16()) / 2.0,
        );
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        window
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        settle(sw);
    };
    // ui.md §4.3 / D238：按钮回顶时延伸收回与列表滚动共用同一进度与 cubic ease-out，均在 160 ms 同时结束
    click_back_top(&mut now);
    // t = 0 ms：双方进度均为 0
    assert_eq!(
        (window.get_collapsed(), window.get_offset()),
        (201.0, 149.0),
        "回顶 0ms：位置应未变"
    );
    // t = 80 ms：双方剩余比例均应为 (1 - 0.5)^3 = 0.125，进度均为 0.875
    advance(&mut now, 80);
    let c80 = window.get_collapsed();
    let o80 = window.get_offset();
    let c_prog = (201.0 - c80) / 201.0;
    let o_prog = (149.0 - o80) / 149.0;
    assert!(
        (c80 - 201.0 * 0.125).abs() <= 1.5 && (o80 - 149.0 * 0.125).abs() <= 1.5,
        "回顶 80ms 应同为 160ms cubic ease-out：c={c80}, o={o80}"
    );
    assert!(
        (c_prog - o_prog).abs() <= 0.01,
        "回顶 80ms 延伸与列表进度应一致：c_prog={c_prog:.4}, o_prog={o_prog:.4}"
    );
    assert_eq!(window.get_upper_height(), 201.0);
    assert_eq!(window.get_view_y(), 201.0 - c80);
    // t = 160 ms：双方同时到顶
    advance(&mut now, 80);
    assert_eq!((window.get_offset(), window.get_collapsed()), (0.0, 0.0));
    assert_eq!(window.get_view_y(), 201.0);

    // 减少动画时点击回顶直接到位
    assert_eq!(wheel(&mut now, -350.0), (201.0, 149.0));
    advance(&mut now, 200);
    theme.set_reduce_motion(true);
    click_back_top(&mut now);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
    theme.set_reduce_motion(false);

    // 回顶途中再次点击：从当前位置接续不跳变，再经 160 ms 同时到顶
    assert_eq!(wheel(&mut now, -350.0), (201.0, 149.0));
    advance(&mut now, 200);
    click_back_top(&mut now);
    advance(&mut now, 80);
    let re_c0 = window.get_collapsed();
    let re_o0 = window.get_offset();
    assert!(re_c0 > 0.0 && re_c0 < 201.0 && re_o0 > 0.0 && re_o0 < 149.0);
    click_back_top(&mut now);
    assert!(
        (window.get_collapsed() - re_c0).abs() <= 0.5 && (window.get_offset() - re_o0).abs() <= 0.5,
        "再次点击回顶首帧不得跳变：before=({re_c0}, {re_o0}), after=({}, {})",
        window.get_collapsed(),
        window.get_offset()
    );
    advance(&mut now, 80);
    let re_c80 = window.get_collapsed();
    let re_o80 = window.get_offset();
    assert!(
        (re_c80 - re_c0 * 0.125).abs() <= 1.0 && (re_o80 - re_o0 * 0.125).abs() <= 1.0,
        "再次点击回顶后 80ms 应同进度接续：c={re_c80}, o={re_o80}"
    );
    advance(&mut now, 80);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));

    // Partial extension starts with the table at zero; 160 ms collapse must never
    // create a transient table offset.
    assert_eq!(wheel(&mut now, -100.0), (100.0, 0.0));
    advance(&mut now, 200);
    click_back_top(&mut now);
    let mut last_collapse = 100.0;
    for _ in 0..12 {
        advance(&mut now, 16);
        let collapse = window.get_collapsed();
        assert!(collapse <= last_collapse + 0.01);
        assert_eq!(
            window.get_offset(),
            0.0,
            "partial extension must not scroll the table"
        );
        last_collapse = collapse;
    }
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));

    // 回顶途中滚轮打断：延伸上沿与内容相邻帧位移连续，终态满足普通规则（lag = 0）
    assert_eq!(wheel(&mut now, -350.0), (201.0, 149.0));
    advance(&mut now, 200);
    click_back_top(&mut now);
    advance(&mut now, 80);
    let int_c0 = window.get_collapsed();
    let int_o0 = window.get_offset();
    let int_vy0 = window.get_view_y();
    assert!(int_c0 > 0.0 && int_c0 < 201.0 && int_o0 > 0.0 && int_o0 < 149.0);
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    dispatch_wheel(-80.0);
    settle(sw);
    assert!(
        (window.get_collapsed() - int_c0).abs() <= 0.5
            && (window.get_offset() - int_o0).abs() <= 0.5
            && (window.get_view_y() - int_vy0).abs() <= 0.5,
        "滚轮打断首帧不得跳变：before=({int_c0}, {int_o0}, {int_vy0}), after=({}, {}, {})",
        window.get_collapsed(),
        window.get_offset(),
        window.get_view_y()
    );
    let mut prev_vy = window.get_view_y();
    let mut prev_o = window.get_offset();
    let mut max_vy_step = 0.0_f32;
    let mut max_o_step = 0.0_f32;
    for _ in 0..20 {
        advance(&mut now, 8);
        let vy = window.get_view_y();
        let o = window.get_offset();
        max_vy_step = max_vy_step.max((vy - prev_vy).abs());
        max_o_step = max_o_step.max((o - prev_o).abs());
        prev_vy = vy;
        prev_o = o;
    }
    println!(
        "[back_top] wheel interrupt max_step: view_y={max_vy_step:.2}, offset={max_o_step:.2}"
    );
    assert!(
        max_vy_step <= 25.0 && max_o_step <= 25.0,
        "滚轮打断后相邻帧位移应连续：max_vy_step={max_vy_step}, max_o_step={max_o_step}"
    );
    let final_c = window.get_collapsed();
    let final_o = window.get_offset();
    let final_p = final_c + final_o;
    let expect_c = final_p.min(201.0);
    assert!(
        (final_c - expect_c).abs() <= 0.5 && (final_o - (final_p - expect_c)).abs() <= 0.5,
        "滚轮打断终态应满足普通规则：p={final_p}, collapsed={final_c}, offset={final_o}"
    );

    // 回顶途中拖动滚动条打断：延伸上沿不跳变且平滑追随，终态满足普通规则
    scroll_home(&window, sw);
    assert_eq!(wheel(&mut now, -350.0), (201.0, 149.0));
    advance(&mut now, 200);
    click_back_top(&mut now);
    advance(&mut now, 80);
    let drag_c0 = window.get_collapsed();
    let drag_vy0 = window.get_view_y();
    let list_top =
        drag_vy0 + theme.get_control_height() + theme.get_space_16() + theme.get_row_height_table();
    let visible_h = 500.0 - list_top;
    let content_h = 40.0 * theme.get_row_height_table();
    let scrollable = content_h - visible_h;
    let thumb_h = (visible_h * visible_h / content_h).max(24.0);
    let thumb_y = list_top + (visible_h - thumb_h) * window.get_offset() / scrollable;
    let drag_start = LogicalPosition::new(956.0, thumb_y + 10.0);
    let drag_end = LogicalPosition::new(956.0, thumb_y + 90.0);
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: drag_start,
    });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: drag_start,
        button,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: drag_end });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: drag_end,
            button,
        });
    settle(sw);
    assert!(
        (window.get_view_y() - drag_vy0).abs() <= 0.5
            && (window.get_collapsed() - drag_c0).abs() <= 0.5,
        "拖动滚动条打断首帧延伸上沿不得跳变：before=({drag_c0}, {drag_vy0}), after=({}, {})",
        window.get_collapsed(),
        window.get_view_y()
    );
    let mut prev_drag_vy = window.get_view_y();
    let mut max_drag_vy_step = 0.0_f32;
    for _ in 0..20 {
        advance(&mut now, 8);
        let vy = window.get_view_y();
        max_drag_vy_step = max_drag_vy_step.max((vy - prev_drag_vy).abs());
        prev_drag_vy = vy;
    }
    println!("[back_top] scrollbar interrupt max_step: view_y={max_drag_vy_step:.2}");
    assert!(
        max_drag_vy_step <= 25.0,
        "拖动滚动条打断后延伸上沿相邻帧位移应连续：max_drag_vy_step={max_drag_vy_step}"
    );
    let drag_fc = window.get_collapsed();
    let drag_fo = window.get_offset();
    let drag_fp = drag_fc + drag_fo;
    let drag_ec = drag_fp.min(201.0);
    assert!(
        (drag_fc - drag_ec).abs() <= 0.5 && (drag_fo - (drag_fp - drag_ec)).abs() <= 0.5,
        "拖动滚动条打断终态应满足普通规则：p={drag_fp}, collapsed={drag_fc}, offset={drag_fo}"
    );
    scroll_home(&window, sw);

    // 场景 A：向下滚到约 150 后把窗口拉高到内容完全放得下，表格收回原位、“回到顶部”隐藏
    assert_eq!(wheel(&mut now, -150.0), (150.0, 0.0));
    sw.set_size(LogicalSize::new(960.0, 1700.0));
    settle(sw);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
    assert_eq!(window.get_view_y(), 201.0);
    advance(&mut now, 200);
    {
        let theme = window.global::<probe::Theme>();
        let (width, _height, pixels) = render_frame(sw);
        let text = color_rgb(theme.get_text());
        let toolbar_height = (theme.get_control_height() + theme.get_space_16()).ceil() as usize;
        let center_x = width / 2;
        assert!(
            !pixels.iter().enumerate().any(|(index, pixel)| {
                let x = index % width;
                let y = index / width;
                (x as isize - center_x as isize).unsigned_abs() <= 90
                    && y < toolbar_height
                    && [pixel.red, pixel.green, pixel.blue] == text
            }),
            "窗口拉高到内容完全放得下后应隐藏“回到顶部”按钮"
        );
    }

    // 场景 B：只拉高一部分时直接夹到新上限，之后再滚一格滚轮不出现跳动
    sw.set_size(LogicalSize::new(960.0, 500.0));
    settle(sw);
    assert_eq!(wheel(&mut now, -1000.0), (201.0, 799.0));
    // 40*34 - (1200 - 201 - 78) = 439 = 201 + 238
    sw.set_size(LogicalSize::new(960.0, 1200.0));
    settle(sw);
    assert_eq!(
        (window.get_collapsed(), window.get_offset()),
        (201.0, 238.0)
    );
    assert_eq!(wheel(&mut now, -60.0), (201.0, 238.0));
    assert_eq!(wheel(&mut now, 60.0), (201.0, 178.0));
    // 再拉高到上限低于 collapse_range：40*34 - (1500 - 201 - 78) = 139
    sw.set_size(LogicalSize::new(960.0, 1500.0));
    settle(sw);
    assert_eq!((window.get_collapsed(), window.get_offset()), (139.0, 0.0));
    assert_eq!(window.get_view_y(), 62.0);
    assert_eq!(wheel(&mut now, 60.0), (79.0, 0.0));

    // 进行中且目标仍在范围内的滚动与回到顶部动画不被拉高打断
    sw.set_size(LogicalSize::new(960.0, 500.0));
    settle(sw);
    scroll_home(&window, sw);
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    dispatch_wheel(-120.0);
    settle(sw);
    advance(&mut now, 40);
    let mid_resize = window.get_collapsed() + window.get_offset();
    assert!(mid_resize > 0.0 && mid_resize < 120.0);
    sw.set_size(LogicalSize::new(960.0, 600.0));
    settle(sw);
    advance(&mut now, 150);
    assert_eq!((window.get_collapsed(), window.get_offset()), (120.0, 0.0));

    assert_eq!(wheel(&mut now, -180.0), (201.0, 99.0));
    let top_pos = LogicalPosition::new(
        sw.size().width as f32 / 2.0,
        (window.global::<probe::Theme>().get_control_height()
            + window.global::<probe::Theme>().get_space_16())
            / 2.0,
    );
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: top_pos });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: top_pos,
        button,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: top_pos,
            button,
        });
    settle(sw);
    advance(&mut now, 40);
    let mid_top = window.get_collapsed() + window.get_offset();
    assert!(mid_top > 0.0 && mid_top < 300.0);
    sw.set_size(LogicalSize::new(960.0, 550.0));
    settle(sw);
    advance(&mut now, 200);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));

    // 回到顶部按钮出现与消失的中间时刻透明度在 (0, 1) 之间，完全消失后不可见且点击无效
    sw.set_size(LogicalSize::new(960.0, 500.0));
    theme.set_mode(probe::ThemeMode::Light);
    theme.set_reduce_motion(false);
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(10.0, 10.0),
    });
    settle(sw);
    scroll_home(&window, sw);
    advance(&mut now, 200);
    let button_state = |win: &probe::CollapseProbe, sw: &Rc<MinimalSoftwareWindow>| {
        let theme = win.global::<probe::Theme>();
        let toolbar_bg = color_rgb(theme.get_bg());
        let text = color_rgb(theme.get_text());
        let view_y = win.get_view_y().round() as usize;
        let toolbar_h = (theme.get_control_height() + theme.get_space_16()).round() as usize;
        let (width, _, pixels) = render_frame(sw);
        let center_x = width / 2;
        let mut has_exact_text = false;
        let mut has_visible_change = false;
        for y in (view_y + 10)..(view_y + toolbar_h - 10) {
            for x in (center_x - 85)..(center_x + 85) {
                let px = pixels[y * width + x];
                let rgb = [px.red, px.green, px.blue];
                if rgb == text {
                    has_exact_text = true;
                }
                if rgb != toolbar_bg {
                    has_visible_change = true;
                }
            }
        }
        (has_exact_text, has_visible_change)
    };
    assert_eq!(button_state(&window, sw), (false, false));
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    dispatch_wheel(-350.0);
    settle(sw);
    advance(&mut now, 40);
    let (mid_in_exact, mid_in_changed) = button_state(&window, sw);
    assert!(
        !mid_in_exact && mid_in_changed,
        "回到顶部按钮出现中途应处于半透明过渡态：exact={mid_in_exact}, changed={mid_in_changed}"
    );
    advance(&mut now, 200);
    let (shown_exact, _) = button_state(&window, sw);
    assert!(shown_exact, "回到顶部按钮出现完成后应绘出完整文字色");

    // ui.md §4.3 / D238：回顶时延伸与列表同时在 160 ms 到顶，到达顶部后按钮开始 160 ms 飞出
    assert_eq!(
        (window.get_collapsed(), window.get_offset()),
        (201.0, 149.0)
    );
    click_back_top(&mut now);
    advance(&mut now, 80);
    assert!(window.get_collapsed() > 0.0 && window.get_offset() > 0.0);
    assert!(button_state(&window, sw).0, "未到顶前按钮仍完整显示");
    advance(&mut now, 80);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
    advance(&mut now, 40);
    let (mid_out_exact, mid_out_changed) = button_state(&window, sw);
    assert!(
        !mid_out_exact && mid_out_changed,
        "回到顶部后按钮应已开始飞出：exact={mid_out_exact}, changed={mid_out_changed}"
    );
    // 反向滚动打断后按正常规则重新显示
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    dispatch_wheel(-40.0);
    settle(sw);
    advance(&mut now, 200);
    assert!(window.get_collapsed() + window.get_offset() > 0.0);
    assert!(button_state(&window, sw).0, "打断回顶后按钮应重新显示");
    click_back_top(&mut now);
    advance(&mut now, 400);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
    assert_eq!(button_state(&window, sw), (false, false));
    let hidden_pos = LogicalPosition::new(
        sw.size().width as f32 / 2.0,
        window.get_view_y() + (theme.get_control_height() + theme.get_space_16()) / 2.0,
    );
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: hidden_pos,
    });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: hidden_pos,
        button,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: hidden_pos,
            button,
        });
    settle(sw);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
    assert_eq!(button_state(&window, sw), (false, false));

    // 工具行空白处、工具行按钮、表头行的滚轮均转给表格滚动（未延伸与延伸到顶）
    let wheel_at = |now: &mut Duration, position: LogicalPosition, delta_y: f32| {
        RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position,
                delta_x: 0.0,
                delta_y,
            });
        settle(sw);
        advance(now, 150);
        window.get_collapsed() + window.get_offset()
    };
    let toolbar_h = theme.get_control_height() + theme.get_space_16();
    let header_h = theme.get_row_height_table();
    let toolbar_blank = |view_y: f32| LogicalPosition::new(340.0, view_y + toolbar_h / 2.0);
    let toolbar_button = |view_y: f32| LogicalPosition::new(36.0, view_y + toolbar_h / 2.0);
    let header_row = |view_y: f32| LogicalPosition::new(400.0, view_y + toolbar_h + header_h / 2.0);

    // 未延伸时分别滚动工具行空白处、工具行按钮、表头
    for (name, pos) in [
        ("工具行空白处", toolbar_blank(201.0)),
        ("工具行按钮", toolbar_button(201.0)),
        ("表头", header_row(201.0)),
    ] {
        scroll_home(&window, sw);
        assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
        let next = wheel_at(&mut now, pos, -40.0);
        assert!(next > 0.0, "未延伸时在{name}滚动应增加总位移：after={next}");
    }

    // 延伸到顶后在这两行再滚，位移继续增加
    let mut total = wheel_at(&mut now, toolbar_blank(window.get_view_y()), -200.0);
    assert_eq!(window.get_collapsed(), 201.0);
    assert_eq!(window.get_view_y(), 0.0);
    for (name, pos) in [
        ("工具行空白处", toolbar_blank(0.0)),
        ("工具行按钮", toolbar_button(0.0)),
        ("表头", header_row(0.0)),
    ] {
        let next = wheel_at(&mut now, pos, -40.0);
        assert!(
            next > total,
            "延伸到顶后在{name}滚动应继续增加总位移：before={total}, after={next}"
        );
        total = next;
    }

    verify_effort_tip_and_row_hover_transitions(&window, sw, &mut now);
    verify_held_position_probe(&window, sw, &mut now);

    unfreeze_render_clock();
    window.hide().unwrap();
}

/// 减少动画下用一次大幅向回翻把探针表格直接送回顶部。
fn scroll_home(window: &probe::CollapseProbe, sw: &Rc<MinimalSoftwareWindow>) {
    let theme = window.global::<probe::Theme>();
    let reduced = theme.get_reduce_motion();
    theme.set_reduce_motion(true);
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, window.get_view_y() + 200.0),
            delta_x: 0.0,
            delta_y: 100_000.0,
        });
    settle(sw);
    theme.set_reduce_motion(reduced);
    settle(sw);
}

/// 保持位置超过自然上限时的滚动条与分页：滑块占满轨道且拖动不改变位置，
/// 加载态不收回延伸；回顶途中列表变短不打断回顶。
fn verify_held_position_probe(
    window: &probe::CollapseProbe,
    sw: &Rc<MinimalSoftwareWindow>,
    now: &mut Duration,
) {
    let data = window.global::<probe::LedgerData>();
    let theme = window.global::<probe::Theme>();
    sw.set_size(LogicalSize::new(960.0, 500.0));
    theme.set_reduce_motion(false);
    let set_rows = |count: usize| {
        data.set_requests(ModelRc::new(VecModel::from(vec![
            Default::default();
            count
        ])));
        settle(sw);
    };
    set_rows(40);
    scroll_home(window, sw);

    let advance = |now: &mut Duration, ms: u64| {
        let steps = ms.div_ceil(8).max(1);
        for i in 1..=steps {
            let dt = (ms as f64 * i as f64 / steps as f64).round() as u64;
            RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
            settle(sw);
        }
        *now += Duration::from_millis(ms);
    };
    let wheel = |now: &mut Duration, delta_y: f32| {
        RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(400.0, 340.0),
                delta_x: 0.0,
                delta_y,
            });
        settle(sw);
        advance(now, 180);
        (window.get_collapsed(), window.get_offset())
    };

    assert_eq!(wheel(now, -300.0), (201.0, 99.0));
    data.set_loading(true);
    set_rows(5);
    assert_eq!((window.get_collapsed(), window.get_offset()), (201.0, 0.0));
    data.set_loading(false);

    // 拖动占满轨道的滑块不改变位置
    let button = PointerEventButton::Left;
    let start = LogicalPosition::new(956.0, 200.0);
    let end = LogicalPosition::new(956.0, 120.0);
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: start });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: end });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button,
        });
    settle(sw);
    advance(now, 180);
    assert_eq!((window.get_collapsed(), window.get_offset()), (201.0, 0.0));

    // 减少动画下上限同样随向回滚下降
    theme.set_reduce_motion(true);
    assert_eq!(wheel(now, 51.0), (150.0, 0.0));
    assert_eq!(wheel(now, -100.0), (150.0, 0.0));
    theme.set_reduce_motion(false);

    // 回顶途中列表变短不打断回顶
    set_rows(40);
    assert_eq!(wheel(now, -300.0), (201.0, 249.0));
    advance(now, 200);
    let top = LogicalPosition::new(
        480.0,
        window.get_view_y() + (theme.get_control_height() + theme.get_space_16()) / 2.0,
    );
    RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: top });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: top,
        button,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: top,
            button,
        });
    settle(sw);
    advance(now, 40);
    let mid = window.get_collapsed();
    set_rows(5);
    assert!(mid > 0.0 && window.get_collapsed() == mid);
    advance(now, 400);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
}

/// 安装并授权虚构 Agent 插件：概览按钮组只保留已启用插件的选中。
fn install_agent_plugins(db_path: &Path, data_dir: &Path, ids: &[&str]) {
    install_agent_plugins_with_rules(db_path, data_dir, ids, "");
}

fn install_agent_plugins_with_rules(db_path: &Path, data_dir: &Path, ids: &[&str], rules: &str) {
    let plugins = data_dir.join("plugins");
    for id in ids {
        fs::create_dir_all(plugins.join(id)).unwrap();
        fs::write(
            plugins.join(id).join("plugin.toml"),
            format!(
                "[plugin]\napi_version=1\nid='{id}'\nname='{id}'\nversion='1.0.0'\nkind='agent'\nhomepage='https://example.com'\n{rules}"
            ),
        )
        .unwrap();
    }
    let (loaded, _) = app::usage::load_plugin_registry(db_path, &[], &plugins).unwrap();
    let conn = store::open(db_path).unwrap();
    for id in ids {
        let entry = loaded.iter().find(|p| p.id == *id).unwrap();
        let digest = &entry
            .digests
            .as_ref()
            .unwrap_or_else(|| panic!("虚构清单须通过校验：{:?}", entry.errors))
            .access;
        conn.execute("INSERT INTO plugins(id,enabled,approved_digest,extra_roots)VALUES(?1,1,?2,'[]') ON CONFLICT(id) DO UPDATE SET enabled=1,approved_digest=excluded.approved_digest",(*id, digest)).unwrap();
    }
}

/// 保留逐拍的定时器、异步回调与动画时钟，但不为无人读取的中间时刻反复光栅化整窗。
/// 首拍建立布局，末拍同步观测值；墨迹断言另取真实软件渲染帧。
fn advance_ledger_probe(sw: &Rc<MinimalSoftwareWindow>, now: &mut Duration, ms: u64) {
    let steps = ms.div_ceil(8).max(1);
    for i in 1..=steps {
        let dt = (ms * i + steps / 2) / steps;
        RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
        drain_offscreen_events();
        if i == 1 || i == steps {
            settle(sw);
        } else {
            slint::platform::update_timers_and_animations();
        }
    }
    *now += Duration::from_millis(ms);
}

/// 真实主窗口下的条件切换与刷新（ui.md §4.3 / D238）：
/// 插件、时间范围（含自定义日期）、维度、状态四个入口均直接回到顶部（offset = 0）且延伸量保持；
/// 结果到达前后都不得跳回旧位置；连续切换以最后一次为准；回顶动画途中切换条件立即停止；
/// 重复点击同一条件、后台入库刷新与更换展示币种都不回顶。
fn verify_reload_keeps_position(sw: &Rc<MinimalSoftwareWindow>) {
    use app::bridge::main_window::ui::{LedgerDimension as UiDimension, LedgerStatusFilter};

    let dir = TempDir::new("u-keep-ledger");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path());
    install_agent_plugins(&db_path, dir.path(), &["example-alpha"]);

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        // 只测界面读取，不启动用量扫描。
        user_plugin_dir: dir.path().join("no-usage-plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    sw.set_size(LogicalSize::new(960.0, 640.0));
    window.show().unwrap();
    views.window_shown();

    let data = window.global::<LedgerData>();
    let theme = window.global::<Theme>();
    let client_bar = window.global::<ClientBarData>();
    theme.set_reduce_motion(false);
    wait_rows(&data, 3);

    let mut now = render_time();
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    let advance = |now: &mut Duration, ms: u64| {
        advance_ledger_probe(sw, now, ms);
    };
    let wheel = |now: &mut Duration, delta_y: f32| {
        RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(400.0, 520.0),
                delta_x: 0.0,
                delta_y,
            });
        settle(sw);
        advance(now, 200);
        (data.get_list_collapsed(), data.get_list_offset())
    };
    let position = || (data.get_list_collapsed(), data.get_list_offset());
    let loaded = |now: &mut Duration| {
        pump_until(|| !data.get_loading(), Duration::from_secs(5));
        advance(now, 800);
        pump_until(|| !data.get_revealing(), Duration::from_secs(5));
        advance(now, 100);
    };
    // 发起条件切换：加载中与结果落地后均在顶部且延伸量为 expected_collapsed
    let reload =
        |now: &mut Duration, name: &str, expected: (f32, f32), change: &mut dyn FnMut()| {
            change();
            // 软件切换经零时长定时器派发；不绘制，避免查询结果在断言前落地
            slint::platform::update_timers_and_animations();
            assert!(data.get_loading(), "{name}：应发起重读");
            let before = (data.get_list_collapsed(), data.get_list_offset());
            assert_eq!(before, expected, "{name}：结果到达前应已回到顶部且延伸不变");
            loaded(now);
            assert_eq!(
                position(),
                expected,
                "{name}：重读后（加载中为 {before:?}）"
            );
        };
    let same_data_range = RangeSelection::Custom {
        start: date(2026, 12, 1).at(0, 0, 0, 0),
        end: Some(date(2026, 12, 9).at(0, 0, 0, 0)),
    };
    let empty_range = RangeSelection::Custom {
        start: date(2026, 12, 1).at(0, 0, 0, 0),
        end: Some(date(2026, 12, 1).at(1, 0, 0, 0)),
    };

    data.invoke_dimension_changed(UiDimension::Request);
    loaded(&mut now);
    assert_eq!(data.get_requests().row_count(), 201);

    // 只延伸一部分时四个入口都保持延伸量且表内偏移为 0
    let partial = wheel(&mut now, -100.0);
    assert_eq!(partial, (100.0, 0.0));
    reload(&mut now, "插件", partial, &mut || {
        client_bar.invoke_plugin_selected("example-alpha".into());
    });
    reload(&mut now, "时间范围", partial, &mut || {
        ruler.select(same_data_range);
    });
    reload(&mut now, "维度", partial, &mut || {
        data.invoke_dimension_changed(UiDimension::Model);
    });
    let model_groups = data.get_requests();
    assert!(model_groups.row_count() > 0);
    for row in model_groups.iter() {
        assert_eq!(row.row_kind, 0);
        assert_eq!(row.model_plugin_id, "example-alpha");
        assert_eq!(row.model_plugin_badge, "EX");
        assert_eq!(row.model_plugins, "example-alpha");
        assert!(row.suppress_model_icon);
    }
    reload(&mut now, "维度切回", partial, &mut || {
        data.invoke_dimension_changed(UiDimension::Request);
    });
    reload(&mut now, "未计价", partial, &mut || {
        data.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
    });
    assert_eq!(data.get_requests().row_count(), 1);
    reload(&mut now, "全部", partial, &mut || {
        data.invoke_status_filter_changed(LedgerStatusFilter::All);
    });

    // 冻结时钟，在旧行淡出前核对视口末行，底部露出一部分的行也要保留。
    let session = window.global::<app::bridge::main_window::ui::SessionData>();
    for (progress, height) in [(1.0, 70.0), (0.0, 34.0)] {
        session.set_progress(progress);
        let visible = (data.get_list_height() / height).ceil() as usize;
        assert!(visible > 1 && data.get_requests().row_count() > visible);
        data.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
        pump_until(|| !data.get_loading(), Duration::from_secs(5));
        assert!(data.get_revealing());
        assert_eq!(data.get_requests().row_count(), visible);
        loaded(&mut now);
        assert_eq!(data.get_requests().row_count(), 1);
        data.invoke_status_filter_changed(LedgerStatusFilter::All);
        loaded(&mut now);
    }

    // D238：表内有偏移时，四个切换入口均直接回到顶部（offset = 0）且延伸量保持不变
    let deep = wheel(&mut now, -200.0);
    assert!(deep.0 > 200.0 && deep.1 > 0.0, "{deep:?}");
    let extended = deep.0;
    reload(
        &mut now,
        "插件（有偏移回顶）",
        (extended, 0.0),
        &mut || {
            client_bar.invoke_plugin_selected("".into());
        },
    );
    let deep = wheel(&mut now, -200.0);
    assert!(deep.1 > 0.0, "{deep:?}");
    reload(
        &mut now,
        "时间范围（有偏移回顶）",
        (extended, 0.0),
        &mut || {
            ruler.select(seed_range());
        },
    );
    let deep = wheel(&mut now, -200.0);
    assert!(deep.1 > 0.0, "{deep:?}");
    reload(
        &mut now,
        "维度（有偏移回顶）",
        (extended, 0.0),
        &mut || {
            data.invoke_dimension_changed(UiDimension::Model);
        },
    );
    reload(
        &mut now,
        "维度切回（保持延伸）",
        (extended, 0.0),
        &mut || {
            data.invoke_dimension_changed(UiDimension::Request);
        },
    );
    let deep = wheel(&mut now, -200.0);
    assert!(deep.1 > 0.0, "{deep:?}");
    reload(
        &mut now,
        "状态筛选（有偏移回顶）",
        (extended, 0.0),
        &mut || {
            data.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
        },
    );
    assert_eq!(data.get_requests().row_count(), 1);
    reload(
        &mut now,
        "状态切回（保持延伸）",
        (extended, 0.0),
        &mut || {
            data.invoke_status_filter_changed(LedgerStatusFilter::All);
        },
    );

    // 减少动画下切换客户端同样直接回顶且延伸不变
    let deep = wheel(&mut now, -200.0);
    assert!(deep.1 > 0.0, "{deep:?}");
    theme.set_reduce_motion(true);
    reload(
        &mut now,
        "减少动画（回顶）",
        (extended, 0.0),
        &mut || {
            client_bar.invoke_plugin_selected("example-alpha".into());
        },
    );
    theme.set_reduce_motion(false);

    // 同一条件重复点击不回顶、保持位置
    let held = wheel(&mut now, -200.0);
    assert!(held.1 > 0.0, "{held:?}");
    client_bar.invoke_plugin_selected("example-alpha".into());
    ruler.select(seed_range());
    data.invoke_dimension_changed(UiDimension::Request);
    data.invoke_status_filter_changed(LedgerStatusFilter::All);
    advance(&mut now, 100);
    assert_eq!(position(), held, "同一条件重复点击不应回顶");

    // 更换展示币种不回顶、保持位置
    settings
        .update(|s| s.money.display = SettingsCurrency::Cny)
        .unwrap();
    advance(&mut now, 100);
    assert_eq!(position(), held, "更换展示币种不应回顶");
    settings
        .update(|s| s.money.display = SettingsCurrency::Usd)
        .unwrap();
    advance(&mut now, 100);
    assert_eq!(position(), held, "换回美元不应回顶");

    // 连续切换以最后一次为准，且回顶保持延伸
    client_bar.invoke_plugin_selected("".into());
    ruler.select(same_data_range);
    data.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
    loaded(&mut now);
    assert_eq!(position(), (extended, 0.0));
    assert_eq!(data.get_requests().row_count(), 1);
    data.invoke_status_filter_changed(LedgerStatusFilter::All);
    loaded(&mut now);

    // 回顶动画进行中切换条件：动画立即停止，保持当时延伸量且表内偏移为 0
    let _ = wheel(&mut now, -200.0);
    assert!(data.get_list_offset() > 0.0);
    let back_top_pos = LogicalPosition::new(
        sw.size().width as f32 / 2.0,
        theme.get_titlebar_height()
            + theme.get_client_bar_height()
            + theme.get_range_row_height()
            + (theme.get_control_height() + theme.get_space_16()) / 2.0,
    );
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: back_top_pos,
    });
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: back_top_pos,
        button: PointerEventButton::Left,
    });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: back_top_pos,
            button: PointerEventButton::Left,
        });
    settle(sw);
    advance(&mut now, 80);
    let mid_c = data.get_list_collapsed();
    assert!(mid_c > 0.0 && mid_c < extended && data.get_back_topping());
    ruler.select(seed_range());
    settle(sw);
    assert!(!data.get_back_topping(), "切换条件应立即停止回顶动画");
    assert!((data.get_list_collapsed() - mid_c).abs() <= 0.5);
    assert_eq!(data.get_list_offset(), 0.0);
    loaded(&mut now);
    assert!((data.get_list_collapsed() - mid_c).abs() <= 0.5);
    assert_eq!(data.get_list_offset(), 0.0);

    // 切到短列表：延伸保持、偏移归零，上限随向回滚下降
    let _ = wheel(&mut now, -300.0);
    let extended = data.get_list_collapsed();
    reload(&mut now, "短列表", (extended, 0.0), &mut || {
        data.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
    });
    assert_eq!(wheel(&mut now, -100.0), (extended, 0.0));
    let lowered = wheel(&mut now, 60.0);
    assert_eq!(lowered, (extended - 60.0, 0.0));
    assert_eq!(wheel(&mut now, -100.0), lowered);
    reload(&mut now, "空列表", (lowered.0, 0.0), &mut || {
        ruler.select(empty_range);
    });
    assert_eq!(data.get_requests().row_count(), 0);
    let lowest = wheel(&mut now, 40.0);
    assert_eq!(lowest, (lowered.0 - 40.0, 0.0));
    assert_eq!(wheel(&mut now, -100.0), lowest);
    reload(&mut now, "空列表换状态", (lowest.0, 0.0), &mut || {
        data.invoke_status_filter_changed(LedgerStatusFilter::All);
    });
    reload(&mut now, "恢复长列表", (lowest.0, 0.0), &mut || {
        ruler.select(seed_range());
    });
    assert_eq!(wheel(&mut now, -200.0).0, extended);

    // 定期刷新只做上方新增行补偿，不回顶
    wheel(&mut now, 100_000.0);
    let (collapsed_before, offset_before) = wheel(&mut now, -400.0);
    assert!(offset_before > 0.0);
    let insert_seq = data.get_insert_seq();
    write_records(
        &db_path,
        dir.path(),
        vec![record(
            6,
            60,
            "example-sonnet-4",
            Some("/workspace/team-a/service-core"),
            [1_000, 0, 0, 100],
        )],
    );
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(
        || data.get_insert_seq() == insert_seq + 1,
        Duration::from_secs(5),
    );
    settle(sw);
    assert_eq!(position(), (collapsed_before, offset_before + 34.0));

    unfreeze_render_clock();
    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// 第二个虚构软件：写入缓存为主、几乎没有新增输入，单独选中时收起“新增输入”列。
fn seed_beta_records(db_path: &Path, data_dir: &Path) {
    let mut conn = store::open(db_path).unwrap();
    let overrides = pricing::load_overrides(data_dir.join(pricing::OVERRIDES_FILE))
        .unwrap()
        .unwrap();
    let merged = pricing::merge_overrides(app::resources::builtin_prices(), &overrides).unwrap();
    let records: Vec<_> = (0u32..3)
        .map(|i| {
            let mut beta = record(
                2_000 + i,
                -30 - i64::from(i),
                "example-sonnet-4",
                Some("/workspace/team-a/service-core"),
                [10, 5_000, 90_000, 500],
            );
            beta.plugin_id = "example-beta".into();
            (beta, DuplicatePolicy::Ignore)
        })
        .collect();
    let file = FileState {
        plugin_id: "example-beta".into(),
        stream_id: "main".into(),
        path: data_dir.join("beta.jsonl"),
        file_key: "beta-1".into(),
        size: 1024,
        mtime: base_ts(),
        offset: 1024,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: base_ts(),
    };
    store::write_usage(
        &mut conn,
        &records,
        store::UsageFile::State(&file),
        &pricing::make_pricer(Arc::new(merged)),
        &TimeZone::system(),
    )
    .unwrap();
}

/// 一行画面里各段文字的右缘（横向间隔超过 10px 视为另一列）。
fn ink_right_edges(
    pixels: &[PremultipliedRgbaColor],
    width: usize,
    y0: usize,
    y1: usize,
) -> Vec<usize> {
    let background = pixels[y0 * width + 1];
    let mut edges = Vec::new();
    let mut last: Option<usize> = None;
    for x in 0..width {
        let inked = (y0..y1).any(|y| {
            let px = pixels[y * width + x];
            u32::from(px.red.abs_diff(background.red))
                + u32::from(px.green.abs_diff(background.green))
                + u32::from(px.blue.abs_diff(background.blue))
                >= 24
        });
        if !inked {
            continue;
        }
        if let Some(previous) = last
            && x - previous > 10
        {
            edges.push(previous);
        }
        last = Some(x);
    }
    edges.extend(last);
    edges
}

/// 切换软件引起列数变化后表头与各行逐列对齐；主窗口各区右键关闭详情。
fn verify_plugin_columns_and_right_close(sw: &Rc<MinimalSoftwareWindow>) {
    use app::bridge::main_window::ui::LedgerDimension as UiDimension;

    // 墨迹检查依赖字形，用英文界面。
    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    app::i18n::apply(Some(english.messages));
    let dir = TempDir::new("u-columns-ledger");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path());
    seed_beta_records(&db_path, dir.path());
    install_agent_plugins(&db_path, dir.path(), &["example-alpha", "example-beta"]);

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        // 只测界面读取，不启动用量扫描。
        user_plugin_dir: dir.path().join("no-usage-plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    let (width, height) = (960.0, 640.0);
    sw.set_size(LogicalSize::new(width, height));
    window.show().unwrap();
    views.window_shown();

    let data = window.global::<LedgerData>();
    let theme = window.global::<Theme>();
    let client_bar = window.global::<ClientBarData>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    wait_rows(&data, 3);

    let mut now = render_time();
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    let advance = |now: &mut Duration, ms: u64| {
        advance_ledger_probe(sw, now, ms);
    };
    let loaded = |now: &mut Duration| {
        pump_until(|| !data.get_loading(), Duration::from_secs(5));
        advance(now, 800);
        pump_until(|| !data.get_revealing(), Duration::from_secs(5));
        advance(now, 400);
    };
    data.invoke_dimension_changed(UiDimension::Request);
    loaded(&mut now);

    let row_h = theme.get_row_height_table();
    let list_top = || height - data.get_list_height();
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(1.0, 1.0),
    });
    let assert_aligned = |tag: &str, hidden: (bool, bool)| {
        let plugin = client_bar.get_selected_plugin_id();
        for row in data.get_requests().iter().filter(|row| row.row_kind == 1) {
            assert!(!row.model_plugin_id.is_empty(), "{tag}：退场不能清空行身份");
            assert_eq!(row.suppress_model_icon, !plugin.is_empty(), "{tag}");
            if !plugin.is_empty() {
                assert_eq!(row.model_plugin_id, plugin, "{tag}");
            }
        }
        assert_eq!(
            (data.get_hide_input(), data.get_hide_cache_write()),
            hidden,
            "{tag}"
        );
        let (pw, _, pixels) = render_frame(sw);
        let line = |top: f32| {
            ink_right_edges(
                &pixels,
                pw,
                (top + 4.0).round() as usize,
                (top + row_h - 4.0).round() as usize,
            )
        };
        let header = line(list_top() - row_h);
        assert!(header.len() >= 6, "{tag}：表头列 {header:?}");
        for index in 0..3 {
            let row = line(list_top() + row_h * index as f32);
            // 右侧四列都是右对齐数字列，逐列比较右缘
            for back in 1..=4 {
                let (h, r) = (header[header.len() - back], row[row.len() - back]);
                assert!(
                    h.abs_diff(r) <= 2,
                    "{tag} 第 {index} 行倒数第 {back} 列：表头 {header:?}，行 {row:?}"
                );
            }
        }
    };
    let select = |plugin: &str| client_bar.invoke_plugin_selected(plugin.into());

    assert_aligned("全部", (false, false));
    for (plugin, hidden) in [
        ("example-alpha", (false, true)),
        ("example-beta", (true, false)),
        ("example-alpha", (false, true)),
        ("", (false, false)),
        ("example-beta", (true, false)),
    ] {
        select(plugin);
        loaded(&mut now);
        assert_aligned(plugin, hidden);
    }
    // 不等结果连续切换，只有最后一次生效
    for plugin in ["", "example-beta", "example-alpha"] {
        select(plugin);
        settle(sw);
    }
    loaded(&mut now);
    assert_aligned("连续切换", (false, true));

    // —— 右键关闭详情 ——
    let click = |now: &mut Duration, x: f32, y: f32, button: PointerEventButton| {
        let position = LogicalPosition::new(x, y);
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        window
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        settle(sw);
        advance(now, 600);
    };
    let row_y = |index: usize| list_top() + row_h * (index as f32 + 0.5);
    let closed = |tag: &str| {
        assert!(!data.get_drawer_open(), "{tag}：应关闭详情");
        assert_eq!(data.get_selected_request_id(), -1, "{tag}：不应选中行");
    };
    let toolbar_y = list_top() - row_h - (theme.get_control_height() + theme.get_space_16()) / 2.0;
    let title = theme.get_titlebar_height();
    let clients = theme.get_client_bar_height();
    let range = theme.get_range_row_height();
    let readouts = title + clients + range + theme.get_space_12();
    let chart = readouts + theme.get_overview_readout_height();
    let targets = [
        ("标题栏", width / 2.0, title / 2.0),
        ("页签", 48.0, title / 2.0),
        ("插件排", 48.0, title + clients / 2.0),
        ("时间筛选", 48.0, title + clients + range / 2.0),
        (
            "指标",
            64.0,
            readouts + theme.get_overview_readout_height() / 2.0,
        ),
        (
            "图表",
            64.0,
            chart + theme.get_overview_chart_height() / 2.0,
        ),
        (
            "额度区域",
            width - 96.0,
            readouts + theme.get_control_height(),
        ),
        ("行", 120.0, row_y(1)),
        ("表头", 120.0, list_top() - row_h / 2.0),
        ("工具行", 480.0, toolbar_y),
        ("抽屉标题", width - 120.0, toolbar_y + row_h),
        ("抽屉内容", width - 120.0, row_y(3)),
        ("抽屉空白", width - 20.0, height - 20.0),
    ];
    for (tag, x, y) in targets {
        click(&mut now, 120.0, row_y(0), PointerEventButton::Left);
        assert!(data.get_drawer_open(), "{tag}：左键应打开详情");
        click(&mut now, x, y, PointerEventButton::Right);
        closed(tag);
    }
    // 抽屉展开动画的起点，额度区尚未被抽屉盖住；同一右键也必须在窗口层生效。
    data.set_drawer_open(true);
    click(
        &mut now,
        width - 96.0,
        readouts + theme.get_control_height(),
        PointerEventButton::Right,
    );
    closed("抽屉进入前的额度区");
    // 详情未打开时右键无动作
    click(&mut now, 120.0, row_y(1), PointerEventButton::Right);
    closed("未打开");
    // 详情打开时左键与滚轮照常落到下层
    click(&mut now, 120.0, row_y(0), PointerEventButton::Left);
    let selected = data.get_selected_request_id();
    click(&mut now, 120.0, row_y(1), PointerEventButton::Left);
    assert!(data.get_drawer_open());
    assert_ne!(data.get_selected_request_id(), selected);
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(120.0, row_y(1)),
            delta_x: 0.0,
            delta_y: -60.0,
        });
    settle(sw);
    advance(&mut now, 200);
    assert_eq!(data.get_list_collapsed(), 60.0);

    unfreeze_render_clock();
    app::i18n::apply(None);
    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// 思考等级悬停浮层（不按下指针）与相邻列表行悬停过渡（进入 40 ms / 离开 200 ms）。
fn verify_effort_tip_and_row_hover_transitions(
    window: &probe::CollapseProbe,
    sw: &Rc<MinimalSoftwareWindow>,
    now: &mut Duration,
) {
    let data = window.global::<probe::LedgerData>();
    let theme = window.global::<probe::Theme>();
    sw.set_size(LogicalSize::new(960.0, 500.0));
    theme.set_mode(probe::ThemeMode::Dark);
    theme.set_reduce_motion(false);
    data.set_requests(ModelRc::new(VecModel::from(vec![Default::default(); 1])));
    let rows = VecModel::from(
        [
            ("high +1", "high · 10\nlow · 5"),
            (
                "medium +2",
                "medium · 999,000\nlow · 500,000\nminimal · 100,000",
            ),
            ("", ""),
            ("", ""),
            ("", ""),
        ]
        .into_iter()
        .map(|(effort_text, effort_tip)| {
            let mut row = data.get_requests().row_data(0).unwrap();
            row.row_kind = 0;
            row.effort_text = effort_text.into();
            row.effort_tip = effort_tip.into();
            row
        })
        .collect::<Vec<_>>(),
    );
    data.set_requests(ModelRc::new(rows));
    settle(sw);
    scroll_home(window, sw);

    let advance = |now: &mut Duration, ms: u64| {
        let steps = ms.div_ceil(8).max(1);
        for i in 1..=steps {
            let dt = (ms as f64 * i as f64 / steps as f64).round() as u64;
            RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
            settle(sw);
        }
        *now += Duration::from_millis(ms);
    };
    let cols = window.get_columns();
    let effort_origin_x = cols.effort_x;
    let effort_center_x = cols.effort_x + cols.effort_w / 2.0;
    let view_y = window.get_view_y();
    let toolbar_h = theme.get_control_height() + theme.get_space_16();
    let row_h = theme.get_row_height_table();
    let row0_top = view_y + toolbar_h + row_h;
    let row0_y = row0_top + row_h / 2.0;
    let row1_top = row0_top + row_h;
    let row1_y = row1_top + row_h / 2.0;
    let tip0_top = (row1_top + theme.get_space_4()).round() as usize;
    let tip1_top = (row1_top + row_h + theme.get_space_4()).round() as usize;
    let tip_border = color_rgb(theme.get_outline_dim());
    let tip_surface = color_rgb(theme.get_surface());
    let dist_rgb = |a: [u8; 3], b: [u8; 3]| -> u32 {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum()
    };
    let is_between_rgb = |px: [u8; 3], a: [u8; 3], b: [u8; 3]| {
        dist_rgb(px, a) > 0
            && dist_rgb(px, b) > 0
            && dist_rgb(px, a) + dist_rgb(px, b) == dist_rgb(a, b)
    };

    let has_tip_border = |sw: &Rc<MinimalSoftwareWindow>, x0: usize, x1: usize, y: usize| {
        let (width, _, pixels) = render_frame(sw);
        let hits = (x0..x1)
            .filter(|&x| {
                let px = pixels[y * width + x];
                [px.red, px.green, px.blue] == tip_border
            })
            .count();
        hits * 4 >= (x1 - x0) * 3
    };
    let sample_border_px = |sw: &Rc<MinimalSoftwareWindow>, x: usize, y: usize| {
        let (width, _, pixels) = render_frame(sw);
        let px = pixels[y * width + x];
        [px.red, px.green, px.blue]
    };
    let sample_coords = |sw: &Rc<MinimalSoftwareWindow>, coords: &[(usize, usize, [u8; 3])]| {
        let (width, _, pixels) = render_frame(sw);
        coords
            .iter()
            .map(|&(x, y, _)| {
                let px = pixels[y * width + x];
                [px.red, px.green, px.blue]
            })
            .collect::<Vec<_>>()
    };
    let is_translucent = |full: &[(usize, usize, [u8; 3])], hidden: &[[u8; 3]], mid: &[[u8; 3]]| {
        full.iter()
            .zip(hidden)
            .zip(mid)
            .any(|((&(_, _, a), &b), &c)| c != a && c != b)
    };
    let origin = effort_origin_x.round() as usize;

    // 1. 悬停稳定 100ms 后用 120ms 渐显，移开渐隐并保留文字。换行必须重新等待与渐显。
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(10.0, 10.0),
    });
    advance(now, 400);
    assert!(!has_tip_border(sw, origin + 12, origin + 52, tip0_top));
    assert!(!has_tip_border(sw, origin + 12, origin + 100, tip1_top));
    let base_border0 = sample_border_px(sw, origin + 20, tip0_top);

    // 完整渐显并记录文字像素位置，供渐隐与再次渐显校验文字非空且半透明
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row0_y),
    });
    advance(now, 250);
    assert!(
        has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "仅移动指针并等待悬停延时与淡入结束后应完整显示浮层"
    );
    // 文字像素取与浮层底色差异明显的点（不依赖字体笔画能否达到纯文字色）
    let tip0_text_coords: Vec<(usize, usize, [u8; 3])> = {
        let (width, _, pixels) = render_frame(sw);
        let mut coords = Vec::new();
        for y in (tip0_top + 8)..(tip0_top + 36) {
            for x in (origin + 8)..(origin + 90) {
                let px = pixels[y * width + x];
                let rgb = [px.red, px.green, px.blue];
                if dist_rgb(rgb, tip_surface) >= 24 {
                    coords.push((x, y, rgb));
                }
            }
        }
        coords
    };
    assert!(
        !tip0_text_coords.is_empty(),
        "完全显示的思考等级浮层内应绘出文字像素"
    );

    // 移出单元格：渐隐中途（40ms）边框半透明，且原文字仍在（未清空）
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(60.0, row0_y),
    });
    advance(now, 40);
    let fade_out_border = sample_border_px(sw, origin + 20, tip0_top);
    assert!(
        is_between_rgb(fade_out_border, base_border0, tip_border),
        "渐隐 40ms 时浮层边框应为半透明过渡色：{tip_border:?} -> {fade_out_border:?} -> {base_border0:?}"
    );
    let fade_out_px = sample_coords(sw, &tip0_text_coords);
    advance(now, 120);
    assert!(
        !has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "指针移出思考等级单元格并等待渐隐结束后应隐藏浮层"
    );
    // 文字像素既不等于完全显示、也不等于完全隐藏时的值，即处于半透明过渡态（未被清空）
    let hidden_px = sample_coords(sw, &tip0_text_coords);
    assert!(
        is_translucent(&tip0_text_coords, &hidden_px, &fade_out_px),
        "渐隐 40ms 时思考等级浮层文字不应清空，应处于半透明过渡态"
    );

    // 再次进入单元格：渐显中途（40ms）边框与文字均处于半透明过渡态
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row0_y),
    });
    advance(now, 140);
    let fade_in_border = sample_border_px(sw, origin + 20, tip0_top);
    assert!(
        is_between_rgb(fade_in_border, base_border0, tip_border),
        "渐显 40ms 时浮层边框应为半透明过渡色：{base_border0:?} -> {fade_in_border:?} -> {tip_border:?}"
    );
    let fade_in_px = sample_coords(sw, &tip0_text_coords);
    assert!(
        is_translucent(&tip0_text_coords, &hidden_px, &fade_in_px),
        "渐显 40ms 时思考等级浮层文字应处于半透明过渡态"
    );
    advance(now, 120);
    assert!(has_tip_border(sw, origin + 12, origin + 52, tip0_top));

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row1_y),
    });
    settle(sw);
    assert!(
        !has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "直接移到第 1 行后旧行浮层应消失"
    );
    let base_border1 = sample_border_px(sw, origin + 20, tip1_top);
    advance(now, 80);
    assert_eq!(
        sample_border_px(sw, origin + 20, tip1_top),
        base_border1,
        "换行后不足等待时间，新提示不得抢先出现"
    );
    // 同一格内继续移动不重新计时。
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x + 1.0, row1_y),
    });
    advance(now, 60);
    assert!(
        is_between_rgb(
            sample_border_px(sw, origin + 20, tip1_top),
            base_border1,
            tip_border,
        ),
        "第二行也应从透明开始淡入"
    );
    advance(now, 120);
    assert!(has_tip_border(sw, origin + 12, origin + 100, tip1_top));

    // 项目维度不显示思考等级列，即使行数据带 effort_tip 也不出现浮层
    data.set_dimension(probe::LedgerDimension::Project);
    advance(now, 160);
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row0_y),
    });
    advance(now, 160);
    assert!(
        !has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "项目维度不应显示思考等级列或悬停浮层"
    );
    data.set_dimension(probe::LedgerDimension::Model);
    settle(sw);

    // 同一会话行切换来源筛选：只有“全部”时，标题列会在相同悬停延时后显示插件名。
    data.set_dimension(probe::LedgerDimension::Session);
    advance(now, 400);
    let source_x = window.get_columns().name_x;
    let mut rows: Vec<_> = data.get_requests().iter().collect();
    rows[0].model_plugin_id = "example-alpha".into();
    rows[0].model_plugins = "Example Alpha".into();
    rows[0].model_plugin_badge = "EA".into();
    rows[0].suppress_model_icon = false;
    data.set_requests(ModelRc::new(VecModel::from(rows)));
    for single in [false, true] {
        let mut row = data.get_requests().row_data(0).unwrap();
        row.suppress_model_icon = single;
        data.get_requests().set_row_data(0, row);
        window.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(source_x + 4.0, row0_y),
        });
        advance(now, 400);
        let left = source_x.round() as usize;
        assert_eq!(has_tip_border(sw, left + 12, left + 42, tip0_top), !single);
    }
    data.set_dimension(probe::LedgerDimension::Model);
    advance(now, 400);

    // 2. 指针从一行移到相邻行，在中间时刻两行背景色都处于过渡值
    let row_bg = color_rgb(theme.get_row_bg());
    let row_hover = color_rgb(theme.get_row_hover());
    let dist = |a: [u8; 3], b: [u8; 3]| -> u32 {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum()
    };
    let is_between = |px: [u8; 3]| {
        dist(px, row_bg) > 0
            && dist(px, row_hover) > 0
            && dist(px, row_bg) + dist(px, row_hover) == dist(row_bg, row_hover)
    };
    let sample_rows = |sw: &Rc<MinimalSoftwareWindow>| {
        let (width, _, pixels) = render_frame(sw);
        let x = 500usize;
        let p0 = pixels[row0_y.round() as usize * width + x];
        let p1 = pixels[row1_y.round() as usize * width + x];
        ([p0.red, p0.green, p0.blue], [p1.red, p1.green, p1.blue])
    };

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(500.0, row0_y),
    });
    settle(sw);
    advance(now, 400);
    assert_eq!(sample_rows(sw), (row_hover, row_bg));

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(500.0, row1_y),
    });
    settle(sw);
    advance(now, 20);
    let (mid0, mid1) = sample_rows(sw);
    assert!(
        is_between(mid0),
        "离开行在 20ms 时应处于过渡值：{row_hover:?} -> {mid0:?} -> {row_bg:?}"
    );
    assert!(
        is_between(mid1),
        "进入行在 20ms 时应处于过渡值：{row_bg:?} -> {mid1:?} -> {row_hover:?}"
    );

    advance(now, 80);
    let (leave_mid, enter_end) = sample_rows(sw);
    assert_eq!(enter_end, row_hover, "进入行在 100ms 时应已到悬停终值");
    assert!(
        is_between(leave_mid),
        "离开行在 100ms 时仍应处于过渡值：{leave_mid:?}"
    );

    advance(now, 100);
    assert_eq!(sample_rows(sw), (row_bg, row_hover));
}

/// 输出回到顶部按钮可见状态的浅色与深色离屏截图，并断言按钮文字已绘出。
fn shoot_back_to_top(
    window: &probe::CollapseProbe,
    sw: &Rc<MinimalSoftwareWindow>,
    shots: Option<&Path>,
) {
    let theme = window.global::<probe::Theme>();
    for (mode, suffix) in [
        (probe::ThemeMode::Light, "light"),
        (probe::ThemeMode::Dark, "dark"),
    ] {
        theme.set_mode(mode);
        let (width, height, pixels) = render_frame(sw);
        let text = color_rgb(theme.get_text());
        let toolbar_height = (theme.get_control_height() + theme.get_space_16()).ceil() as usize;
        let center_x = width / 2;
        assert!(
            pixels.iter().enumerate().any(|(index, pixel)| {
                let x = index % width;
                let y = index / width;
                (x as isize - center_x as isize).unsigned_abs() <= 90
                    && y < toolbar_height
                    && [pixel.red, pixel.green, pixel.blue] == text
            }),
            "滚动后应绘出“回到顶部”按钮文字"
        );
        if let Some(dir) = shots {
            write_png(
                &pixels,
                width,
                height,
                &dir.join(format!("ledger-back-to-top-{suffix}.png")),
            );
        }
    }
}

fn color_rgb(color: slint::Color) -> [u8; 3] {
    let color = color.to_argb_u8();
    [color.red, color.green, color.blue]
}

fn effort_column_content_dimensions_and_screenshots(sw: &Rc<MinimalSoftwareWindow>) {
    use app::bridge::main_window::ui::LedgerDimension as UiDimension;

    let sw = Rc::clone(sw);
    let dir = TempDir::new("u82-ledger-effort");
    let db_path = dir.path().join("pikatok.db");

    write_test_price_override(dir.path());

    let mut conn = store::open(&db_path).unwrap();
    store::rebuild_rollup(&mut conn, None, &TimeZone::system()).unwrap();
    drop(conn);

    let make = |id: u32,
                offset: i64,
                model: &str,
                cwd: Option<&str>,
                effort: Option<&str>,
                tokens: [u64; 4]| {
        let mut r = record(id, offset, model, cwd, tokens);
        r.effort = effort.map(str::to_owned);
        r
    };

    let proj_a = Some("/workspace/team-a/effort-proj");
    let alt_model = "EXAMPLE-SONNET-4";
    let records = vec![
        // 大小写变体按同一 id 合并。
        // high: 6000 (example-sonnet-4) + 5000 (alt_model) = 11000
        // medium: 8000 (alt_model)
        // xhigh: 2000 (example-sonnet-4)
        make(
            1,
            0,
            "example-sonnet-4",
            proj_a,
            Some("high"),
            [4_000, 1_000, 0, 1_000],
        ),
        make(
            2,
            -10,
            alt_model,
            proj_a,
            Some("high"),
            [3_000, 1_000, 0, 1_000],
        ),
        make(
            3,
            -20,
            alt_model,
            proj_a,
            Some("medium"),
            [5_000, 2_000, 0, 1_000],
        ),
        make(
            4,
            -30,
            "example-sonnet-4",
            proj_a,
            Some("xhigh"),
            [1_000, 500, 0, 500],
        ),
        // 无思考等级记录的已合并模型请求
        make(5, -40, "example-sonnet-4", proj_a, None, [1_000, 0, 0, 200]),
        // 未定价且无思考等级记录的模型
        make(
            6,
            -50,
            "example-no-effort-model",
            proj_a,
            None,
            [500, 0, 0, 100],
        ),
    ];
    write_records(&db_path, dir.path(), records);

    let window = MainWindow::new().unwrap();
    let (_signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, _writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    window.global::<Theme>().set_reduce_motion(true);
    window.show().unwrap();
    sw.set_size(LogicalSize::new(1085.0, 732.0));
    views.window_shown();

    let wait_loaded = |win: &MainWindow, sw: &Rc<MinimalSoftwareWindow>| {
        let data = win.global::<LedgerData>();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            drain_offscreen_events();
            settle(sw);
            if !data.get_loading() && !data.get_revealing() && data.get_has_snapshot() {
                break;
            }
            assert!(Instant::now() < deadline, "等待账本加载超时");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait_loaded(&window, &sw);

    let ledger_data = window.global::<LedgerData>();

    // 1. 模型维度：多档合并写 "high +2"，悬停提示按用量从高到低；无记录写 "—"。
    assert_eq!(ledger_data.get_dimension(), UiDimension::Model);
    let model_rows: Vec<_> = ledger_data.get_requests().iter().collect();
    let merged_row = model_rows
        .iter()
        .find(|r| r.row_kind == 0 && r.name_text == "example-sonnet-4")
        .expect("应有合并后的模型汇总行");
    assert_eq!(merged_row.effort_text.as_str(), "high +2");
    assert_eq!(
        merged_row.effort_tip.as_str(),
        "high · 11K\nmedium · 8,000\nxhigh · 2,000"
    );
    let no_effort_row = model_rows
        .iter()
        .find(|r| r.row_kind == 0 && r.name_text == "example-no-effort-model")
        .expect("应有无记录的模型汇总行");
    assert_eq!(no_effort_row.effort_text.as_str(), "—");
    assert_eq!(no_effort_row.effort_tip.as_str(), "");

    let shot_dir = std::env::var_os("PIKATOK_EFFORT_SHOTS")
        .map(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.screenshots/wrap-effort"));
    if let Some(dir) = &shot_dir {
        fs::create_dir_all(dir).unwrap();
    }

    let shoot_all = |dim_name: &str,
                     win: &MainWindow,
                     sw: &Rc<MinimalSoftwareWindow>,
                     shot_dir: Option<&PathBuf>| {
        let Some(dir) = shot_dir else {
            return;
        };
        let theme = win.global::<Theme>();
        for (mode, theme_name) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            theme.set_mode(mode);
            for (scale, scale_name) in [(1.0f32, "100"), (1.75f32, "175")] {
                sw.dispatch_event(WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
                sw.set_size(LogicalSize::new(1085.0, 678.0));
                let (w, h, pixels) = render_frame(sw);
                write_png(
                    &pixels,
                    w,
                    h,
                    &dir.join(format!("{dim_name}-{theme_name}-{scale_name}.png")),
                );
            }
        }
        sw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
        sw.set_size(LogicalSize::new(1085.0, 678.0));
    };

    shoot_all("model", &window, &sw, shot_dir.as_ref());

    // 2. 展开模型汇总行：逐条明细行显示原值与 "—"。
    let merged_key = merged_row.group_key.clone();
    ledger_data.invoke_group_toggled(merged_key);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        drain_offscreen_events();
        settle(&sw);
        if ledger_data.get_requests().iter().any(|r| r.row_kind == 1) {
            break;
        }
        assert!(Instant::now() < deadline, "等待展开明细超时");
        std::thread::sleep(Duration::from_millis(10));
    }
    let detail_efforts: Vec<_> = ledger_data
        .get_requests()
        .iter()
        .filter(|r| r.row_kind == 1)
        .map(|r| r.effort_text.to_string())
        .collect();
    assert_eq!(detail_efforts, vec!["high", "high", "medium", "xhigh", "—"]);

    // 3. 项目维度：界面不显示思考等级列，汇总行字段留空。
    ledger_data.invoke_dimension_changed(UiDimension::Project);
    wait_loaded(&window, &sw);
    let project_rows: Vec<_> = ledger_data.get_requests().iter().collect();
    let project_summary = project_rows
        .iter()
        .find(|r| r.row_kind == 0)
        .expect("应有项目汇总行");
    assert_eq!(project_summary.effort_text.as_str(), "");
    assert_eq!(project_summary.effort_tip.as_str(), "");
    shoot_all("project", &window, &sw, shot_dir.as_ref());

    // 4. 请求维度：逐条请求显示原值，无记录显示 "—"。
    ledger_data.invoke_dimension_changed(UiDimension::Request);
    wait_loaded(&window, &sw);
    let req_efforts: Vec<_> = ledger_data
        .get_requests()
        .iter()
        .filter(|r| r.row_kind == 1)
        .map(|r| r.effort_text.to_string())
        .collect();
    assert_eq!(
        req_efforts,
        vec!["high", "high", "medium", "xhigh", "—", "—"]
    );
    shoot_all("request", &window, &sw, shot_dir.as_ref());

    // 5. 会话维度：切换正常且汇总行不含思考等级文字。
    ledger_data.invoke_dimension_changed(UiDimension::Session);
    wait_loaded(&window, &sw);
    assert_eq!(ledger_data.get_dimension(), UiDimension::Session);
    for row in ledger_data.get_requests().iter() {
        assert_eq!(row.effort_text.as_str(), "");
    }

    window.hide().unwrap();
}

/// 返回概览时恢复表格位置（ui.md §4.3）：
/// a. 概览滚到延伸+表内偏移后进入设置再返回，位置一致；
/// b. 同样状态进入设置、隐藏窗口再显示后返回概览，位置一致；
/// c. 切换维度、结果返回前进入设置再返回，延伸保持且显示新维度；
/// d. 返回概览后尚未布局就再次离开，再返回仍为最初位置；
/// e. 返回概览时列表为空，之后新增数据，延伸保持且不跳滚；
/// g. 回到顶部按钮动画中途或点击后立即进入设置再返回，停在顶部。
fn verify_resume_overview_position(sw: &Rc<MinimalSoftwareWindow>) {
    use app::bridge::main_window::ui::LedgerDimension as UiDimension;

    let dir = TempDir::new("fe-fix-g-resume");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path());

    let window = MainWindow::new().unwrap();
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    sw.set_size(LogicalSize::new(960.0, 640.0));
    window.show().unwrap();
    views.window_shown();

    let data = window.global::<LedgerData>();
    let theme = window.global::<Theme>();
    theme.set_reduce_motion(false);
    wait_rows(&data, 3);

    let mut now = render_time();
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    let advance = |now: &mut Duration, ms: u64, drain: bool| {
        let steps = ms.div_ceil(8).max(1);
        for i in 1..=steps {
            let dt = (ms as f64 * i as f64 / steps as f64).round() as u64;
            RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
            if drain {
                drain_offscreen_events();
            }
            settle(sw);
        }
        *now += Duration::from_millis(ms);
    };
    let scroll_down = |now: &mut Duration, delta_y: f32| {
        RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(400.0, 520.0),
                delta_x: 0.0,
                delta_y,
            });
        settle(sw);
        advance(now, 180, true);
    };
    let wait_bg = || {
        let until = Instant::now() + Duration::from_millis(120);
        while Instant::now() < until {
            drain_offscreen_events();
            std::thread::sleep(Duration::from_millis(5));
        }
        drain_offscreen_events();
    };
    let open_settings = || {
        window.set_settings_open(true);
        window.invoke_settings_toggled(true);
        settle(sw);
        assert_eq!(views.page(), Some(Page::Settings));
    };
    let close_settings = || {
        window.set_settings_open(false);
        window.invoke_settings_toggled(false);
        assert_eq!(views.page(), Some(Page::Overview));
    };

    // 切到请求维度并滚到上半区收起且表内也有偏移
    data.invoke_dimension_changed(UiDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(data.get_requests().row_count(), 201);
    scroll_down(&mut now, -300.0);
    let collapsed = data.get_list_collapsed();
    let offset = data.get_list_offset();
    assert!(
        collapsed > 0.0 && offset > 0.0,
        "应同时有延伸与表内偏移：collapsed={collapsed}, offset={offset}"
    );

    // a. 进入设置再返回，位置一致
    open_settings();
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 100, true);
    assert!(
        (data.get_list_collapsed() - collapsed).abs() <= 0.5
            && (data.get_list_offset() - offset).abs() <= 0.5,
        "a. 返回概览后位置应一致：expected=({collapsed}, {offset}), actual=({}, {})",
        data.get_list_collapsed(),
        data.get_list_offset()
    );

    // b. 同样状态进入设置，隐藏窗口再显示，返回概览，位置一致
    open_settings();
    views.window_hidden();
    assert_eq!(views.page(), None);
    views.window_shown();
    assert_eq!(views.page(), Some(Page::Settings));
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 100, true);
    assert!(
        (data.get_list_collapsed() - collapsed).abs() <= 0.5
            && (data.get_list_offset() - offset).abs() <= 0.5,
        "b. 设置页隐藏再显示后返回概览位置应一致：expected=({collapsed}, {offset}), actual=({}, {})",
        data.get_list_collapsed(),
        data.get_list_offset()
    );

    // b 附：停在概览页隐藏再显示，位置同样保留
    views.window_hidden();
    assert_eq!(views.page(), None);
    views.window_shown();
    assert_eq!(views.page(), Some(Page::Overview));
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 100, true);
    assert!(
        (data.get_list_collapsed() - collapsed).abs() <= 0.5
            && (data.get_list_offset() - offset).abs() <= 0.5,
        "b. 概览页隐藏再显示后位置应一致：expected=({collapsed}, {offset}), actual=({}, {})",
        data.get_list_collapsed(),
        data.get_list_offset()
    );

    // c. 概览滚动后切换维度，结果返回前进入设置再返回：延伸保持，短列表偏移归零
    data.invoke_dimension_changed(UiDimension::Project);
    settle(sw);
    open_settings();
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert!(!data.get_revealing(), "c. 返回后波浪刷新应已结束");
    assert!(
        (data.get_list_collapsed() - collapsed).abs() <= 0.5,
        "c. 返回后收起量应保持：expected={collapsed}, actual={}",
        data.get_list_collapsed()
    );
    assert_eq!(data.get_list_offset(), 0.0, "c. 返回后表内偏移应为 0");
    assert_eq!(
        names(&data),
        [
            "team-b/service-core",
            "team-a/service-core",
            "super-long-project-repository-name-for-truncation",
            "未知项目",
        ]
    );

    // d. 返回概览后尚未布局完成就再次离开，再返回：收起量与表格偏移都与最初一致
    data.invoke_dimension_changed(UiDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    scroll_down(&mut now, -300.0);
    let collapsed_d = data.get_list_collapsed();
    let offset_d = data.get_list_offset();
    assert!(collapsed_d > 0.0 && offset_d > 0.0);
    // d1. 返回后尚未绘制任何帧（LedgerView 尚未完成布局）就立即再次离开
    open_settings();
    close_settings();
    open_settings();
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 100, true);
    assert!(
        (data.get_list_collapsed() - collapsed_d).abs() <= 0.5
            && (data.get_list_offset() - offset_d).abs() <= 0.5,
        "d1. 尚未绘制即再次离开并返回后收起量与表内偏移应仍为最初位置：expected=({collapsed_d}, {offset_d}), actual=({}, {})",
        data.get_list_collapsed(),
        data.get_list_offset()
    );
    // d2. 返回后仅绘制首帧（不等定时器与后续布局），确认不会在 collapse_range=0 时提前恢复并清掉待恢复值
    open_settings();
    close_settings();
    {
        let size = sw.size();
        let mut buffer =
            vec![PremultipliedRgbaColor::default(); size.width as usize * size.height as usize];
        slint::platform::update_timers_and_animations();
        sw.request_redraw();
        sw.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, size.width as usize);
        });
    }
    if data.get_returning_to_page() {
        assert_eq!(
            data.get_list_collapsed(),
            0.0,
            "d2. 待恢复期间收起量应仍为 0"
        );
        assert_eq!(
            data.get_list_offset(),
            0.0,
            "d2. 待恢复期间表内偏移应仍为 0"
        );
    } else {
        assert!(
            (data.get_list_collapsed() - collapsed_d).abs() <= 0.5
                && (data.get_list_offset() - offset_d).abs() <= 0.5,
            "d2. 首帧若已恢复则收起量与表内偏移必须分别正确（不得把总偏移写入表内偏移）：expected=({collapsed_d}, {offset_d}), actual=({}, {})",
            data.get_list_collapsed(),
            data.get_list_offset()
        );
    }
    open_settings();
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 100, true);
    assert!(
        (data.get_list_collapsed() - collapsed_d).abs() <= 0.5
            && (data.get_list_offset() - offset_d).abs() <= 0.5,
        "d2. 尚未布局完成即再次离开并返回后收起量与表内偏移应仍为最初位置：expected=({collapsed_d}, {offset_d}), actual=({}, {})",
        data.get_list_collapsed(),
        data.get_list_offset()
    );

    // e. 返回概览时列表为空，之后加入数据：延伸保持且不跳滚
    open_settings();
    {
        let mut conn = store::open(&db_path).unwrap();
        store::reset_file(
            &mut conn,
            "example-alpha",
            "main",
            &dir.path().join("alpha.jsonl"),
            &TimeZone::system(),
        )
        .unwrap();
    }
    close_settings();
    pump_until(
        || !data.get_loading() && data.get_requests().row_count() == 0,
        Duration::from_secs(5),
    );
    advance(&mut now, 500, true);
    assert!(!data.get_revealing());
    assert!((data.get_list_collapsed() - collapsed_d).abs() <= 0.5);
    assert_eq!(data.get_list_offset(), 0.0);

    seed_ledger_db(&db_path, dir.path());
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(
        || !data.get_loading() && data.get_requests().row_count() > 200,
        Duration::from_secs(5),
    );
    advance(&mut now, 500, true);
    assert!(!data.get_revealing());
    assert!(
        (data.get_list_collapsed() - collapsed_d).abs() <= 0.5,
        "e. 新增数据后延伸应保持"
    );
    assert_eq!(data.get_list_offset(), 0.0, "e. 新增数据后不应跳滚偏移");

    // f. 会话阅读器打开状态下进入设置再返回：首次恢复后收起量、普通表偏移与侧栏偏移分别正确
    {
        let extra_sessions: Vec<_> = (0u32..40)
            .map(|i| {
                let mut rec = record(
                    1000 + i,
                    -20_000 - i64::from(i) * 10,
                    "example-sonnet-4",
                    Some("/workspace/team-a/service-core"),
                    [1_000, 5_000, 0, 500],
                );
                rec.session = Some(format!("sess-resume-{i:02}"));
                rec
            })
            .collect();
        write_records(&db_path, dir.path(), extra_sessions);
    }
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    data.invoke_dimension_changed(UiDimension::Session);
    pump_until(
        || !data.get_loading() && data.get_requests().row_count() >= 40,
        Duration::from_secs(5),
    );
    advance(&mut now, 500, true);
    scroll_down(&mut now, -320.0);
    let collapsed_s = data.get_list_collapsed();
    let table_offset_s = data.get_list_offset();
    assert!(
        collapsed_s > 0.0 && table_offset_s > 0.0,
        "f. 打开阅读器前应同时有延伸与表内偏移：collapsed={collapsed_s}, offset={table_offset_s}"
    );
    let session = window.global::<app::bridge::main_window::ui::SessionData>();
    let target_session = data.get_requests().row_data(0).unwrap();
    data.invoke_group_toggled(target_session.group_key.clone());
    assert!(session.get_opened());
    advance(&mut now, 400, true);
    assert!(session.get_progress() > 0.999);
    // 滚一下侧栏，确保侧栏偏移非零
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(100.0, 400.0),
            delta_x: 0.0,
            delta_y: -120.0,
        });
    advance(&mut now, 120, true);
    let side_offset_s = data.get_list_offset();
    let saved_table_s = session.get_saved_table_offset();
    assert!(
        (saved_table_s - table_offset_s).abs() <= 0.5,
        "f. 打开阅读器后保存的普通表偏移应不变：expected={table_offset_s}, actual={saved_table_s}"
    );
    assert!(
        side_offset_s > 0.0,
        "f. 侧栏滚动后偏移应大于 0：{side_offset_s}"
    );
    // 会话阅读器打开时在工具行与表头位置滚动，普通表格保存的位移不变
    for (name, y) in [("工具行", 22.0), ("表头", 56.0)] {
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(400.0, y),
                delta_x: 0.0,
                delta_y: -120.0,
            });
        advance(&mut now, 120, true);
        assert!(
            (session.get_saved_table_offset() - saved_table_s).abs() <= 0.5,
            "f. 会话阅读器打开时在{name}滚动，保存的普通表偏移应不变：expected={saved_table_s}, actual={}",
            session.get_saved_table_offset()
        );
    }

    open_settings();
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 100, true);
    assert!(
        (data.get_list_collapsed() - collapsed_s).abs() <= 0.5,
        "f. 阅读器返回概览后收起量应一致：expected={collapsed_s}, actual={}",
        data.get_list_collapsed()
    );
    assert!(
        (session.get_saved_table_offset() - saved_table_s).abs() <= 0.5,
        "f. 阅读器返回概览后保存的普通表偏移应一致：expected={saved_table_s}, actual={}",
        session.get_saved_table_offset()
    );
    assert!(
        (data.get_list_offset() - side_offset_s).abs() <= 0.5,
        "f. 阅读器返回概览后侧栏偏移应一致：expected={side_offset_s}, actual={}",
        data.get_list_offset()
    );

    // 关闭会话阅读器后，普通表格的收起量与表内偏移也应分别正确恢复
    assert!(data.invoke_handle_escape());
    advance(&mut now, 400, true);
    assert!(
        (data.get_list_collapsed() - collapsed_s).abs() <= 0.5
            && (data.get_list_offset() - saved_table_s).abs() <= 0.5,
        "f. 关闭阅读器后收起量与表内偏移应分别恢复：expected=({collapsed_s}, {saved_table_s}), actual=({}, {})",
        data.get_list_collapsed(),
        data.get_list_offset()
    );

    // g. 点击“回到顶部”按钮：动画中途与点击后立即进入设置再返回，均停在顶部
    data.invoke_dimension_changed(UiDimension::Request);
    settle(sw);
    wait_bg();
    advance(&mut now, 500, true);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    let click_back_top = |now: &mut Duration| {
        let pos = LogicalPosition::new(
            sw.size().width as f32 / 2.0,
            theme.get_titlebar_height()
                + theme.get_client_bar_height()
                + theme.get_range_row_height()
                + (theme.get_control_height() + theme.get_space_16()) / 2.0,
        );
        let button = PointerEventButton::Left;
        RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
        window
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: pos });
        window.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button,
        });
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased {
                position: pos,
                button,
            });
    };

    // g1. 动画进行到约一半（80 ms / 160 ms）时进入设置再返回
    scroll_down(&mut now, -300.0);
    advance(&mut now, 200, true);
    let before_g1 = data.get_list_collapsed() + data.get_list_offset();
    assert!(before_g1 > 0.0, "g1. 点击前应已滚动：{before_g1}");
    click_back_top(&mut now);
    settle(sw);
    advance(&mut now, 80, true);
    let mid_g1 = data.get_list_collapsed() + data.get_list_offset();
    assert!(
        data.get_back_topping(),
        "g1. 动画中途 back_topping 应为 true"
    );
    assert!(
        mid_g1 > 0.0 && mid_g1 < before_g1,
        "g1. 回顶动画中途位置应在 (0, {before_g1}) 之间：{mid_g1}"
    );
    open_settings();
    assert!(
        !data.get_back_topping(),
        "g1. 进入设置后 back_topping 应已复位为 false"
    );
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(data.get_list_collapsed(), 0.0, "g1. 返回后收起量应为 0");
    assert_eq!(data.get_list_offset(), 0.0, "g1. 返回后表内偏移应为 0");

    // g2. 点击回到顶部按钮后立即（未推进时间）进入设置再返回
    scroll_down(&mut now, -300.0);
    advance(&mut now, 200, true);
    let before_g2 = data.get_list_collapsed() + data.get_list_offset();
    assert!(before_g2 > 0.0, "g2. 点击前应已滚动：{before_g2}");
    click_back_top(&mut now);
    assert!(
        data.get_back_topping(),
        "g2. 点击后应立即将 back_topping 置为 true"
    );
    open_settings();
    assert!(
        !data.get_back_topping(),
        "g2. 进入设置后 back_topping 应已复位为 false"
    );
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(data.get_list_collapsed(), 0.0, "g2. 返回后收起量应为 0");
    assert_eq!(data.get_list_offset(), 0.0, "g2. 返回后表内偏移应为 0");

    // Esc 先关闭抽屉，不动列表；再按一次才像回顶按钮一样回滚与收回延伸。
    scroll_down(&mut now, -300.0);
    let before = (data.get_list_collapsed(), data.get_list_offset());
    assert!(before.0 > 0.0 && before.1 > 0.0);
    let escape = || {
        let text: slint::SharedString = slint::platform::Key::Escape.into();
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        settle(sw);
    };
    data.set_drawer_open(true);
    window.invoke_focus_shortcuts();
    escape();
    assert!(!data.get_drawer_open() && !data.get_back_topping());
    assert_eq!((data.get_list_collapsed(), data.get_list_offset()), before);
    escape();
    advance(&mut now, 80, true);
    assert!(data.get_back_topping() && data.get_list_collapsed() < before.0);
    advance(&mut now, 100, true);
    assert_eq!(
        (data.get_list_collapsed(), data.get_list_offset()),
        (0.0, 0.0)
    );
    escape();
    assert!(!data.get_back_topping());

    // h. 离开概览后改筛选：保留可容纳的位置，缩短到一行时只夹取表内偏移。
    theme.set_reduce_motion(true);
    scroll_down(&mut now, -300.0);
    let extension = data.get_list_collapsed();
    let offset = data.get_list_offset();
    assert!(extension > 0.0 && offset > 0.0);
    for (start, end, rows, expected_offset) in [
        (
            date(2026, 12, 1).at(0, 0, 0, 0),
            date(2026, 12, 9).at(0, 0, 0, 0),
            201,
            offset,
        ),
        (
            date(2026, 12, 7).at(14, 30, 0, 0),
            date(2026, 12, 7).at(14, 31, 0, 0),
            1,
            0.0,
        ),
    ] {
        open_settings();
        assert!(ruler.select(RangeSelection::Custom {
            start,
            end: Some(end),
        }));
        assert_eq!(views.page(), Some(Page::Settings));
        close_settings();
        wait_rows(&data, rows);
        advance_ledger_probe(sw, &mut now, 100);
        assert_eq!(data.get_list_collapsed(), extension);
        assert_eq!(data.get_list_offset(), expected_offset);
    }

    unfreeze_render_clock();
    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// 速率列与详情抽屉“速率”“首字时间”两行的显示（ui.md §4.3、plugin-spec.md §5）。
fn speed_and_first_token_column_and_drawer(sw: &Rc<MinimalSoftwareWindow>, shots: Option<&Path>) {
    use app::bridge::main_window::ui::LedgerDimension as UiDimension;

    let sw = Rc::clone(sw);
    let dir = TempDir::new("u90-ledger-speed");
    let db_path = dir.path().join("pikatok.db");

    write_test_price_override(dir.path());

    let mut conn = store::open(&db_path).unwrap();
    store::rebuild_rollup(&mut conn, None, &TimeZone::system()).unwrap();
    drop(conn);

    install_agent_plugins_with_rules(
        &db_path,
        dir.path(),
        &["example-alpha"],
        "first_token_estimated=true",
    );
    install_agent_plugins(&db_path, dir.path(), &["example-direct"]);
    let make = |id: u32,
                offset: i64,
                model: &str,
                output: u64,
                duration_ms: Option<u64>,
                first_token_ms: Option<u64>| {
        let mut r = record(
            id,
            offset,
            model,
            Some("/workspace/speed-proj"),
            [1_000, 0, 0, output],
        );
        if id == 2 {
            r.plugin_id = "example-direct".into();
        }
        r.duration_ms = duration_ms;
        r.first_token_ms = first_token_ms;
        r
    };

    let records = vec![
        // 有耗时、毫秒级首字时间：304 / 2s = 152 tok/s，首字时间 850 ms
        make(1, 0, "example-sonnet-4", 304, Some(2_000), Some(850)),
        // 有耗时、秒级首字时间：100 / 2s = 50 tok/s，首字时间 1.8 s
        make(2, -10, "example-sonnet-4", 100, Some(2_000), Some(1_800)),
        // 缺失耗时与首字时间：不计入分组平均速率
        make(3, -20, "example-sonnet-4", 5_000, None, None),
        // 另一模型全部缺失耗时
        make(4, -30, "example-no-speed-model", 100, None, None),
    ];
    write_records(&db_path, dir.path(), records);

    let window = MainWindow::new().unwrap();
    let (_signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.path().join("settings.toml"), None, signals).unwrap();
    let (writer, _writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.path().join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(seed_range(), &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.path().to_path_buf(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    window.global::<Theme>().set_reduce_motion(true);
    window.show().unwrap();
    sw.set_size(LogicalSize::new(1085.0, 732.0));
    views.window_shown();

    let wait_loaded = |win: &MainWindow, sw: &Rc<MinimalSoftwareWindow>| {
        let data = win.global::<LedgerData>();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            drain_offscreen_events();
            settle(sw);
            if !data.get_loading() && !data.get_revealing() && data.get_has_snapshot() {
                break;
            }
            assert!(Instant::now() < deadline, "等待账本加载超时");
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    wait_loaded(&window, &sw);

    let ledger_data = window.global::<LedgerData>();

    // 1. 模型汇总行：只按有耗时的两条计算 (304 + 100) / (2s + 2s) = 101 tok/s
    let model_rows: Vec<_> = ledger_data.get_requests().iter().collect();
    let sonnet_row = model_rows
        .iter()
        .find(|r| r.row_kind == 0 && r.name_text == "example-sonnet-4")
        .expect("应有 example-sonnet-4 汇总行");
    assert_eq!(sonnet_row.speed_text.as_str(), "101");
    assert_eq!(sonnet_row.speed_unit.as_str(), "tok/s");
    assert_eq!(sonnet_row.first_token_value.as_str(), "约1.3");
    assert_eq!(sonnet_row.first_token_unit.as_str(), "s");

    let no_speed_row = model_rows
        .iter()
        .find(|r| r.row_kind == 0 && r.name_text == "example-no-speed-model")
        .expect("应有 example-no-speed-model 汇总行");
    assert_eq!(no_speed_row.speed_text.as_str(), "—");
    assert_eq!(no_speed_row.speed_unit.as_str(), "");
    assert_eq!(no_speed_row.first_token_value.as_str(), "—");
    assert_eq!(no_speed_row.first_token_unit.as_str(), "");
    assert!(!ledger_data.get_show_first_token());
    ledger_data.set_show_first_token(true);
    assert!(!ledger_data.get_loading());
    assert_eq!(ledger_data.get_requests().row_count(), model_rows.len());

    // 项目合并不同插件；会话按来源分开，不应把一个插件的推算标记扩散给另一组。
    ledger_data.invoke_dimension_changed(UiDimension::Project);
    wait_loaded(&window, &sw);
    assert!(
        ledger_data
            .get_requests()
            .iter()
            .any(|r| r.row_kind == 0 && r.first_token_value == "约1.3")
    );
    ledger_data.invoke_dimension_changed(UiDimension::Session);
    wait_loaded(&window, &sw);
    let times: Vec<_> = ledger_data
        .get_requests()
        .iter()
        .filter(|r| r.row_kind == 0)
        .map(|r| r.first_token_value.to_string())
        .collect();
    assert!(times.iter().any(|v| v == "约850") && times.iter().any(|v| v == "1.8"));

    // 2. 请求维度：逐条显示速率与单位；缺耗时显示 "—"
    ledger_data.invoke_dimension_changed(UiDimension::Request);
    wait_loaded(&window, &sw);
    let req_rows: Vec<_> = ledger_data
        .get_requests()
        .iter()
        .filter(|r| r.row_kind == 1)
        .collect();
    assert_eq!(req_rows.len(), 4);
    let first_tokens: Vec<_> = req_rows
        .iter()
        .map(|r| (r.first_token_value.as_str(), r.first_token_unit.as_str()))
        .collect();
    assert_eq!(
        first_tokens,
        [("约850", "ms"), ("1.8", "s"), ("—", ""), ("—", "")]
    );
    assert_eq!(req_rows[0].speed_text.as_str(), "152");
    assert_eq!(req_rows[0].speed_unit.as_str(), "tok/s");
    assert_eq!(req_rows[1].speed_text.as_str(), "50");
    assert_eq!(req_rows[1].speed_unit.as_str(), "tok/s");
    assert_eq!(req_rows[2].speed_text.as_str(), "—");
    assert_eq!(req_rows[2].speed_unit.as_str(), "");
    assert_eq!(req_rows[3].speed_text.as_str(), "—");
    assert_eq!(req_rows[3].speed_unit.as_str(), "");
    shoot(&window, &sw, shots, "ledger-speed-table");

    // 3. 详情抽屉：毫秒、秒、缺失三种首字时间与速率格式
    ledger_data.invoke_request_selected(req_rows[0].row_id);
    settle(&sw);
    let detail = ledger_data.get_detail();
    assert_eq!(detail.speed_text.as_str(), "152");
    assert_eq!(detail.speed_unit.as_str(), "tok/s");
    assert_eq!(detail.first_token_text.as_str(), "约850 ms");
    shoot(&window, &sw, shots, "ledger-speed-drawer");

    ledger_data.invoke_request_selected(req_rows[1].row_id);
    settle(&sw);
    let detail = ledger_data.get_detail();
    assert_eq!(detail.speed_text.as_str(), "50");
    assert_eq!(detail.speed_unit.as_str(), "tok/s");
    assert_eq!(detail.first_token_text.as_str(), "1.8 s");

    ledger_data.invoke_request_selected(req_rows[2].row_id);
    settle(&sw);
    let detail = ledger_data.get_detail();
    assert_eq!(detail.speed_text.as_str(), "—");
    assert_eq!(detail.speed_unit.as_str(), "");
    assert_eq!(detail.first_token_text.as_str(), "—");

    let en = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    app::i18n::apply(Some(en.messages));
    ledger_data.invoke_request_selected(req_rows[0].row_id);
    settle(&sw);
    assert_eq!(
        ledger_data.get_detail().first_token_text.as_str(),
        "~850 ms"
    );
    assert_eq!(app::tr!("首字"), "TTFT");
    app::i18n::apply(None);
    window.hide().unwrap();
}

/// 校验表头与行共用列坐标、右对齐墨迹右缘与思考等级居中、hide_* 列隐藏与换位、
/// 列变化 240ms 过渡（含途中接续与减少动画）、1085/1800 宽度无重叠及展开侧栏宽 250。
fn verify_columns_alignment_transitions_and_sidebar(sw: &Rc<MinimalSoftwareWindow>) {
    let window = probe::CollapseProbe::new().unwrap();
    window.show().unwrap();
    let data = window.global::<probe::LedgerData>();
    let theme = window.global::<probe::Theme>();
    // 墨迹检查依赖字形：系统缺中文字体时中文画成空白，故第 1 至 4 段用英文界面（全部被测文字为 ASCII），
    // 第 5 段的中文侧栏宽检查前切回内置中文。
    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    app::i18n::apply(Some(english.messages));
    theme.set_mode(probe::ThemeMode::Light);
    theme.set_reduce_motion(false);
    window.set_reveal(0.0);
    data.set_hide_input(false);
    data.set_hide_cache_write(false);
    data.set_dimension(probe::LedgerDimension::Model);

    let make_row = |row_kind: i32, effort: &str, cost: &str| probe::LedgerRequestItem {
        row_kind,
        group_key: if row_kind == 0 {
            "g-align".into()
        } else {
            "".into()
        },
        row_id: if row_kind == 0 { 0 } else { 1 },
        expanded: row_kind == 0,
        date_text: "12-07 14:30".into(),
        name_text: "Example Sonnet 4".into(),
        effort_text: effort.into(),
        effort_tip: "high · 10\nlow · 5".into(),
        cost_text: cost.into(),
        hit_rate_text: "92.5%".into(),
        input_text: "242.55K".into(),
        cache_read_text: "98.77M".into(),
        cache_write_text: "7,212".into(),
        output_text: "654.3K".into(),
        speed_text: "152".into(),
        // 末字符与表头 "Speed" 相同（同为 d、同字号），右缘比较不受不同末字形右侧留白差异影响
        speed_unit: "tok/d".into(),
        unpriced: row_kind == 1 && cost == "Unpriced",
        ..Default::default()
    };
    let req_model = Rc::new(VecModel::from(vec![
        make_row(0, "high", "$2.91"),
        make_row(1, "high", "$0.24"),
        make_row(1, "—", "Unpriced"),
    ]));
    data.set_requests(ModelRc::from(req_model.clone()));

    let mut now = render_time();
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    let advance = |now: &mut Duration, ms: u64| {
        let steps = ms.div_ceil(8).max(1);
        for i in 1..=steps {
            let dt = (ms as f64 * i as f64 / steps as f64).round() as u64;
            RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
            settle(sw);
        }
        *now += Duration::from_millis(ms);
    };

    // 将指针移开表体，避免悬停底色影响墨迹取样
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(10.0, 10.0),
    });

    let ink_bounds_x = |pixels: &[PremultipliedRgbaColor],
                        width: usize,
                        bg: [u8; 3],
                        x0: usize,
                        x1: usize,
                        y0: usize,
                        y1: usize|
     -> Option<(usize, usize)> {
        let mut min_x = usize::MAX;
        let mut max_x = 0usize;
        let mut found = false;
        for y in y0..y1 {
            for x in x0..x1 {
                let px = pixels[y * width + x];
                let d = u32::from(px.red.abs_diff(bg[0]))
                    + u32::from(px.green.abs_diff(bg[1]))
                    + u32::from(px.blue.abs_diff(bg[2]));
                if d >= 24 {
                    found = true;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        found.then_some((min_x, max_x))
    };

    // 1. 缩放 1.0 与 1.5 下检查全部右对齐列墨迹右缘差 ≤ 1.5px、思考等级中心差 ≤ 1px
    for scale in [1.0f32, 1.5f32] {
        sw.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        sw.set_size(LogicalSize::new(1085.0, 640.0));
        settle(sw);
        let (pw, _ph, pixels) = render_frame(sw);
        let cols = window.get_columns();
        let view_y = window.get_view_y();
        let toolbar_h = theme.get_control_height() + theme.get_space_16();
        let row_h = theme.get_row_height_table();
        let header_bg = color_rgb(theme.get_bg());
        let sum_bg = color_rgb(theme.get_row_bg());
        let sub_bg = color_rgb(theme.get_row_bg_sub());

        let y_range = |row_idx: f32| {
            let top = view_y + toolbar_h + row_h * row_idx;
            (
                ((top + 3.0) * scale).round() as usize,
                ((top + row_h - 3.0) * scale).round() as usize,
            )
        };
        let (hy0, hy1) = y_range(0.0);
        let (sy0, sy1) = y_range(1.0);
        let (dy0, dy1) = y_range(2.0);
        let (uy0, uy1) = y_range(3.0);

        let right_cols = [
            ("Actual cost", cols.cost_x, cols.cost_w),
            ("Hit rate", cols.hit_rate_x, cols.hit_rate_w),
            ("New input", cols.left_opt_x, cols.left_opt_w),
            ("Cache read", cols.cache_read_x, cols.cache_read_w),
            ("Cache write", cols.cw_right_x, cols.cw_right_w),
            ("Output", cols.output_x, cols.output_w),
            ("Speed", cols.speed_x, cols.speed_w),
        ];
        println!("[align] scale={scale:.1} width=1085");
        for (label, cx, cw) in right_cols {
            let x0 = (cx * scale).floor().max(0.0) as usize;
            let x1 = ((cx + cw) * scale).ceil().min(pw as f32) as usize;
            let (_, h_max) =
                ink_bounds_x(&pixels, pw, header_bg, x0, x1, hy0, hy1).expect("表头应有墨迹");
            let (_, s_max) =
                ink_bounds_x(&pixels, pw, sum_bg, x0, x1, sy0, sy1).expect("汇总行应有墨迹");
            let (_, d_max) =
                ink_bounds_x(&pixels, pw, sub_bg, x0, x1, dy0, dy1).expect("明细行应有墨迹");
            let h_r = (h_max + 1) as f32 / scale;
            let s_r = (s_max + 1) as f32 / scale;
            let d_r = (d_max + 1) as f32 / scale;
            let ds = (s_r - h_r).abs();
            let dd = (d_r - h_r).abs();
            println!(
                "[align]   {label}: header_r={h_r:.2} sum_r={s_r:.2} (diff={ds:.2}) detail_r={d_r:.2} (diff={dd:.2})"
            );
            assert!(
                ds <= 1.5 && dd <= 1.5,
                "scale={scale} 列「{label}」右缘差超限：sum_diff={ds:.2}, detail_diff={dd:.2}"
            );
        }

        // 未计价行的命中率列正常显示
        let hx0 = (cols.hit_rate_x * scale).floor().max(0.0) as usize;
        let hx1 = ((cols.hit_rate_x + cols.hit_rate_w) * scale)
            .ceil()
            .min(pw as f32) as usize;
        assert!(
            ink_bounds_x(&pixels, pw, sub_bg, hx0, hx1, uy0, uy1).is_some(),
            "未计价行的命中率列应正常渲染墨迹"
        );

        // 思考等级列居中：标题与数据中心差 ≤ 1px
        let ex0 = (cols.effort_x * scale).floor().max(0.0) as usize;
        let ex1 = ((cols.effort_x + cols.effort_w) * scale)
            .ceil()
            .min(pw as f32) as usize;
        let (eh0, eh1) =
            ink_bounds_x(&pixels, pw, header_bg, ex0, ex1, hy0, hy1).expect("思考等级标题应有墨迹");
        let (es0, es1) =
            ink_bounds_x(&pixels, pw, sum_bg, ex0, ex1, sy0, sy1).expect("汇总思考等级应有墨迹");
        let (ed0, ed1) =
            ink_bounds_x(&pixels, pw, sub_bg, ex0, ex1, dy0, dy1).expect("明细思考等级应有墨迹");
        let hc = (eh0 + eh1 + 1) as f32 / 2.0 / scale;
        let sc = (es0 + es1 + 1) as f32 / 2.0 / scale;
        let dc = (ed0 + ed1 + 1) as f32 / 2.0 / scale;
        let cs = (sc - hc).abs();
        let cd = (dc - hc).abs();
        println!(
            "[align]   思考等级(居中): header_c={hc:.2} sum_c={sc:.2} (diff={cs:.2}) detail_c={dc:.2} (diff={cd:.2})"
        );
        assert!(
            cs <= 1.0 && cd <= 1.0,
            "scale={scale} 思考等级居中差超限：sum_diff={cs:.2}, detail_diff={cd:.2}"
        );
    }

    sw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    sw.set_size(LogicalSize::new(1085.0, 640.0));
    settle(sw);

    let assert_no_overlap = |tag: &str, c: &probe::LedgerColumns, win_w: f32| {
        let mut ranges = vec![
            ("arrow", c.arrow_x, c.arrow_w),
            ("date", c.date_x, c.date_w),
            ("name", c.name_x, c.name_w),
            ("cost", c.cost_x, c.cost_w),
            ("hit_rate", c.hit_rate_x, c.hit_rate_w),
            ("cache_read", c.cache_read_x, c.cache_read_w),
            ("output", c.output_x, c.output_w),
            ("speed", c.speed_x, c.speed_w),
        ];
        if c.effort_w > 0.01 {
            ranges.push(("effort", c.effort_x, c.effort_w));
        }
        if c.left_opt_w > 0.01 {
            ranges.push(("left_opt", c.left_opt_x, c.left_opt_w));
        }
        if c.cw_right_w > 0.01 {
            ranges.push(("cw_right", c.cw_right_x, c.cw_right_w));
        }
        if c.first_token_w > 0.01 {
            ranges.push(("first_token", c.first_token_x, c.first_token_w));
        }
        ranges.sort_by(|a, b| a.1.total_cmp(&b.1));
        for pair in ranges.windows(2) {
            let (n1, x1, w1) = pair[0];
            let (n2, x2, _) = pair[1];
            assert!(
                x1 + w1 <= x2 + 0.01,
                "{tag} width={win_w}: 列 {n1} ({x1}+{w1}={}) 与 {n2} ({x2}) 重叠",
                x1 + w1
            );
        }
        let speed_end = if c.first_token_w > 0.01 {
            c.first_token_x + c.first_token_w
        } else {
            c.speed_x + c.speed_w
        };
        assert!(
            (speed_end - (win_w - theme.get_table_pad_right())).abs() <= 0.1,
            "{tag} width={win_w}: 速率右缘 {speed_end} 应等于 {}",
            win_w - theme.get_table_pad_right()
        );
    };

    // 2. 四个维度的列集合与顺序 + 1085/1800 宽度无重叠 + 会话名称列随宽度变化
    theme.set_reduce_motion(true);
    for (dim, expect_effort) in [
        (probe::LedgerDimension::Request, true),
        (probe::LedgerDimension::Model, true),
        (probe::LedgerDimension::Project, false),
        (probe::LedgerDimension::Session, false),
    ] {
        data.set_dimension(dim);
        sw.set_size(LogicalSize::new(1085.0, 640.0));
        settle(sw);
        let c1085 = window.get_columns();
        assert_eq!(c1085.effort_o == 1.0, expect_effort);
        assert_eq!(c1085.effort_w > 0.0, expect_effort);
        assert_eq!(c1085.date_w, 88.0);
        if expect_effort {
            assert_eq!(c1085.effort_w, 88.0);
            assert!(c1085.name_x + c1085.name_w < c1085.effort_x);
            assert!(c1085.effort_x + c1085.effort_w < c1085.cost_x);
        } else {
            assert!(c1085.name_x + c1085.name_w < c1085.cost_x);
        }
        assert!(c1085.cost_x + c1085.cost_w < c1085.hit_rate_x);
        assert!(c1085.hit_rate_x + c1085.hit_rate_w < c1085.left_opt_x);
        assert!(c1085.left_opt_x + c1085.left_opt_w < c1085.cache_read_x);
        assert!(c1085.cache_read_x + c1085.cache_read_w < c1085.cw_right_x);
        assert!(c1085.cw_right_x + c1085.cw_right_w < c1085.output_x);
        assert!(c1085.output_x + c1085.output_w < c1085.speed_x);
        assert_no_overlap(&format!("{dim:?}"), &c1085, 1085.0);
        assert_eq!(c1085.first_token_w, 0.0);
        for width in [960.0, 1085.0] {
            sw.set_size(LogicalSize::new(width, 640.0));
            data.set_show_first_token(true);
            settle(sw);
            let with = window.get_columns();
            assert_eq!(with.first_token_w, theme.get_table_first_token_width());
            assert!(with.speed_x + with.speed_w < with.first_token_x);
            assert_no_overlap("首字", &with, width);
            data.set_show_first_token(false);
            settle(sw);
        }
        assert_eq!(window.get_columns(), c1085);

        sw.set_size(LogicalSize::new(1800.0, 640.0));
        settle(sw);
        let c1800 = window.get_columns();
        assert_no_overlap(&format!("{dim:?}"), &c1800, 1800.0);
        if dim == probe::LedgerDimension::Project {
            assert!((c1085.name_w - 180.0).abs() <= 0.01);
            assert!((c1800.name_w - 180.0).abs() <= 0.01);
            // 最小窗口宽（1085）与收窄宽度（960，使剩余 − 84×7 落在 120..180 内）下数字列不重叠且宽度不低于 84
            for w in [1085.0f32, 960.0f32] {
                sw.set_size(LogicalSize::new(w, 640.0));
                settle(sw);
                let cp = window.get_columns();
                assert_no_overlap("Project-narrow", &cp, w);
                assert!(
                    cp.num_w >= 84.0 - 0.01,
                    "项目维度 width={w} 数字列宽应 ≥ 84px，实际 {:.2}",
                    cp.num_w
                );
            }
            sw.set_size(LogicalSize::new(960.0, 640.0));
            settle(sw);
            let c960 = window.get_columns();
            assert!(
                c960.name_w < 180.0 && c960.name_w >= 120.0,
                "项目维度在 960px 下应按 clamp(剩余-84×列数, 120, 180) 收窄，实际 {:.2}",
                c960.name_w
            );
            sw.set_size(LogicalSize::new(1085.0, 640.0));
            settle(sw);
        }
        if dim == probe::LedgerDimension::Session {
            assert!(
                c1800.name_w > c1085.name_w,
                "会话维度名称列应随窗口变宽而增大：1085={}, 1800={}",
                c1085.name_w,
                c1800.name_w
            );
            assert!((c1800.name_w - 360.0).abs() <= 0.01);
        }
    }

    // 3. hide_input / hide_cache_write 各自的列位置
    sw.set_size(LogicalSize::new(1085.0, 640.0));
    data.set_dimension(probe::LedgerDimension::Model);
    data.set_hide_input(true);
    data.set_hide_cache_write(false);
    settle(sw);
    let c_hi = window.get_columns();
    assert_eq!(c_hi.input_o, 0.0);
    assert_eq!(c_hi.cw_left_o, 1.0);
    assert_eq!(c_hi.cw_right_o, 0.0);
    assert_eq!(c_hi.cw_right_w, 0.0);
    assert!(c_hi.left_opt_x + c_hi.left_opt_w < c_hi.cache_read_x);
    assert_no_overlap("hide_input", &c_hi, 1085.0);

    data.set_hide_input(false);
    data.set_hide_cache_write(true);
    settle(sw);
    let c_hcw = window.get_columns();
    assert_eq!(c_hcw.input_o, 1.0);
    assert_eq!(c_hcw.cw_left_o, 0.0);
    assert_eq!(c_hcw.cw_right_o, 0.0);
    assert_eq!(c_hcw.cw_right_w, 0.0);
    assert!(c_hcw.cache_read_x + c_hcw.cache_read_w + theme.get_space_8() - c_hcw.output_x <= 0.01);
    assert_no_overlap("hide_cache_write", &c_hcw, 1085.0);

    data.set_hide_input(true);
    data.set_hide_cache_write(true);
    settle(sw);
    let c_both = window.get_columns();
    assert_eq!(c_both.input_o, 0.0);
    assert_eq!(c_both.cw_left_o, 0.0);
    assert_eq!(c_both.cw_right_o, 0.0);
    assert_eq!(c_both.left_opt_w, 0.0);
    assert_eq!(c_both.cw_right_w, 0.0);
    assert_no_overlap("hide_both", &c_both, 1085.0);

    // 4. 切换维度过渡：中途表头与行同列 x 相等且在起止值之间，结束后到位；途中再次切换接续
    data.set_hide_input(false);
    data.set_hide_cache_write(false);
    data.set_dimension(probe::LedgerDimension::Model);
    settle(sw);
    let c_start = window.get_columns();
    data.set_dimension(probe::LedgerDimension::Session);
    settle(sw);
    let c_target_snap = {
        theme.set_reduce_motion(true);
        settle(sw);
        let t = window.get_columns();
        data.set_dimension(probe::LedgerDimension::Model);
        settle(sw);
        theme.set_reduce_motion(false);
        settle(sw);
        t
    };
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
    data.set_dimension(probe::LedgerDimension::Session);
    settle(sw);
    // 切换后立刻把行数据换成会话维度空 effort_text，验证淡出期间仍保留原文字
    req_model.set_row_data(0, make_row(0, "", "$2.91"));
    req_model.set_row_data(1, make_row(1, "", "$0.24"));
    advance(&mut now, 120);
    let c_mid = window.get_columns();
    assert!(
        c_mid.effort_o > 0.0 && c_mid.effort_o < 1.0,
        "120ms 时思考等级透明度应在 (0, 1) 内：{}",
        c_mid.effort_o
    );
    assert!(
        c_mid.cost_x < c_start.cost_x && c_mid.cost_x > c_target_snap.cost_x,
        "120ms 时实际消耗 x 应在起止之间：start={}, mid={}, target={}",
        c_start.cost_x,
        c_mid.cost_x,
        c_target_snap.cost_x
    );
    // 从渲染像素核对：120ms 时表头与行的「实际消耗」「缓存输入」「输出」「速率」右缘一致，
    // 且淡出中的思考等级列仍绘出文字
    {
        let (pw, _ph, pixels) = render_frame(sw);
        let view_y = window.get_view_y();
        let toolbar_h = theme.get_control_height() + theme.get_space_16();
        let row_h = theme.get_row_height_table();
        let header_bg = color_rgb(theme.get_bg());
        let sum_bg = color_rgb(theme.get_row_bg());
        let hy0 = (view_y + toolbar_h + 3.0).round() as usize;
        let hy1 = (view_y + toolbar_h + row_h - 3.0).round() as usize;
        let sy0 = (view_y + toolbar_h + row_h + 3.0).round() as usize;
        let sy1 = (view_y + toolbar_h + row_h * 2.0 - 3.0).round() as usize;
        for (label, cx, cw) in [
            ("Actual cost", c_mid.cost_x, c_mid.cost_w),
            ("Cache read", c_mid.cache_read_x, c_mid.cache_read_w),
            ("Output", c_mid.output_x, c_mid.output_w),
            ("Speed", c_mid.speed_x, c_mid.speed_w),
        ] {
            let x0 = cx.floor().max(0.0) as usize;
            let x1 = (cx + cw).ceil().min(pw as f32) as usize;
            let (_, h_max) =
                ink_bounds_x(&pixels, pw, header_bg, x0, x1, hy0, hy1).expect("过渡中表头应有墨迹");
            let (_, s_max) =
                ink_bounds_x(&pixels, pw, sum_bg, x0, x1, sy0, sy1).expect("过渡中汇总行应有墨迹");
            let diff = ((s_max as f32) - (h_max as f32)).abs();
            assert!(
                diff <= 1.5,
                "过渡中途列「{label}」表头与行右缘应一致：h={h_max}, s={s_max}"
            );
        }
        let ex0 = c_mid.effort_x.floor().max(0.0) as usize;
        let ex1 = (c_mid.effort_x + c_mid.effort_w).ceil().min(pw as f32) as usize;
        assert!(
            ink_bounds_x(&pixels, pw, sum_bg, ex0, ex1, sy0, sy1).is_some(),
            "淡出期间即使新行 effort_text 为空，思考等级列也应保留原文字直到不可见"
        );
    }

    // B4：淡出期间若虚拟列表行被复用（行标识变化）且新行无等级，不得沿用上一行的等级文字
    let mut reused = make_row(0, "", "$2.91");
    reused.row_id = 99;
    reused.group_key = "g-reused".into();
    req_model.set_row_data(0, reused);
    settle(sw);
    {
        let (pw, _ph, pixels) = render_frame(sw);
        let view_y = window.get_view_y();
        let toolbar_h = theme.get_control_height() + theme.get_space_16();
        let row_h = theme.get_row_height_table();
        let sum_bg = color_rgb(theme.get_row_bg());
        let sy0 = (view_y + toolbar_h + row_h + 3.0).round() as usize;
        let sy1 = (view_y + toolbar_h + row_h * 2.0 - 3.0).round() as usize;
        let ex0 = c_mid.effort_x.floor().max(0.0) as usize;
        let ex1 = (c_mid.effort_x + c_mid.effort_w).ceil().min(pw as f32) as usize;
        assert!(
            ink_bounds_x(&pixels, pw, sum_bg, ex0, ex1, sy0, sy1).is_none(),
            "淡出期间行标识变化且新行无等级时，思考等级列必须为空"
        );
    }

    // 途中切回模型：从当前值接续，不跳回起点
    req_model.set_row_data(0, make_row(0, "high", "$2.91"));
    data.set_dimension(probe::LedgerDimension::Model);
    settle(sw);
    let c_cont = window.get_columns();
    assert!(
        (c_cont.cost_x - c_mid.cost_x).abs() <= 0.5,
        "途中再次切换应从当前值接续：mid={}, cont={}",
        c_mid.cost_x,
        c_cont.cost_x
    );
    advance(&mut now, 260);
    let c_done = window.get_columns();
    assert!(
        (c_done.cost_x - c_start.cost_x).abs() <= 0.05 && c_done.effort_o == 1.0,
        "过渡结束后应精确到位：start={}, done={}",
        c_start.cost_x,
        c_done.cost_x
    );

    // hide_input 换位：原位淡出、新位淡入，不重叠且不滑过缓存输入
    data.set_hide_input(true);
    settle(sw);
    advance(&mut now, 60);
    let s1 = window.get_columns();
    assert!(s1.input_o > 0.0 && s1.input_o < 1.0 && s1.cw_left_o == 0.0);
    assert!(s1.cw_right_o > 0.0 && s1.cw_right_o < 1.0);
    advance(&mut now, 120);
    let s2 = window.get_columns();
    assert!(s2.input_o == 0.0 && s2.cw_left_o > 0.0 && s2.cw_left_o < 1.0);
    assert!(s2.cw_right_o > 0.0 && s2.cw_right_o < 1.0);
    advance(&mut now, 100);
    let s3 = window.get_columns();
    assert_eq!((s3.input_o, s3.cw_left_o, s3.cw_right_o), (0.0, 1.0, 0.0));

    // B5：hide_* 动画途中再次切换时，新增输入与写入缓存不得同时大于 0（先退后进）
    data.set_hide_input(false);
    settle(sw);
    advance(&mut now, 180);
    let mid_before_flip = window.get_columns();
    assert!(
        mid_before_flip.input_o > 0.0 && mid_before_flip.cw_left_o == 0.0,
        "前置条件：180ms 时应处于新增输入淡入阶段：{:?}",
        (mid_before_flip.input_o, mid_before_flip.cw_left_o)
    );
    data.set_hide_input(true);
    settle(sw);
    let mut saw_input_only = false;
    let mut saw_cw_only = false;
    for _ in 0..14 {
        advance(&mut now, 20);
        let c = window.get_columns();
        assert!(
            !(c.input_o > 0.0 && c.cw_left_o > 0.0),
            "hide_input 途中再次切换不得在同一位置叠字：input_o={}, cw_left_o={}",
            c.input_o,
            c.cw_left_o
        );
        if c.input_o > 0.0 && c.cw_left_o == 0.0 {
            saw_input_only = true;
            assert!(!saw_cw_only, "新增输入退出后不应在写入缓存进入后再次出现");
        }
        if c.cw_left_o > 0.0 && c.input_o == 0.0 {
            saw_cw_only = true;
        }
    }
    assert!(
        saw_input_only && saw_cw_only,
        "途中切换应先退新增输入再进写入缓存：saw_input_only={saw_input_only}, saw_cw_only={saw_cw_only}"
    );
    data.set_hide_input(false);
    advance(&mut now, 260);

    app::i18n::apply(None);

    // 5. 会话展开侧栏：未展开时按钮组宽不变，中文展开后侧栏宽为 250
    window.set_reveal(0.0);
    settle(sw);
    let group_w_closed = window.get_dim_group_w();
    window.set_reveal(1.0);
    settle(sw);
    let group_w_open = window.get_dim_group_w();
    let side_open = window.get_side();
    println!(
        "[sidebar] group_w_closed={group_w_closed:.2}, group_w_open={group_w_open:.2}, side_open={side_open:.2}"
    );
    assert!(
        group_w_open < group_w_closed,
        "展开时维度按钮组应收窄内边距：closed={group_w_closed}, open={group_w_open}"
    );
    assert!(
        (side_open - 250.0).abs() <= 0.1,
        "中文下展开后侧栏宽应为 250：{side_open}（group_w_open={group_w_open}）"
    );

    unfreeze_render_clock();
    window.hide().unwrap();
}
