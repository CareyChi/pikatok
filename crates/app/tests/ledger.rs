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
        import { LedgerData, LedgerView } from "../ui/views/ledger.slint";
        import { Theme, ThemeMode } from "../ui/theme.slint";
        export { LedgerData, Theme, ThemeMode }
        export component CollapseProbe inherits Window {
            out property <length> collapsed: view.collapsed;
            out property <length> offset: view.scroll_offset;
            out property <length> upper-height: upper.height;
            out property <length> view-y: view.y;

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
}
fn render_time() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    match RENDER_CLOCK.with(Cell::get) {
        Some((base, tick)) => base + tick.map_or(Duration::ZERO, |t| t.elapsed()),
        None => START.get_or_init(Instant::now).elapsed(),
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
    RENDER_CLOCK.with(|c| c.set(None));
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
    assert_ne!(data.get_view_reset_seq(), reset_seq);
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
    tick(25);
    settings
        .update(|s| s.money.display = SettingsCurrency::Cny)
        .unwrap();
    assert_eq!(data.get_view_reset_seq(), reset, "金额重排不重置视口");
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
    // 旧批次在 220ms 左右到期（120ms 淡入 + 100ms 保持），不得熄灭后来才更新的同一个位置。
    tick(249);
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

    // 整表重读时直接回到顶部（不经过动画）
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

    // 表格滚动后回到顶部按钮出现；点击后动画中途处于起点与 0 之间，结束后为 0
    assert_eq!(wheel(&mut now, -350.0), (201.0, 149.0));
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

    RENDER_CLOCK.with(|c| c.set(None));
    window.hide().unwrap();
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

    // 3. 项目维度：项目汇总行留空。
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
