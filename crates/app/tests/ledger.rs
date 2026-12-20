//! U23 汇总与明细表的模块级测试与离屏渲染截图（ui.md §4.2、§4.3、§6）。
//!
//! 环境变量 `PIKATOK_SHOT_DIR`：把各状态的浅色、深色画面写入该目录。

mod common;

use std::{
    cell::Cell,
    collections::{BTreeSet, VecDeque},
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
        import { LedgerData, LedgerDimension, LedgerView } from "../ui/views/ledger.slint";
        import { Theme, ThemeMode } from "../ui/theme.slint";
        export { LedgerData, LedgerDimension, Theme, ThemeMode }
        export component CollapseProbe inherits Window {
            out property <length> collapsed: view.collapsed;
            out property <length> offset: view.scroll_offset;
            out property <length> upper-height: upper.height;
            out property <length> view-y: view.y;
            out property <length> back-top-x: view.back_top_x;
            out property <length> back-top-y: view.back_top_y;
            out property <length> back-top-w: view.back_top_w;
            out property <length> back-top-h: view.back_top_h;

            upper := Rectangle {
                y: 0px;
                height: 201px;
            }
            view := LedgerView {
                y: 201px - self.collapsed;
                width: 100%;
                height: root.height - self.y;
                collapse_range: 201px;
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
    let file = FileState {
        plugin_id: "example-alpha".into(),
        stream_id: "main".into(),
        path: data_dir.join("alpha.jsonl"),
        file_key: "alpha-1".into(),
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
    let records: Vec<_> = records
        .into_iter()
        .map(|record| (record, DuplicatePolicy::Ignore))
        .collect();
    store::write_usage(
        &mut conn,
        &records,
        store::UsageFile::State(&file),
        &pricer,
        &tz,
    )
    .unwrap();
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
    verify_request_dimension(&sw_win, shots.as_deref());
    verify_load_more_failure_preserves_rows();
    verify_error_state_when_database_missing();
    verify_session_dimension(&sw_win, shots.as_deref());
    verify_scroll_collapse(&sw_win, shots.as_deref());
    println!("[ledger] start: verify_back_top_shadow");
    reset_offscreen_state(&sw_win);
    verify_back_top_shadow(&sw_win);
    println!("[ledger] start: verify_switch_scroll_to_top");
    reset_offscreen_state(&sw_win);
    verify_switch_scroll_to_top(&sw_win);
    println!("[ledger] start: verify_resume_overview_position");
    reset_offscreen_state(&sw_win);
    verify_resume_overview_position(&sw_win);
    println!("[ledger] start: effort_column_content_dimensions_and_screenshots");
    reset_offscreen_state(&sw_win);
    effort_column_content_dimensions_and_screenshots(&sw_win);
    println!("[ledger] start: speed_and_first_token_column_and_drawer");
    reset_offscreen_state(&sw_win);
    speed_and_first_token_column_and_drawer(&sw_win, shots.as_deref());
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

    // 1. 模型维度汇总：日志原名按展示名合并，按实际消耗降序，全未计价组显示 —
    let data = window.global::<LedgerData>();
    wait_rows(&data, 2);
    assert_eq!(
        names(&data),
        ["Example Sonnet 4", "example-unknown-preview-202612"]
    );
    let sonnet = data.get_requests().row_data(0).unwrap();
    assert_eq!(sonnet.date_text.as_str(), "12-07 14:30");
    assert_eq!(sonnet.cost_text.as_str(), "$150.97");
    assert_eq!(sonnet.input_text.as_str(), "12.59M");
    let unknown = data.get_requests().row_data(1).unwrap();
    assert_eq!(unknown.cost_text.as_str(), "—");
    assert_eq!(data.get_unpriced_count().as_str(), "1");
    shoot(&window, sw_win, shots, "ledger-groups-model");

    // 2. 展开：汇总行、200 条明细、加载行、下一个汇总行
    data.invoke_group_toggled(sonnet.group_key.clone());
    wait_rows(&data, 203);
    assert!(data.get_has_more());
    assert_eq!(data.get_load_more_row(), 201);
    let first = data.get_requests().row_data(1).unwrap();
    assert_eq!(first.row_kind, 1);
    assert_eq!(first.date_text.as_str(), "12-07 14:30");
    assert_eq!(first.name_text.as_str(), "Example Sonnet 4");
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
    assert_eq!(detail.price_model_text.as_str(), "Example Sonnet 4");
    assert!(detail.has_reported_cost);
    assert_eq!(detail.reported_cost_text.as_str(), "$0.240000");
    assert_eq!(detail.total_text.as_str(), "$0.244290");
    // 展示币种与价格表币种相同：不出现折合行（ui.md §4.3）
    assert_eq!(detail.converted_line.as_str(), "");
    assert_eq!(detail.tier_line.as_str(), "238,412 > 200,000 → 第 2 档");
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
    let reset_seq = data.get_view_reset_seq();
    let scroll_top_seq = data.get_scroll_top_seq();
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
                    .row_data(1)
                    .is_some_and(|row| row.date_text.as_str() == "12-07 14:31")
        },
        Duration::from_secs(5),
    );
    assert_eq!(data.get_requests().row_count(), 203);
    assert!(data.get_requests().row_data(0).unwrap().expanded);
    assert!(data.get_drawer_open());
    assert_eq!(data.get_selected_request_id(), first.row_id);
    assert_eq!(data.get_view_reset_seq(), reset_seq);
    assert_eq!(data.get_scroll_top_seq(), scroll_top_seq);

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
    wait_rows(&data, 3);
    assert!(!data.get_requests().row_data(0).unwrap().expanded);
    let unpriced = data.get_requests().row_data(2).unwrap();
    assert_eq!(unpriced.cost_text.as_str(), "未定价");
    assert!(unpriced.unpriced);
    data.invoke_request_selected(unpriced.row_id);
    assert!(!data.get_detail().is_priced);
    assert!(data.get_detail().can_add_price);
    shoot(&window, sw_win, shots, "ledger-drawer-unpriced");

    // 再点收起
    data.invoke_group_toggled(unknown.group_key);
    assert_eq!(data.get_requests().row_count(), 2);
    assert!(!data.get_drawer_open());

    // 8. 项目维度：展开并滚动收起后切维度，切换瞬间进入加载态，结果返回前不显示“无记录”
    data.invoke_group_toggled(sonnet.group_key.clone());
    wait_rows(&data, 203);
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, 500.0),
            delta_x: 0.0,
            delta_y: -300.0,
        });
    settle(sw_win);
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Project);
    assert_loading_before_results(&data, 203);
    shoot(&window, sw_win, shots, "ledger-project-loading-scrolled");
    wait_rows(&data, 4);

    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Model);
    assert_ne!(data.get_scroll_top_seq(), scroll_top_seq);
    assert_loading_before_results(&data, 4);
    wait_rows(&data, 2);

    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Project);
    assert_loading_before_results(&data, 2);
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
    wait_rows(&data, 2);
    let sonnet = data.get_requests().row_data(0).unwrap();
    data.invoke_group_toggled(sonnet.group_key);
    wait_rows(&data, 203);
    assert!(data.get_has_more());
    assert!(!data.get_load_more_failed());
    assert_eq!(data.get_load_more_row(), 201);

    // 移走数据库，触发下一页加载失败；先等其他视图的只读连接关闭
    wait_view_reads_settled(&window);
    fs::rename(&db_path, &moved_db).unwrap();
    data.invoke_load_more_requested();
    pump_until(
        || !data.get_loading_more() && data.get_load_more_failed(),
        Duration::from_secs(5),
    );
    assert!(data.get_error_text().is_empty());
    assert_eq!(data.get_requests().row_count(), 203);
    assert!(data.get_requests().row_data(0).unwrap().expanded);
    assert!(data.get_has_more());
    assert_eq!(data.get_load_more_row(), 201);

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
        wait_rows(&data, 2);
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
    tick(17);
    assert_eq!(row(1), next, "第二行尚未到原定的 18ms");
    tick(19);
    assert!(row(1).row_kind == 1 && row(1).highlighted);
    let second = row(1);
    let third = row(2);
    let reset = data.get_view_reset_seq();
    let scroll_top_seq = data.get_scroll_top_seq();
    tick(25);
    settings
        .update(|s| s.money.display = SettingsCurrency::Cny)
        .unwrap();
    assert_eq!(data.get_view_reset_seq(), reset, "金额重排不重置视口");
    assert_eq!(
        data.get_scroll_top_seq(),
        scroll_top_seq,
        "金额重排不触发回顶"
    );
    assert!(row(0).cost_text.starts_with('¥') && row(0).highlighted);
    assert_eq!(row(1), second, "从当前第二行转向新金额，不能一次替换整表");
    assert_eq!(row(2), third);
    tick(42);
    assert_eq!(row(1), second);
    tick(44);
    assert!(row(1).cost_text.starts_with('¥') && row(1).highlighted);
    tick(50);
    settings
        .update(|s| s.money.display = SettingsCurrency::Usd)
        .unwrap();
    assert!(row(0).cost_text.starts_with('$'));
    assert!(row(1).cost_text.starts_with('¥'));
    tick(69);
    assert!(row(1).cost_text.starts_with('$'));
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
    tick(1033);
    notify(SettingsCurrency::Jpy, 151_000_000_000);
    assert_eq!(row(1), old_second);
    tick(1039);
    assert_ne!(row(1).cost_text, old_second.cost_text);
    app::rates::set_current_snapshot(old_rates);
    settings
        .update(|s| s.money.display = SettingsCurrency::Usd)
        .unwrap();
    data.invoke_dimension_changed(LedgerDimension::Model);
    RENDER_CLOCK.with(|v| v.set(Some((render_time(), Some(Instant::now())))));
    wait_rows(&data, 2);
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
    wait_rows(&data, 2);

    capture_switch_frames(&window, sw_win);
    verify_settings_during_wave(&window, sw_win, &settings);
    // 切换维度：进入加载态；首次载入不标记新增行
    let insert_seq = data.get_insert_seq();
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Request);
    assert_loading_before_results(&data, 2);

    // 1. 第一页 200 条加加载行；按时间从新到旧，名称列为模型名
    wait_rows(&data, 201);
    let first = data.get_requests().row_data(0).unwrap();
    assert_eq!(first.row_kind, 1);
    assert_eq!(first.date_text.as_str(), "12-07 14:30");
    assert_eq!(first.name_text.as_str(), "Example Sonnet 4");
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
    let reset_seq = data.get_view_reset_seq();
    let scroll_top_seq = data.get_scroll_top_seq();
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
    assert_eq!(data.get_view_reset_seq(), reset_seq);
    assert_eq!(data.get_scroll_top_seq(), scroll_top_seq);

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
    wait_rows(&data, 2);
    assert_eq!(data.get_insert_seq(), insert_seq + 2);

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
    wait_rows(&data, 2);
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Session);
    assert_loading_before_results(&data, 2);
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
    data.invoke_group_toggled(named.group_key.clone());
    assert!(detail.get_opened());
    let transition = detail.get_transition();
    data.invoke_group_toggled(named.group_key.clone());
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Session);
    assert_eq!(detail.get_transition(), transition);
    assert!(detail.get_opened());
    pump_until(
        || {
            detail.get_models_tip().contains("example-sonnet-4")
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

    // 内容变少到放得下时延伸距离与滚动偏移归零
    set_rows(5);
    assert_eq!(window.get_collapsed(), 0.0);
    assert_eq!(window.get_offset(), 0.0);

    // view_reset_seq 直接回到顶部（不经过动画）
    set_rows(40);
    assert_eq!(wheel(&mut now, -300.0), (201.0, 99.0));
    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);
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
    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);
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
    let position = LogicalPosition::new(
        sw.size().width as f32 / 2.0,
        (theme.get_control_height() + theme.get_space_16()) / 2.0,
    );
    let button = PointerEventButton::Left;
    RENDER_CLOCK.with(|c| c.set(Some((now, None))));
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
    advance(&mut now, 120);
    let mid_back = window.get_collapsed() + window.get_offset();
    assert!(
        mid_back > 0.0 && mid_back < 350.0,
        "回到顶部动画中途位置应在 (0, 350) 之间：{mid_back}"
    );
    assert_eq!(window.get_upper_height(), 201.0);
    assert_eq!(window.get_view_y(), 201.0 - window.get_collapsed());
    advance(&mut now, 250);
    assert_eq!((window.get_offset(), window.get_collapsed()), (0.0, 0.0));
    assert_eq!(window.get_view_y(), 201.0);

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
    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);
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
    advance(&mut now, 80);
    let mid_top = window.get_collapsed() + window.get_offset();
    assert!(mid_top > 0.0 && mid_top < 300.0);
    sw.set_size(LogicalSize::new(960.0, 550.0));
    settle(sw);
    advance(&mut now, 300);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));

    // 回到顶部按钮出现与消失的中间时刻透明度在 (0, 1) 之间，完全消失后不可见且点击无效
    sw.set_size(LogicalSize::new(960.0, 500.0));
    theme.set_mode(probe::ThemeMode::Light);
    theme.set_reduce_motion(false);
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(10.0, 10.0),
    });
    settle(sw);
    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);
    advance(&mut now, 200);
    let button_state = |win: &probe::CollapseProbe, sw: &Rc<MinimalSoftwareWindow>| {
        let theme = win.global::<probe::Theme>();
        let surface = color_rgb(theme.get_surface());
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
                if rgb != surface {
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

    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);
    advance(&mut now, 40);
    let (mid_out_exact, mid_out_changed) = button_state(&window, sw);
    assert!(
        !mid_out_exact && mid_out_changed,
        "回到顶部按钮消失中途应处于半透明过渡态：exact={mid_out_exact}, changed={mid_out_changed}"
    );
    advance(&mut now, 200);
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
        data.set_view_reset_seq(data.get_view_reset_seq() + 1);
        settle(sw);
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
    verify_switch_scroll_top_probe(&window, sw, &mut now);

    unfreeze_render_clock();
    window.hide().unwrap();
}

