//! 设置的账户与提醒分段（U12）：虚构插件、内存密钥与假传输，离屏渲染，不联网、不弹出窗口。
//!
//! 环境变量 `PIKATOK_SHOT_DIR`：把各状态的浅色、深色画面写入该目录。

#[path = "common/settings_target.rs"]
mod settings_target;

mod common;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use app::accounts::{AccountForm, split_account_signals};
use app::bridge::Bridge;
use app::bridge::main_window::accounts::{AccountSettings, AccountsConfig, AccountsTarget};
use app::bridge::main_window::ui::{
    AccountFieldError, AccountsData, AccountsListError, AccountsLoadState, AccountsStep,
    AccountsTrialState, AlertsData, MainView, MainWindow, OverviewData, PluginsData, Theme,
    ThemeMode,
};
use app::bridge::main_window::views::{
    MainViews, Navigation, Page, SharedSettings, ViewEnv, ViewModule,
};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection};
use app::quota_service::{QuotaControl, QuotaIo, QuotaServiceConfig, spawn_quota_service};
use app::secrets::{Secret, SecretError, SecretStore};
use app::settings::{BalanceCurrency, QuotaOrder, Settings};
use app::usage::{PLUGIN_API_VERSION, UsageConfig, spawn_usage};
use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{Timestamp, tz::TimeZone};
use model::{Account, QuotaReport, QuotaWindow, Unit, WriteRequest};
use plugin::{BuiltinPlugin, Environment, HostInfo, load_plugins};
use quota::{HttpClient, HttpRequest, HttpResponse, QuotaError, SystemCredentialReader};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType, TargetPixel,
};
use slint::platform::{
    EventLoopProxy, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, SharedString};
use store::ChangeSignal;

const BUILTINS: &[(&str, &str)] = &[("example-auto", AUTO), ("example-manual", MANUAL)];

const MANUAL: &str = r#"
[plugin]
api_version = 1
id = "example-manual"
name = "Example Relay"
version = "1.0.0"
kind = "service"

[[input]]
id = "base"
label = "服务地址"
type = "url"
default = "https://api.example.com"

[[input]]
id = "key"
label = "访问密钥"
type = "secret"

[[input]]
id = "region"
label = "区域"
type = "choice"
required = false
choices = ["east", "west"]

[[input]]
id = "limit"
label = "上限"
type = "number"
required = false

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
id = "primary"
label = "示例窗口"
used_percent = { response = "usage", path = "/used" }
resets_at = { response = "usage", path = "/reset", time = "rfc3339" }

[[quota.report.balance]]
id = "wallet"
label = "钱包"
amount = { response = "usage", path = "/left" }
total = { response = "usage", path = "/total" }
currency = "CNY"
"#;

const AUTO: &str = r#"
[plugin]
api_version = 1
id = "example-auto"
name = "Example Agent"
version = "1.0.0"
kind = "service"

[[credential]]
id = "login"
from = [{ path = "{home}/login.json" }]
format = "json"
fields = { token = "/access" }

[quota]
hosts = ["api.example.com"]
account = "auto"

[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/usage"
headers = { Authorization = "Bearer {{cred.login.token}}" }

[[quota.report.window]]
id = "primary"
used_percent = { response = "usage", path = "/used" }
"#;

/// 内存密钥存储；`broken` 时写入与删除失败。
#[derive(Clone, Default)]
struct MemorySecrets {
    entries: Arc<Mutex<BTreeMap<String, String>>>,
    broken: Arc<AtomicBool>,
}

impl MemorySecrets {
    fn check(&self) -> Result<(), SecretError> {
        if self.broken.load(Ordering::Relaxed) {
            Err(SecretError::Unavailable)
        } else {
            Ok(())
        }
    }

    fn values(&self) -> Vec<String> {
        self.entries.lock().unwrap().values().cloned().collect()
    }
}

impl SecretStore for MemorySecrets {
    fn set(&self, name: &str, secret: &Secret) -> Result<(), SecretError> {
        self.check()?;
        let mut entries = self.entries.lock().unwrap();
        entries.insert(name.to_owned(), secret.expose().to_owned());
        Ok(())
    }

    fn get(&self, name: &str) -> Result<Option<Secret>, SecretError> {
        Ok(self.entries.lock().unwrap().get(name).map(Secret::new))
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        self.check()?;
        self.entries.lock().unwrap().remove(name);
        Ok(())
    }
}

impl quota::SecretStore for MemorySecrets {
    fn read(&self, name: &str) -> Result<Option<String>, quota::SecretError> {
        Ok(self.entries.lock().unwrap().get(name).cloned())
    }
}

/// 密钥为 `bad-key` 时返回 401，其余返回固定额度；记录收到的鉴权头。
struct FakeHttp(Arc<Mutex<Vec<String>>>);

impl HttpClient for FakeHttp {
    fn send(&self, request: &HttpRequest, _timeout: Duration) -> Result<HttpResponse, QuotaError> {
        let authorization = request.headers["Authorization"].clone();
        let rejected = authorization.ends_with("bad-key");
        self.0.lock().unwrap().push(authorization);
        Ok(HttpResponse {
            status: if rejected { 401 } else { 200 },
            location: None,
            body: br#"{"plan":"Example Pro","used":38,"reset":"2030-01-02T03:04:00Z","left":86.2,"total":100}"#
                .to_vec(),
        })
    }
}

type Task = Box<dyn FnOnce() + Send>;

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    tasks: Sender<Task>,
}

struct Proxy(Sender<Task>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(&self, event: Task) -> Result<(), EventLoopError> {
        self.0
            .send(event)
            .map_err(|_| EventLoopError::EventLoopTerminated)
    }
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.tasks.clone())))
    }
}

#[derive(Clone, Copy, Default)]
struct Rgb([u8; 3]);

impl TargetPixel for Rgb {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let inverse = 255 - u32::from(color.alpha);
        for (channel, source) in self.0.iter_mut().zip([color.red, color.green, color.blue]) {
            let mixed = u32::from(source) + u32::from(*channel) * inverse / 255;
            *channel = mixed.min(255) as u8;
        }
    }

    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self([r, g, b])
    }
}

struct Screen {
    window: MainWindow,
    adapter: Rc<MinimalSoftwareWindow>,
    tasks: Receiver<Task>,
    shots: Option<PathBuf>,
}

