//! U06 账本视图模块级测试与离屏渲染截图（dev-ui.md U06；ui.md §4.3、§6），
//! 以及 U13 的“按配置倍率”列（pricing.md §7）。
//!
//! 环境变量 `PIKATOK_SHOT_DIR`：把各状态的浅色、深色画面写入该目录。

mod common;

use std::{
    collections::VecDeque,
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
            ui::{
                LedgerData, LedgerGroupMode, LedgerStatusFilter, MainView, MainWindow, RangeBar,
                Theme, ThemeMode,
            },
            views::{
                LedgerFilter as NavLedgerFilter, MainViews, Navigation, Page, SharedSettings,
                ViewEnv,
            },
        },
    },
    settings::Settings,
    usage::{UsageConfig, spawn_usage},
};
use crossbeam_channel::unbounded;
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Profile, ServiceTier, SwitchLogEntry,
    TokenCounts, UsageRecord, WriteRequest,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalSize, Model, ModelRc, VecModel,
    platform::{
        EventLoopProxy, Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};
use switch::Target;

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
    win.request_redraw();
    let size = win.size();
    let width = size.width as usize;
    let height = size.height as usize;
    let mut buffer = vec![PremultipliedRgbaColor::default(); width * height];
    win.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width);
    });
    let mut rgb = Vec::with_capacity(width * height * 3);
    for px in buffer {
        rgb.push(px.red);
        rgb.push(px.green);
        rgb.push(px.blue);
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

fn seed_ledger_db(db_path: &Path, data_dir: &Path, plugin_id: &str) {
    let mut conn = store::open(db_path).unwrap();
    let tz = TimeZone::system();
    store::rebuild_rollup(&mut conn, None, &tz).unwrap();

    let builtin = app::resources::builtin_prices().clone();
    let overrides = pricing::load_overrides(data_dir.join(pricing::OVERRIDES_FILE))
        .unwrap()
        .unwrap();
    let merged = pricing::merge_overrides(&builtin, &overrides).unwrap();
    let pricer = pricing::make_pricer(Arc::new(merged));

    let base_ts = date(2026, 12, 7)
        .at(14, 30, 0, 0)
        .to_zoned(tz.clone())
        .unwrap()
        .timestamp();

    let file = FileState {
        plugin_id: plugin_id.into(),
        stream_id: "main".into(),
        path: data_dir.join("alpha.jsonl"),
        file_key: "alpha-1".into(),
        size: 1024,
        mtime: base_ts,
        offset: 1024,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: base_ts,
    };

    let mut records = vec![
        // 1. 高档位（T2 >200K）+ 自报费用对照
        (
            UsageRecord {
                plugin_id: plugin_id.into(),
                stream_id: "main".into(),
                dedup: [1; 32],
                dedup_parts: Vec::new(),
                ts: base_ts,
                model: "example-sonnet-4".into(),
                provider: Some("example".into()),
                service_tier: ServiceTier::Standard,
                session: Some("sess-alpha-01".into()),
                cwd: Some("/workspace/team-a/service-core".into()),
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 1_200,
                    cache_read: 230_000,
                    cache_write_5m: 7_212,
                    cache_write_1h: 0,
                    output: 2_000,
                    reasoning: 0,
                },
                reported_cost: Some(Money {
                    nano: 240_000_000,
                    currency: Currency::Usd,
                }),
            },
            DuplicatePolicy::Ignore,
        ),
        // 2. 未计价模型（UnpricedModel）
        (
            UsageRecord {
                plugin_id: plugin_id.into(),
                stream_id: "main".into(),
                dedup: [2; 32],
                dedup_parts: Vec::new(),
                ts: Timestamp::from_second(base_ts.as_second() - 120).unwrap(),
                model: "example-unknown-preview-202612".into(),
                provider: Some("example".into()),
                service_tier: ServiceTier::Standard,
                session: Some("sess-alpha-01".into()),
                cwd: Some("/workspace/team-a/service-core".into()),
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 4_500,
                    cache_read: 12_000,
                    cache_write_5m: 0,
                    cache_write_1h: 0,
                    output: 1_300,
                    reasoning: 400,
                },
                reported_cost: None,
            },
            DuplicatePolicy::Ignore,
        ),
        // 3. 长模型名 + 同名不同上级目录项目 + 大数值
        (
            UsageRecord {
                plugin_id: plugin_id.into(),
                stream_id: "main".into(),
                dedup: [3; 32],
                dedup_parts: Vec::new(),
                ts: Timestamp::from_second(base_ts.as_second() - 900).unwrap(),
                model: "example-sonnet-4-very-long-model-identifier-for-elide-test".into(),
                provider: Some("example".into()),
                service_tier: ServiceTier::Standard,
                session: Some("sess-alpha-02".into()),
                cwd: Some("/workspace/team-b/service-core".into()),
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 12_345_678,
                    cache_read: 98_765_432,
                    cache_write_5m: 0,
                    cache_write_1h: 0,
                    output: 654_321,
                    reasoning: 0,
                },
                reported_cost: None,
            },
            DuplicatePolicy::Ignore,
        ),
        // 4. 第 1 档正常请求 + 超长项目名
        (
            UsageRecord {
                plugin_id: plugin_id.into(),
                stream_id: "main".into(),
                dedup: [4; 32],
                dedup_parts: Vec::new(),
                ts: Timestamp::from_second(base_ts.as_second() - 3600).unwrap(),
                model: "example-sonnet-4".into(),
                provider: Some("example".into()),
                service_tier: ServiceTier::Standard,
                session: Some("sess-alpha-03".into()),
                cwd: Some("/workspace/very-long-organization-name/super-long-project-repository-name-for-truncation".into()),
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 8_400,
                    cache_read: 42_000,
                    cache_write_5m: 3_100,
                    cache_write_1h: 0,
                    output: 1_850,
                    reasoning: 0,
                },
                reported_cost: None,
            },
            DuplicatePolicy::Ignore,
        ),
    ];

    // 追加 210 条分页数据验证按需加载（总计 214 条 > REQUEST_PAGE_SIZE 200）
    for i in 0u32..210 {
        let mut dedup = [0u8; 32];
        dedup[0] = 0xAA;
        dedup[1..5].copy_from_slice(&i.to_be_bytes());
        records.push((
            UsageRecord {
                plugin_id: plugin_id.into(),
                stream_id: "main".into(),
                dedup,
                dedup_parts: Vec::new(),
                ts: Timestamp::from_second(base_ts.as_second() - 4000 - i64::from(i) * 10).unwrap(),
                model: "example-sonnet-4".into(),
                provider: Some("example".into()),
                service_tier: ServiceTier::Standard,
                session: Some(format!("sess-page-{:02}", i / 30)),
                cwd: Some("/workspace/team-a/service-core".into()),
                subagent: false,
                granularity: Granularity::Request,
                tokens: TokenCounts {
                    input: 1_000 + u64::from(i),
                    cache_read: 5_000,
                    cache_write_5m: 0,
                    cache_write_1h: 0,
                    output: 500,
                    reasoning: 0,
                },
                reported_cost: None,
            },
            DuplicatePolicy::Ignore,
        ));
    }

    store::write_usage(
        &mut conn,
        &records,
        store::UsageFile::State(&file),
        &pricer,
        &tz,
    )
    .unwrap();
}

