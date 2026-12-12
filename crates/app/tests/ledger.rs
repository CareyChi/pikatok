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

// 单独编译表格组件，模拟父级提供可收起区域（ui.md §4.2）。
mod probe {
    slint::slint! {
        #[edition = "1.19"]
        import { LedgerData, LedgerView } from "../ui/views/ledger.slint";
        import { Theme, ThemeMode } from "../ui/theme.slint";
        export { LedgerData, Theme, ThemeMode }
        export component CollapseProbe inherits Window {
            out property <length> collapsed: view.collapsed;
            out property <length> offset: view.scroll_offset;

            VerticalLayout {
                Rectangle { height: 104px - view.collapsed; }
                view := LedgerView {
                    vertical-stretch: 1;
                    collapse_range: 104px;
                }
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

impl Platform for OffscreenPlatform {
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

/// 筛选或维度刚切换、结果未返回：加载中，无行，无错误（不得显示“无记录”）。
fn assert_loading_before_results(data: &LedgerData) {
    assert!(data.get_loading());
    assert_eq!(data.get_requests().row_count(), 0);
    assert!(data.get_error_text().is_empty());
}

#[test]
fn ledger_view_end_to_end_and_offscreen_screenshots() {
    common::init_resources();
    let sw_win = ensure_offscreen_platform();
    let shots = std::env::var_os("PIKATOK_SHOT_DIR").map(PathBuf::from);
    verify_summary_and_details(&sw_win, shots.as_deref());
    verify_request_dimension(&sw_win, shots.as_deref());
    verify_load_more_failure_preserves_rows();
    verify_error_state_when_database_missing();
    verify_session_dimension(&sw_win, shots.as_deref());
    verify_scroll_collapse(&sw_win, shots.as_deref());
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
        data.invoke_request_selected(first.row_id);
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
        data.invoke_request_selected(first.row_id);
        assert_eq!(data.get_detail().converted_line.as_str(), "");
    }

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
    assert_loading_before_results(&data);
    shoot(&window, sw_win, shots, "ledger-project-loading-scrolled");
    wait_rows(&data, 4);

    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Model);
    assert_ne!(data.get_view_reset_seq(), reset_seq);
    assert_loading_before_results(&data);
    wait_rows(&data, 2);

    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Project);
    assert_loading_before_results(&data);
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
    assert_loading_before_results(&data);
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
    for (mode, suffix) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
        window.global::<Theme>().set_mode(mode);
        render_png(sw, &dir.join(format!("{name}-{suffix}.png")));
    }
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

    // 切换维度：进入加载态；首次载入不标记新增行
    let insert_seq = data.get_insert_seq();
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Request);
    assert_loading_before_results(&data);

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

    // 2. 点行直接打开详情抽屉，没有展开与收起
    data.invoke_request_selected(first.row_id);
    assert!(data.get_drawer_open());
    assert_eq!(data.get_detail().model_text.as_str(), "example-sonnet-4");
    assert!(data.invoke_handle_escape());
    assert!(!data.get_drawer_open());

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

    // 7. 切回汇总维度：整表重读，不标记新增行
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Model);
    assert_loading_before_results(&data);
    wait_rows(&data, 2);
    assert_eq!(data.get_insert_seq(), insert_seq + 2);

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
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
    data.invoke_dimension_changed(app::bridge::main_window::ui::LedgerDimension::Session);
    assert_loading_before_results(&data);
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
    assert_loading_before_results(&data);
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

/// 滚轮与父级收起区域的联动（ui.md §4.2）。
fn verify_scroll_collapse(sw: &Rc<MinimalSoftwareWindow>, shots: Option<&Path>) {
    sw.set_size(LogicalSize::new(960.0, 400.0));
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
    // 负值向后翻。位置落在表格的行上。
    let wheel = |delta_y: f32| {
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(400.0, 190.0),
                delta_x: 0.0,
                delta_y,
            });
        settle(sw);
        (window.get_collapsed(), window.get_offset())
    };
    let loads = Rc::new(Cell::new(0));
    let counter = Rc::clone(&loads);
    data.on_load_more_requested(move || counter.set(counter.get() + 1));

    // 内容放得下时不收起
    set_rows(5);
    assert_eq!(wheel(-60.0), (0.0, 0.0));

    // 先收起，收满后滚动表格；回到顶部后按同样距离归还
    set_rows(40);
    data.set_has_more(true);
    data.set_load_more_row(39);
    assert_eq!(wheel(-60.0), (60.0, 0.0));
    assert_eq!(wheel(-60.0), (104.0, 16.0));
    assert_eq!(wheel(-60.0), (104.0, 76.0));
    assert_eq!(loads.get(), 0);
    assert_eq!(wheel(60.0), (104.0, 16.0));
    assert_eq!(wheel(60.0), (60.0, 0.0));
    assert_eq!(wheel(60.0), (0.0, 0.0));

    // 滚到加载行时取下一页
    wheel(-10_000.0);
    assert!(loads.get() > 0);

    // 内容变少到放得下时收起距离归零
    set_rows(5);
    assert_eq!(window.get_collapsed(), 0.0);
    assert_eq!(window.get_offset(), 0.0);

    // 整表重读时回到顶部
    set_rows(40);
    assert_eq!(wheel(-300.0).0, 104.0);
    data.set_view_reset_seq(data.get_view_reset_seq() + 1);
    settle(sw);
    assert_eq!((window.get_collapsed(), window.get_offset()), (0.0, 0.0));

    // 滚动位置不在顶部时插入新行：滚动位置按视口上方插入的行数补偿，不播放动画
    assert_eq!(wheel(-300.0).0, 104.0);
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

    // 表格滚动后按钮出现；截图记录按钮可见状态，点击后表格与收起量一并归零。
    let (collapsed, offset) = wheel(-300.0);
    assert!(collapsed > 0.0 || offset > 0.0);
    shoot_back_to_top(&window, sw, shots);

    let theme = window.global::<probe::Theme>();
    let position = LogicalPosition::new(
        sw.size().width as f32 / 2.0,
        (theme.get_control_height() + theme.get_space_16()) / 2.0,
    );
    let button = PointerEventButton::Left;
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
    assert_eq!((window.get_offset(), window.get_collapsed()), (0.0, 0.0));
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