impl Screen {
    /// 执行排队的界面任务，直到条件成立。
    fn pump_until(&self, what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        loop {
            if let Ok(task) = self.tasks.recv_timeout(Duration::from_millis(20)) {
                task();
            }
            slint::platform::update_timers_and_animations();
            if done() {
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "超时：{what}");
        }
    }

    /// 渲染一帧；条件元素、焦点与 `changed` 回调在渲染时生效。
    fn render(&self) -> (u32, u32, Vec<Rgb>) {
        slint::platform::update_timers_and_animations();
        let size = self.adapter.size();
        let mut buffer = vec![Rgb::default(); (size.width * size.height) as usize];
        self.adapter.request_redraw();
        self.adapter.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, size.width as usize);
        });
        slint::platform::update_timers_and_animations();
        (size.width, size.height, buffer)
    }

    fn shot(&self, name: &str) {
        self.render();
        let Some(dir) = &self.shots else {
            return;
        };
        let theme = self.window.global::<Theme>();
        let previous_motion = theme.get_reduce_motion();
        theme.set_reduce_motion(true);
        for (suffix, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
            theme.set_mode(mode);
            write_png(&dir.join(format!("{name}-{suffix}.png")), self.render());
            if std::env::var_os("PIKATOK_MOTION_SHOTS").is_some()
                && matches!(
                    name,
                    "add-1-choose" | "add-2-fill" | "add-3-failed" | "add-3-preview"
                )
            {
                let base = self.adapter.size();
                let previous = self.window.window().scale_factor();
                let logical = base.to_logical(previous);
                for (factor, dpi) in [(1.5, 150), (1.75, 175)] {
                    self.window
                        .window()
                        .dispatch_event(WindowEvent::ScaleFactorChanged {
                            scale_factor: factor,
                        });
                    self.adapter.set_size(logical.to_physical(factor));
                    self.render();
                    write_png(
                        &dir.join(format!("{name}-{suffix}-{dpi}.png")),
                        self.render(),
                    );
                }
                self.window
                    .window()
                    .dispatch_event(WindowEvent::ScaleFactorChanged {
                        scale_factor: previous,
                    });
                self.adapter.set_size(base);
                self.render();
            }
        }
        theme.set_mode(ThemeMode::Light);
        theme.set_reduce_motion(previous_motion);
    }

    fn press(&self, key: Key) {
        self.render();
        let text = SharedString::from(key);
        let window = self.window.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
        self.render();
    }

    fn type_text(&self, text: &str) {
        self.render();
        for character in text.chars() {
            let text = SharedString::from(character.to_string());
            let window = self.window.window();
            window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            window.dispatch_event(WindowEvent::KeyReleased { text });
        }
        self.render();
    }

    /// 按 Ctrl+A 选中输入框内容后键入。
    fn replace_text(&self, text: &str) {
        self.render();
        let control = SharedString::from(Key::Control);
        let window = self.window.window();
        let pressed = control.clone();
        window.dispatch_event(WindowEvent::KeyPressed { text: pressed });
        self.type_text("a");
        window.dispatch_event(WindowEvent::KeyReleased { text: control });
        self.type_text(text);
    }

    /// 单击左侧锚点目录：0 常规、1 插件、2 账户。
    fn anchor(&self, index: u8) {
        self.render();
        let position = LogicalPosition::new(60.0, 80.0 + 8.0 + f32::from(index) * 32.0 + 14.0);
        let button = PointerEventButton::Left;
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        window.dispatch_event(WindowEvent::PointerExited);
        self.render();
    }

    /// 在窗口坐标处单击左键，用于点选展开的下拉选项。
    fn click(&self, position: LogicalPosition) {
        self.render();
        let button = PointerEventButton::Left;
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        window.dispatch_event(WindowEvent::PointerExited);
        self.render();
    }

    /// 通过真实的 Slint 指针事件按住账户行，待长按计时到达，再移动并松手。
    fn drag_account(&self, start: LogicalPosition, end: LogicalPosition) {
        self.render();
        let button = PointerEventButton::Left;
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerMoved { position: start });
        window.dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button,
        });
        std::thread::sleep(Duration::from_millis(200));
        self.render();
        window.dispatch_event(WindowEvent::PointerMoved { position: end });
        self.render();
        window.dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button,
        });
        self.render();
    }

    fn set_settings_open(&self, open: bool) {
        self.window.set_settings_open(open);
        self.window.invoke_settings_toggled(open);
    }
}

fn write_png(path: &Path, (width, height, pixels): (u32, u32, Vec<Rgb>)) {
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(kind);
        out.extend(data);
        let mut crc = u32::MAX;
        for &byte in &out[start..] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
        }
        out.extend((!crc).to_be_bytes());
    }

    let mut raw = Vec::new();
    for row in pixels.chunks(width as usize) {
        raw.push(0);
        raw.extend(row.iter().flat_map(|pixel| pixel.0));
    }
    // zlib 流：不压缩的 deflate 块
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.len().div_ceil(65535);
    for (index, block) in raw.chunks(65535).enumerate() {
        zlib.push(u8::from(index + 1 == blocks));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(block);
    }
    let (mut a, mut b) = (1_u32, 0_u32);
    for &byte in &raw {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    zlib.extend(((b << 16) | a).to_be_bytes());

    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut png, b"IHDR", &header);
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    fs::write(path, png).unwrap();
}

fn accounts_in(db_path: &Path) -> Vec<Account> {
    store::query_accounts(&store::open_read_only(db_path).unwrap()).unwrap()
}

/// 在额度服务线程直接写账户并等它完成。
fn seed(quota: &QuotaControl, job: impl FnOnce(&mut app::accounts::Accounts) + Send + 'static) {
    let (done, wait) = unbounded();
    quota
        .accounts(move |accounts| {
            job(accounts);
            done.send(()).unwrap();
        })
        .unwrap();
    wait.recv_timeout(Duration::from_secs(20)).unwrap();
}

