//! 设置的配置分段与切换对话框（U13）：临时目录中的虚构配置文件与内存密钥，离屏渲染，
//! 不读写本机客户端目录、不联网、不弹出窗口。
//!
//! 环境变量 `PIKATOK_SHOT_DIR`：把各状态的浅色、深色画面写入该目录。

mod common;

use std::{
    cell::{Cell, RefCell},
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

use app::bridge::Bridge;
use app::bridge::main_window::ui::{
    MainWindow, ProfileFailure, ProfileFieldError, ProfileSwitchPhase, ProfilesData,
    ProfilesListError, ProfilesLoadState, StorageData, Theme, ThemeMode,
};
use app::bridge::main_window::views::{MainViews, SharedSettings, ViewEnv};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection};
use app::profiles::split_profile_signals;
use app::secrets::{Secret, SecretError, SecretStore};
use app::settings::Settings;
use app::tray::TrayProfile;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::tz::TimeZone;
use model::Profile;
use plugin::Environment;
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType, TargetPixel,
};
use slint::platform::{
    EventLoopProxy, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, SharedString};
use switch::Target;

/// 截图中代替临时目录的虚构位置。
const SHOWN_CLAUDE: &str = r"D:\Example\.claude\settings.json";
const SHOWN_CODEX: &str = r"D:\Example\.codex\config.toml";
const SHOWN_DATA: &str = r"D:\Example\pikatok";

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
        let mut values: Vec<String> = self.entries.lock().unwrap().values().cloned().collect();
        values.sort();
        values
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
        for (suffix, mode) in [("light", ThemeMode::Light), ("dark", ThemeMode::Dark)] {
            theme.set_mode(mode);
            write_png(&dir.join(format!("{name}-{suffix}.png")), self.render());
        }
        theme.set_mode(ThemeMode::Light);
    }

    fn press(&self, key: Key) {
        self.render();
        let text = SharedString::from(key);
        let window = self.window.window();
        window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window.dispatch_event(WindowEvent::KeyReleased { text });
        self.render();
    }

    /// 经锚点目录滚到配置分段（插件、账户、提醒之后的第四项）。
    fn show_profiles(&self) {
        self.render();
        let position = LogicalPosition::new(260.0, 80.0 + 8.0 + 3.0 * 32.0 + 14.0);
        let button = PointerEventButton::Left;
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        window.dispatch_event(WindowEvent::PointerExited);
        self.render();
    }

    fn resize(&self, width: f32, height: f32) {
        self.adapter.set_size(LogicalSize::new(width, height));
        self.render();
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

struct Fixture {
    screen: Screen,
    views: MainViews,
    db_path: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    secrets: MemorySecrets,
    menu: Rc<RefCell<Vec<Vec<TrayProfile>>>>,
    attention: Rc<Cell<u32>>,
}

impl Fixture {
    fn data(&self) -> ProfilesData<'_> {
        self.screen.window.global::<ProfilesData>()
    }

    fn stored(&self) -> Vec<Profile> {
        store::query_profiles(&store::open_read_only(&self.db_path).unwrap()).unwrap()
    }

    fn id(&self, name: &str) -> i32 {
        let profile = self.stored().into_iter().find(|p| p.name == name).unwrap();
        i32::try_from(profile.id).unwrap()
    }

    /// 界面列表中各行的名称，按分组依次排列。
    fn listed(&self) -> Vec<String> {
        self.data()
            .get_groups()
            .iter()
            .flat_map(|group| group.rows.iter().collect::<Vec<_>>())
            .map(|row| row.name.into())
            .collect()
    }

    /// 界面列表中标为当前的配置。
    fn current(&self) -> Vec<String> {
        self.data()
            .get_groups()
            .iter()
            .flat_map(|group| group.rows.iter().collect::<Vec<_>>())
            .filter(|row| row.current)
            .map(|row| row.name.into())
            .collect()
    }

    fn pump_until(&self, what: &str, done: impl FnMut() -> bool) {
        self.screen.pump_until(what, done);
    }

    /// 打开新建表单并填写名称与接口；`url` 非空时同时填写密钥。
    fn fill_new(&self, client: i32, name: &str, url: &str, secret: &str) {
        let data = self.data();
        data.invoke_add_requested();
        data.invoke_client_selected(client);
        data.set_name_text(name.into());
        data.set_url_text(url.into());
        data.set_secret_text(secret.into());
    }

    fn save(&self, name: &str) {
        self.data().invoke_save_requested();
        self.pump_until(name, || {
            !self.data().get_form_open() && self.listed().iter().any(|row| row == name)
        });
    }

    fn switch(&self, id: i32) {
        self.data().invoke_switch_requested(id);
        assert_eq!(self.data().get_switch_phase(), ProfileSwitchPhase::Confirm);
        self.data().invoke_switch_confirmed();
        assert_eq!(self.data().get_switch_phase(), ProfileSwitchPhase::Running);
    }

    fn wait_phase(&self, phase: ProfileSwitchPhase) {
        self.pump_until("切换状态", || self.data().get_switch_phase() == phase);
    }

    /// 切换结束且列表已按最新记录刷新。
    fn wait_current(&self, name: &str) {
        self.pump_until("切换完成", || {
            self.data().get_switch_phase() == ProfileSwitchPhase::Closed
                && !self.data().get_switching()
                && self.current().iter().any(|row| row == name)
        });
    }

    /// 数据分段露出的临时目录同样换成虚构位置。
    fn hide_data_dir(&self) {
        let storage = self.screen.window.global::<StorageData>();
        storage.set_data_dir(SHOWN_DATA.into());
    }

    fn shot_form(&self, name: &str, shown: &str, height: f32) {
        self.data().set_config_path(shown.into());
        self.hide_data_dir();
        self.screen.resize(1160.0, height);
        self.screen.show_profiles();
        self.screen.shot(name);
        self.screen.resize(1160.0, 640.0);
    }

    fn shot_list(&self, name: &str) {
        self.hide_data_dir();
        self.screen.show_profiles();
        self.screen.shot(name);
    }

    fn shot_dialog(&self, name: &str, shown: &str) {
        self.data().set_switch_path(shown.into());
        self.screen.shot(name);
    }
}