#[test]
fn ledger_view_end_to_end_and_offscreen_screenshots() {
    common::init_resources();
    let sw_win = ensure_offscreen_platform();
    let dir = TempDir::new("u06-ledger");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path(), "example-alpha");

    let window = MainWindow::new().unwrap();
    let bars: Vec<RangeBar> = (0..7)
        .map(|i| RangeBar {
            day_label: format!("12/{:02}", 7 - i).into(),
            tooltip_date: String::new().into(),
            value_text: String::new().into(),
            ratio: 0.4 + i as f32 * 0.08,
        })
        .collect();
    window.set_chart_bars(ModelRc::new(VecModel::from(bars)));
    window.set_chart_axis_zero("$0.00".into());
    window.set_chart_axis_half("$74.31".into());
    window.set_chart_axis_max("$148.62".into());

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
    let mut ruler = RangeRulerState::new(date(2026, 12, 7), &settings.get().money);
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
    window.invoke_switch_view(MainView::Ledger);
    assert_eq!(views.page(), Some(Page::Ledger));

    let data = window.global::<LedgerData>();
    pump_until(
        || !data.get_loading() && data.get_requests().row_count() == 200,
        Duration::from_secs(5),
    );

    // 1. 验证分页与首屏内容
    assert!(data.get_has_more());
    let first = data.get_requests().row_data(0).unwrap();
    assert_eq!(first.tier_badge.as_str(), "T2 >200K");
    assert_eq!(first.cost_text.as_str(), "$0.24");
    assert!(!first.unpriced);

    let second = data.get_requests().row_data(1).unwrap();
    assert_eq!(second.cost_text.as_str(), "未定价");
    assert!(second.unpriced);
    assert!(!second.cost_text.as_str().contains('0'));

    // 日志原名按价格条目的展示名称显示，匹配不到时为原名
    assert_eq!(first.model_text.as_str(), "Example Sonnet 4");
    assert_eq!(second.model_text.as_str(), "example-unknown-preview-202612");
    let options: Vec<_> = data.get_model_options().iter().collect();
    assert_eq!(
        options,
        [
            "全部模型",
            "Example Sonnet 4",
            "example-unknown-preview-202612"
        ]
    );

    // 验证同名项目附上级目录区分
    assert_eq!(first.project_text.as_str(), "team-a/service-core");
    let third = data.get_requests().row_data(2).unwrap();
    assert_eq!(third.project_text.as_str(), "team-b/service-core");

    // 没有任何配置时该列常驻，显示占位
    assert_eq!(first.multiplied_text.as_str(), "—");

    // 截屏：按请求
    let shots = std::env::var_os("PIKATOK_SHOT_DIR").map(PathBuf::from);
    shoot(&window, &sw_win, shots.as_deref(), "ledger-requests");

    // 2. 验证增量分页加载（200 -> 214）
    data.invoke_load_more_requested();
    pump_until(
        || !data.get_loading_more() && data.get_requests().row_count() == 214,
        Duration::from_secs(5),
    );
    assert!(!data.get_has_more());

    // 3. 点击高档位行打开详情抽屉（含计价算式与自报费用对照）
    data.invoke_request_selected(first.row_id);
    assert!(data.get_drawer_open());
    let detail = data.get_detail();
    assert!(detail.is_priced);
    assert_eq!(detail.model_text.as_str(), "example-sonnet-4");
    assert_eq!(detail.price_model_text.as_str(), "Example Sonnet 4");
    assert!(detail.has_reported_cost);
    assert_eq!(detail.reported_cost_text.as_str(), "$0.240000");
    assert_eq!(detail.total_text.as_str(), "$0.244290");
    assert_eq!(
        detail.basis_line.as_str(),
        "计档量 238,412 = 输入 1,200 + 缓存读 230,000 + 缓存写 7,212"
    );
    assert_eq!(detail.tier_line.as_str(), "238,412 > 200,000 → 第 2 档");
    assert_eq!(data.get_formula_lines().row_count(), 4);

    // 截屏：已计价详情抽屉
    shoot(&window, &sw_win, shots.as_deref(), "ledger-drawer-priced");

    // 4. 键盘操作：下移选中到未计价行
    data.invoke_step_selected_row(1);
    let unpriced_detail = data.get_detail();
    assert!(!unpriced_detail.is_priced);
    assert_eq!(unpriced_detail.status_phrase.as_str(), "未定价");
    assert!(unpriced_detail.can_add_price);

    // 截屏：未计价详情抽屉
    shoot(&window, &sw_win, shots.as_deref(), "ledger-drawer-unpriced");

    // 5. Ctrl+F 聚焦筛选与 Esc 关闭抽屉
    let before_seq = data.get_focus_filter_seq();
    window.invoke_focus_ledger_filter();
    assert_eq!(data.get_focus_filter_seq(), before_seq + 1);
    assert!(data.invoke_handle_escape());
    assert!(!data.get_drawer_open());
    assert!(!data.invoke_handle_escape());

    // 6. 按会话分组 + 展开显示其请求
    data.invoke_group_mode_changed(LedgerGroupMode::Sessions);
    pump_until(
        || !data.get_loading() && data.get_sessions().row_count() > 0,
        Duration::from_secs(5),
    );
    let first_session = data.get_sessions().row_data(0).unwrap();
    assert_eq!(first_session.row_kind, 0);
    let base_count = data.get_sessions().row_count();
    data.invoke_session_toggled(first_session.session_key.clone());
    pump_until(
        || {
            data.get_sessions().row_count() > base_count
                && data
                    .get_sessions()
                    .row_data(1)
                    .is_some_and(|r| r.row_kind == 1)
        },
        Duration::from_secs(5),
    );
    let child_row = data.get_sessions().row_data(1).unwrap();
    assert_eq!(child_row.row_kind, 1);
    assert_eq!(child_row.project_text.as_str(), "Example Sonnet 4");

    // 截屏：按会话（含展开子请求）
    shoot(&window, &sw_win, shots.as_deref(), "ledger-sessions");

    // 按展示名称跳转：包含它对应的两个日志原名（214 条中除未计价模型外全部）
    views.navigate(Navigation::Ledger(NavLedgerFilter::Model(
        "Example Sonnet 4".into(),
    )));
    pump_until(
        || !data.get_loading() && data.get_requests().row_count() == 200,
        Duration::from_secs(5),
    );
    assert_eq!(data.get_selected_model_idx(), 1);
    data.invoke_load_more_requested();
    pump_until(
        || !data.get_loading_more() && data.get_requests().row_count() == 213,
        Duration::from_secs(5),
    );

    // 7. 从别处跳转带入筛选：仅高档位
    views.navigate(Navigation::Ledger(NavLedgerFilter::HighTier));
    pump_until(
        || {
            data.get_status_filter() == LedgerStatusFilter::HighTier
                && !data.get_loading()
                && data.get_requests().row_count() == 2
        },
        Duration::from_secs(5),
    );
    assert_eq!(data.get_group_mode(), LedgerGroupMode::Requests);

    // 8. 从别处跳转带入筛选：未计价 -> 点击“为该模型添加价格”跳价格视图
    views.navigate(Navigation::Ledger(NavLedgerFilter::Unpriced));
    pump_until(
        || {
            data.get_status_filter() == LedgerStatusFilter::Unpriced
                && !data.get_loading()
                && data.get_requests().row_count() == 1
        },
        Duration::from_secs(5),
    );
    let only_unpriced = data.get_requests().row_data(0).unwrap();
    data.invoke_request_selected(only_unpriced.row_id);
    data.invoke_add_price_for_selected();
    pump_until(
        || views.page() == Some(Page::Pricing),
        Duration::from_secs(5),
    );

    // 清理资源
    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    drop(window);

    // 9. “按配置倍率”列与切换记录、配置变化后的刷新
    verify_multiplied_column(&sw_win, shots.as_deref());

    // 10. 验证数据库不可用时显示固定错误短语“读取失败”
    verify_error_state_when_database_missing();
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

