//! U08 插件分段与授权对话框的模块级测试与离屏渲染截图（dev-ui.md U08；ui.md §4.6、§4.7、§6）。
//!
//! 截图写到 `PIKATOK_SHOTS` 指定的目录，未指定时写到系统临时目录。

#[path = "common/settings_target.rs"]
mod settings_target;

mod common;

use std::{
    cell::RefCell,
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use app::{
    bridge::{
        Bridge,
        main_window::{
            plugins::{PluginSettings, PluginsChanged, PluginsConfig},
            ui::{
                MainWindow, PluginAccess, PluginGroup, PluginOrigin, PluginRow, PluginsData, Theme,
                ThemeMode,
            },
            views::{SharedSettings, ViewModule},
        },
    },
    platform::user_env::{self, UserEnvStore},
    settings::Settings,
    usage::read_plugin_rows,
};
use crossbeam_channel::{Receiver, Sender};
use model::{ExtraRoot, PluginPatch, WriteRequest};
use plugin::{Environment, OperatingSystem};
use serde_json::{Value, json};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, SharedString,
    platform::{
        EventLoopProxy, Key, Platform, PlatformError, PointerEventButton, WindowAdapter,
        WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};
use store::{ChangeSignal, WriterHandle};

const BUILTINS: &[(&str, &str)] = &[
    (
        "example-agent",
        r#"
[plugin]
api_version = 1
id = "example-agent"
name = "Example Agent"
version = "1.2.0"
kind = "agent"

[[root]]
id = "logs"
path = "{home}/.example-agent"

[[root]]
id = "extra"
path = "{home}/.example-extra"

[[stream]]
id = "sessions"
globs = ["sessions/**/*.jsonl"]
exclude = ["sessions/tmp/**"]
format = "jsonl"

[[stream.rule]]
emit.timestamp = { path = "/ts", time = "rfc3339" }
emit.model = { path = "/model" }
emit.dedup = [{ path = "/id" }]
emit.input = { path = "/input" }
emit.output = { path = "/output" }
"#,
    ),
    (
        "absent-agent",
        r#"
[plugin]
api_version = 1
id = "absent-agent"
name = "Absent Agent"
version = "0.3.0"
kind = "agent"
notice = "示例插件的特别提示。"

[[root]]
path = "{home}/.absent-agent"

[[user_env]]
name = "EXAMPLE_FLAG"
value = "1"
clear_prompt = "是否关闭示例能力？"

[[stream]]
id = "sessions"
globs = ["*.jsonl"]
format = "jsonl"

[[stream.rule]]
emit.timestamp = { path = "/ts", time = "rfc3339" }
emit.model = { path = "/model" }
emit.dedup = [{ path = "/id" }]
emit.input = { path = "/input" }
emit.output = { path = "/output" }
"#,
    ),
];

/// 用户插件：声明一个超长名称与超长路径。
fn user_manifest(host: &str) -> String {
    format!(
        r#"
[plugin]
api_version = 1
id = "sample-user"
name = "Sample User Plugin With A Deliberately Very Long Display Name For Layout"
version = "2.0.0-preview.20261207"
kind = "agent"

[[root]]
env = "SAMPLE_USER_HOME"

[[root]]
path = "{{home}}/.sample-user/a-very-long-directory-name-without-any-break-points-0123456789abcdefghijklmnopqrstuvwxyz0123456789/logs"

[[input]]
id = "base_url"
label = "接口地址"
type = "url"
default = "https://{host}/api"

[[stream]]
id = "sessions"
globs = ["**/*.jsonl"]
format = "jsonl"

[[stream.rule]]
emit.timestamp = {{ path = "/ts", time = "rfc3339" }}
emit.model = {{ path = "/model" }}
emit.dedup = [{{ path = "/id" }}]
emit.input = {{ path = "/input" }}
emit.output = {{ path = "/output" }}
"#
    )
}

/// 在 `user_manifest` 上增加一个根目录、一个文件匹配与访问主机。
fn expanded_manifest(input_label: &str, quota_hosts: &str) -> String {
    let manifest = user_manifest("other.example.com")
        .replace("接口地址", input_label)
        .replace(
            r#"globs = ["**/*.jsonl"]"#,
            r#"globs = ["**/*.jsonl", "archive/*.jsonl"]"#,
        );
    format!(
        r#"{manifest}
[[root]]
path = "{{home}}/.sample-user-added"

[quota]
hosts = [{quota_hosts}]
account = "manual"

[[quota.request]]
id = "balance"
method = "GET"
url = "https://quota.example.com/credits"

[[quota.report.balance]]
id = "main"
amount = {{ response = "balance", path = "/amount" }}
currency = "USD"
"#
    )
}

/// 标为新增的路径、主机与 `url` 输入缺省值。
fn added(access: &PluginAccess) -> Vec<SharedString> {
    let paths = access.paths.iter().filter(|path| path.added);
    let hosts = access.hosts.iter().filter(|host| host.added);
    let inputs = access.inputs.iter().filter(|input| input.added);
    paths
        .map(|path| path.value)
        .chain(hosts.map(|host| host.value))
        .chain(inputs.map(|input| input.default_value))
        .collect()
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
        self.0.lock().unwrap().push_back(event);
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

fn fake_pick() -> io::Result<Option<PathBuf>> {
    Ok(Some(std::env::temp_dir()))
}

fn fake_open(_: &Path) -> io::Result<()> {
    Err(io::Error::other("测试中不打开文件夹"))
}

type EnvWrite = (String, Option<String>);

/// 用户级环境变量的替身：只记录写入与删除，不接触本机环境。
struct FakeUserEnv(Sender<EnvWrite>);

impl UserEnvStore for FakeUserEnv {
    fn read(&mut self, _: &str) -> io::Result<Option<String>> {
        Ok(None)
    }

    fn write(&mut self, name: &str, value: Option<&str>) -> io::Result<()> {
        self.0
            .send((name.into(), value.map(str::to_owned)))
            .map_err(io::Error::other)
    }
}

/// 此前提交的写入与删除；读写按提交顺序执行，以删除哨兵变量为界。
fn env_writes(writes: &Receiver<EnvWrite>) -> Vec<EnvWrite> {
    const SENTINEL: &str = "EXAMPLE_SENTINEL";
    user_env::clear(SENTINEL);
    let mut seen = Vec::new();
    loop {
        let write = writes.recv_timeout(Duration::from_secs(10)).unwrap();
        if write.0 == SENTINEL {
            return seen;
        }
        seen.push(write);
    }
}

struct Harness {
    screen: Rc<MinimalSoftwareWindow>,
    events: EventQueue,
    window: MainWindow,
    root: PathBuf,
    shots: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        screen.set_size(LogicalSize::new(1160.0, 640.0));
        let events = EventQueue::default();
        slint::platform::set_platform(Box::new(OffscreenPlatform {
            window: Rc::clone(&screen),
            events: Arc::clone(&events),
        }))
        .unwrap();
        let window = MainWindow::new().unwrap();
        window.set_tab_focus_enabled(true);
        window.show().unwrap();
        let root = std::env::temp_dir().join(format!("pikatok-u08-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let shots = std::env::var_os("PIKATOK_SHOTS").map_or_else(
            || std::env::temp_dir().join("pikatok-u08-shots"),
            PathBuf::from,
        );
        fs::create_dir_all(&shots).unwrap();
        Self {
            screen,
            events,
            window,
            root,
            shots,
        }
    }

    fn data(&self) -> PluginsData<'_> {
        self.window.global::<PluginsData>()
    }

    fn pump(&self) {
        let pending: Vec<_> = self.events.lock().unwrap().drain(..).collect();
        for event in pending {
            event();
        }
        slint::platform::update_timers_and_animations();
    }

    fn pump_until(&self, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.pump();
            if done() {
                return;
            }
            assert!(Instant::now() < deadline, "等待异步界面更新超时");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn row(&self, id: &str) -> Option<PluginRow> {
        self.data().get_rows().iter().find(|row| row.id == id)
    }

    fn key(&self, key: impl Into<SharedString>) {
        let text = key.into();
        self.window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        self.pump();
    }

    fn click(&self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        window.dispatch_event(WindowEvent::PointerExited);
        self.pump();
    }

    fn visit_plugins(&self) {
        self.render();
        self.click(60., 134.);
        self.render();
    }

    fn render(&self) -> Vec<u8> {
        // 先渲染一帧使条件元素实例化并执行 `init` 与 `changed`。
        let size = self.screen.size();
        let (width, height) = (size.width as usize, size.height as usize);
        let mut buffer = vec![PremultipliedRgbaColor::default(); width * height];
        for _ in 0..3 {
            self.pump();
            self.screen.request_redraw();
            self.screen.draw_if_needed(|renderer| {
                renderer.render(&mut buffer, width);
            });
        }
        buffer
            .iter()
            .flat_map(|pixel| [pixel.red, pixel.green, pixel.blue])
            .collect()
    }

    /// 浅色与深色各存一张。
    fn shot(&self, name: &str) {
        // 存图只保留合成的显示路径；实际文件读取与断言继续使用真实的隔离目录。
        let data = self.data();
        let temp = std::env::temp_dir();
        let prefix = temp.to_string_lossy();
        let display =
            |path: &SharedString| path.as_str().replace(&*prefix, "{fixture-temp}").into();
        let original_consent = data.get_consent();
        let mut consent = original_consent.clone();
        consent.source_dir = display(&consent.source_dir);
        let original_manifest = data.get_manifest_path();
        let original_roots = data.get_roots();
        let roots = original_roots
            .iter()
            .map(|mut row| {
                row.path = display(&row.path);
                row
            })
            .collect::<Vec<_>>();
        data.set_consent(consent);
        data.set_manifest_path(display(&original_manifest));
        data.set_roots(slint::ModelRc::new(slint::VecModel::from(roots)));
        for (mode, suffix) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            self.window.global::<Theme>().set_mode(mode);
            let rgb = self.render();
            let size = self.screen.size();
            fs::write(
                self.shots.join(format!("{name}-{suffix}.png")),
                encode_png(size.width, size.height, &rgb),
            )
            .unwrap();
        }
        data.set_roots(original_roots);
        data.set_manifest_path(original_manifest);
        data.set_consent(original_consent);
    }

    fn resize(&self, width: f32, height: f32) {
        self.screen.set_size(LogicalSize::new(width, height));
        self.render();
    }
}

fn module(
    harness: &Harness,
    data_dir: &Path,
    db_path: &Path,
    writer: Sender<WriteRequest>,
    builtins: &'static [(&'static str, &'static str)],
    settings: Rc<SharedSettings>,
) -> Rc<RefCell<PluginSettings>> {
    let home = harness.root.join("home");
    PluginSettings::new(
        &harness.window,
        PluginsConfig {
            data_dir: data_dir.to_owned(),
            db_path: db_path.to_owned(),
            writer,
            settings,
            builtins,
            environment: Ok(Environment {
                persisted: None,
                home,
                config: None,
                data: None,
                local_data: None,
                cache: None,
                variables: Default::default(),
                platform: OperatingSystem::Windows,
            }),
            pick_folder: fake_pick,
            open_folder: fake_open,
        },
    )
}

fn writer(db_path: &Path) -> WriterHandle {
    store::spawn_writer(
        store::open(db_path).unwrap(),
        pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        jiff::tz::TimeZone::UTC,
    )
    .unwrap()
}

/// 等写线程提交该插件的状态，并按页面可见时的行为交给模块，随后确认这次界面写入已提交
/// （装配层对每个界面写入确认一次）。
fn committed(
    harness: &Harness,
    writer: &WriterHandle,
    module: &Rc<RefCell<PluginSettings>>,
    id: &str,
) {
    signalled(harness, writer, module, id);
    module.borrow_mut().write_confirmed();
}

/// 同 [`committed`]，但不发出界面写入的提交确认；也用于不经模块发出的写入。
fn signalled(
    harness: &Harness,
    writer: &WriterHandle,
    module: &Rc<RefCell<PluginSettings>>,
    id: &str,
) {
    // 写线程启动时还会发出价格相关的信号。
    let signal = loop {
        let signal = writer
            .signals
            .recv_timeout(Duration::from_secs(10))
            .unwrap();
        if matches!(signal, ChangeSignal::PluginChanged { .. }) {
            break signal;
        }
    };
    assert!(matches!(&signal, ChangeSignal::PluginChanged { id: changed } if changed == id));
    module.borrow_mut().data_changed(&signal);
    harness.pump();
}

fn write_user_plugin(data_dir: &Path, id: &str, manifest: &str) {
    let directory = data_dir.join("plugins").join(id);
    fs::create_dir_all(&directory).unwrap();
    fs::write(directory.join("plugin.toml"), manifest).unwrap();
}

/// 重放真实按下、移动与松开，不直接调用排序回调。松开后的无键移动不能滚动页面。
fn check_drag_insert_and_page_pan(harness: &Harness) {
    harness.window.set_settings_open(true);
    harness.window.global::<Theme>().set_reduce_motion(true);
    let rows: Vec<_> = (0..12)
        .map(|i| PluginRow {
            id: format!("demo-{i}").into(),
            name: format!("Example {i}").into(),
            group: PluginGroup::Found,
            group_head: i == 0,
            ..Default::default()
        })
        .collect();
    harness
        .data()
        .set_rows(std::rc::Rc::new(slint::VecModel::from(rows)).into());
    let moves = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&moves);
    harness.data().on_reorder_requested(move |from, to| {
        seen.borrow_mut().push((from.to_string(), to.to_string()));
    });
    let clicks = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&clicks);
    harness
        .data()
        .on_expand_toggled(move |id| seen.borrow_mut().push(id.to_string()));
    harness.visit_plugins();
    let window = harness.window.window();
    let button = PointerEventButton::Left;
    let at = |y| LogicalPosition::new(320., y);
    let drag = |y, end| {
        window.dispatch_event(WindowEvent::PointerMoved { position: at(y) });
        window.dispatch_event(WindowEvent::PointerPressed {
            position: at(y),
            button,
        });
        window.dispatch_event(WindowEvent::PointerMoved { position: at(end) });
        harness.render();
    };
    let release = |y| {
        window.dispatch_event(WindowEvent::PointerReleased {
            position: at(y),
            button,
        });
        harness.pump_until(|| !harness.data().get_landing());
    };
    harness.click(320., 162.);
    assert_eq!(clicks.borrow().as_slice(), ["demo-0"]);
    drag(162., 248.);
    assert_eq!(harness.data().get_dragging_id(), "demo-0");
    release(248.);
    assert_eq!(
        moves.borrow().as_slice(),
        [("demo-0".into(), "demo-2".into())]
    );
    assert_eq!(clicks.borrow().len(), 1);
    window.dispatch_event(WindowEvent::PointerMoved { position: at(590.) });
    harness.render();
    harness.click(320., 162.);
    assert_eq!(clicks.borrow().as_slice(), ["demo-0", "demo-0"]);

    drag(162., 248.);
    harness.key(Key::Escape);
    release(248.);
    assert_eq!(moves.borrow().len(), 1);
    drag(162., 248.);
    let outside = LogicalPosition::new(15., 248.);
    window.dispatch_event(WindowEvent::PointerMoved { position: outside });
    harness.render();
    window.dispatch_event(WindowEvent::PointerReleased {
        position: outside,
        button,
    });
    harness.pump_until(|| !harness.data().get_landing());
    assert_eq!(moves.borrow().len(), 1);

    window.dispatch_event(WindowEvent::PointerScrolled {
        position: at(400.),
        delta_x: 0.,
        delta_y: -160.,
    });
    harness.render();
    harness.click(320., 162.);
    assert_ne!(clicks.borrow().last().map(String::as_str), Some("demo-0"));
}