#[test]
fn accounts_and_alerts_sections() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-accounts-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    let settings_path = dir.join("settings.toml");
    let shots = std::env::var_os("PIKATOK_SHOT_DIR").map(PathBuf::from);
    if let Some(shots) = &shots {
        fs::create_dir_all(shots).unwrap();
    }

    let (tasks_sender, tasks) = unbounded();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: adapter.clone(),
        tasks: tasks_sender,
    }))
    .unwrap();
    let window = MainWindow::new().unwrap();
    app::bridge::main_window::attach_select_ui(&window);
    window.set_tab_focus_enabled(true);
    window.show().unwrap();
    adapter.set_size(LogicalSize::new(1160.0, 640.0));
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    window.global::<Theme>().set_mode(ThemeMode::Light);
    let screen = Screen {
        window,
        adapter,
        tasks,
        shots,
    };

    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));
    let connection = store::open(&db_path).unwrap();
    connection
        .execute(
            "INSERT INTO plugins (id,enabled,extra_roots) VALUES ('example-manual',0,'[]')",
            [],
        )
        .unwrap();
    let writer = store::spawn_writer(connection, pricer, TimeZone::UTC).unwrap();
    // 添加账户只看实际可用的清单：内置旧开关为关仍可用，同样的用户清单未经授权不可用。
    let account_dir = dir.join("account-fixtures");
    let pending = account_dir.join("plugins/unapproved");
    fs::create_dir_all(&pending).unwrap();
    fs::write(
        pending.join("plugin.toml"),
        MANUAL.replace("example-manual", "unapproved"),
    )
    .unwrap();
    let (signals, account_changes) = split_account_signals(writer.signals.clone()).unwrap();
    let secrets = MemorySecrets::default();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let builtin: Vec<_> = BUILTINS
        .iter()
        .map(|&(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect();
    let host = HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: "0.1.0".parse().unwrap(),
        other_ids: Vec::new(),
    };
    let states = app::usage::read_plugin_rows(&db_path).unwrap();
    let plugins = load_plugins(&builtin, &account_dir.join("plugins"), &host, &states).unwrap();
    for plugin in &plugins {
        assert!(plugin.errors.is_empty(), "{:?}", plugin.errors);
    }
    let mut environment = Environment::current().unwrap();
    environment.home = dir.clone();
    environment.variables.clear();
    // 额度服务只管手动插件：自动账户由测试直接写入，不按凭据增删
    let service = spawn_quota_service(QuotaServiceConfig {
        db_path: db_path.clone(),
        writer: writer.sender.clone(),
        account_changes,
        plugins: plugins
            .into_iter()
            .filter(|plugin| plugin.id == "example-manual")
            .collect(),
        env: environment,
        settings: Settings::default(),
        io: QuotaIo {
            http: Arc::new(FakeHttp(requests.clone())),
            query_secrets: Arc::new(secrets.clone()),
            account_secrets: Box::new(secrets.clone()),
            credentials: Arc::new(SystemCredentialReader),
            notify: Box::new(|_, _| Ok(())),
        },
        on_started: Box::new(|_| {}),
        on_attempt: Arc::new(|_| {}),
    })
    .unwrap();

    account_flows(
        &screen,
        &account_dir,
        &db_path,
        &service.control,
        &secrets,
        &requests,
    );
    views_flows(
        &screen,
        &dir,
        &db_path,
        &settings_path,
        &writer,
        signals,
        &service.control,
    );

    service.stop().unwrap();
    writer.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

fn account_flows(
    screen: &Screen,
    dir: &Path,
    db_path: &Path,
    quota: &QuotaControl,
    secrets: &MemorySecrets,
    requests: &Mutex<Vec<String>>,
) {
    let config = |db_path: PathBuf| AccountsConfig {
        data_dir: dir.to_path_buf(),
        db_path,
        builtins: BUILTINS,
    };
    let module = AccountSettings::new(&screen.window, config(db_path.to_path_buf()));
    module.borrow_mut().set_quota_control(quota.clone());
    let data = screen.window.global::<AccountsData>();
    let ready = || data.get_load_state() == AccountsLoadState::Ready;
    let field = |index| data.get_fields().row_data(index).unwrap();

    // —— 加载与无账户 ——
    screen.window.set_settings_open(true);
    module.borrow_mut().activate();
    assert_eq!(data.get_load_state(), AccountsLoadState::Loading);
    screen.anchor(2);
    screen.shot("accounts-loading");
    screen.pump_until("首次读取", ready);
    assert_eq!(data.get_auto_rows().row_count(), 0);
    assert_eq!(data.get_manual_rows().row_count(), 0);
    screen.shot("accounts-empty");

    // —— 第一步：只列手动插件，键盘可选 ——
    data.invoke_add_requested();
    assert_eq!(data.get_step(), AccountsStep::Choose);
    assert_eq!(data.get_plugins().row_count(), 1);
    assert_eq!(
        data.get_plugins().row_data(0).unwrap().plugin_id,
        "example-manual"
    );
    screen.shot("add-1-choose");
    screen.press(Key::Return);
    assert_eq!(data.get_step(), AccountsStep::Fill);

    // —— 第二步：缺省值、校验与密钥输入 ——
    assert_eq!(data.get_label_text(), "Example Relay");
    assert_eq!(data.get_fields().row_count(), 4);
    assert_eq!(field(0).value, "https://api.example.com");
    assert!(field(1).secret && !field(1).stored);
    assert_eq!(
        field(2).choices.iter().collect::<Vec<_>>(),
        ["—", "east", "west"]
    );
    screen.shot("add-2-fill");
    data.invoke_field_edited(0, "api.example.com".into());
    data.invoke_field_edited(3, "abc".into());
    data.invoke_submit_requested();
    assert_eq!(data.get_step(), AccountsStep::Fill);
    assert_eq!(field(0).error, AccountFieldError::Url);
    assert_eq!(field(1).error, AccountFieldError::Required);
    assert_eq!(field(3).error, AccountFieldError::Number);
    screen.shot("add-2-invalid");
    assert!(requests.lock().unwrap().is_empty());

    // —— 第三步：试查询中、失败、返回修改、预览 ——
    data.invoke_field_edited(0, "".into());
    data.invoke_field_edited(3, "".into());
    data.invoke_field_edited(1, "bad-key".into());
    data.invoke_submit_requested();
    assert_eq!(data.get_step(), AccountsStep::Preview);
    assert_eq!(data.get_trial_state(), AccountsTrialState::Running);
    screen.shot("add-3-running");
    screen.pump_until("试查询失败", || {
        data.get_trial_state() == AccountsTrialState::Failed
    });
    assert_eq!(data.get_trial_error(), "凭据被拒绝");
    assert!(!data.get_trial_detail().contains("bad-key"));
    screen.shot("add-3-failed");
    data.invoke_save_requested();
    assert!(!data.get_saving());

    data.invoke_back_requested();
    assert_eq!(field(1).value, "bad-key");
    data.invoke_field_edited(1, "fictional-key".into());
    data.invoke_submit_requested();
    screen.pump_until("试查询成功", || {
        data.get_trial_state() == AccountsTrialState::Ready
    });
    assert_eq!(data.get_preview_plan(), "Example Pro");
    let rows: Vec<_> = data.get_preview_rows().iter().collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].value, "剩余 62%");
    assert_eq!(rows[1].value, "¥86.20");
    screen.shot("add-3-preview");
    assert!(accounts_in(db_path).is_empty() && secrets.values().is_empty());

    data.invoke_save_requested();
    assert!(data.get_saving());
    screen.pump_until("保存", || data.get_manual_rows().row_count() == 1);
    assert_eq!(data.get_step(), AccountsStep::Closed);
    let saved = accounts_in(db_path).remove(0);
    assert_eq!(saved.inputs["base"], "https://api.example.com");
    assert!(!saved.inputs.contains_key("key"));
    assert_eq!(secrets.values(), ["fictional-key"]);

    // —— 列表：分组、长名称、未加密、停用自动账户 ——
    seed(quota, |accounts| {
        accounts
            .ensure_auto("example-auto", "Example Agent")
            .unwrap();
        let manifest = plugin::parse_manifest(MANUAL).unwrap();
        let values = [
            ("base", "http://192.168.1.20:3000"),
            ("key", "fictional-long"),
        ];
        accounts
            .save(
                &manifest,
                &AccountForm {
                    id: 0,
                    label: "名称特别长的备用中转账户".repeat(4),
                    values: values
                        .map(|(id, value)| (id.to_owned(), Secret::new(value)))
                        .into(),
                    refresh_secs: None,
                    enabled: true,
                    sort: 1,
                },
            )
            .unwrap();
    });
    module
        .borrow_mut()
        .data_changed(&ChangeSignal::AccountChanged { id: 0 });
    screen.pump_until("重读账户", || data.get_manual_rows().row_count() == 2);
    assert_eq!(data.get_auto_rows().row_count(), 1);
    assert!(data.get_manual_rows().row_data(1).unwrap().unencrypted);
    screen.anchor(2);
    screen.shot("accounts-list");
    screen.adapter.set_size(LogicalSize::new(960.0, 520.0));
    screen.anchor(2);
    screen.shot("accounts-list-min");
    screen.adapter.set_size(LogicalSize::new(1160.0, 640.0));

    assert!(data.get_manual_rows().row_data(0).unwrap().can_delete);
    assert!(!data.get_auto_rows().row_data(0).unwrap().can_delete);
    let auto_id = data.get_auto_rows().row_data(0).unwrap().id;
    data.invoke_delete_requested(auto_id);
    assert_eq!(data.get_confirm_id(), 0);
    data.set_confirm_id(auto_id);
    data.invoke_delete_confirmed();
    assert_eq!(data.get_confirm_id(), 0);
    assert!(
        accounts_in(db_path)
            .iter()
            .any(|account| account.id == i64::from(auto_id))
    );
    data.invoke_toggle_requested(auto_id, false);
    screen.pump_until("停用自动账户", || {
        !data.get_auto_rows().row_data(0).unwrap().enabled
    });
    assert_eq!(data.get_list_error(), AccountsListError::None);

    order_and_interval(screen, dir, db_path, &module);

    // —— 编辑：密钥不回显，留空沿用 ——
    let id = saved.id as i32;
    data.invoke_edit_requested(id);
    assert_eq!(data.get_step(), AccountsStep::Fill);
    assert!(data.get_editing());
    assert!(field(1).stored && field(1).value.is_empty());
    screen.shot("edit-fill");
    data.invoke_label_edited("改名后的账户".into());
    requests.lock().unwrap().clear();
    data.invoke_submit_requested();
    screen.pump_until("编辑试查询", || {
        data.get_trial_state() == AccountsTrialState::Ready
    });
    assert!(
        requests
            .lock()
            .unwrap()
            .contains(&"Bearer fictional-key".to_owned())
    );
    data.invoke_save_requested();
    screen.pump_until("编辑保存", || {
        data.get_manual_rows()
            .iter()
            .any(|row| row.name == "改名后的账户")
    });
    let edited = accounts_in(db_path)
        .into_iter()
        .find(|account| account.id == saved.id)
        .unwrap();
    assert_eq!(edited.secret_refs, saved.secret_refs);

    // —— Esc 放弃表单而不关闭设置，再按一次才关闭 ——
    screen.set_settings_open(true);
    data.invoke_add_requested();
    screen.press(Key::Return);
    screen.type_text(" 2");
    screen.press(Key::Escape);
    assert_eq!(data.get_step(), AccountsStep::Closed);
    assert!(screen.window.get_settings_open());
    screen.press(Key::Escape);
    assert!(!screen.window.get_settings_open());
    screen.window.set_settings_open(true);

    // —— 删除确认：Esc 取消，键盘确认 ——
    screen.anchor(2);
    data.invoke_delete_requested(id);
    screen.shot("delete-confirm");
    screen.press(Key::Escape);
    assert_eq!(data.get_confirm_id(), 0);
    assert!(screen.window.get_settings_open());
    data.invoke_delete_requested(id);
    screen.press(Key::Backtab);
    screen.press(Key::Space);
    screen.pump_until("删除", || data.get_manual_rows().row_count() == 1);
    assert_eq!(secrets.values(), ["fictional-long"]);

    // —— 保存与删除失败 ——
    secrets.broken.store(true, Ordering::Relaxed);
    data.invoke_add_requested();
    data.invoke_plugin_chosen(0);
    data.invoke_field_edited(1, "fictional-new".into());
    data.invoke_submit_requested();
    screen.pump_until("试查询", || {
        data.get_trial_state() == AccountsTrialState::Ready
    });
    data.invoke_save_requested();
    screen.pump_until("保存失败", || data.get_save_failed());
    assert!(!data.get_saving());
    assert!(!data.get_save_error().contains("fictional-new"));
    assert_eq!(data.get_step(), AccountsStep::Preview);
    screen.shot("save-failed");
    data.invoke_cancel_requested();
    let remaining = data.get_manual_rows().row_data(0).unwrap().id;
    data.invoke_delete_requested(remaining);
    data.invoke_delete_confirmed();
    screen.pump_until("删除失败", || {
        data.get_list_error() == AccountsListError::Delete
    });
    assert_eq!(data.get_manual_rows().row_count(), 1);
    screen.shot("delete-failed");
    secrets.broken.store(false, Ordering::Relaxed);

    // —— 离开设置丢弃已填内容 ——
    data.invoke_add_requested();
    data.invoke_plugin_chosen(0);
    data.invoke_field_edited(1, "fictional-draft".into());
    module.borrow_mut().deactivate();
    assert_eq!(data.get_step(), AccountsStep::Closed);
    assert_eq!(data.get_fields().row_count(), 0);
    drop(module);

    // —— 额度服务未接入时写入失败，开关回到已保存状态 ——
    let module = AccountSettings::new(&screen.window, config(db_path.to_path_buf()));
    module.borrow_mut().activate();
    screen.pump_until("再次读取", || data.get_auto_rows().row_count() == 1);
    data.invoke_toggle_requested(auto_id, true);
    assert_eq!(data.get_list_error(), AccountsListError::Save);
    assert!(!data.get_auto_rows().row_data(0).unwrap().enabled);
    drop(module);

    // —— 读取失败 ——
    let module = AccountSettings::new(&screen.window, config(dir.join("missing.db")));
    module.borrow_mut().activate();
    screen.pump_until("读取失败", || {
        data.get_load_state() == AccountsLoadState::Failed
    });
    screen.anchor(2);
    screen.shot("accounts-read-failed");
    drop(module);
    screen.set_settings_open(false);
}