/// 在默认与最小窗口尺寸下各截一组，结束时恢复默认尺寸。
fn shoot_both_sizes(
    window: &MainWindow,
    sw: &Rc<MinimalSoftwareWindow>,
    dir: Option<&Path>,
    name: &str,
) {
    shoot(window, sw, dir, &format!("{name}-1160x640"));
    sw.set_size(LogicalSize::new(960.0, 520.0));
    shoot(window, sw, dir, &format!("{name}-960x520"));
    sw.set_size(LogicalSize::new(1160.0, 640.0));
}

/// 等到条件连续成立：一次写入可能引发多次重载，单次成立后模型仍可能被清空。
fn pump_until_stable(mut predicate: impl FnMut() -> bool) {
    let mut since = None;
    pump_until(
        || {
            if !predicate() {
                since = None;
                return false;
            }
            since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(200)
        },
        Duration::from_secs(5),
    );
}

fn verify_multiplied_column(sw_win: &Rc<MinimalSoftwareWindow>, shots: Option<&Path>) {
    let target = Target::ALL[0];
    let dir = TempDir::new("u13-ledger-multiplied");
    let db_path = dir.path().join("pikatok.db");
    write_test_price_override(dir.path());
    seed_ledger_db(&db_path, dir.path(), target.plugin_id());

    let profiles_writer = store::spawn_writer(
        store::open(&db_path).unwrap(),
        pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        TimeZone::system(),
    )
    .unwrap();

    let window = MainWindow::new().unwrap();
    let bridge = Bridge::new(
        (),
        dir.path().join("settings.toml"),
        None,
        profiles_writer.signals.clone(),
    )
    .unwrap();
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
    let mut ruler = RangeRulerState::new(date(2026, 12, 7), &settings.get().money);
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
    window.invoke_switch_view(MainView::Ledger);

    let data = window.global::<LedgerData>();
    let multiplied = |index: usize| {
        data.get_requests()
            .row_data(index)
            .map(|row| row.multiplied_text.to_string())
    };
    pump_until_stable(|| !data.get_loading() && data.get_requests().row_count() == 200);
    assert_eq!(multiplied(0).as_deref(), Some("—"));

    // 配置与切换记录经写线程落库，账本靠变更信号刷新
    let mut profile = Profile {
        id: 0,
        target: target.as_str().into(),
        name: "示例配置".into(),
        base_url: None,
        secret_ref: None,
        models: Default::default(),
        extra: Default::default(),
        multiplier_ppm: 600_000,
        sort: 0,
    };
    profiles_writer
        .sender
        .send(WriteRequest::ProfileSave(profile.clone()))
        .unwrap();
    let reader = store::open_read_only(&db_path).unwrap();
    pump_until(
        || !store::query_profiles(&reader).unwrap().is_empty(),
        Duration::from_secs(5),
    );
    profile.id = store::query_profiles(&reader).unwrap()[0].id;

    // 时间线：全部归属该配置，其间一段为外部修改（未知配置）
    let base = date(2026, 12, 7)
        .at(14, 30, 0, 0)
        .to_zoned(TimeZone::system())
        .unwrap()
        .timestamp()
        .as_second();
    for (offset, profile_id) in [
        (7_000, Some(profile.id)),
        (3_700, None),
        (1_000, Some(profile.id)),
    ] {
        profiles_writer
            .sender
            .send(WriteRequest::SwitchLog(SwitchLogEntry {
                target: target.as_str().into(),
                profile_id,
                ts: Timestamp::from_second(base - offset).unwrap(),
                hash_before: String::new(),
                hash_after: String::new(),
                written_keys: Vec::new(),
            }))
            .unwrap();
    }
    pump_until_stable(|| {
        multiplied(0).as_deref() == Some("$0.15") && multiplied(3).as_deref() == Some("—")
    });
    let rows = data.get_requests();
    let row = |index| rows.row_data(index).unwrap();
    assert_eq!(row(0).cost_text.as_str(), "$0.24");
    // 未计价：不显示原价或 0
    assert_eq!(row(1).cost_text.as_str(), "未定价");
    assert_eq!(row(1).multiplied_text.as_str(), "—");
    assert_eq!(row(2).multiplied_text.as_str(), "$88.83");
    // 外部修改期间：只有官方等价
    assert_eq!(row(3).multiplied_text.as_str(), "—");
    assert_ne!(row(3).cost_text.as_str(), "—");
    assert_eq!(row(4).multiplied_text.as_str(), "$0.0072");
    shoot_both_sizes(&window, sw_win, shots, "multiplied-requests");

    data.invoke_load_more_requested();
    pump_until_stable(|| !data.get_loading_more() && data.get_requests().row_count() == 214);
    assert_eq!(multiplied(213).as_deref(), Some("$0.0076"));

    data.invoke_group_mode_changed(LedgerGroupMode::Sessions);
    pump_until_stable(|| !data.get_loading() && data.get_sessions().row_count() > 0);
    let session = |index| data.get_sessions().row_data(index).unwrap();
    // 会话只合计有倍率金额的请求
    assert_eq!(session(0).cost_text.as_str(), "$0.24 · 1 未计价");
    assert_eq!(session(0).multiplied_text.as_str(), "$0.15");
    assert_eq!(session(1).multiplied_text.as_str(), "$88.83");
    assert_eq!(session(2).multiplied_text.as_str(), "—");
    assert_ne!(session(2).cost_text.as_str(), "—");

    data.invoke_session_toggled(session(0).session_key);
    pump_until_stable(|| {
        data.get_sessions()
            .row_data(2)
            .is_some_and(|row| row.row_kind == 1)
    });
    assert_eq!(session(1).multiplied_text.as_str(), "$0.15");
    assert_eq!(session(2).multiplied_text.as_str(), "—");
    shoot_both_sizes(&window, sw_win, shots, "multiplied-sessions");

    // 修改倍率后历史金额随之重算
    profile.multiplier_ppm = 2_000_000;
    profiles_writer
        .sender
        .send(WriteRequest::ProfileSave(profile))
        .unwrap();
    pump_until_stable(|| {
        data.get_sessions()
            .row_data(0)
            .is_some_and(|row| row.multiplied_text.as_str() == "$0.49")
    });

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((reader, writes));
    profiles_writer.join().unwrap();
    bridge.join().unwrap();
}

fn verify_error_state_when_database_missing() {
    let dir = TempDir::new("u06-ledger-err");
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
    let mut ruler = RangeRulerState::new(date(2026, 12, 7), &settings.get().money);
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
    window.invoke_switch_view(MainView::Ledger);

    let data = window.global::<LedgerData>();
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
