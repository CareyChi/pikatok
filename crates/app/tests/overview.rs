//! 概览视图（dev-ui.md U05、U18）：经主窗口装配走一遍各状态与跳转。
//!
//! 设置环境变量 `PIKATOK_SCREENSHOT_DIR` 时把离屏渲染的画面写到该目录。数据全部为虚构。

mod common;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::range_chart::apply_chart_metric;
use app::bridge::main_window::ui::{
    AccountsData, AccountsStep, MainView, MainWindow, OverviewData, OverviewDimension, SidebarData,
    Theme, ThemeMode,
};
use app::bridge::main_window::views::{MainViews, Page, SharedSettings, ViewEnv};
use app::bridge::main_window::{QuickRange, RangeRulerState};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::{Sender, unbounded};
use jiff::{SignedDuration, Timestamp, civil::date, tz::TimeZone};
use model::{
    Account, Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer,
    PricingStatus, QuotaErrorKind, QuotaReport, QuotaWindow, ServiceTier, TokenCounts, Unit,
    UsageRecord, WriteRequest,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, PhysicalSize,
    platform::{
        EventLoopProxy, Key, Platform, PlatformError, PointerEventButton, WindowAdapter,
        WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};
use store::ChangeSignal;

type Events = Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>;

struct Proxy(Events);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), EventLoopError> {
        self.0.lock().unwrap().push_back(event);
        Ok(())
    }
}

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    events: Events,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(Arc::clone(&self.events))))
    }
}

fn pump(events: &Events) {
    let pending: Vec<_> = events.lock().unwrap().drain(..).collect();
    for event in pending {
        event();
    }
    slint::platform::update_timers_and_animations();
}

fn pump_until(events: &Events, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        pump(events);
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "等待界面更新超时");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn press(window: &MainWindow, key: Key) {
    let text: slint::SharedString = key.into();
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn click(window: &MainWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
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
    window.window().dispatch_event(WindowEvent::PointerExited);
}

/// 用独立写线程写入账户数据；返回时全部请求已落库。
fn write_accounts(db: &Path, requests: impl FnOnce(&Sender<WriteRequest>)) {
    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));
    let writer = store::spawn_writer(store::open(db).unwrap(), pricer, TimeZone::UTC).unwrap();
    requests(&writer.sender);
    writer.join().unwrap();
}

fn save_account(writer: &Sender<WriteRequest>, label: &str, sort: i32) {
    writer
        .send(WriteRequest::AccountSave(Account {
            id: 0,
            plugin_id: "example-relay".into(),
            auto: false,
            label: label.into(),
            inputs: BTreeMap::new(),
            secret_refs: BTreeMap::new(),
            refresh_secs: None,
            enabled: true,
            sort,
        }))
        .unwrap();
}

/// 一个虚构额度窗口：标签、时长、已用百分比与距现在的重置秒数。
fn quota_window(label: &str, minutes: u32, percent: u32, reset_in: i64) -> QuotaWindow {
    QuotaWindow {
        id: label.into(),
        label: Some(label.into()),
        used_ppm: percent * 10_000,
        used: None,
        limit: None,
        unit: Unit::Percent,
        window_minutes: Some(minutes),
        resets_at: Some(
            Timestamp::now()
                .checked_add(SignedDuration::from_secs(reset_in))
                .unwrap(),
        ),
    }
}

fn report(writer: &Sender<WriteRequest>, account_id: i64, windows: Vec<QuotaWindow>) {
    writer
        .send(WriteRequest::QuotaResult {
            account_id,
            result: Ok(QuotaReport {
                plan: Some("Example Pro".into()),
                windows,
                balances: Vec::new(),
                fetched_at: Timestamp::now(),
            }),
        })
        .unwrap();
}

struct Screen {
    adapter: Rc<MinimalSoftwareWindow>,
    directory: Option<PathBuf>,
}