/// 排序方式、统一账户拖动与刷新间隔；结束时恢复按剩余比例。
fn order_and_interval(
    screen: &Screen,
    dir: &Path,
    db_path: &Path,
    module: &RefCell<AccountSettings>,
) {
    let data = screen.window.global::<AccountsData>();
    let path = dir.join("order.toml");
    let (_signals, receiver) = unbounded();
    let bridge = Bridge::new((), path.clone(), None, receiver).unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    module.borrow_mut().set_settings(Rc::clone(&settings));
    assert_eq!(data.get_order_index(), 0);

    data.invoke_order_selected(1);
    assert_eq!(data.get_order_index(), 1);
    assert_eq!(data.get_list_error(), AccountsListError::None);
    assert_eq!(settings.get().quota.order, QuotaOrder::Manual);
    screen.pump_until("排序落盘", || {
        Settings::load(&path).is_ok_and(|(loaded, _)| loaded.quota.order == QuotaOrder::Manual)
    });

    let manual = || {
        data.get_manual_rows()
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    let order = || data.get_rows().iter().map(|row| row.id).collect::<Vec<_>>();
    let disk_order = || {
        // 读取统一排序的实际数据库字段，不用旧升降按键的“自动账户优先”规则二次排序。
        accounts_in(db_path)
            .into_iter()
            .map(|row| (row.id, row.sort))
            .collect::<Vec<_>>()
    };
    let expected_disk_order = |ids: &[i32]| {
        ids.iter()
            .enumerate()
            .map(|(rank, &id)| (i64::from(id), rank as i32))
            .collect::<Vec<_>>()
    };
    let [first, second] = manual()[..] else {
        panic!("手动账户应有两行：{:?}", manual());
    };
    let auto = data.get_auto_rows().row_data(0).unwrap().id;
    assert_eq!(order().len(), 3);
    assert!(order().contains(&auto));
    screen.anchor(2);
    screen.shot("accounts-order-manual");
    screen.adapter.set_size(LogicalSize::new(960.0, 520.0));
    screen.anchor(2);
    screen.shot("accounts-order-manual-min");
    screen.adapter.set_size(LogicalSize::new(1160.0, 640.0));
    screen.anchor(2);

    // 账户锚点下首个账户的中心为 y=173，三条测试账户都没有展开的分组或下拉。
    let row_y = |index: usize| 173.0 + index as f32 * 42.0;
    let row_pos = |index| LogicalPosition::new(205.0, row_y(index));
    let move_row = |from: i32, to: i32| {
        let mut expected = order();
        let at = expected.iter().position(|&id| id == from).unwrap();
        let target = expected.iter().position(|&id| id == to).unwrap();
        assert_ne!(at, target);
        expected.remove(at);
        expected.insert(target, from);
        let before = order();
        screen.drag_account(row_pos(at), row_pos(target));
        let persisted = expected_disk_order(&expected);
        // 落地前仍是旧顺序；一旦换成新顺序，写库前后的任何一帧都不得再回到旧顺序。
        let mut switched = false;
        screen.pump_until("长按拖动后界面与账本顺序一致", || {
            screen.render();
            let shown = order();
            if shown == expected {
                switched = true;
            } else {
                assert!(!switched && shown == before, "拖动后闪回旧顺序：{shown:?}");
            }
            switched && disk_order() == persisted
        });
    };

    // 按剩余比例时也能拖动；以实际可见顺序为基准保存，自动切到手动排序。
    data.invoke_order_selected(0);
    assert_eq!(data.get_order_index(), 0);
    screen.render();
    let initial = order();
    screen.click(row_pos(0));
    assert_eq!(order(), initial, "短按账户名不应排序");
    move_row(auto, first);
    assert_eq!(data.get_order_index(), 1);
    assert_eq!(settings.get().quota.order, QuotaOrder::Manual);
    screen.pump_until("拖动后手动排序落盘", || {
        Settings::load(&path).is_ok_and(|(loaded, _)| loaded.quota.order == QuotaOrder::Manual)
    });

    // 反向拖动一次，随后保留自动账户第一行，并将两条手动账户倒序。
    move_row(auto, first);
    for (index, id) in [auto, second, first].into_iter().enumerate() {
        let current = order();
        if current[index] != id {
            move_row(id, current[index]);
        }
    }
    assert_eq!(order(), [auto, second, first]);
    assert_eq!(manual(), [second, first]);

    // 销毁再创建设置页面，重新加载账户后顺序不变。
    module.borrow_mut().deactivate();
    screen.set_settings_open(false);
    screen.render();
    screen.set_settings_open(true);
    module.borrow_mut().activate();
    screen.anchor(2);
    screen.pump_until("重开设置保留顺序", || {
        data.get_load_state() == AccountsLoadState::Ready && order() == [auto, second, first]
    });
    assert_eq!(disk_order(), expected_disk_order(&[auto, second, first]));

    // 间隔：自动账户也可改
    let stored = |id: i32| {
        accounts_in(db_path)
            .into_iter()
            .find(|account| account.id == i64::from(id))
            .unwrap()
            .refresh_secs
    };
    for (id, choice, secs) in [
        (auto, 6, Some(0)),
        (first, 3, Some(900)),
        (second, 1, Some(60)),
    ] {
        data.invoke_interval_selected(id, choice);
        screen.pump_until("修改间隔", || {
            data.get_auto_rows()
                .iter()
                .chain(data.get_manual_rows().iter())
                .any(|row| row.id == id && row.interval == choice)
        });
        assert_eq!(stored(id), secs);
    }
    screen.anchor(2);
    screen.shot("accounts-order-intervals");
    data.invoke_interval_selected(second, 0);
    screen.pump_until("恢复默认间隔", || {
        data.get_manual_rows()
            .iter()
            .all(|row| row.id != second || row.interval == 0)
    });
    assert_eq!(stored(second), None);

    // Tab 到首个手动账户的间隔字段；列表浮在行上，不改变账户行的几何。
    screen.press(Key::Tab);
    data.invoke_cancel_requested();
    for _ in 0..4 {
        screen.press(Key::Tab);
    }
    let motion = screen.window.global::<Theme>().get_reduce_motion();
    screen.window.global::<Theme>().set_reduce_motion(true);
    screen.press(Key::Return);
    screen.shot("accounts-interval-open");
    screen.press(Key::Escape);
    assert!(screen.window.get_settings_open());

    // 指针点选展开的选项：单击“5 分钟”行（窗口坐标，与截图中的行位置一致），选中并收起，设置保持打开
    screen.press(Key::Return);
    let row = order().iter().position(|&id| id == second).unwrap();
    let theme = screen.window.global::<Theme>();
    let center = row_y(row);
    let half = theme.get_control_height() / 2.0;
    let above = center - half;
    let h = screen
        .adapter
        .size()
        .to_logical(screen.window.window().scale_factor())
        .height;
    let below = h - center - half;
    let extent = 7.0 * theme.get_row_height_list();
    let top = if below < extent && above > below {
        (above - extent).max(0.0)
    } else {
        center + half
    };
    let option_center = top + theme.get_row_height_list() * 2.5;
    let popup = screen
        .window
        .global::<app::bridge::main_window::ui::SelectPopupData>();
    let field_x = popup.get_field_x() + popup.get_field_width() / 2.;
    screen.click(LogicalPosition::new(950.0, option_center));
    screen.pump_until("指针选择间隔", || {
        data.get_manual_rows()
            .iter()
            .any(|row| row.id == second && row.interval == 2)
    });
    assert_eq!(stored(second), Some(300));
    assert!(screen.window.get_settings_open());

    // 移回原顺序，后续步骤按“先保存的账户在前”进行
    move_row(second, first);
    assert_eq!(manual(), [first, second]);
    for (id, expected) in [(first, 3), (second, 2)] {
        let slot = order().iter().position(|&row| row == id).unwrap();
        screen.click(LogicalPosition::new(field_x, row_y(slot)));
        screen.pump_until("排序后间隔字段绑定到当前账户", || {
            screen.render();
            popup.get_requested()
        });
        assert_eq!(popup.get_index(), expected, "不可沿用另一行的间隔");
        screen.press(Key::Escape);
        screen.pump_until("账户字段已收起", || {
            screen.render();
            !popup.get_requested()
        });
    }
    screen.window.global::<Theme>().set_reduce_motion(motion);
    data.invoke_order_selected(0);
    assert_eq!(data.get_order_index(), 0);
    assert_eq!(settings.get().quota.order, QuotaOrder::Remaining);
}

/// 概览额度块拖动结束后：同一次回调内换成新顺序，保存前后、倒计时重绘与额度刷新都不写回旧顺序。
fn overview_drag_keeps_new_order(
    screen: &Screen,
    db_path: &Path,
    settings: &SharedSettings,
    account_ids: [i32; 2],
) {
    let overview = screen.window.global::<OverviewData>();
    let shown = || {
        let mut ids: Vec<i32> = overview
            .get_quota_rows()
            .iter()
            .map(|row| row.account_id)
            .collect();
        ids.dedup();
        ids
    };
    screen.set_settings_open(false);
    screen.pump_until("概览列出两个账户", || {
        let ids = shown();
        ids.len() == account_ids.len() && account_ids.iter().all(|id| ids.contains(id))
    });
    screen.render();
    let mut expected = shown();
    let (from, to) = (expected[0], expected[1]);
    expected.swap(0, 1);

    overview.invoke_reorder_quota(from, to);
    assert_eq!(shown(), expected, "回调返回时额度行应已是新顺序");
    assert_eq!(settings.get().quota.order, QuotaOrder::Manual);
    let accounts = screen.window.global::<AccountsData>();
    let listed: Vec<_> = accounts
        .get_rows()
        .iter()
        .map(|row| row.id)
        .filter(|id| expected.contains(id))
        .collect();
    assert_eq!(listed, expected, "设置账户列表应同时换序");

    overview.invoke_quota_redraw();
    overview.invoke_refresh_quota();
    assert_eq!(shown(), expected);

    let saved = || {
        let stored = accounts_in(db_path);
        let sort = |id: i32| {
            stored
                .iter()
                .find(|account| account.id == i64::from(id))
                .unwrap()
                .sort
        };
        expected
            .windows(2)
            .all(|pair| sort(pair[0]) < sort(pair[1]))
    };
    screen.pump_until("概览排序落盘", || {
        screen.render();
        assert_eq!(shown(), expected, "写库完成前不得回到旧顺序");
        saved()
    });
    // 写库完成后的重读、定时刷新与倒计时重绘也保持新顺序。
    for frame in 0..50 {
        if frame == 25 {
            overview.invoke_quota_redraw();
        }
        screen.pump_until("写库后的一帧", || true);
        screen.render();
        assert_eq!(shown(), expected, "写库完成后第 {frame} 帧回到旧顺序");
    }
}

fn views_flows(
    screen: &Screen,
    dir: &Path,
    db_path: &Path,
    settings_path: &Path,
    writer: &store::WriterHandle,
    signals: Receiver<ChangeSignal>,
    quota: &QuotaControl,
) {
    // 在接通 Bridge 前，前半段的写库通知已排队；验证真实内置清单下的突发合并。
    let backlog = signals.len();
    assert!(backlog >= 2, "夹具应带有待处理的账户及额度通知");
    let bridge = Bridge::new((), settings_path.to_path_buf(), None, signals).unwrap();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.to_path_buf(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("plugins"),
        env: Environment::current().unwrap(),
        sender: writer.sender.clone(),
        passive: None,
    })
    .unwrap();
    let mut initial = Settings::default();
    // GeneralSettings 投影配置到窗口；这段场景需要打开默认关闭的 Tab 遍历。
    initial.developer.tab_focus = true;
    let settings = SharedSettings::new(initial, bridge.settings_saver());
    let mut ruler = RangeRulerState::new(RangeSelection::Last7Days, &settings.get().money);
    let views = MainViews::attach(
        &screen.window,
        &bridge,
        ViewEnv {
            data_dir: dir.to_path_buf(),
            db_path: db_path.to_path_buf(),
            writer: writer.sender.clone(),
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );
    views.set_quota_control(quota.clone());
    let accounts = screen.window.global::<AccountsData>();
    views.window_shown();

    // —— 从主窗口外打开添加账户 ——
    assert_eq!(views.page(), Some(Page::Overview));
    assert!(!screen.window.get_settings_open());
    screen.render();
    let navigate_started = Instant::now();
    views.navigate(Navigation::Accounts(AccountsTarget::Add));
    screen.pump_until("外部添加请求切到设置页", || {
        views.page() == Some(Page::Settings) && screen.window.get_settings_open()
    });
    screen.pump_until("添加账户导航加载账户数据", || {
        accounts.get_load_state() != AccountsLoadState::Loading
    });
    assert_eq!(accounts.get_load_state(), AccountsLoadState::Ready);
    screen.pump_until("打开添加账户", || {
        accounts.get_step() == AccountsStep::Choose
    });
    assert!(accounts.get_plugins().row_count() > 0);
    eprintln!(
        "[account-nav] {} queued signals, {} built-in manifests, ready in {:.3}s",
        backlog,
        app::resources::builtin_plugins().len(),
        navigate_started.elapsed().as_secs_f64()
    );
    screen.shot("navigate-add");

    // 同一个页面的“添加账户”实际按钮也打开表单（程序内指针）。
    accounts.invoke_cancel_requested();
    screen.anchor(2);
    screen.click(LogicalPosition::new(1095.0, 95.0));
    assert_eq!(accounts.get_step(), AccountsStep::Choose);

    // 仅额度插件不可从行内停用；已打开的添加账户列表仍保留该选项。
    let plugins = screen.window.global::<PluginsData>();
    screen.pump_until("读取额度插件", || !plugins.get_loading());
    let available = |id: &str| {
        accounts
            .get_plugins()
            .iter()
            .any(|choice| choice.plugin_id == id)
    };
    let id = plugins
        .get_quota_rows()
        .iter()
        .find(|row| row.enabled && available(&row.id))
        .unwrap()
        .id;
    plugins.invoke_enable_toggled(id.clone(), false);
    assert!(available(&id));
    assert_eq!(accounts.get_step(), AccountsStep::Choose);

    // —— 打开指定账户的编辑 ——
    let manifest = app::resources::builtin_plugins()
        .iter()
        .find_map(|(_, text)| {
            let manifest = plugin::parse_manifest(text).unwrap();
            let is_manual = matches!(
                manifest.quota.as_ref()?.account,
                plugin::AccountMode::Manual
            );
            let [input] = manifest.input.as_slice() else {
                return None;
            };
            (is_manual && matches!(input.r#type, plugin::InputType::Secret)).then_some(manifest)
        })
        .unwrap();
    let plugin_id = manifest.plugin.id.clone();
    screen.set_settings_open(false);
    // 与后续拖动共用账户写入口，避免裸写产生的 AccountChanged 被当成下一次写入的确认。
    seed(quota, move |accounts| {
        accounts
            .save(
                &manifest,
                &AccountForm {
                    id: 0,
                    label: "示例账户".into(),
                    values: [(manifest.input[0].id.clone(), Secret::new("fictional-edit"))].into(),
                    refresh_secs: None,
                    enabled: true,
                    sort: 5,
                },
            )
            .unwrap();
    });
    let mut id = 0;
    screen.pump_until("写入账户", || {
        id = accounts_in(db_path)
            .into_iter()
            .find(|account| account.plugin_id == plugin_id && account.label == "示例账户")
            .map_or(0, |account| account.id);
        id != 0
    });
    views.navigate(Navigation::Accounts(AccountsTarget::Edit(id)));
    screen.pump_until("打开编辑", || accounts.get_step() == AccountsStep::Fill);
    assert!(accounts.get_editing());
    assert_eq!(accounts.get_label_text(), "示例账户");
    screen.shot("navigate-edit");
    accounts.invoke_cancel_requested();
    assert_eq!(accounts.get_step(), AccountsStep::Closed);

    // 账户表单各关闭路径：新增/编辑切页、关闭设置、主窗口隐藏均回到 Closed。
    accounts.invoke_add_requested();
    assert_eq!(accounts.get_step(), AccountsStep::Choose);
    assert!(accounts.get_editing());
    screen.window.invoke_switch_view(MainView::Pricing);
    assert_eq!(accounts.get_step(), AccountsStep::Closed);
    screen.window.invoke_switch_view(MainView::Overview);

    screen.set_settings_open(true);
    accounts.invoke_add_requested();
    assert_eq!(accounts.get_step(), AccountsStep::Choose);
    screen.set_settings_open(false);
    assert_eq!(accounts.get_step(), AccountsStep::Closed);

    screen.set_settings_open(true);
    accounts.invoke_add_requested();
    assert_eq!(accounts.get_step(), AccountsStep::Choose);
    views.window_hidden();
    assert_eq!(accounts.get_step(), AccountsStep::Closed);
    views.window_shown();

    // 概览只列有标准 5h/7d 窗口的账户（ui.md §4.4）。
    // 前半段的试查询使用自定义窗口，原先试查后保存的账户也已删除。
    // 给实际留存的账户各写一份报告，不依赖后台刷新何时调度。
    let remaining: Vec<_> = accounts_in(db_path)
        .into_iter()
        .filter(|account| account.enabled && !account.auto && account.plugin_id == "example-manual")
        .collect();
    let [manual] = remaining.as_slice() else {
        panic!("前半段应只保留一个已启用的手动示例账户");
    };
    let windows = [(manual.id, "5h", 300), (id, "7d", 10_080)];
    for (account_id, label, minutes) in windows {
        writer
            .sender
            .send(WriteRequest::QuotaResult {
                account_id,
                result: Ok(QuotaReport {
                    fetched_at: Timestamp::now(),
                    plan: None,
                    windows: vec![QuotaWindow {
                        id: label.into(),
                        label: Some(label.into()),
                        group: None,
                        used_ppm: 250_000,
                        used: None,
                        limit: None,
                        unit: Unit::Percent,
                        window_minutes: Some(minutes),
                        resets_at: None,
                    }],
                    balances: Vec::new(),
                }),
            })
            .unwrap();
    }
    screen.pump_until("两个标准额度报告已落盘", || {
        let db = store::open_read_only(db_path).unwrap();
        windows.iter().all(|&(account_id, label, minutes)| {
            store::query_quota_snapshots(&db, account_id)
                .unwrap()
                .iter()
                .any(|snapshot| {
                    snapshot.label.as_deref() == Some(label)
                        && snapshot.window_minutes == Some(minutes)
                        && snapshot.used_ppm == Some(250_000)
                })
        })
    });
    overview_drag_keeps_new_order(screen, db_path, &settings, [manual.id as i32, id as i32]);
    screen.set_settings_open(true);

    // —— 提醒阈值 ——
    let alerts = screen.window.global::<AlertsData>();
    let balance = |index| alerts.get_balances().row_data(index).unwrap();
    assert_eq!(alerts.get_thresholds_text(), "80, 95");
    screen.anchor(0);
    screen.shot("alerts");
    let threshold = settings_target::center(
        &screen.window,
        i_slint_core::items::AccessibleRole::TextInput,
        "窗口阈值",
    );
    // 单击输入框一次即可编辑，回车保存
    screen.click(threshold);
    screen.replace_text("70");
    screen.press(Key::Return);
    assert_eq!(alerts.get_thresholds_text(), "70");
    assert_eq!(settings.get().alerts.thresholds, [70]);
    // 单击框内左侧留白同样聚焦，Tab 移走焦点时保存
    assert!(screen.window.get_tab_focus_enabled());
    screen.press(Key::Tab);
    screen.click(LogicalPosition::new(threshold.x - 76., threshold.y));
    screen.replace_text("95, 80");
    screen.press(Key::Tab);
    assert_eq!(alerts.get_thresholds_text(), "80, 95");
    assert_eq!(settings.get().alerts.thresholds, [80, 95]);
    screen.window.invoke_focus_shortcuts();
    alerts.set_thresholds_text("80, abc".into());
    alerts.invoke_thresholds_committed();
    assert!(alerts.get_thresholds_invalid());
    assert_eq!(settings.get().alerts.thresholds, [80, 95]);

    alerts.invoke_add_requested();
    alerts.invoke_amount_committed(0);
    assert!(!balance(0).invalid);
    alerts.invoke_amount_edited(0, "-1".into());
    alerts.invoke_amount_committed(0);
    assert!(balance(0).invalid);
    assert!(settings.get().alerts.balance_below.is_empty());
    screen.shot("alerts-invalid");

    alerts.set_thresholds_text("90,70".into());
    alerts.invoke_thresholds_committed();
    assert!(!alerts.get_thresholds_invalid());
    assert_eq!(alerts.get_thresholds_text(), "70, 90");
    assert_eq!(settings.get().alerts.thresholds, [70, 90]);
    alerts.invoke_amount_edited(0, "5".into());
    alerts.invoke_amount_committed(0);
    alerts.invoke_currency_selected(0, 1);
    let saved = settings.get().alerts.balance_below;
    assert_eq!(
        (saved[0].currency, saved[0].amount.as_str()),
        (BalanceCurrency::Cny, "5")
    );
    assert!(!alerts.get_save_failed());
    screen.shot("alerts-saved");
    screen.pump_until("设置落盘", || {
        Settings::load(settings_path)
            .is_ok_and(|(loaded, _)| loaded.alerts == settings.get().alerts)
    });

    // 直接离开设置时提交输入框内容
    alerts.invoke_amount_edited(0, "7.5".into());
    screen.set_settings_open(false);
    assert_eq!(settings.get().alerts.balance_below[0].amount, "7.5");
    screen.set_settings_open(true);
    assert_eq!(balance(0).amount, "7.5");
    alerts.invoke_remove_requested(0);
    assert!(settings.get().alerts.balance_below.is_empty());
    assert_eq!(alerts.get_balances().row_count(), 0);

    // 真实语言回调持有设置模块的可变借用，视图通知必须等回调结束。
    settings
        .update(|s| s.general.language = "lang-en".into())
        .unwrap();
    let views = Rc::new(views);
    let weak = Rc::downgrade(&views);
    let applied = RefCell::new(settings.get().general.language);
    settings.on_change(move |s| {
        if *applied.borrow() != s.general.language {
            *applied.borrow_mut() = s.general.language.clone();
            app::i18n::apply_language(s.general.language.as_str());
            weak.upgrade().unwrap().language_changed();
        }
    });
    let appearance = screen
        .window
        .global::<app::bridge::main_window::ui::AppearanceData>();
    appearance.invoke_language_selected(0);
    slint::platform::update_timers_and_animations();
    assert!(settings.get().general.language.is_builtin());
    assert_eq!(appearance.get_language_index(), 0);

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
}