/// 切换操作触发的平滑回顶探针：动画期间滚轮与滚动条拖动不打断、不触发加载下一页、
/// 中途再次切换从当前位置继续不重来、已在顶部与减少动画立即通知到位。
fn verify_switch_scroll_top_probe(
    window: &probe::CollapseProbe,
    sw: &Rc<MinimalSoftwareWindow>,
    now: &mut Duration,
) {
    let data = window.global::<probe::LedgerData>();
    let theme = window.global::<probe::Theme>();
    sw.set_size(LogicalSize::new(960.0, 500.0));
    theme.set_reduce_motion(false);
    data.set_requests(ModelRc::new(VecModel::from(vec![Default::default(); 40])));
    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);

    let finished: Rc<std::cell::RefCell<Vec<i32>>> = Rc::default();
    let finished_log = Rc::clone(&finished);
    let loads = Rc::new(Cell::new(0));
    let load_counter = Rc::clone(&loads);
    let loads_at_finish = Rc::new(Cell::new(0));
    let loads_at_finish_cb = Rc::clone(&loads_at_finish);
    let loads_for_finish = Rc::clone(&loads);
    data.on_scroll_top_finished(move |seq| {
        loads_at_finish_cb.set(loads_for_finish.get());
        finished_log.borrow_mut().push(seq);
    });
    data.on_load_more_requested(move || load_counter.set(load_counter.get() + 1));

    let advance = |now: &mut Duration, ms: u64| {
        let steps = ms.div_ceil(8).max(1);
        for i in 1..=steps {
            let dt = (ms as f64 * i as f64 / steps as f64).round() as u64;
            RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
            settle(sw);
        }
        *now += Duration::from_millis(ms);
    };

    // 1. 已在顶部时立即通知到位
    let seq = data.get_scroll_top_seq() + 1;
    data.set_scroll_top_seq(seq);
    settle(sw);
    assert_eq!(finished.borrow().as_slice(), &[seq]);
    finished.borrow_mut().clear();

    // 2. 滚动到 300px 后触发回顶：途中滚轮与拖动滚动条不打断、不触发加载下一页
    RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, 340.0),
            delta_x: 0.0,
            delta_y: -300.0,
        });
    settle(sw);
    advance(now, 150);
    assert_eq!((window.get_collapsed(), window.get_offset()), (201.0, 99.0));

    data.set_has_more(true);
    data.set_load_more_row(0);
    loads.set(0);

    let seq1 = data.get_scroll_top_seq() + 1;
    RENDER_CLOCK.with(|c| c.set(Some((*now, None))));
    data.set_scroll_top_seq(seq1);
    settle(sw);
    advance(now, 100);
    let mid1 = window.get_collapsed() + window.get_offset();
    assert!(
        mid1 > 0.0 && mid1 < 300.0,
        "切换回顶动画中途位置应在 (0, 300) 之间：{mid1}"
    );
    assert!(finished.borrow().is_empty());
    assert_eq!(loads.get(), 0, "回顶动画期间不应触发加载下一页");

    // 滚轮与滚动条拖动均不打断回顶动画
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, 340.0),
            delta_x: 0.0,
            delta_y: -240.0,
        });
    let view_top = window.get_view_y();
    let list_top =
        view_top + theme.get_control_height() + theme.get_space_16() + theme.get_row_height_table();
    let visible_h = 500.0 - list_top;
    let content_h = 40.0 * theme.get_row_height_table();
    let scrollable = content_h - visible_h;
    let thumb_h = (visible_h * visible_h / content_h).max(24.0);
    let thumb_y = list_top + (visible_h - thumb_h) * window.get_offset() / scrollable;
    let drag_start = LogicalPosition::new(956.0, thumb_y + 10.0);
    let drag_end = LogicalPosition::new(956.0, thumb_y + 160.0);
    let button = PointerEventButton::Left;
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
    advance(now, 20);
    let after_input = window.get_collapsed() + window.get_offset();
    assert!(
        after_input <= mid1,
        "滚轮与滚动条拖动不应打断回顶动画：before={mid1}, after={after_input}"
    );
    assert!(finished.borrow().is_empty());

    // 动画中再次触发切换：从当前位置继续到顶部，不重来（总计 320 ms 内到位），只通知最新 seq
    let seq2 = data.get_scroll_top_seq() + 1;
    data.set_scroll_top_seq(seq2);
    settle(sw);
    advance(now, 160);
    let mid2 = window.get_collapsed() + window.get_offset();
    assert!(
        mid2 > 0.0 && mid2 < after_input,
        "第二次切换回顶动画中途位置应在 (0, {after_input}) 之间：{mid2}"
    );
    assert!(finished.borrow().is_empty());
    assert_eq!(loads.get(), 0, "回顶动画期间不应触发加载下一页");

    // 到位后只通知最新 seq；探针未模拟 reload 置 loading/has_more=false，故回到顶部后按正常规则触发加载
    advance(now, 60);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
    assert_eq!(finished.borrow().as_slice(), &[seq2]);
    assert_eq!(
        loads_at_finish.get(),
        0,
        "回顶完成回调时不应已触发加载下一页"
    );
    assert_eq!(
        loads.get(),
        1,
        "回到顶部且允许加载时应按正常规则触发加载下一页"
    );
    finished.borrow_mut().clear();

    // 3. 减少动画时立即复位并通知到位
    theme.set_reduce_motion(true);
    window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, 340.0),
            delta_x: 0.0,
            delta_y: -300.0,
        });
    settle(sw);
    assert_eq!((window.get_collapsed(), window.get_offset()), (201.0, 99.0));
    let seq3 = data.get_scroll_top_seq() + 1;
    data.set_scroll_top_seq(seq3);
    settle(sw);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));
    assert_eq!(finished.borrow().as_slice(), &[seq3]);

    data.set_has_more(false);
    data.set_load_more_row(-1);
    theme.set_reduce_motion(false);
}