impl Screen {
    /// 按浅色与深色各渲染一次；布局的绑定环只在渲染时暴露，因此不写文件时也渲染。
    fn shoot(&self, window: &MainWindow, name: &str, width: u32, height: u32, scale: f32) {
        window
            .window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        let size = PhysicalSize::new(
            (width as f32 * scale) as u32,
            (height as f32 * scale) as u32,
        );
        self.adapter.set_size(size);
        for (mode, suffix) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            window.global::<Theme>().set_mode(mode);
            // 布局随尺寸变化后再画一次。
            self.render(size);
            let rgb = self.render(size);
            if let Some(directory) = &self.directory {
                fs::write(
                    directory.join(format!("overview-{name}-{suffix}.png")),
                    png(size.width, size.height, &rgb),
                )
                .unwrap();
            }
        }
    }

    fn render(&self, size: PhysicalSize) -> Vec<u8> {
        slint::platform::update_timers_and_animations();
        let mut buffer =
            vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        self.adapter.request_redraw();
        self.adapter.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, size.width as usize);
        });
        buffer
            .iter()
            .flat_map(|pixel| [pixel.red, pixel.green, pixel.blue])
            .collect()
    }
}

/// 不压缩的最小 PNG。
fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(u32::MAX, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
            crc
        })
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let body = [kind.as_slice(), data].concat();
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    let raw: Vec<u8> = rgb
        .chunks(width as usize * 3)
        .flat_map(|row| std::iter::once(0).chain(row.iter().copied()))
        .collect();
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.chunks(0xFFFF).count();
    for (index, block) in raw.chunks(0xFFFF).enumerate() {
        zlib.push(u8::from(index + 1 == blocks));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(block);
    }
    let (a, b) = raw.iter().fold((1_u32, 0_u32), |(a, b), &byte| {
        let a = (a + u32::from(byte)) % 65_521;
        (a, (b + a) % 65_521)
    });
    zlib.extend(((b << 16) | a).to_be_bytes());

    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// 一条虚构请求及其计价结果。
struct Sample {
    plugin: &'static str,
    day: jiff::civil::Date,
    model: &'static str,
    project: Option<&'static str>,
    tokens: [u64; 3],
    /// 币种与纳元金额；`None` 表示未计价。
    cost: Option<(Currency, i64)>,
    tier: u8,
}

fn write(db: &Path, samples: &[Sample]) {
    let mut connection = store::open(db).unwrap();
    store::rebuild_rollup(&mut connection, None, &TimeZone::UTC).unwrap();
    for (index, sample) in samples.iter().enumerate() {
        let ts: Timestamp = format!("{}T12:00:00Z", sample.day).parse().unwrap();
        let file = FileState {
            plugin_id: sample.plugin.into(),
            stream_id: "main".into(),
            path: db.with_file_name(format!("{}.jsonl", sample.plugin)),
            file_key: sample.plugin.into(),
            size: 1,
            mtime: ts,
            offset: 1,
            cursor: None,
            context: Default::default(),
            bad_records: 0,
            last_error: None,
            inapplicable: false,
            read_at: ts,
        };
        let mut dedup = [0; 32];
        dedup[..8].copy_from_slice(&(index as u64).to_be_bytes());
        let record = UsageRecord {
            plugin_id: sample.plugin.into(),
            stream_id: "main".into(),
            dedup,
            dedup_parts: Vec::new(),
            ts,
            model: sample.model.into(),
            provider: None,
            service_tier: ServiceTier::Standard,
            session: None,
            cwd: sample.project.map(Into::into),
            subagent: false,
            granularity: Granularity::Request,
            tokens: TokenCounts {
                input: sample.tokens[0],
                cache_read: sample.tokens[1],
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: sample.tokens[2],
                reasoning: 0,
            },
            reported_cost: None,
        };
        let priced = Priced {
            status: if sample.cost.is_some() {
                PricingStatus::Priced
            } else {
                PricingStatus::UnpricedModel
            },
            price_model: None,
            price_from: None,
            tier: sample.cost.map(|_| sample.tier),
            cost: sample.cost.map(|(currency, nano)| Money { nano, currency }),
        };
        let pricer: Pricer = Arc::new(move |_| priced.clone());
        store::write_usage(
            &mut connection,
            &[(record, DuplicatePolicy::Ignore)],
            store::UsageFile::State(&file),
            &pricer,
            &TimeZone::UTC,
        )
        .unwrap();
    }
}