#[test]
fn profiles_section_and_switch_dialog() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-profiles-ui-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    let shots = std::env::var_os("PIKATOK_SHOT_DIR").map(PathBuf::from);
    if let Some(shots) = &shots {
        fs::create_dir_all(shots).unwrap();
    }
    // 客户端配置目录全部落在临时主目录内，不跟随本机环境变量。
    let mut environment = Environment::current().unwrap();
    environment.home = dir.join("home");
    environment.variables.clear();
    let claude = Target::ClaudeCode.config_path(|_| None, &environment.home);
    let codex = Target::Codex.config_path(|_| None, &environment.home);

    let (tasks_sender, tasks) = unbounded();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: adapter.clone(),
        tasks: tasks_sender,
    }))
    .unwrap();
    let window = MainWindow::new().unwrap();
    window.show().unwrap();
    adapter.set_size(LogicalSize::new(1160.0, 640.0));
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    window.global::<Theme>().set_mode(ThemeMode::Light);

    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));
    let writer =
        store::spawn_writer(store::open(&db_path).unwrap(), pricer, TimeZone::UTC).unwrap();
    let (signals, confirmations) = split_profile_signals(writer.signals.clone()).unwrap();
    let bridge = Bridge::new((), dir.join("settings.toml"), None, signals).unwrap();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("plugins"),
        env: environment.clone(),
        sender: writer.sender.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(RangeSelection::Last7Days, &settings.get().money);
    let views = MainViews::attach(
        &window,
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

    let secrets = MemorySecrets::default();
    let menu = Rc::new(RefCell::new(Vec::new()));
    let attention = Rc::new(Cell::new(0));
    {
        let mut profiles = views.profiles().borrow_mut();
        let latest = Rc::clone(&menu);
        profiles.on_menu(move |groups| *latest.borrow_mut() = groups);
        let count = Rc::clone(&attention);
        profiles.on_attention(move || count.set(count.get() + 1));
        profiles.start(confirmations, Box::new(secrets.clone()), environment);
    }
    let fixture = Fixture {
        screen: Screen {
            window,
            adapter,
            tasks,
            shots,
        },
        views,
        db_path,
        claude,
        codex,
        secrets,
        menu,
        attention,
    };

    empty_and_form(&fixture);
    list_and_edit(&fixture);
    switching(&fixture);
    failures(&fixture);
    long_text_and_delete(&fixture);

    fixture.views.window_hidden();
    drop(fixture);
    drop(settings);
    usage.stop().unwrap();
    writer.join().unwrap();
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

fn empty_and_form(fixture: &Fixture) {
    let data = fixture.data();
    let screen = &fixture.screen;

    // —— 加载与无配置 ——
    screen.window.set_settings_open(true);
    fixture.views.window_shown();
    assert_eq!(data.get_load_state(), ProfilesLoadState::Loading);
    fixture.shot_list("profiles-loading");
    fixture.pump_until("首次读取", || {
        data.get_load_state() == ProfilesLoadState::Ready
    });
    assert_eq!(data.get_groups().row_count(), 0);
    assert!(fixture.menu.borrow().is_empty());
    fixture.shot_list("profiles-empty");

    // —— 新建：官方登录只需名称与倍率；写入位置随客户端变化 ——
    data.invoke_add_requested();
    assert!(data.get_form_open() && !data.get_editing());
    assert_eq!(data.get_multiplier_text(), "1");
    assert_eq!(data.get_models().row_count(), 5);
    assert_eq!(
        data.get_config_path(),
        fixture.claude.display().to_string().as_str()
    );
    fixture.shot_form("form-official", SHOWN_CLAUDE, 640.0);
    data.invoke_client_selected(1);
    assert_eq!(data.get_models().row_count(), 1);
    assert_eq!(
        data.get_config_path(),
        fixture.codex.display().to_string().as_str()
    );
    data.invoke_client_selected(0);

    // —— 校验错误 ——
    data.set_url_text("api.example.com".into());
    data.set_multiplier_text("0".into());
    data.invoke_extra_added();
    data.invoke_extra_name_edited(0, "EXAMPLE_FLAG".into());
    data.invoke_extra_value_edited(0, "1".into());
    data.invoke_extra_added();
    data.invoke_extra_name_edited(1, "EXAMPLE_FLAG".into());
    data.invoke_extra_type_selected(1, 1);
    data.invoke_extra_value_edited(1, "{".into());
    data.invoke_save_requested();
    assert!(data.get_form_open() && !data.get_saving());
    assert_eq!(data.get_name_error(), ProfileFieldError::Required);
    assert_eq!(data.get_url_error(), ProfileFieldError::Url);
    assert_eq!(data.get_secret_error(), ProfileFieldError::Required);
    assert_eq!(data.get_multiplier_error(), ProfileFieldError::Number);
    let second = data.get_extras().row_data(1).unwrap();
    assert_eq!(second.name_error, ProfileFieldError::Duplicate);
    assert_eq!(second.value_error, ProfileFieldError::Json);
    fixture.shot_form("form-invalid", SHOWN_CLAUDE, 1000.0);
    fixture.shot_form("form-invalid-default", SHOWN_CLAUDE, 640.0);

    // —— 保存自定义接口：密钥只进凭据存储 ——
    data.invoke_cancel_requested();
    fixture.fill_new(0, "示例中转", "https://api.example.com/v1", "fictional-key");
    data.invoke_extra_added();
    data.invoke_extra_name_edited(0, "EXAMPLE_FLAG".into());
    data.invoke_extra_value_edited(0, "1".into());
    data.set_multiplier_text("0.6".into());
    data.invoke_model_edited(0, "example-model".into());
    fixture.shot_form("form-custom", SHOWN_CLAUDE, 1000.0);
    fixture.save("示例中转");
    assert_eq!(data.get_secret_text(), "");
    assert_eq!(fixture.secrets.values(), ["fictional-key"]);
    let profile = fixture.stored().remove(0);
    assert_eq!(profile.multiplier_ppm, 600_000);
    assert_eq!(profile.extra["EXAMPLE_FLAG"], "1");
    assert!(
        profile
            .secret_ref
            .as_deref()
            .unwrap()
            .starts_with("profile/claude_code/")
    );
    assert!(!format!("{profile:?}").contains("fictional-key"));
}

fn list_and_edit(fixture: &Fixture) {
    let data = fixture.data();

    fixture.fill_new(0, "官方账户", "", "");
    fixture.save("官方账户");
    fixture.fill_new(1, "示例备用", "https://backup.example.com/v1", "backup-key");
    fixture.save("示例备用");
    assert_eq!(fixture.listed(), ["示例中转", "官方账户", "示例备用"]);
    assert_eq!(data.get_groups().row_count(), 2);
    assert_eq!(fixture.menu.borrow().len(), 2);
    assert!(fixture.current().is_empty());
    fixture.shot_list("profiles-list");

    // —— 排序 ——
    data.invoke_move_requested(fixture.id("官方账户"), true);
    fixture.pump_until("上移", || {
        fixture.listed() == ["官方账户", "示例中转", "示例备用"]
    });
    data.invoke_move_requested(fixture.id("官方账户"), false);
    fixture.pump_until("下移", || {
        fixture.listed() == ["示例中转", "官方账户", "示例备用"]
    });

    // —— 编辑：密钥不回显，留空沿用 ——
    data.invoke_edit_requested(fixture.id("示例中转"));
    assert!(data.get_editing() && data.get_secret_stored());
    assert_eq!(data.get_secret_text(), "");
    assert_eq!(data.get_multiplier_text(), "0.6");
    assert_eq!(
        data.get_models().row_data(0).unwrap().value,
        "example-model"
    );
    fixture.shot_form("form-edit", SHOWN_CLAUDE, 1000.0);
    data.set_multiplier_text("0.8".into());
    data.invoke_save_requested();
    fixture.pump_until("编辑保存", || {
        !data.get_form_open() && fixture.stored()[0].multiplier_ppm == 800_000
    });
    assert_eq!(fixture.secrets.values(), ["backup-key", "fictional-key"]);

    // —— 凭据存储不可用：表单保留并报错 ——
    fixture.secrets.broken.store(true, Ordering::Relaxed);
    fixture.fill_new(0, "无法保存", "https://api.example.com", "unsaved-key");
    data.invoke_save_requested();
    fixture.pump_until("保存失败", || data.get_save_failed());
    assert!(data.get_form_open() && !data.get_saving());
    assert!(!data.get_save_error().contains("unsaved-key"));
    assert_eq!(fixture.stored().len(), 3);
    fixture.shot_form("form-save-failed", SHOWN_CLAUDE, 1000.0);
    fixture.secrets.broken.store(false, Ordering::Relaxed);
    data.invoke_cancel_requested();
    assert!(!data.get_form_open());
    assert_eq!(data.get_secret_text(), "");
}

fn switching(fixture: &Fixture) {
    let data = fixture.data();
    let screen = &fixture.screen;
    let relay = fixture.id("示例中转");
    let official = fixture.id("官方账户");

    // —— 主窗口发起：确认，Esc 取消 ——
    data.invoke_switch_requested(relay);
    assert_eq!(data.get_switch_phase(), ProfileSwitchPhase::Confirm);
    fixture.shot_dialog("switch-confirm", SHOWN_CLAUDE);
    screen.press(Key::Escape);
    assert_eq!(data.get_switch_phase(), ProfileSwitchPhase::Closed);
    assert!(screen.window.get_settings_open());
    assert!(!fixture.claude.exists());

    fixture.switch(relay);
    fixture.wait_current("示例中转");
    let written = fs::read_to_string(&fixture.claude).unwrap();
    assert!(written.contains("https://api.example.com/v1"));
    assert!(written.contains("fictional-key"));
    assert!(fixture.menu.borrow()[0][0].current);
    assert_eq!(fixture.attention.get(), 0);
    fixture.shot_list("profiles-current");

    // —— 外部修改，从托盘发起：请求打开主窗口，取消后不写入 ——
    let external = r#"{ "env": { "EXAMPLE_OTHER": "1" } }"#;
    fs::write(&fixture.claude, external).unwrap();
    fixture
        .views
        .profiles()
        .borrow_mut()
        .switch_from_tray(official.into());
    assert_eq!(data.get_switch_phase(), ProfileSwitchPhase::Closed);
    assert!(data.get_switching());
    fixture.wait_phase(ProfileSwitchPhase::External);
    assert_eq!(fixture.attention.get(), 1);
    fixture.shot_dialog("switch-external", SHOWN_CLAUDE);
    // 提示未处理时再点托盘只引起注意
    fixture
        .views
        .profiles()
        .borrow_mut()
        .switch_from_tray(relay.into());
    assert_eq!(fixture.attention.get(), 2);
    assert_eq!(data.get_switch_name(), "官方账户");
    data.invoke_switch_cancelled();
    assert_eq!(data.get_switch_phase(), ProfileSwitchPhase::Closed);
    fixture.pump_until("记录外部修改", || fixture.current().is_empty());
    assert_eq!(fs::read_to_string(&fixture.claude).unwrap(), external);

    // —— 再次被修改后继续 ——
    fs::write(&fixture.claude, r#"{ "env": { "EXAMPLE_OTHER": "2" } }"#).unwrap();
    fixture.switch(official);
    fixture.wait_phase(ProfileSwitchPhase::External);
    data.invoke_switch_confirmed();
    assert_eq!(data.get_switch_phase(), ProfileSwitchPhase::Running);
    fixture.shot_dialog("switch-running", SHOWN_CLAUDE);
    fixture.wait_current("官方账户");
    let written = fs::read_to_string(&fixture.claude).unwrap();
    assert!(written.contains("EXAMPLE_OTHER"));
    assert!(!written.contains("fictional-key"));
    assert_eq!(fixture.attention.get(), 2);
}

fn failures(fixture: &Fixture) {
    let data = fixture.data();

    // —— 从托盘发起的切换失败：打开主窗口显示原因 ——
    fs::create_dir_all(fixture.codex.parent().unwrap()).unwrap();
    let unterminated = "model = \"example-model\n";
    fs::write(&fixture.codex, unterminated).unwrap();
    let backup = fixture.id("示例备用");
    fixture
        .views
        .profiles()
        .borrow_mut()
        .switch_from_tray(backup.into());
    fixture.wait_phase(ProfileSwitchPhase::Failed);
    assert_eq!(data.get_switch_failure(), ProfileFailure::Parse);
    assert!(!data.get_switch_detail().contains("backup-key"));
    assert_eq!(fixture.attention.get(), 3);
    assert_eq!(fs::read_to_string(&fixture.codex).unwrap(), unterminated);
    fixture.shot_dialog("switch-failed-parse", SHOWN_CODEX);
    // 焦点在“关闭”上
    fixture.screen.press(Key::Return);
    assert_eq!(data.get_switch_phase(), ProfileSwitchPhase::Closed);

    // —— 目标不接受的额外项值 ——
    fixture.fill_new(0, "数值额外项", "https://api.example.com", "number-key");
    data.invoke_extra_added();
    data.invoke_extra_name_edited(0, "EXAMPLE_LIMIT".into());
    data.invoke_extra_type_selected(0, 1);
    data.invoke_extra_value_edited(0, "4".into());
    fixture.save("数值额外项");
    fixture.switch(fixture.id("数值额外项"));
    fixture.wait_phase(ProfileSwitchPhase::Failed);
    assert_eq!(data.get_switch_failure(), ProfileFailure::InvalidField);
    assert_eq!(data.get_switch_detail(), "extra.EXAMPLE_LIMIT");
    fixture.shot_dialog("switch-failed-field", SHOWN_CLAUDE);
    data.invoke_switch_cancelled();
}

fn long_text_and_delete(fixture: &Fixture) {
    let data = fixture.data();
    let screen = &fixture.screen;
    let name = "名称特别长的备用中转配置".repeat(5);
    let url = format!("https://{}.example.com/v1", "long-subdomain.".repeat(8));

    // —— 长名称与长地址：默认与最小窗口 ——
    fixture.fill_new(1, &name, &url, "long-key");
    fixture.save(&name);
    let label = fixture.menu.borrow()[1][1].label.clone();
    assert_eq!(label.chars().count(), 48);
    assert!(label.ends_with('…'));
    fixture.shot_list("profiles-long");
    screen.resize(960.0, 520.0);
    fixture.shot_list("profiles-long-min");
    data.invoke_switch_requested(fixture.id(&name));
    fixture.shot_dialog(
        "switch-long-min",
        &format!(
            r"D:\Example\{}.codex\config.toml",
            r"very-long-folder\".repeat(6)
        ),
    );
    data.invoke_switch_cancelled();
    data.invoke_edit_requested(fixture.id(&name));
    data.set_config_path(SHOWN_CODEX.into());
    fixture.shot_list("form-edit-min");
    data.invoke_cancel_requested();
    screen.resize(960.0, 640.0);

    // —— 删除：确认后连同密钥删除 ——
    let id = fixture.id(&name);
    data.invoke_delete_requested(id);
    fixture.shot_list("profiles-delete-confirm");
    data.invoke_delete_confirmed();
    fixture.pump_until("删除", || !fixture.listed().contains(&name));
    assert_eq!(data.get_list_error(), ProfilesListError::None);
    assert!(!fixture.secrets.values().contains(&"long-key".to_owned()));
}
