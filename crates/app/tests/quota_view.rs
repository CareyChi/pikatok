//! 额度视图（dev-ui.md U11）：经主窗口装配走一遍各状态、键盘与刷新。
//!
//! 设置环境变量 `PIKATOK_SCREENSHOT_DIR` 时把离屏渲染的画面写到该目录。数据全部为虚构。

mod common;

use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use app::accounts::split_account_signals;
use app::bridge::Bridge;
use app::bridge::main_window::quota::QuotaViewFeed;
use app::bridge::main_window::ui::{MainView, MainWindow, QuotaData, Theme, ThemeMode};
use app::bridge::main_window::views::{MainViews, Page, SharedSettings, ViewEnv};
use app::bridge::main_window::{QuickRange, RangeRulerState};
use app::quota_service::{QuotaIo, QuotaServiceConfig, spawn_quota_service};
use app::secrets::{Secret, SecretError, SecretStore};
use app::settings::Settings;
use app::usage::{PLUGIN_API_VERSION, UsageConfig, spawn_usage};
use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{SignedDuration, Timestamp, ToSpan, Zoned, tz::TimeZone};
use model::{
    Account, Balance, Currency, QuotaErrorKind, QuotaReport, QuotaWindow, Unit, WriteRequest,
};
use plugin::{BuiltinPlugin, Environment, HostInfo, load_plugins};
use quota::{HttpClient, HttpRequest, HttpResponse, QuotaError, SystemCredentialReader};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, PhysicalSize,
    platform::{
        EventLoopProxy, Key, Platform, PlatformError, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};

const MANIFEST: &str = r#"
[plugin]
api_version = 1
id = "example-relay"
name = "Example Relay"
version = "1.0.0"
kind = "service"

[[input]]
id = "key"
label = "访问密钥"
type = "secret"

[quota]
hosts = ["api.example.com"]
account = "manual"

[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/usage"
headers = { Authorization = "Bearer {{input.key}}" }

[quota.report]
plan = { response = "usage", path = "/plan" }

[[quota.report.window]]
id = "extra"
label = "附加窗口"
used_percent = { response = "usage", path = "/used" }
"#;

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

fn pump_until(events: &Events, what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        pump(events);
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "等待超时：{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn press(window: &MainWindow, key: impl Into<slint::SharedString>) {
    let text = key.into();
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

fn press_ctrl(window: &MainWindow, key: &str) {
    let control: slint::SharedString = Key::Control.into();
    window.window().dispatch_event(WindowEvent::KeyPressed {
        text: control.clone(),
    });
    press(window, key);
    window
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text: control });
}

struct Screen {
    adapter: Rc<MinimalSoftwareWindow>,
    directory: Option<PathBuf>,
}

impl Screen {
    /// 按浅色与深色各渲染一张；不写截图时也渲染，使视图按尺寸布局。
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
                    directory.join(format!("quota-{name}-{suffix}.png")),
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

#[derive(Clone, Default)]
struct MemorySecrets(Arc<Mutex<BTreeMap<String, String>>>);

impl SecretStore for MemorySecrets {
    fn set(&self, name: &str, secret: &Secret) -> Result<(), SecretError> {
        self.0
            .lock()
            .unwrap()
            .insert(name.to_owned(), secret.expose().to_owned());
        Ok(())
    }