/// 真实主窗口下切换维度的平滑回顶：
/// 结果先到/后到两种次序、动画中途再次切换只显示最后结果、在顶部无等待、
/// 减少动画立即复位、定期刷新不改变滚动位置。
fn verify_switch_scroll_to_top(sw: &Rc<MinimalSoftwareWindow>) {
    use app::bridge::main_window::ui::LedgerDimension as UiDimension;

    let dir = TempDir::new("u-reset-ledger");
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
    wait_rows(&data, 2);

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

    // 1. 列表在顶部时切换：时钟冻结仍无额外等待
    data.invoke_dimension_changed(UiDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert!(!data.get_revealing());
    assert_eq!(data.get_requests().row_count(), 201);
    assert_eq!(data.get_list_collapsed(), 0.0);
    assert_eq!(data.get_list_offset(), 0.0);

    // 2. 结果先到：动画中间帧位置介于原位置与 0 之间且显示旧内容，到位后显示新内容
    scroll_down(&mut now, -300.0);
    let scrolled_total = data.get_list_collapsed() + data.get_list_offset();
    assert!(scrolled_total > 0.0);
    data.invoke_dimension_changed(UiDimension::Project);
    settle(sw);
    wait_bg();
    advance(&mut now, 120, true);
    let mid_total = data.get_list_collapsed() + data.get_list_offset();
    assert!(
        mid_total > 0.0 && mid_total < scrolled_total,
        "切换动画中间帧应在 (0, {scrolled_total}) 之间：{mid_total}"
    );
    assert!(data.get_loading());
    assert_eq!(data.get_requests().row_count(), 201);
    assert_eq!(data.get_requests().row_data(0).unwrap().row_kind, 1);

    advance(&mut now, 220, true);
    assert_eq!(data.get_list_collapsed(), 0.0);
    assert_eq!(data.get_list_offset(), 0.0);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(data.get_requests().row_count(), 4);
    assert_eq!(
        names(&data),
        [
            "team-b/service-core",
            "team-a/service-core",
            "super-long-project-repository-name-for-truncation",
            "未知项目",
        ]
    );

    // 3. 结果后到：动画先到达顶部，之后结果到来直接应用
    data.invoke_dimension_changed(UiDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(data.get_requests().row_count(), 201);

    scroll_down(&mut now, -300.0);
    assert!(data.get_list_collapsed() + data.get_list_offset() > 0.0);
    data.invoke_dimension_changed(UiDimension::Project);
    settle(sw);
    advance(&mut now, 340, false);
    assert_eq!(data.get_list_collapsed(), 0.0);
    assert_eq!(data.get_list_offset(), 0.0);
    assert!(data.get_loading());
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(data.get_list_collapsed(), 0.0);
    assert_eq!(data.get_list_offset(), 0.0);
    assert_eq!(data.get_requests().row_count(), 4);

    // 4. 动画中再次切换：从当前位置继续不重来，只显示最后一次结果
    data.invoke_dimension_changed(UiDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    scroll_down(&mut now, -300.0);
    let total_before = data.get_list_collapsed() + data.get_list_offset();
    assert!(total_before > 0.0);
    data.invoke_dimension_changed(UiDimension::Project);
    settle(sw);
    wait_bg();
    advance(&mut now, 120, true);
    let mid_double = data.get_list_collapsed() + data.get_list_offset();
    assert!(mid_double > 0.0 && mid_double < total_before);
    assert_eq!(data.get_requests().row_count(), 201);

    data.invoke_dimension_changed(UiDimension::Model);
    wait_bg();
    advance(&mut now, 220, true);
    assert_eq!(data.get_list_collapsed(), 0.0);
    assert_eq!(data.get_list_offset(), 0.0);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(
        names(&data),
        ["Example Sonnet 4", "example-unknown-preview-202612"]
    );

    // 5. 减少动画时立即复位且无等待
    data.invoke_dimension_changed(UiDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    theme.set_reduce_motion(true);
    scroll_down(&mut now, -300.0);
    assert!(data.get_list_collapsed() + data.get_list_offset() > 0.0);
    data.invoke_dimension_changed(UiDimension::Model);
    settle(sw);
    assert_eq!(data.get_list_collapsed(), 0.0);
    assert_eq!(data.get_list_offset(), 0.0);
    pump_until(
        || !data.get_loading() && !data.get_revealing(),
        Duration::from_secs(5),
    );
    assert_eq!(
        names(&data),
        ["Example Sonnet 4", "example-unknown-preview-202612"]
    );

    // 6. 定期刷新不改变滚动位置（仅做上方新增行补偿）
    theme.set_reduce_motion(false);
    data.invoke_dimension_changed(UiDimension::Request);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    scroll_down(&mut now, -300.0);
    let collapsed_before = data.get_list_collapsed();
    let offset_before = data.get_list_offset();
    assert!(collapsed_before > 0.0 && offset_before > 0.0);
    let scroll_top_seq = data.get_scroll_top_seq();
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
    assert_eq!(data.get_scroll_top_seq(), scroll_top_seq);
    assert_eq!(data.get_list_collapsed(), collapsed_before);
    assert_eq!(data.get_list_offset(), offset_before + 34.0);

    // 7. 在设置页改变筛选后切回概览：LedgerView 在 begin_scroll_reset 之后才创建，
    //    新建的 LedgerView.init 应通知滚动复位完成，使新结果能显示。
    window.set_settings_open(true);
    window.invoke_settings_toggled(true);
    settle(sw);
    assert_eq!(views.page(), Some(Page::Settings));
    assert!(data.get_list_collapsed() > 0.0 && data.get_list_offset() > 0.0);

    // 在设置页改变时间范围筛选后切回概览：LedgerView 在 begin_scroll_reset 之后才创建，
    // 新建的 LedgerView.init 应通知滚动复位完成，使新结果能显示。
    ruler.select(RangeSelection::Custom {
        start: date(2026, 12, 1).at(0, 0, 0, 0),
        end: Some(date(2026, 12, 1).at(1, 0, 0, 0)),
    });
    assert_eq!(views.page(), Some(Page::Settings));

    window.set_settings_open(false);
    window.invoke_settings_toggled(false);
    assert_eq!(views.page(), Some(Page::Overview));
    assert!(data.get_loading());
    wait_bg();
    assert!(
        data.get_loading(),
        "LedgerView 尚未创建时应等待 scroll_top_finished（row_count={}, error={:?}）",
        data.get_requests().row_count(),
        data.get_error_text(),
    );
    settle(sw);
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert_eq!(data.get_list_collapsed(), 0.0);
    assert_eq!(data.get_list_offset(), 0.0);
    assert_eq!(data.get_requests().row_count(), 0);

    ruler.select(seed_range());
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert!(!data.get_revealing());
    assert!(data.get_requests().row_count() > 200);

    unfreeze_render_clock();
    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
}

/// 思考等级悬停浮层（不按下指针）与相邻列表行悬停过渡（进入 100 ms / 离开 200 ms）。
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
    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);

    let advance = |now: &mut Duration, ms: u64| {
        let steps = ms.div_ceil(8).max(1);
        for i in 1..=steps {
            let dt = (ms as f64 * i as f64 / steps as f64).round() as u64;
            RENDER_CLOCK.with(|c| c.set(Some((*now + Duration::from_millis(dt), None))));
            settle(sw);
        }
        *now += Duration::from_millis(ms);
    };
    let s8 = theme.get_space_8();
    let s12 = theme.get_space_12();
    let pad_r = theme.get_table_pad_right();
    let date_x = s12 + 16.0 + s8;
    let name_x = date_x + 88.0 + s8;
    let fixed_no_name = date_x + 88.0 + s8 + 88.0 + s8 + s8 * 6.0 + pad_r;
    let logical_w = sw.size().width as f32 / window.window().scale_factor();
    let name_w = (logical_w - fixed_no_name - 84.0 * 6.0).clamp(120.0, 180.0);
    let effort_origin_x = name_x + name_w + s8;
    let effort_center_x = effort_origin_x + 44.0;
    let view_y = window.get_view_y();
    let toolbar_h = theme.get_control_height() + theme.get_space_16();
    let row_h = theme.get_row_height_table();
    let row0_top = view_y + toolbar_h + row_h;
    let row0_y = row0_top + row_h / 2.0;
    let row1_top = row0_top + row_h;
    let row1_y = row1_top + row_h / 2.0;
    let tip0_top = (row1_top + theme.get_space_4()).round() as usize;
    let tip1_top = (row1_top + row_h + theme.get_space_4()).round() as usize;
    let hairline = color_rgb(theme.get_hairline());

    let has_tip_border = |sw: &Rc<MinimalSoftwareWindow>, x0: usize, x1: usize, y: usize| {
        let (width, _, pixels) = render_frame(sw);
        let hits = (x0..x1)
            .filter(|&x| {
                let px = pixels[y * width + x];
                [px.red, px.green, px.blue] == hairline
            })
            .count();
        hits * 4 >= (x1 - x0) * 3
    };
    let origin = effort_origin_x.round() as usize;

    // 1. 只发送 PointerMoved（不按下）到多档单元格即出现浮层，移开即消失，直接移到另一行显示新行内容
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(10.0, 10.0),
    });
    advance(now, 250);
    assert!(!has_tip_border(sw, origin + 12, origin + 52, tip0_top));
    assert!(!has_tip_border(sw, origin + 12, origin + 100, tip1_top));

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row0_y),
    });
    settle(sw);
    assert!(
        has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "仅 PointerMoved 到第 0 行思考等级单元格时应出现浮层"
    );

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(60.0, row0_y),
    });
    settle(sw);
    assert!(
        !has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "指针移出思考等级单元格后应隐藏浮层"
    );

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row0_y),
    });
    settle(sw);
    assert!(has_tip_border(sw, origin + 12, origin + 52, tip0_top));

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row1_y),
    });
    settle(sw);
    assert!(
        !has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "直接移到第 1 行后旧行浮层应消失"
    );
    assert!(
        has_tip_border(sw, origin + 12, origin + 100, tip1_top),
        "直接移到第 1 行单元格后应显示新行（更宽）浮层"
    );

    // 项目维度不显示思考等级列，即使行数据带 effort_tip 也不出现浮层
    data.set_dimension(probe::LedgerDimension::Project);
    settle(sw);
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(effort_center_x, row0_y),
    });
    settle(sw);
    assert!(
        !has_tip_border(sw, origin + 12, origin + 52, tip0_top),
        "项目维度不应显示思考等级列或悬停浮层"
    );
    data.set_dimension(probe::LedgerDimension::Model);
    settle(sw);

    // 2. 指针从一行移到相邻行，在中间时刻两行背景色都处于过渡值
    let row_bg = color_rgb(theme.get_row_bg());
    let charge_off = color_rgb(theme.get_charge_off());
    let dist = |a: [u8; 3], b: [u8; 3]| -> u32 {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum()
    };
    let is_between = |px: [u8; 3]| {
        dist(px, row_bg) > 0
            && dist(px, charge_off) > 0
            && dist(px, row_bg) + dist(px, charge_off) == dist(row_bg, charge_off)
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
    advance(now, 250);
    assert_eq!(sample_rows(sw), (charge_off, row_bg));

    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(500.0, row1_y),
    });
    settle(sw);
    advance(now, 50);
    let (mid0, mid1) = sample_rows(sw);
    assert!(
        is_between(mid0),
        "离开行在 50ms 时应处于过渡值：{charge_off:?} -> {mid0:?} -> {row_bg:?}"
    );
    assert!(
        is_between(mid1),
        "进入行在 50ms 时应处于过渡值：{row_bg:?} -> {mid1:?} -> {charge_off:?}"
    );

    advance(now, 70);
    let (t120_0, t120_1) = sample_rows(sw);
    assert_eq!(
        t120_1, charge_off,
        "进入行在 120ms 时应已到悬停终值（100ms）"
    );
    assert!(
        is_between(t120_0),
        "离开行在 120ms 时仍应处于过渡值（200ms）：{t120_0:?}"
    );

    advance(now, 100);
    assert_eq!(sample_rows(sw), (row_bg, charge_off));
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