/// 真实按住浮起（不展开、不改序）、短按展开、落位后移除预览，以及左侧目录选中块滑动。
fn check_long_press_and_nav_slide(harness: &Harness) {
    harness.window.set_settings_open(false);
    harness.render();
    harness.window.global::<Theme>().set_mode(ThemeMode::Light);
    harness.window.global::<Theme>().set_reduce_motion(false);
    harness.window.set_settings_open(true);
    let rows: Vec<_> = (0..12)
        .map(|i| PluginRow {
            id: format!("demo-{i}").into(),
            name: format!("Example {i}").into(),
            group: PluginGroup::Found,
            group_head: i == 0,
            ..Default::default()
        })
        .collect();
    harness
        .data()
        .set_rows(Rc::new(slint::VecModel::from(rows)).into());
    let moves = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&moves);
    harness.data().on_reorder_requested(move |from, to| {
        seen.borrow_mut().push((from.to_string(), to.to_string()));
    });
    let clicks = Rc::new(RefCell::new(Vec::new()));
    let seen = Rc::clone(&clicks);
    harness
        .data()
        .on_expand_toggled(move |id| seen.borrow_mut().push(id.to_string()));
    harness.visit_plugins();

    let window = harness.window.window();
    let button = PointerEventButton::Left;
    let at = |y| LogicalPosition::new(320., y);

    // 短按（未满 180 ms 且未移动）仍按点击展开行。
    harness.click(320., 162.);
    assert_eq!(harness.data().get_dragging_id(), "");
    assert_eq!(clicks.borrow().as_slice(), ["demo-0"]);
    clicks.borrow_mut().clear();

    // 按住不动 180 ms 后浮起；松手不展开行、不改变顺序、落位后移除预览。
    window.dispatch_event(WindowEvent::PointerMoved { position: at(162.) });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: at(162.),
        button,
    });
    harness.pump();
    assert_eq!(harness.data().get_dragging_id(), "");
    harness.pump_until(|| harness.data().get_dragging_id() == "demo-0");
    window.dispatch_event(WindowEvent::PointerReleased {
        position: at(162.),
        button,
    });
    harness.pump();
    assert!(harness.data().get_landing());
    assert!(!harness.data().get_dropping());
    harness.pump_until(|| !harness.data().get_landing());
    assert_eq!(harness.data().get_dragging_id(), "");
    assert!(clicks.borrow().is_empty());
    assert!(moves.borrow().is_empty());

    // 拖动落位后预览移除，且按目标位置回调重排。
    window.dispatch_event(WindowEvent::PointerMoved { position: at(162.) });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: at(162.),
        button,
    });
    window.dispatch_event(WindowEvent::PointerMoved { position: at(248.) });
    harness.render();
    assert_eq!(harness.data().get_dragging_id(), "demo-0");
    assert_eq!(harness.data().get_drop_target_id(), "demo-2");
    window.dispatch_event(WindowEvent::PointerReleased {
        position: at(248.),
        button,
    });
    harness.pump();
    assert!(harness.data().get_landing());
    assert!(harness.data().get_dropping());
    harness.pump_until(|| !harness.data().get_landing());
    assert_eq!(harness.data().get_dragging_id(), "");
    assert_eq!(
        moves.borrow().as_slice(),
        [("demo-0".into(), "demo-2".into())]
    );
    assert!(clicks.borrow().is_empty());

    // 左侧目录选中块：从当前插件项继续向下两项，中间时刻介于起点与终点之间。
    let render_once = || {
        harness.pump();
        let size = harness.screen.size();
        let (width, height) = (size.width as usize, size.height as usize);
        let mut buffer = vec![PremultipliedRgbaColor::default(); width * height];
        harness.screen.request_redraw();
        harness.screen.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, width);
        });
        (width, height, buffer)
    };
    let charge = harness.window.global::<Theme>().get_charge();
    let target = [charge.red(), charge.green(), charge.blue()];
    let bar_top = |width: usize, height: usize, buffer: &[PremultipliedRgbaColor]| {
        (75..height.min(360)).find(|&y| {
            (0..width.min(24)).any(|x| {
                let p = buffer[y * width + x];
                p.red.abs_diff(target[0]) <= 12
                    && p.green.abs_diff(target[1]) <= 12
                    && p.blue.abs_diff(target[2]) <= 12
            })
        })
    };
    let mut start_y = None;
    harness.pump_until(|| {
        let (width, height, buffer) = render_once();
        start_y = bar_top(width, height, &buffer);
        start_y.is_some()
    });
    let y0 = start_y.unwrap();
    let y2 = y0 + 2 * 32;
    let nav_target = LogicalPosition::new(60., y2 as f32 + 14.);
    window.dispatch_event(WindowEvent::PointerMoved {
        position: nav_target,
    });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: nav_target,
        button,
    });
    window.dispatch_event(WindowEvent::PointerReleased {
        position: nav_target,
        button,
    });
    window.dispatch_event(WindowEvent::PointerExited);
    let mut mid_y = None;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let (width, height, buffer) = render_once();
        if let Some(y) = bar_top(width, height, &buffer)
            && y > y0 + 2
        {
            mid_y = Some(y);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let mid = mid_y.expect("目录选中块应离开起点并滑向目标项");
    assert!(
        mid > y0 && mid < y2,
        "目录选中块中间时刻应介于两项之间：start={y0}, mid={mid}, end={y2}"
    );
    harness.pump_until(|| {
        let (width, height, buffer) = render_once();
        bar_top(width, height, &buffer).is_some_and(|y| y.abs_diff(y2) <= 2)
    });
}