    fn get(&self, name: &str) -> Result<Option<Secret>, SecretError> {
        Ok(self.0.lock().unwrap().get(name).map(Secret::new))
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        self.0.lock().unwrap().remove(name);
        Ok(())
    }
}

impl quota::SecretStore for MemorySecrets {
    fn read(&self, name: &str) -> Result<Option<String>, quota::SecretError> {
        Ok(self.0.lock().unwrap().get(name).cloned())
    }
}

/// 每个请求等到放行后返回固定额度。
struct GatedHttp(Receiver<()>);

impl HttpClient for GatedHttp {
    fn send(&self, _request: &HttpRequest, _timeout: Duration) -> Result<HttpResponse, QuotaError> {
        // 放行端释放时直接返回。
        let _ = self.0.recv();
        Ok(HttpResponse {
            status: 200,
            location: None,
            body: br#"{"plan":"Example Pro","used":38}"#.to_vec(),
        })
    }
}

fn account(plugin: &str, label: &str, sort: i32) -> Account {
    Account {
        id: 0,
        plugin_id: plugin.into(),
        auto: false,
        label: label.into(),
        inputs: BTreeMap::new(),
        secret_refs: BTreeMap::new(),
        refresh_secs: None,
        enabled: true,
        sort,
    }
}

fn ago(hours: i64) -> Timestamp {
    Timestamp::now()
        .checked_sub(SignedDuration::from_hours(hours))
        .unwrap()
}

fn window(
    id: &str,
    label: &str,
    percent: u32,
    minutes: u32,
    resets_at: Option<Timestamp>,
) -> QuotaWindow {
    QuotaWindow {
        id: id.into(),
        label: Some(label.into()),
        used_ppm: percent * 10_000,
        used: None,
        limit: None,
        unit: Unit::Percent,
        window_minutes: Some(minutes),
        resets_at,
    }
}

fn balance(amount: &str, currency: Currency) -> Balance {
    Balance {
        id: "wallet".into(),
        label: Some("钱包".into()),
        amount: amount.parse().unwrap(),
        total: None,
        unit: Unit::Money(currency),
    }
}

fn report(
    writer: &Sender<WriteRequest>,
    account_id: i64,
    at: Timestamp,
    plan: &str,
    windows: Vec<QuotaWindow>,
    balances: Vec<Balance>,
) {
    writer
        .send(WriteRequest::QuotaResult {
            account_id,
            result: Ok(QuotaReport {
                plan: Some(plan.into()),
                windows,
                balances,
                fetched_at: at,
            }),
        })
        .unwrap();
}

const LONG_NAME: &str =
    "示例长名称账户用于核对截断行为的备用订阅 example-long-account-name-for-elision-2026";

/// 账户 1：两个窗口与余额；2：单点、出错、长名称；3：无数据；4：仅本机日志；5：余额；6：停用。
fn seed(writer: &Sender<WriteRequest>) {
    let mut relay = account("example-relay", "Example Relay", 0);
    relay.secret_refs.insert("key".into(), "relay-key".into());
    // 只在手动触发时查询。
    relay.refresh_secs = Some(0);
    let mut passive = account("example-passive", "示例本机账户", 3);
    passive.auto = true;
    let mut disabled = account("example-other", "停用账户", 5);
    disabled.enabled = false;
    for account in [
        relay,
        account("example-other", LONG_NAME, 1),
        account("example-other", "尚无数据", 2),
        passive,
        account("example-other", "示例钱包", 4),
        disabled,
    ] {
        writer.send(WriteRequest::AccountSave(account)).unwrap();
    }

    // 每步：距今小时数、5 小时窗口、周窗口、余额。
    let steps = [
        (140, 10, 8, "100"),
        (116, 55, 21, "92.4"),
        (96, 80, 34, "71"),
        (70, 25, 47, "170"),
        (44, 62, 61, "142.8"),
        (20, 30, 12, "118"),
        (2, 72, 19, "86.2"),
    ];
    for (hours, short, weekly, money) in steps {
        let at = ago(hours);
        let weekly_reset = if hours > 30 { ago(30) } else { ago(30 - 168) };
        report(
            writer,
            1,
            at,
            "Example Pro",
            vec![
                window("short", "5 小时", short, 300, Some(ago(hours - 4))),
                window("weekly", "每周", weekly, 10_080, Some(weekly_reset)),
            ],
            vec![balance(money, Currency::Cny)],
        );
    }

    report(
        writer,
        2,
        ago(30),
        "Example Enterprise Plan With A Very Long Marketing Name",
        vec![window(
            "month",
            "每月额度（含全部示例模型与附加调用次数的合并计量）",
            93,
            43_200,
            Some(ago(-200)),
        )],
        Vec::new(),
    );
    writer
        .send(WriteRequest::QuotaResult {
            account_id: 2,
            result: Err((
                QuotaErrorKind::Network,
                "connection to api.example.com timed out while reading the response body; "
                    .repeat(8),
            )),
        })
        .unwrap();

    writer
        .send(WriteRequest::PassiveQuota {
            plugin_id: "example-passive".into(),
            reports: vec![(
                vec![window("short", "5 小时", 44, 300, Some(ago(-3)))],
                ago(1),
            )],
        })
        .unwrap();

    for (hours, money) in [(150, "40"), (100, "31.5"), (52, "18.25"), (3, "0.0042")] {
        report(
            writer,
            5,
            ago(hours),
            "按量",
            Vec::new(),
            vec![balance(money, Currency::Usd)],
        );
    }
}

#[test]
fn quota_view_shows_states_and_follows_refresh() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-quota-view-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");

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

    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));
    let writer =
        store::spawn_writer(store::open(&db_path).unwrap(), pricer, TimeZone::UTC).unwrap();
    let (signals, account_changes) = split_account_signals(writer.signals.clone()).unwrap();
    // 插件目录位置放一个文件，使首次读取失败。
    let plugins_dir = dir.join("plugins");
    fs::write(&plugins_dir, "").unwrap();

    let window_ = MainWindow::new().unwrap();
    window_.window().set_size(LogicalSize::new(1160.0, 640.0));
    let bridge = Bridge::new((), dir.join("settings.toml"), None, signals).unwrap();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("usage-plugins"),
        env: Environment::current().unwrap(),
        sender: writer.sender.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(Zoned::now().date(), &settings.get().money);
    ruler.select_preset(QuickRange::Last7Days);
    let views = MainViews::attach(
        &window_,
        &bridge,
        ViewEnv {
            data_dir: dir.clone(),
            db_path: db_path.clone(),
            writer: writer.sender.clone(),
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );
    let feed = QuotaViewFeed::new();
    views.quota().borrow_mut().connect_feed(&feed, &bridge);
    let data = window_.global::<QuotaData>();
    let row = |index| data.get_accounts().row_data(index).unwrap();

    window_.show().unwrap();
    views.window_shown();
    // Ctrl+3 切到额度页。
    press_ctrl(&window_, "3");
    assert_eq!(window_.get_active_view(), MainView::Quota);
    assert_eq!(views.page(), Some(Page::Quota));
    screen.shoot(&window_, "loading", 1160, 640, 1.0);
    pump_until(&events, "读取失败", || data.get_failed());
    assert!(!data.get_loaded());
    screen.shoot(&window_, "load-error", 1160, 640, 1.0);

    fs::remove_file(&plugins_dir).unwrap();
    fs::create_dir_all(plugins_dir.join("example-relay")).unwrap();
    fs::write(plugins_dir.join("example-relay/plugin.toml"), MANIFEST).unwrap();
    press_ctrl(&window_, "4");
    assert_eq!(window_.get_active_view(), MainView::Pricing);
    press_ctrl(&window_, "3");
    pump_until(&events, "空列表", || data.get_loaded());
    assert!(!data.get_failed());
    assert_eq!(data.get_accounts().row_count(), 0);
    screen.shoot(&window_, "empty", 1160, 640, 1.0);

    seed(&writer.sender);
    pump_until(&events, "种子数据", || {
        data.get_accounts().row_count() == 5 && row(4).balances.row_count() == 1
    });
    screen.shoot(&window_, "normal", 1160, 640, 1.0);
    // 画布宽度跟随窗口。
    pump(&events);
    let relay = row(0);
    assert_eq!(relay.name, "Example Relay");
    assert_eq!(relay.plan, "Example Pro");
    assert_eq!(relay.windows.row_count(), 2);
    let short = relay.windows.row_data(0).unwrap();
    assert_eq!(
        (short.label.as_str(), short.used.as_str()),
        ("5 小时", "72%")
    );
    assert!(short.has_points && !short.path.is_empty() && !short.marker_path.is_empty());
    let wallet = relay.balances.row_data(0).unwrap();
    assert_eq!(wallet.amount, "¥86.20");
    assert_eq!(wallet.spent.row_count(), 7);

    let failed = row(1);
    assert_eq!(failed.error, "网络错误");
    assert_eq!(failed.error_time, "刚刚");
    assert!(failed.error_message.ends_with('…'));
    assert_eq!(failed.windows.row_count(), 1);
    let bare = row(2);
    assert_eq!(bare.fetched, "");
    assert_eq!(
        (bare.windows.row_count(), bare.balances.row_count()),
        (0, 0)
    );
    assert!(row(3).fetched_detail.ends_with("来源 本机日志"));
    assert!(!data.get_can_refresh());

    // 整页内容。
    screen.shoot(&window_, "all", 1160, 1900, 1.0);
    screen.shoot(&window_, "all-min", 960, 1900, 1.0);
    screen.shoot(&window_, "normal-min", 960, 520, 1.0);
    screen.shoot(&window_, "normal-150", 1160, 640, 1.5);
    screen.shoot(&window_, "all-150", 1160, 1900, 1.5);

    // 悬停账户的获取时间。
    screen.shoot(&window_, "pre-hover", 1160, 640, 1.0);
    for x in (960..1052).step_by(4) {
        window_.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x as f32, 170.0),
        });
        pump(&events);
    }
    screen.shoot(&window_, "hover", 1160, 640, 1.0);
    window_.window().dispatch_event(WindowEvent::PointerExited);

    // 单日范围与没有任何历史点的范围。
    ruler.select_preset(QuickRange::Today);
    pump_until(&events, "单日", || data.get_axis_start() == "00:00");
    screen.shoot(&window_, "today", 1160, 640, 1.0);
    // 跨到没有历史点的日期：范围只由按钮决定，随“今天”推进
    let past = Zoned::now().date().checked_sub(30.days()).unwrap();
    ruler.set_today(past);
    pump_until(&events, "无历史点", || {
        data.get_axis_start() == "00:00" && !row(0).windows.row_data(0).unwrap().has_points
    });
    screen.shoot(&window_, "no-points", 1160, 640, 1.0);
    ruler.set_today(Zoned::now().date());
    ruler.select_preset(QuickRange::Last7Days);
    pump_until(&events, "近 7 天", || {
        row(0).windows.row_data(0).unwrap().has_points
    });

    // 刷新：服务开始查询到写入结果之间为“刷新中”。
    let (release, gate) = unbounded();
    let secrets = MemorySecrets::default();
    secrets.set("relay-key", &Secret::new("test-key")).unwrap();
    let host = HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: "0.1.0".parse().unwrap(),
        other_ids: Vec::new(),
    };
    let builtin = [BuiltinPlugin {
        directory: "example-relay",
        manifest: MANIFEST,
    }];
    let plugins = load_plugins(&builtin, &dir.join("no-plugins"), &host, &[]).unwrap();
    assert!(plugins[0].errors.is_empty(), "{:?}", plugins[0].errors);
    let mut environment = Environment::current().unwrap();
    environment.home = dir.clone();
    environment.variables.clear();
    let service = spawn_quota_service(QuotaServiceConfig {
        db_path: db_path.clone(),
        writer: writer.sender.clone(),
        account_changes,
        plugins,
        env: environment,
        settings: Settings::default(),
        io: QuotaIo {
            http: Arc::new(GatedHttp(gate)),
            query_secrets: Arc::new(secrets.clone()),
            account_secrets: Box::new(secrets.clone()),
            credentials: Arc::new(SystemCredentialReader),
            notify: Box::new(|_, _| Ok(())),
        },
        on_started: feed.on_started(),
    })
    .unwrap();
    views.set_quota_control(service.control.clone());
    assert!(data.get_can_refresh());
    screen.shoot(&window_, "ready", 1160, 640, 1.0);
    pump(&events);
    assert!(!row(0).refreshing);
    // 键盘：第一个按钮是首个账户的“刷新”。
    press(&window_, Key::Tab);
    screen.shoot(&window_, "focus-refresh", 1160, 640, 1.0);
    press(&window_, Key::Return);
    pump_until(&events, "刷新中", || row(0).refreshing);
    screen.shoot(&window_, "refreshing", 1160, 640, 1.0);
    // 离开页面期间结束的查询不残留“刷新中”。
    press_ctrl(&window_, "1");
    assert_eq!(window_.get_active_view(), MainView::Overview);
    release.send(()).unwrap();
    pump_until(&events, "写入结果", || {
        let connection = store::open_read_only(&db_path).unwrap();
        store::query_quota_snapshots(&connection, 1)
            .unwrap()
            .iter()
            .any(|snapshot| snapshot.item == "extra")
    });
    press_ctrl(&window_, "3");
    // 持有焦点的按钮已随页面销毁，快捷键仍然可用。
    assert_eq!(window_.get_active_view(), MainView::Quota);
    pump_until(&events, "刷新结束", || {
        !row(0).refreshing && row(0).windows.row_count() == 3
    });
    assert_eq!(row(0).fetched, "刚刚");
    screen.shoot(&window_, "refreshed", 1160, 1900, 1.0);

    // “编辑”打开设置的账户分段，Esc 返回额度页。
    press_ctrl(&window_, "1");
    press_ctrl(&window_, "3");
    pump_until(&events, "返回额度页", || {
        views.page() == Some(Page::Quota)
    });
    screen.shoot(&window_, "again", 1160, 640, 1.0);
    press(&window_, Key::Tab);
    press(&window_, Key::Tab);
    screen.shoot(&window_, "focus-edit", 1160, 640, 1.0);
    press(&window_, Key::Return);
    pump_until(&events, "打开设置", || window_.get_settings_open());
    assert_eq!(views.page(), Some(Page::Settings));
    screen.shoot(&window_, "edit", 1160, 640, 1.0);
    pump(&events);
    press(&window_, Key::Escape);
    pump(&events);
    // 编辑表单打开时第一次 Esc 取消表单。
    if window_.get_settings_open() {
        press(&window_, Key::Escape);
        pump(&events);
    }
    assert!(!window_.get_settings_open(), "Esc 应关闭设置");
    assert_eq!(views.page(), Some(Page::Quota));

    drop(release);
    service.stop().unwrap();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    writer.join().unwrap();
    drop(window_);
    bridge.join().unwrap();
    // 返回额度页触发的后台读取可能仍打开着数据库，待其结束后删除临时目录。
    pump_until(&events, "清理临时目录", || {
        fs::remove_dir_all(&dir).is_ok()
    });
}