/// 回到顶部按钮的软件渲染多层阴影：下缘外 2、6、12 px 依次由深变浅且均不同于无按钮时，
/// 18 px 处与无按钮时相同；浅色与深色各测一次；按钮隐藏后恢复（ui.md §4.3）。
fn verify_back_top_shadow(sw: &Rc<MinimalSoftwareWindow>) {
    sw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    let window = probe::CollapseProbe::new().unwrap();
    window.show().unwrap();
    let theme = window.global::<probe::Theme>();
    theme.set_reduce_motion(true);
    let data = window.global::<probe::LedgerData>();
    data.set_requests(ModelRc::new(VecModel::from(vec![Default::default(); 40])));
    settle(sw);

    let btn_h = (theme.get_control_height() + theme.get_space_16() - theme.get_border_width())
        .round() as usize;
    let offsets = [2usize, 6, 12, 18];
    let side_offsets = [2usize, 6, 10, 14];
    let luma = |rgb: [u8; 3]| {
        0.2126 * f64::from(rgb[0]) + 0.7152 * f64::from(rgb[1]) + 0.0722 * f64::from(rgb[2])
    };
    let pixel_rgb = |pixels: &[PremultipliedRgbaColor], width: usize, x: usize, y: usize| {
        let px = pixels[y * width + x];
        [px.red, px.green, px.blue]
    };
    let sample_offsets = |win: &probe::CollapseProbe, sw: &Rc<MinimalSoftwareWindow>| {
        let view_y = win.get_view_y().round() as usize;
        let (width, _height, pixels) = render_frame(sw);
        let cx = width / 2;
        offsets.map(|d| pixel_rgb(&pixels, width, cx, view_y + btn_h + d))
    };
    let btn_bounds_px = |win: &probe::CollapseProbe, sw: &Rc<MinimalSoftwareWindow>| {
        let scale = f64::from(sw.scale_factor());
        let left_f = f64::from(win.get_back_top_x()) * scale;
        let right_f = f64::from(win.get_back_top_x() + win.get_back_top_w()) * scale;
        let top_f = f64::from(win.get_view_y() + win.get_back_top_y()) * scale;
        let bottom_f =
            f64::from(win.get_view_y() + win.get_back_top_y() + win.get_back_top_h()) * scale;
        (left_f, right_f, top_f, bottom_f)
    };
    let is_int = |v: f64| (v - v.round()).abs() < 1e-6;
    let is_half = |v: f64| ((v - v.floor()) - 0.5).abs() < 1e-6;

    // 两种相差 1 物理像素的窗口宽度使居中按钮边线分别落在整数与 .5 半像素位置，
    // 确保本机也能覆盖不同字体宽度在 CI 上触发的半像素取整场景。
    let mut saw_integer_edge = false;
    let mut saw_half_pixel_edge = false;
    for win_w in [960.0_f32, 961.0_f32] {
        sw.set_size(LogicalSize::new(win_w, 500.0));
        settle(sw);

        for (mode, name) in [
            (probe::ThemeMode::Light, "light"),
            (probe::ThemeMode::Dark, "dark"),
        ] {
            theme.set_mode(mode);
            data.set_view_reset_seq(data.get_view_reset_seq() + 1);
            settle(sw);
            let baseline = sample_offsets(&window, sw);
            let (bw, _, base_pixels) = render_frame(sw);
            let base_view_y = window.get_view_y().round() as usize;

            // 向下滚动足够距离使按钮完全显示
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(400.0, 340.0),
                    delta_x: 0.0,
                    delta_y: -350.0,
                });
            settle(sw);
            assert!(
                window.get_collapsed() >= 200.0,
                "{name} (w={win_w}) 模式下应已滚动延伸并显示回到顶部按钮"
            );
            let shown = sample_offsets(&window, sw);
            assert_ne!(
                shown[0], baseline[0],
                "{name} (w={win_w}) 2px 处应与无按钮时不同"
            );
            assert_ne!(
                shown[1], baseline[1],
                "{name} (w={win_w}) 6px 处应与无按钮时不同"
            );
            assert_ne!(
                shown[2], baseline[2],
                "{name} (w={win_w}) 12px 处应与无按钮时不同"
            );
            assert!(
                luma(shown[0]) < luma(shown[1]) && luma(shown[1]) < luma(shown[2]),
                "{name} (w={win_w}) 阴影应随距离由深变浅：2px={:?}, 6px={:?}, 12px={:?}",
                shown[0],
                shown[1],
                shown[2]
            );
            assert_eq!(
                shown[3], baseline[3],
                "{name} (w={win_w}) 18px 处应与无按钮时相同：shown={:?}, baseline={:?}",
                shown[3], baseline[3]
            );

            // 左、右两侧外缘取样：直接由按钮布局坐标与缩放比例换算物理像素边缘，
            // 分别取距各自外缘相同的整数物理像素位置（left = floor(left_f) - d，right = ceil(right_f) + d - 1）。
            let (sw_w, _, shown_pixels) = render_frame(sw);
            assert_eq!(sw_w, bw);
            let (left_f, right_f, top_f, bottom_f) = btn_bounds_px(&window, sw);
            if is_int(left_f) && is_int(right_f) {
                saw_integer_edge = true;
            } else if is_half(left_f) && is_half(right_f) {
                saw_half_pixel_edge = true;
            }
            let left_outer = left_f.floor() as usize;
            let right_outer = right_f.ceil() as usize;
            let btn_top_px = top_f.round() as usize;
            let btn_bottom_px = bottom_f.round() as usize;
            let top_y = btn_top_px + 1;
            let mid_y = (btn_top_px + btn_bottom_px) / 2;
            let base_mid_y = base_view_y + btn_h / 2;
            let left_top =
                side_offsets.map(|d| pixel_rgb(&shown_pixels, sw_w, left_outer - d, top_y));
            let right_top =
                side_offsets.map(|d| pixel_rgb(&shown_pixels, sw_w, right_outer + d - 1, top_y));
            let left_mid =
                side_offsets.map(|d| pixel_rgb(&shown_pixels, sw_w, left_outer - d, mid_y));
            let right_mid =
                side_offsets.map(|d| pixel_rgb(&shown_pixels, sw_w, right_outer + d - 1, mid_y));
            let left_base =
                side_offsets.map(|d| pixel_rgb(&base_pixels, sw_w, left_outer - d, base_mid_y));
            let right_base = side_offsets
                .map(|d| pixel_rgb(&base_pixels, sw_w, right_outer + d - 1, base_mid_y));
            for i in 0..3 {
                assert_ne!(
                    left_mid[i], left_base[i],
                    "{name} (w={win_w}) 左侧 {}px 应有阴影",
                    side_offsets[i]
                );
                assert_ne!(
                    right_mid[i], right_base[i],
                    "{name} (w={win_w}) 右侧 {}px 应有阴影",
                    side_offsets[i]
                );
            }
            assert!(
                luma(left_mid[0]) < luma(left_mid[1]) && luma(left_mid[1]) < luma(left_mid[2]),
                "{name} (w={win_w}) 左侧阴影应由深变浅：{left_mid:?}"
            );
            assert!(
                luma(right_mid[0]) < luma(right_mid[1]) && luma(right_mid[1]) < luma(right_mid[2]),
                "{name} (w={win_w}) 右侧阴影应由深变浅：{right_mid:?}"
            );
            assert_eq!(
                left_mid[3], left_base[3],
                "{name} (w={win_w}) 左侧 14px 处应无阴影"
            );
            assert_eq!(
                right_mid[3], right_base[3],
                "{name} (w={win_w}) 右侧 14px 处应无阴影"
            );
            assert_eq!(
                left_top, left_mid,
                "{name} (w={win_w}) 左侧顶端应与中段一致（无顶部圆角凸起）"
            );
            assert_eq!(
                right_top, right_mid,
                "{name} (w={win_w}) 右侧顶端应与中段一致（无顶部圆角凸起）"
            );
            // 所有取样距离统一判定“左右差不超过 1 层阴影”：
            // 按钮居中且左右边线因字体宽度落在半像素（如 429.5、530.5），或某层阴影偏移 sx 落在半像素
            // （如 d = 2 时 sx = 12 * 2 / 16 = 1.5px）时，软件渲染器对 .5 固定向一侧取整，
            // 左右各处都可能出现一侧比另一侧多叠 1 层阴影。
            let layer_alpha = f64::from(theme.get_shadow_layer_color().to_argb_u8().alpha) / 255.0;
            for (i, d) in side_offsets.iter().enumerate() {
                for c in 0..3 {
                    let one_layer =
                        (f64::from(left_mid[i][c].max(right_mid[i][c])) * layer_alpha).ceil() as u8;
                    assert!(
                        left_mid[i][c].abs_diff(right_mid[i][c]) <= one_layer,
                        "{name} (w={win_w}) 左右 {d}px 处阴影差超过 1 层（one_layer={one_layer}, left_f={left_f}, right_f={right_f}）：left={left_mid:?}, right={right_mid:?}"
                    );
                }
            }

            // 隐藏按钮后恢复
            data.set_view_reset_seq(data.get_view_reset_seq() + 1);
            settle(sw);
            let restored = sample_offsets(&window, sw);
            assert_eq!(
                restored, baseline,
                "{name} (w={win_w}) 按钮隐藏后下缘各处应恢复原底色"
            );
        }

        // 淡入到一半时，按钮矩形内部不应透出阴影
        theme.set_reduce_motion(false);
        let mut now = render_time();
        RENDER_CLOCK.with(|c| c.set(Some((now, None))));
        let popup_half = (theme.get_motion_popup() / 2) as u64;
        for (mode, name) in [
            (probe::ThemeMode::Light, "light"),
            (probe::ThemeMode::Dark, "dark"),
        ] {
            theme.set_mode(mode);
            let surface = color_rgb(theme.get_surface());
            let hairline = color_rgb(theme.get_hairline());
            data.set_view_reset_seq(data.get_view_reset_seq() + 1);
            settle(sw);
            now += Duration::from_millis(240);
            RENDER_CLOCK.with(|c| c.set(Some((now, None))));
            settle(sw);

            RENDER_CLOCK.with(|c| c.set(Some((now, None))));
            window
                .window()
                .dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(400.0, 340.0),
                    delta_x: 0.0,
                    delta_y: -350.0,
                });
            settle(sw);
            let steps = popup_half.div_ceil(8).max(1);
            for i in 1..=steps {
                let dt = (popup_half as f64 * i as f64 / steps as f64).round() as u64;
                RENDER_CLOCK.with(|c| c.set(Some((now + Duration::from_millis(dt), None))));
                settle(sw);
            }
            now += Duration::from_millis(popup_half);

            assert!(
                window.get_collapsed() >= 200.0,
                "{name} (w={win_w}) 淡入一半时应已延伸：collapsed={}, view_y={}",
                window.get_collapsed(),
                window.get_view_y()
            );
            let view_y = window.get_view_y().round() as usize;
            let (fw, _, fade_pixels) = render_frame(sw);
            let (left_f, right_f, top_f, bottom_f) = btn_bounds_px(&window, sw);
            let border_left_x = left_f.round() as usize;
            let border_right_x = right_f.round() as usize;
            let btn_top_px = top_f.round() as usize;
            let btn_bottom_px = bottom_f.round() as usize;
            assert!(
                btn_top_px <= view_y
                    && btn_bottom_px >= view_y + btn_h - 8
                    && btn_bottom_px <= view_y + btn_h,
                "{name} (w={win_w}) 淡入中按钮纵向坐标异常：view_y={view_y}, btn_h={btn_h}, top_f={top_f}, bottom_f={bottom_f}"
            );
            let border_px = pixel_rgb(&fade_pixels, fw, border_left_x, view_y + 2);
            assert!(
                border_px != surface && border_px != hairline,
                "{name} (w={win_w}) 淡入一半时按钮边框应处于半透明过渡态：x={border_left_x}, px={border_px:?}, left_f={left_f}, right_f={right_f}"
            );
            let inner_left = border_left_x + 2;
            let inner_right = border_right_x.saturating_sub(2);
            for y in [view_y + 2, btn_bottom_px.saturating_sub(1)] {
                for x in inner_left..inner_right {
                    let px = pixel_rgb(&fade_pixels, fw, x, y);
                    // 8 位预乘 alpha 混合（back_top_t 约 0.5）下同色叠加存在 ±1 取整误差，而阴影会使亮度明显降低
                    assert!(
                        px.into_iter().zip(surface).all(|(a, b)| a.abs_diff(b) <= 1),
                        "{name} (w={win_w}) 淡入一半时按钮内部 ({x}, {y}) 不应出现阴影：actual={px:?}, surface={surface:?}"
                    );
                }
            }
            now += Duration::from_millis(240);
            RENDER_CLOCK.with(|c| c.set(Some((now, None))));
            settle(sw);
        }
        unfreeze_render_clock();
        theme.set_reduce_motion(true);
    }
    assert!(
        saw_integer_edge && saw_half_pixel_edge,
        "两种窗口宽度应分别覆盖整数与半像素按钮边线：saw_integer_edge={saw_integer_edge}, saw_half_pixel_edge={saw_half_pixel_edge}"
    );

    // 导出浅色、深色 2 倍缩放按钮区域截图
    if let Some(shot_dir) = std::env::var_os("PIKATOK_SHADOW_SHOT_DIR").map(PathBuf::from) {
        fs::create_dir_all(&shot_dir).unwrap();
        sw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 2.0 });
        sw.set_size(LogicalSize::new(960.0, 500.0));
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(400.0, 340.0),
                delta_x: 0.0,
                delta_y: -350.0,
            });
        settle(sw);
        for (mode, name) in [
            (probe::ThemeMode::Light, "light"),
            (probe::ThemeMode::Dark, "dark"),
        ] {
            theme.set_mode(mode);
            let (width, height, pixels) = render_frame(sw);
            let cx = width / 2;
            let x0 = cx.saturating_sub(280);
            let x1 = (cx + 280).min(width);
            let y1 = 168.min(height);
            let cw = x1 - x0;
            let mut crop = Vec::with_capacity(cw * y1);
            for y in 0..y1 {
                crop.extend_from_slice(&pixels[y * width + x0..y * width + x1]);
            }
            write_png(
                &crop,
                cw,
                y1,
                &shot_dir.join(format!("back-top-shadow-{name}-2x.png")),
            );
        }
        sw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    }

    window.hide().unwrap();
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
    let alt_model = "example-sonnet-4-very-long-model-identifier-for-elide-test";
    let records = vec![
        // 两个原名合并到 "Example Sonnet 4"：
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
        .find(|r| r.row_kind == 0 && r.name_text == "Example Sonnet 4")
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
/// c. 回顶动画中途进入设置再返回，列表在顶部且显示新维度；
/// d. 返回概览后尚未布局就再次离开，再返回仍为最初位置；
/// e. 返回概览时列表为空，之后新增数据仍停在顶部；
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
    wait_rows(&data, 2);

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

    // c. 概览滚动后切换维度，回顶动画中途进入设置再返回：列表在顶部，显示新维度的行
    let scrolled_total = data.get_list_collapsed() + data.get_list_offset();
    assert!(scrolled_total > 0.0);
    data.invoke_dimension_changed(UiDimension::Project);
    settle(sw);
    wait_bg();
    advance(&mut now, 120, true);
    let mid_total = data.get_list_collapsed() + data.get_list_offset();
    assert!(
        mid_total > 0.0 && mid_total < scrolled_total,
        "c. 回顶动画中途位置应在 (0, {scrolled_total}) 之间：{mid_total}"
    );
    open_settings();
    close_settings();
    pump_until(|| !data.get_loading(), Duration::from_secs(5));
    advance(&mut now, 500, true);
    assert!(!data.get_revealing(), "c. 返回后波浪刷新应已结束");
    assert_eq!(data.get_list_collapsed(), 0.0, "c. 返回后收起量应为 0");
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

    // e. 返回概览时列表为空，之后加入数据：停在顶部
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
    assert_eq!(data.get_list_collapsed(), 0.0);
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
    assert_eq!(data.get_list_collapsed(), 0.0, "e. 新增数据后不应跳滚延伸");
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

    // g1. 动画进行到约一半时进入设置再返回
    scroll_down(&mut now, -300.0);
    advance(&mut now, 200, true);
    let before_g1 = data.get_list_collapsed() + data.get_list_offset();
    assert!(before_g1 > 0.0, "g1. 点击前应已滚动：{before_g1}");
    click_back_top(&mut now);
    settle(sw);
    advance(&mut now, 160, true);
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
        .find(|r| r.row_kind == 0 && r.name_text == "Example Sonnet 4")
        .expect("应有 Example Sonnet 4 汇总行");
    assert_eq!(sonnet_row.speed_text.as_str(), "101");
    assert_eq!(sonnet_row.speed_unit.as_str(), "tok/s");

    let no_speed_row = model_rows
        .iter()
        .find(|r| r.row_kind == 0 && r.name_text == "example-no-speed-model")
        .expect("应有 example-no-speed-model 汇总行");
    assert_eq!(no_speed_row.speed_text.as_str(), "—");
    assert_eq!(no_speed_row.speed_unit.as_str(), "");

    // 2. 请求维度：逐条显示速率与单位；缺耗时显示 "—"
    ledger_data.invoke_dimension_changed(UiDimension::Request);
    wait_loaded(&window, &sw);
    let req_rows: Vec<_> = ledger_data
        .get_requests()
        .iter()
        .filter(|r| r.row_kind == 1)
        .collect();
    assert_eq!(req_rows.len(), 4);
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
    assert_eq!(detail.first_token_text.as_str(), "850 ms");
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

    window.hide().unwrap();
}