fn samples() -> Vec<Sample> {
    const USD: Currency = Currency::Usd;
    const AGENT: &str = "example-agent";
    const OTHER: &str = "example-second-agent";
    const LONG_MODEL: &str =
        "example-large-model-with-an-extremely-long-preview-name-2026-12-07-thinking-experimental";
    const LONG_PROJECT: &str = "/home/example/a-very-long-project-directory-name-that-has-to-be-elided-in-the-project-list";
    let sample = |plugin, day, model, project, tokens, cost, tier| Sample {
        plugin,
        day,
        model,
        project,
        tokens,
        cost,
        tier,
    };
    let today = date(2026, 12, 7);
    let earlier = date(2026, 12, 3);
    let before = date(2026, 11, 27);
    let usd = |cents: i64| Some((USD, cents * 10_000_000));
    vec![
        sample(
            AGENT,
            today,
            LONG_MODEL,
            Some(LONG_PROJECT),
            [120_000, 900_000, 40_000],
            usd(4210),
            1,
        ),
        sample(
            AGENT,
            today,
            "example-opus",
            Some("/home/example/work/api"),
            [80_000, 400_000, 22_000],
            usd(1875),
            0,
        ),
        sample(
            OTHER,
            today,
            "example-cny",
            Some("/home/example/play/api"),
            [60_000, 100_000, 9_000],
            Some((Currency::Cny, 86_200_000_000)),
            0,
        ),
        sample(
            OTHER,
            earlier,
            "example-flash",
            Some("/home/example/site"),
            [40_000, 30_000, 5_000],
            usd(410),
            0,
        ),
        sample(
            AGENT,
            earlier,
            "example-mini",
            None,
            [30_000, 10_000, 4_000],
            usd(188),
            0,
        ),
        sample(
            AGENT,
            earlier,
            "example-nano",
            Some("/home/example/tools"),
            [9_000, 1_000, 900],
            usd(1),
            0,
        ),
        sample(
            OTHER,
            earlier,
            "example-turbo",
            Some("/home/example/docs"),
            [5_000, 0, 700],
            usd(42),
            0,
        ),
        sample(
            OTHER,
            earlier,
            "example-unlisted",
            Some("/home/example/sandbox"),
            [7_000, 0, 800],
            None,
            0,
        ),
        sample(
            AGENT,
            before,
            "example-opus",
            Some("/home/example/work/api"),
            [200_000, 500_000, 50_000],
            usd(5200),
            0,
        ),
        sample(
            AGENT,
            date(2026, 11, 1),
            LONG_MODEL,
            Some(LONG_PROJECT),
            [900_000_000_000, 8_000_000_000_000, 70_000_000_000],
            usd(9_876_543_210),
            1,
        ),
        sample(
            AGENT,
            date(2026, 10, 20),
            "example-unlisted",
            None,
            [1_000, 0, 100],
            None,
            0,
        ),
    ]
}