#[test]
fn plugin_section_and_consent_dialog() {
    common::init_resources();
    let (env_sender, env_received) = crossbeam_channel::unbounded();
    user_env::start(FakeUserEnv(env_sender), |_| {}).unwrap();
    let harness = Harness::new();
    // Slint 后端为进程级单例，真实拖动与设置流程共用一次设定。
    check_drag_insert_and_page_pan(&harness);
    check_long_press_and_nav_slide(&harness);
    harness.data().set_rows(slint::ModelRc::default());
    harness.window.global::<Theme>().set_reduce_motion(false);
    harness.window.set_settings_open(false);
    harness.render();

    let root = harness.root.clone();
    fs::create_dir_all(root.join("home/.example-agent")).unwrap();
    // 发送端留到用例结束，桥的信号线程才一直等待
    let (_signals_tx, signals) = crossbeam_channel::unbounded();
    let bridge = Bridge::new((), root.join("settings.toml"), None, signals).unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());

    // 读取失败与空列表
    let empty_dir = root.join("empty");
    fs::create_dir_all(&empty_dir).unwrap();
    let empty_writer = writer(&empty_dir.join("data.db"));
    harness.window.set_settings_open(true);
    {
        let broken = module(
            &harness,
            &empty_dir,
            &root.join("missing.db"),
            empty_writer.sender.clone(),
            &[],
            Rc::clone(&settings),
        );
        harness.shot("loading");
        broken.borrow_mut().activate();
        assert!(harness.data().get_loading());
        harness.pump_until(|| harness.data().get_read_failed());
        assert!(!harness.data().get_loading());
        harness.shot("read-failed");
    }
    harness.data().set_read_failed(false);
    {
        let empty = module(
            &harness,
            &empty_dir,
            &empty_dir.join("data.db"),
            empty_writer.sender.clone(),
            &[],
            Rc::clone(&settings),
        );
        empty.borrow_mut().activate();
        harness.pump_until(|| !harness.data().get_loading());
        assert_eq!(harness.data().get_rows().row_count(), 0);
        harness.shot("empty");
    }
    {
        let mixed = expanded_manifest("接口地址", r#""quota.example.com""#);
        write_user_plugin(&empty_dir, "sample-user", &mixed);
        let quota = mixed.split_once("[quota]").unwrap().1;
        for id in ["quota-a", "quota-b", "quota-c"] {
            write_user_plugin(
                &empty_dir,
                id,
                &format!(
                    r#"
[plugin]
api_version = 1
id = "{id}"
name = "Example"
version = "1.0.0"
kind = "service"
[quota]{quota}"#
                ),
            );
        }
        write_user_plugin(
            &empty_dir,
            "sample-language",
            r#"
[plugin]
api_version = 1
id = "sample-language"
name = "Example"
version = "1.0.0"
kind = "language"
[language]
code = "fr"
[language.messages]
"示例" = "Exemple"
"#,
        );
        let mut initial = Settings::default();
        initial.plugins.order = ["quota-c", "sample-user", "quota-b", "sample-language"]
            .map(String::from)
            .to_vec();
        let split = SharedSettings::new(initial, bridge.settings_saver());
        let view = module(
            &harness,
            &empty_dir,
            &empty_dir.join("data.db"),
            empty_writer.sender.clone(),
            BUILTINS,
            Rc::clone(&split),
        );
        view.borrow_mut().activate();
        let data = harness.data();
        harness.pump_until(|| !data.get_loading());
        let mixed = harness.row("sample-user").unwrap();
        assert!(mixed.usage && mixed.quota);
        let usage = harness.row("example-agent").unwrap();
        assert!(usage.usage && !usage.quota);
        let language = harness.row("sample-language").unwrap();
        assert!(language.language && !language.usage && !language.quota);
        assert_eq!(language.group, PluginGroup::Language);
        assert!(language.group_head);
        assert!(!mixed.language && !usage.language);
        let ids = || {
            data.get_quota_rows()
                .iter()
                .map(|row| row.id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(), ["quota-c", "quota-b", "quota-a"]);
        assert!(data.get_quota_rows().iter().all(|row| !row.group_head
            && row.group == PluginGroup::Found
            && harness.row(&row.id).is_none()));
        let before = split.get().plugins.order;
        data.invoke_reorder_requested("sample-language".into(), "absent-agent".into());
        assert_eq!(split.get().plugins.order, before);
        data.invoke_reorder_requested("quota-c".into(), "example-agent".into());
        assert_eq!(split.get().plugins.order, before);
        data.invoke_reorder_requested("quota-a".into(), "quota-c".into());
        assert_eq!(ids(), ["quota-a", "quota-c", "quota-b"]);
        assert_eq!(
            split.get().plugins.order,
            [
                "quota-a",
                "sample-user",
                "quota-c",
                "sample-language",
                "absent-agent",
                "example-agent",
                "quota-b"
            ]
        );
        data.invoke_reorder_requested("absent-agent".into(), "sample-user".into());
        assert_eq!(
            split.get().plugins.order,
            [
                "quota-a",
                "absent-agent",
                "quota-c",
                "sample-user",
                "sample-language",
                "example-agent",
                "quota-b"
            ]
        );
        assert_eq!(ids(), ["quota-a", "quota-c", "quota-b"]);
        // 加载失败的插件留在列表中，不进入额度分段。放在顺序断言之后，避免改写上面的顺序。
        write_user_plugin(
            &empty_dir,
            "broken-syntax",
            "[plugin]\napi_version = 1\nid = \n",
        );
        write_user_plugin(
            &empty_dir,
            "invalid-locale",
            r#"
[plugin]
api_version = 1
id = "invalid-locale"
name = "Invalid locale"
version = "1.0.0"
kind = "language"
[language]
code = "!"
[language.messages]
"示例" = "Example"
"#,
        );
        data.invoke_reload_requested();
        harness.pump_until(|| harness.row("broken-syntax").is_some());
        let invalid_language = harness.row("invalid-locale").unwrap();
        assert!(invalid_language.language);
        assert_eq!(invalid_language.group, PluginGroup::Failed);
        assert_eq!(ids(), ["quota-a", "quota-c", "quota-b"]);
        data.invoke_enable_toggled("quota-a".into(), true);
        assert!(data.get_consent_open());
        assert_eq!(data.get_consent().id, "quota-a");
        data.invoke_consent_declined();
        committed(&harness, &empty_writer, &view, "quota-a");
        assert!(data.get_quota_rows().row_data(0).unwrap().pending);
        data.invoke_enable_toggled("quota-a".into(), true);
        assert_eq!(data.get_consent().id, "quota-a");
        data.invoke_consent_accepted();
        committed(&harness, &empty_writer, &view, "quota-a");
        assert!(data.get_quota_rows().row_data(0).unwrap().enabled);
        data.invoke_enable_toggled("quota-a".into(), false);
        assert!(data.get_quota_rows().row_data(0).unwrap().enabled);
    }
    empty_writer.join().unwrap();

    let data_dir = root.join("data");
    write_user_plugin(&data_dir, "sample-user", &user_manifest("api.example.com"));
    write_user_plugin(
        &data_dir,
        "broken-syntax",
        "[plugin]\napi_version = 1\nid = \n",
    );
    write_user_plugin(
        &data_dir,
        "broken-rules",
        "[plugin]\napi_version = 99\nid = \"broken-rules\"\nname = \"Broken Rules\"\nversion = \"0.1.0\"\nkind = \"agent\"\n",
    );
    let db_path = data_dir.join("data.db");
    let writer = writer(&db_path);
    // 截留写入，让读取线程始终看到初始快照。打开目录的回复标记此前的读取已交付。
    {
        let (tx, rx) = crossbeam_channel::unbounded();
        let view = module(
            &harness,
            &data_dir,
            &db_path,
            tx,
            BUILTINS,
            Rc::clone(&settings),
        );
        let data = harness.data();
        view.borrow_mut().activate();
        harness.pump_until(|| !data.get_loading());
        data.invoke_expand_toggled("example-agent".into());
        let add = |index| {
            data.invoke_add_root_requested();
            data.set_root_id_index(index);
            data.invoke_add_root_confirmed();
            harness.pump_until(|| !data.get_picking());
        };
        let patch = || {
            let WriteRequest::PluginState { patch, .. } = rx.try_recv().unwrap() else {
                panic!("预期插件写入");
            };
            patch
        };
        view.borrow_mut().window_shown();
        data.invoke_enable_toggled("example-agent".into(), false);
        assert_eq!(patch().enabled, Some(false));
        data.invoke_open_folder_requested();
        harness.pump_until(|| data.get_open_failed());
        assert!(!harness.row("example-agent").unwrap().enabled);
        assert!(!data.get_consent_open());
        data.invoke_enable_toggled("example-agent".into(), true);
        assert_eq!(patch().enabled, Some(true));
        add(0);
        assert_eq!(patch().extra_roots.unwrap().len(), 1);
        data.invoke_reload_requested();
        data.invoke_open_folder_requested();
        harness.pump_until(|| data.get_open_failed());
        add(1);
        assert_eq!(patch().extra_roots.unwrap().len(), 2);
        for _ in 0..4 {
            view.borrow_mut().write_confirmed();
        }
        harness.pump_until(|| data.get_consent_open());
        assert_eq!(data.get_consent().id, "sample-user");
        data.invoke_consent_dismissed();
        data.set_open_failed(false);
    }
    let changes = Rc::new(RefCell::new(Vec::new()));
    let plugins = module(
        &harness,
        &data_dir,
        &db_path,
        writer.sender.clone(),
        BUILTINS,
        Rc::clone(&settings),
    );
    let recorded = Rc::clone(&changes);
    plugins
        .borrow_mut()
        .on_changed(move |change| recorded.borrow_mut().push(change));
    let saved = |id: &str| PluginsChanged::Saved { id: id.into() };

    // 打开主窗口：逐个询问待授权的用户插件
    harness.window.set_settings_open(false);
    plugins.borrow_mut().window_shown();
    std::thread::sleep(Duration::from_millis(500));
    harness.pump_until(|| harness.data().get_consent_open());
    let consent = harness.data().get_consent();
    assert_eq!(consent.id, "sample-user");
    assert!(consent.source_dir.ends_with("sample-user"));
    assert_eq!(
        consent.access.inputs.row_data(0).unwrap().default_value,
        "https://api.example.com/api"
    );
    assert!(added(&consent.access).is_empty());
    harness.render();
    harness.shot("consent-first");
    // 在产品可用的短窗口中构造真正超高的访问声明，验证内容区域实际滚动。
    let mut scroll_demo = consent.clone();
    let sample = scroll_demo.access.paths.row_data(0).unwrap();
    let paths: Vec<_> = (0..32)
        .map(|i| {
            let mut row = sample.clone();
            row.value = format!("{{fixture}}/scope-{i:02}/read-only-example").into();
            row
        })
        .collect();
    scroll_demo.access.paths = slint::ModelRc::new(slint::VecModel::from(paths));
    harness.data().set_consent(scroll_demo);
    harness.resize(920.0, 600.0);
    harness.shot("consent-small");
    let before = harness.render();
    harness
        .window
        .window()
        .dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(460.0, 300.0),
            delta_x: 0.0,
            delta_y: -240.0,
        });
    let after = harness.render();
    let scroll_rows = 220 * 920 * 3..410 * 920 * 3;
    assert_ne!(
        before[scroll_rows.clone()],
        after[scroll_rows],
        "授权访问列表应实际滚动"
    );
    harness.shot("consent-scrolled");
    harness.data().set_consent(consent);
    harness.resize(1160.0, 640.0);

    // Esc 关闭对话框，不写入状态
    harness.key(Key::Escape);
    assert!(!harness.data().get_consent_open());
    assert!(read_plugin_rows(&db_path).unwrap().is_empty());

    // 焦点默认在“保持停用”，回车即保持停用
    plugins.borrow_mut().window_shown();
    harness.pump_until(|| harness.data().get_consent_open());
    harness.render();
    harness.key(Key::Return);
    assert!(!harness.data().get_consent_open());
    committed(&harness, &writer, &plugins, "sample-user");
    let row = read_plugin_rows(&db_path).unwrap().remove(0);
    assert!(!row.enabled && row.approved_digest.is_none());
    assert_eq!(*changes.borrow(), [saved("sample-user")]);

    // 已拒绝的插件不再自动询问
    harness.window.set_settings_open(true);
    plugins.borrow_mut().window_shown();
    plugins.borrow_mut().activate();
    harness.pump_until(|| harness.row("sample-user").is_some_and(|row| row.pending));
    std::thread::sleep(Duration::from_millis(100));
    harness.pump();
    assert!(!harness.data().get_consent_open());

    let group = |id: &str| harness.row(id).unwrap().group;
    assert_eq!(group("example-agent"), PluginGroup::Found);
    assert_eq!(group("absent-agent"), PluginGroup::Missing);
    // 待授权的插件不按声明访问文件系统，无从发现数据
    assert_eq!(group("sample-user"), PluginGroup::Missing);
    assert_eq!(group("broken-syntax"), PluginGroup::Failed);
    assert_eq!(group("broken-rules"), PluginGroup::Failed);
    assert_eq!(harness.row("broken-rules").unwrap().name, "Broken Rules");
    assert_eq!(harness.row("broken-syntax").unwrap().name, "broken-syntax");
    assert_eq!(
        harness.row("sample-user").unwrap().origin,
        PluginOrigin::User
    );
    harness.visit_plugins();
    harness.shot("list");

    // 清单的 notice 带到行数据；没有 notice 的插件为空
    assert_eq!(
        harness.row("absent-agent").unwrap().notice,
        "示例插件的特别提示。"
    );
    assert_eq!(harness.row("example-agent").unwrap().notice, "");

    // 顺序：未列出的插件排在最后按标识排序；同组内两行交换位置并写入设置
    let ids = || {
        harness
            .data()
            .get_rows()
            .iter()
            .map(|row| row.id.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(),
        [
            "example-agent",
            "absent-agent",
            "sample-user",
            "broken-rules",
            "broken-syntax"
        ]
    );
    harness
        .data()
        .invoke_reorder_requested("sample-user".into(), "absent-agent".into());
    assert_eq!(
        ids(),
        [
            "example-agent",
            "sample-user",
            "absent-agent",
            "broken-rules",
            "broken-syntax"
        ]
    );
    let order = settings.get().plugins.order;
    assert!(
        order.iter().position(|id| id == "sample-user")
            < order.iter().position(|id| id == "absent-agent")
    );
    // 跨分组拖动不改变顺序
    harness
        .data()
        .invoke_reorder_requested("example-agent".into(), "absent-agent".into());
    assert_eq!(
        ids(),
        [
            "example-agent",
            "sample-user",
            "absent-agent",
            "broken-rules",
            "broken-syntax"
        ]
    );

    // 关闭开关不换组，条目留在原位；行就地更新，随后全程用键盘操作
    use i_slint_core::{
        accessibility::AccessibleStringProperty, item_tree::ParentItemTraversalMode,
        items::AccessibleRole, window::WindowInner,
    };
    let switch = settings_target::center(&harness.window, AccessibleRole::Switch, "Example Agent");
    harness.click(switch.x, switch.y);
    committed(&harness, &writer, &plugins, "example-agent");
    assert_eq!(group("example-agent"), PluginGroup::Found);
    harness.render();
    // 按真实 Tab 顺序找到该行开关，常规组内可聚焦控件随环境、插件与提醒数变化。
    let focused = (0..64).any(|_| {
        harness.key(Key::Tab);
        let mut item = WindowInner::from_pub(harness.window.window())
            .focus_item
            .borrow()
            .upgrade();
        while let Some(node) = item {
            if node.accessible_role() == AccessibleRole::Switch
                && node
                    .accessible_string_property(AccessibleStringProperty::Label)
                    .as_deref()
                    == Some("Example Agent")
            {
                return true;
            }
            item = node.parent_item(ParentItemTraversalMode::StopAtPopups);
        }
        false
    });
    assert!(focused, "Tab 应能抵达首个插件的开关");
    harness.key(" ");
    committed(&harness, &writer, &plugins, "example-agent");
    assert_eq!(group("example-agent"), PluginGroup::Found);
    assert!(harness.row("example-agent").unwrap().enabled);
    harness.render();
    harness.key(Key::Backtab);
    harness.key(" ");
    assert_eq!(harness.data().get_expanded_id(), "example-agent");
    harness.key(Key::Return);
    assert_eq!(harness.data().get_expanded_id(), "");

    // 加载失败：文件、行号与原因
    harness.data().invoke_expand_toggled("broken-syntax".into());
    let error = harness.data().get_errors().row_data(0).unwrap();
    assert_eq!(error.line, 3);
    assert!(harness.data().get_manifest_path().ends_with("plugin.toml"));
    harness.shot("failed-expanded");

    // 展开行：根目录、数据流与访问声明
    harness.data().invoke_expand_toggled("example-agent".into());
    harness.pump_until(|| !harness.data().get_stats_loading());
    assert!(!harness.data().get_stats_failed());
    assert_eq!(harness.data().get_streams().row_data(0).unwrap().files, "0");
    assert_eq!(harness.data().get_roots().row_count(), 1);
    harness.shot("expanded");

    // 添加根目录：先选所属 id，Esc 可取消
    harness.data().invoke_add_root_requested();
    assert!(harness.data().get_choosing_root_id());
    harness.render();
    harness.shot("root-id");
    harness.key(Key::Escape);
    assert!(!harness.data().get_choosing_root_id());
    assert!(harness.window.get_settings_open());

    harness.data().invoke_add_root_requested();
    harness.data().set_root_id_index(1);
    harness.data().invoke_add_root_confirmed();
    harness.pump_until(|| !harness.data().get_picking());
    committed(&harness, &writer, &plugins, "example-agent");
    let stored = || {
        read_plugin_rows(&db_path)
            .unwrap()
            .into_iter()
            .find(|row| row.id == "example-agent")
            .unwrap()
    };
    assert!(stored().enabled);
    // 候选 id 按清单顺序列出：logs、extra
    assert_eq!(
        stored().extra_roots,
        [ExtraRoot {
            id: Some("extra".into()),
            path: std::env::temp_dir(),
        }]
    );
    let manual = harness.data().get_roots().row_data(0).unwrap();
    assert!(manual.manual && !manual.missing);
    harness.shot("root-added");
    harness.data().invoke_remove_root_requested(0);
    committed(&harness, &writer, &plugins, "example-agent");
    assert!(stored().extra_roots.is_empty());

    // 启停
    harness
        .data()
        .invoke_enable_toggled("example-agent".into(), false);
    committed(&harness, &writer, &plugins, "example-agent");
    assert!(!stored().enabled);
    assert_eq!(group("example-agent"), PluginGroup::Found);
    harness
        .data()
        .invoke_enable_toggled("example-agent".into(), true);
    committed(&harness, &writer, &plugins, "example-agent");
    assert!(stored().enabled);
    // 内置插件不保存批准内容
    assert!(stored().approved_digest.is_none() && stored().approved_access.is_none());
    harness.data().invoke_expand_toggled("example-agent".into());

    // 关闭声明了用户级环境变量的插件先询问；此前对未声明变量的插件的启停与保持停用没有任何写入。
    assert!(env_writes(&env_received).is_empty());
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), false);
    assert!(harness.data().get_clear_prompt_open());
    assert_eq!(harness.data().get_clear_prompt_text(), "是否关闭示例能力？");
    harness.render();
    harness.shot("clear-prompt");
    // 询问期间再点开关不改变询问，也不发出写入
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), true);
    assert!(harness.data().get_clear_prompt_open());
    assert!(env_writes(&env_received).is_empty());
    // 选“同时关闭”才删除，根目录不存在也删除；删除排在关闭状态的写入确认之后：
    // 发出写入与写线程提交之后、确认之前都不删除。
    harness.data().invoke_clear_prompt_accepted();
    assert!(!harness.data().get_clear_prompt_open());
    assert!(env_writes(&env_received).is_empty());
    signalled(&harness, &writer, &plugins, "absent-agent");
    let absent = read_plugin_rows(&db_path)
        .unwrap()
        .into_iter()
        .find(|row| row.id == "absent-agent")
        .unwrap();
    assert!(!absent.enabled);
    assert!(env_writes(&env_received).is_empty());
    plugins.borrow_mut().write_confirmed();
    assert_eq!(env_writes(&env_received), [("EXAMPLE_FLAG".into(), None)]);
    // 较早发出的读取结果可能晚到，等界面回到刚提交的状态再继续操作。
    harness.pump_until(|| !harness.row("absent-agent").unwrap().enabled);
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), true);
    assert!(env_writes(&env_received).is_empty());
    committed(&harness, &writer, &plugins, "absent-agent");
    harness.pump_until(|| harness.row("absent-agent").unwrap().enabled);

    let absent_enabled = || {
        read_plugin_rows(&db_path)
            .unwrap()
            .into_iter()
            .find(|row| row.id == "absent-agent")
            .unwrap()
            .enabled
    };
    // “保持开启”：插件停用，变量保留
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), false);
    harness.data().invoke_clear_prompt_kept();
    assert!(!harness.data().get_clear_prompt_open());
    committed(&harness, &writer, &plugins, "absent-agent");
    assert!(!absent_enabled());
    assert!(env_writes(&env_received).is_empty());
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), true);
    committed(&harness, &writer, &plugins, "absent-agent");
    harness.pump_until(|| harness.row("absent-agent").unwrap().enabled);

    // Esc 等同“保持开启”
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), false);
    harness.render();
    harness.key(Key::Escape);
    assert!(!harness.data().get_clear_prompt_open());
    committed(&harness, &writer, &plugins, "absent-agent");
    assert!(!absent_enabled());
    assert!(env_writes(&env_received).is_empty());
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), true);
    committed(&harness, &writer, &plugins, "absent-agent");
    harness.pump_until(|| harness.row("absent-agent").unwrap().enabled);

    // 打开插件文件夹失败
    harness.data().invoke_open_folder_requested();
    harness.pump_until(|| harness.data().get_open_failed());

    // 未经授权的插件经开关弹出对话框，启用后写入批准摘要
    harness
        .data()
        .invoke_enable_toggled("sample-user".into(), true);
    assert!(harness.data().get_consent_open());
    assert!(!harness.row("sample-user").unwrap().enabled);
    harness.render();
    harness.key(Key::Tab);
    harness.key(Key::Return);
    assert!(!harness.data().get_consent_open());
    committed(&harness, &writer, &plugins, "sample-user");
    let approved = || {
        read_plugin_rows(&db_path)
            .unwrap()
            .into_iter()
            .find(|row| row.id == "sample-user")
            .unwrap()
    };
    let first_digest = approved().approved_digest.unwrap();
    assert!(approved().enabled);
    let first_access = approved().approved_access.unwrap();
    let saved_access: Value = serde_json::from_str(&first_access).unwrap();
    assert_eq!(saved_access["paths"].as_array().unwrap().len(), 3);
    assert_eq!(saved_access["hosts"], json!([]));
    assert_eq!(
        saved_access["inputs"],
        json!([{ "id": "base_url", "default": "https://api.example.com/api" }])
    );
    harness.pump_until(|| {
        harness
            .row("sample-user")
            .is_some_and(|row| row.group == PluginGroup::Missing)
    });

    // 声明变化须重新授权
    write_user_plugin(
        &data_dir,
        "sample-user",
        &expanded_manifest("接口地址", r#""quota.example.com""#),
    );
    changes.borrow_mut().clear();
    harness.data().invoke_reload_requested();
    assert_eq!(*changes.borrow(), [PluginsChanged::Reload]);
    harness.pump_until(|| harness.row("sample-user").is_some_and(|row| row.pending));
    assert!(!harness.row("sample-user").unwrap().enabled);
    plugins.borrow_mut().window_shown();
    harness.pump_until(|| harness.data().get_consent_open());
    let new_items = [
        "{home}/.sample-user-added",
        "archive/*.jsonl",
        "quota.example.com",
        "https://other.example.com/api",
    ];
    assert_eq!(added(&harness.data().get_consent().access), new_items);
    harness.resize(1160.0, 900.0);
    harness.shot("consent-changed");
    harness.resize(1160.0, 640.0);

    // 保持停用不改已保存的声明，再次启用时仍标出
    harness.data().invoke_consent_declined();
    committed(&harness, &writer, &plugins, "sample-user");
    assert_eq!(approved().approved_access.unwrap(), first_access);
    harness.data().invoke_expand_toggled("sample-user".into());
    assert_eq!(added(&harness.data().get_access()), new_items);
    harness
        .data()
        .invoke_enable_toggled("sample-user".into(), true);
    assert_eq!(added(&harness.data().get_consent().access), new_items);
    harness.data().invoke_consent_accepted();
    assert!(added(&harness.data().get_access()).is_empty());
    committed(&harness, &writer, &plugins, "sample-user");
    assert_ne!(approved().approved_digest.unwrap(), first_digest);
    assert_ne!(approved().approved_access.unwrap(), first_access);
    harness.data().invoke_expand_toggled("sample-user".into());

    // 展开超长名称与路径的插件
    harness.pump_until(|| harness.row("sample-user").is_some_and(|row| row.enabled));
    harness.data().invoke_expand_toggled("sample-user".into());
    harness.pump_until(|| !harness.data().get_stats_loading());
    harness.resize(1160.0, 900.0);
    harness.shot("long-text");
    harness.resize(920.0, 900.0);
    harness.shot("long-text-narrow");

    // 只改输入的显示名不算新增
    write_user_plugin(
        &data_dir,
        "sample-user",
        &expanded_manifest("服务地址", r#""quota.example.com", "second.example.com""#),
    );
    harness.data().invoke_reload_requested();
    harness.pump_until(|| harness.row("sample-user").is_some_and(|row| row.pending));
    harness
        .data()
        .invoke_enable_toggled("sample-user".into(), true);
    assert_eq!(
        added(&harness.data().get_consent().access),
        ["second.example.com"]
    );

    // 旧库中已批准但没有保存声明：没有可比对象
    writer
        .sender
        .send(WriteRequest::PluginState {
            id: "sample-user".into(),
            patch: PluginPatch {
                enabled: None,
                approved_digest: None,
                approved_access: Some(None),
                extra_roots: None,
                usage_digest: None,
                dedup_digest: None,
            },
        })
        .unwrap();
    signalled(&harness, &writer, &plugins, "sample-user");
    harness.pump_until(|| added(&harness.data().get_consent().access).is_empty());
    assert!(harness.data().get_consent_open());
    harness.data().invoke_consent_dismissed();

    // 写入发不出去：显示“保存失败”，状态保持不变
    drop(plugins);
    write_user_plugin(
        &data_dir,
        "sample-user",
        &user_manifest("third.example.com"),
    );
    let (dead, _) = crossbeam_channel::unbounded();
    let plugins = module(
        &harness,
        &data_dir,
        &db_path,
        dead,
        BUILTINS,
        Rc::clone(&settings),
    );
    harness.resize(1160.0, 640.0);
    plugins.borrow_mut().activate();
    harness.pump_until(|| harness.row("example-agent").is_some());
    harness
        .data()
        .invoke_enable_toggled("example-agent".into(), false);
    assert!(harness.data().get_save_failed());
    assert!(harness.row("example-agent").unwrap().enabled);
    harness.shot("save-failed");
    // 关闭没有保存成功时不删除变量
    harness
        .data()
        .invoke_enable_toggled("absent-agent".into(), false);
    assert!(harness.data().get_clear_prompt_open());
    harness.data().invoke_clear_prompt_accepted();
    assert!(harness.data().get_save_failed());
    assert!(harness.row("absent-agent").unwrap().enabled);
    assert!(env_writes(&env_received).is_empty());
    harness
        .data()
        .invoke_enable_toggled("sample-user".into(), true);
    harness.data().invoke_consent_accepted();
    assert!(harness.data().get_consent_open());
    harness.shot("consent-save-failed");

    drop(plugins);
    writer.join().unwrap();
    fs::remove_dir_all(&root).unwrap();
}

fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let stride = width as usize * 3;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in rgb.chunks(stride) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut zlib = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65_535).peekable();
    while let Some(chunk) = chunks.next() {
        zlib.push(u8::from(chunks.peek().is_none()));
        let length = chunk.len() as u16;
        zlib.extend_from_slice(&length.to_le_bytes());
        zlib.extend_from_slice(&(!length).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    let (mut low, mut high) = (1u32, 0u32);
    for &byte in &raw {
        low = (low + u32::from(byte)) % 65_521;
        high = (high + low) % 65_521;
    }
    zlib.extend_from_slice(&((high << 16) | low).to_be_bytes());

    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    for (kind, data) in [(b"IHDR", header), (b"IDAT", zlib), (b"IEND", Vec::new())] {
        png.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = png.len();
        png.extend_from_slice(kind);
        png.extend_from_slice(&data);
        let mut crc = !0u32;
        for &byte in &png[start..] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        png.extend_from_slice(&(!crc).to_be_bytes());
    }
    png
}