#[test]
fn overview_follows_range_and_data_and_links_to_the_ledger() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-overview-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());
    // 插件目录位置放一个文件，使首次读取失败。
    let blocked_plugins = dir.join("plugins");
    fs::write(&blocked_plugins, "").unwrap();

    let events: Events = Arc::default();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&adapter),
        events: Arc::clone(&events),
    }))
    .unwrap();
    let screen = Screen {
        adapter,
        directory: std::env::var_os("PIKATOK_SCREENSHOT_DIR").map(PathBuf::from),
    };
    if let Some(directory) = &screen.directory {
        fs::create_dir_all(directory).unwrap();
    }

    let window = MainWindow::new().unwrap();
    window.window().set_size(LogicalSize::new(1160.0, 640.0));
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("usage-plugins"),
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
            data_dir: dir.clone(),
            db_path: db_path.clone(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );
    let data = window.global::<OverviewData>();
    // 指标切换回调按主程序的接法写回窗口。
    let chart = Rc::new(RefCell::new(RangeRulerState::new(
        date(2026, 12, 7),
        &settings.get().money,
    )));
    let selected = Rc::new(RefCell::new(Vec::new()));
    window.on_chart_metric_selected({
        let weak = window.as_weak();
        let chart = Rc::clone(&chart);
        let selected = Rc::clone(&selected);
        move |metric| {
            selected.borrow_mut().push(metric);
            apply_chart_metric(&weak.unwrap(), &mut chart.borrow_mut(), metric);
        }
    });

    window.show().unwrap();
    screen.shoot(&window, "loading", 1160, 640, 1.0);
    views.window_shown();
    pump_until(&events, || data.get_failed() && data.get_quota_failed());
    assert!(!data.get_loaded());
    assert!(!data.get_quota_loaded());
    screen.shoot(&window, "error", 1160, 640, 1.0);

    // 数据变更信号触发重读。
    fs::remove_file(&blocked_plugins).unwrap();
    write(&db_path, &samples());
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-agent".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(&events, || data.get_loaded());
    assert!(!data.get_failed());
    assert_eq!(data.get_requests(), "8");
    // 读数行的折算金额不带 `≈`。
    assert!(data.get_cost().starts_with('$'));
    assert!(!data.get_cost().contains('≈'));
    // 输出 82400 / 总量 1874400；上一范围 50000 / 750000。
    assert_eq!(data.get_output_share(), "4%");
    assert_eq!(data.get_output_share_delta(), "-2");
    assert_eq!(data.get_unpriced_count(), "1");
    assert_eq!(data.get_model_shares().row_count(), 6);
    assert_eq!(data.get_client_shares().row_count(), 2);
    assert!(!data.get_cost_delta().is_empty());

    // 订阅额度块：没有账户。
    signals_tx
        .send(ChangeSignal::AccountChanged { id: 0 })
        .unwrap();
    pump_until(&events, || data.get_quota_loaded());
    assert!(!data.get_quota_failed());
    assert!(!data.get_has_accounts());
    assert_eq!(data.get_quota_rows().row_count(), 0);
    screen.shoot(&window, "quota-no-account", 1160, 640, 1.0);

    // 只有专用窗口的账户不占行。
    write_accounts(&db_path, |writer| {
        save_account(writer, "示例按月账户", 0);
        report(writer, 1, vec![quota_window("30d", 43_200, 10, 86_400)]);
    });
    signals_tx
        .send(ChangeSignal::AccountChanged { id: 1 })
        .unwrap();
    pump_until(&events, || data.get_has_accounts());
    assert_eq!(data.get_quota_rows().row_count(), 0);
    screen.shoot(&window, "quota-no-window", 1160, 640, 1.0);

    // 正常账户与出错且过期的账户。
    write_accounts(&db_path, |writer| {
        save_account(writer, "示例订阅", 1);
        report(
            writer,
            2,
            vec![
                quota_window("5h", 300, 38, 2 * 3_600 + 30 * 60),
                quota_window("7d", 10_080, 80, 3 * 86_400),
            ],
        );
        save_account(writer, "示例出错账户", 2);
        report(writer, 3, vec![quota_window("5h", 300, 10, -3_600)]);
        writer
            .send(WriteRequest::QuotaResult {
                account_id: 3,
                result: Err((QuotaErrorKind::Network, "api.example.com timed out".into())),
            })
            .unwrap();
    });
    signals_tx
        .send(ChangeSignal::QuotaChanged { account_id: 2 })
        .unwrap();
    pump_until(&events, || data.get_quota_rows().row_count() == 2);
    let quota_row = |name: &str| {
        data.get_quota_rows()
            .iter()
            .find(|row| row.hover_text.starts_with(name))
            .unwrap()
    };
    let normal = quota_row("示例订阅");
    assert_eq!(normal.hover_text, "示例订阅 · Example Pro");
    assert_eq!(normal.error, "");
    let five_hour = normal.five_hour;
    assert!(five_hour.present && !five_hour.expired);
    assert_eq!(five_hour.title, "5h 62%");
    assert_eq!(five_hour.countdown, "2h 30min 后刷新");
    assert_eq!((five_hour.ratio, five_hour.level), (0.62, 1));
    let weekly = normal.weekly;
    assert_eq!(weekly.title, "周 20%");
    assert_eq!((weekly.ratio, weekly.level), (0.2, 3));
    let failed = quota_row("示例出错账户");
    assert_eq!(failed.error, "网络错误");
    assert_eq!(failed.hover_text, "示例出错账户 · Example Pro · 网络错误");
    assert!(failed.five_hour.expired);
    assert_eq!(failed.five_hour.countdown, "");
    assert!(!failed.weekly.present);

    screen.shoot(&window, "normal", 1160, 640, 1.0);
    // 指针沿额度块的字母标列下移，悬停详情浮层出现并排版。
    screen.shoot(&window, "pre-hover", 1160, 640, 1.0);
    let size = PhysicalSize::new(1160, 640);
    let idle = screen.render(size);
    let hovered = (200..630).step_by(8).any(|y| {
        window.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(698.0, y as f32),
        });
        pump(&events);
        screen.render(size) != idle
    });
    assert!(hovered);
    screen.shoot(&window, "quota-hover", 1160, 640, 1.0);
    window.window().dispatch_event(WindowEvent::PointerExited);
    screen.shoot(&window, "normal-150", 1160, 640, 1.5);
    screen.shoot(&window, "normal-min", 960, 520, 1.0);
    data.set_dimension(OverviewDimension::Client);
    screen.shoot(&window, "client", 1160, 640, 1.0);
    data.set_dimension(OverviewDimension::Model);

    // 键盘：先是五个读数，逐个切换柱状图指标。
    for metric in 0..5 {
        press(&window, Key::Tab);
        press(&window, Key::Return);
        assert_eq!(selected.borrow().last(), Some(&metric));
        assert_eq!(window.get_chart_metric(), metric);
    }
    // 指针点击第三个读数（请求数）。
    click(&window, 680.0, 170.0);
    assert_eq!(selected.borrow().last(), Some(&2));
    assert_eq!(window.get_chart_metric(), 2);
    screen.shoot(&window, "metric", 1160, 640, 1.0);

    // 读数之后是“模型”“客户端”与同一行右侧的未计价“查看”。
    window.invoke_switch_view(MainView::Ledger);
    window.invoke_switch_view(MainView::Overview);
    for _ in 0..8 {
        press(&window, Key::Tab);
    }
    screen.shoot(&window, "focus", 1160, 640, 1.0);
    press(&window, Key::Return);
    pump_until(&events, || window.get_active_view() == MainView::Ledger);

    window.invoke_switch_view(MainView::Overview);
    data.invoke_high_tier_activated();
    pump_until(&events, || window.get_active_view() == MainView::Ledger);
    // 客户端段：在侧边栏选中该软件，不跳账本（ui.md §4.2）
    window.invoke_switch_view(MainView::Overview);
    let sidebar = window.global::<SidebarData>();
    data.invoke_share_activated(OverviewDimension::Client, 0);
    pump_until(&events, || views.plugin().is_some());
    assert_eq!(
        sidebar.get_selected_plugin_id(),
        views.plugin().unwrap_or_default()
    );
    assert_eq!(window.get_active_view(), MainView::Overview);
    views.select_plugin(None);
    pump_until(&events, || views.plugin().is_none());
    assert_eq!(sidebar.get_selected_plugin_id(), "");
    pump(&events);

    // 单日范围：范围只由按钮决定，跨日推进到指定日期后选“今天”。
    ruler.set_today(date(2026, 11, 1));
    ruler.select_preset(QuickRange::Today);
    pump_until(&events, || data.get_requests() == "1");
    assert_eq!(data.get_unpriced_count(), "");
    screen.shoot(&window, "large", 1160, 640, 1.0);
    screen.shoot(&window, "large-min", 960, 520, 1.0);

    // 全部未计价的范围：金额未知。
    ruler.set_today(date(2026, 10, 20));
    ruler.select_preset(QuickRange::Today);
    pump_until(&events, || data.get_unpriced_count() == "1");
    assert_eq!(data.get_cost(), "—");
    screen.shoot(&window, "unpriced", 1160, 640, 1.0);

    ruler.set_today(date(2026, 12, 8));
    ruler.select_preset(QuickRange::Today);
    pump_until(&events, || !data.get_has_requests());
    assert_eq!(data.get_cost(), "—");
    assert_eq!(data.get_output_share(), "—");
    assert_eq!(data.get_output_share_delta(), "");
    // 订阅额度块不随时间范围与软件选择变化。
    assert_eq!(data.get_quota_rows().row_count(), 2);
    screen.shoot(&window, "empty", 1160, 640, 1.0);

    // 订阅行数超过可用高度时在块内滚动。
    write_accounts(&db_path, |writer| {
        for id in 4..10 {
            save_account(writer, "示例备用订阅", id);
            report(
                writer,
                i64::from(id),
                vec![quota_window("5h", 300, 50, 3_600)],
            );
        }
    });
    signals_tx
        .send(ChangeSignal::AccountChanged { id: 4 })
        .unwrap();
    pump_until(&events, || data.get_quota_rows().row_count() == 8);
    screen.shoot(&window, "quota-many-min", 960, 520, 1.0);

    // “添加账户”直接打开添加账户表单，同电量面板。
    let accounts = window.global::<AccountsData>();
    data.invoke_add_account_activated();
    pump_until(&events, || accounts.get_step() == AccountsStep::Choose);
    assert!(window.get_settings_open());
    assert_eq!(views.page(), Some(Page::Settings));

    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
