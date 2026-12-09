//! 价格页在线更新的各状态与应用流程（ui.md §4.5；pricing.md §8.1）。HTTP 用假实现，不联网。
//!
//! 环境变量 `PIKATOK_SHOT_DIR`：把各状态的浅色、深色画面写入该目录。

mod common;

use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::ui::{
    MainView, MainWindow, PricingData, PricingUpdateFailure, PricingUpdateState, Theme, ThemeMode,
};
use app::bridge::main_window::views::{MainViews, SharedSettings, ViewEnv};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::{Receiver, Sender, unbounded};
use model::QuotaErrorKind;
use pricing::UPDATE_FILE;
use quota::{HttpClient, HttpRequest, HttpResponse, QuotaError};
use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, Model,
    platform::{
        EventLoopProxy, Platform, PlatformError, WindowAdapter, WindowEvent,
        software_renderer::{
            MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType, TargetPixel,
        },
    },
};

/// 返回当前设定响应的客户端，记录请求次数，不访问网络。
struct FakeHttp {
    reply: Mutex<Result<(u16, String), QuotaErrorKind>>,
    calls: Mutex<usize>,
}

impl FakeHttp {
    fn serve(&self, reply: Result<(u16, String), QuotaErrorKind>) {
        *self.reply.lock().unwrap() = reply;
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl HttpClient for FakeHttp {
    fn send(&self, _: &HttpRequest, _: Duration) -> Result<HttpResponse, QuotaError> {
        *self.calls.lock().unwrap() += 1;
        match self.reply.lock().unwrap().clone() {
            Ok((status, body)) => Ok(HttpResponse {
                status,
                location: None,
                body: body.into_bytes(),
            }),
            Err(kind) => Err(QuotaError {
                kind,
                message: "虚构错误".into(),
            }),
        }
    }
}

type Task = Box<dyn FnOnce() + Send>;

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    tasks: Sender<Task>,
}

struct Proxy(Sender<Task>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(&self, event: Task) -> Result<(), slint::EventLoopError> {
        self.0
            .send(event)
            .map_err(|_| slint::EventLoopError::EventLoopTerminated)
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
        let keep = 255 - u32::from(color.alpha);
        for (value, add) in self.0.iter_mut().zip([color.red, color.green, color.blue]) {
            *value = (u32::from(add) + u32::from(*value) * keep / 255).min(255) as u8;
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
    fn data(&self) -> PricingData<'_> {
        self.window.global::<PricingData>()
    }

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

    /// 在给定位置向下滚动滚轮。
    fn scroll(&self, x: f32, y: f32, delta_y: f32) {
        self.render();
        let position = LogicalPosition::new(x, y);
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y,
        });
        window.dispatch_event(WindowEvent::PointerExited);
        self.render();
    }

    fn click(&self, x: f32, y: f32) {
        self.render();
        let position = LogicalPosition::new(x, y);
        let button = slint::platform::PointerEventButton::Left;
        let window = self.window.window();
        window.dispatch_event(WindowEvent::PointerPressed { position, button });
        window.dispatch_event(WindowEvent::PointerReleased { position, button });
        window.dispatch_event(WindowEvent::PointerExited);
        self.render();
    }

    fn check(&self, expected: PricingUpdateState) {
        self.data().invoke_check_update();
        assert_eq!(self.data().get_update_state(), PricingUpdateState::Checking);
        self.pump_until("检查结果", || {
            self.data().get_update_state() == expected
        });
    }

    fn changes(&self) -> Vec<(String, bool)> {
        self.data()
            .get_update_changes()
            .iter()
            .map(|item| (item.name.into(), item.added))
            .collect()
    }

    fn lists(&self, id: &str) -> bool {
        self.data().get_models().iter().any(|model| model.id == id)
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

/// 虚构价格表：每个 id 一个模型。
fn prices(ids: &[String], checked: &str) -> String {
    let models: Vec<_> = ids
        .iter()
        .map(|id| {
            format!(
                r#"{{
  "id": "{id}",
  "name": "Display {id}",
  "match": ["{id}"],
  "provider": "example",
  "currency": "USD",
  "basis": "prompt_total",
  "source_url": "https://example.com/pricing",
  "checked": "{checked}",
  "prices": [
    {{"from": "2026-01-01", "service_tier": "standard", "input": "1.00", "output": "2.00"}}
  ]
}}"#
            )
        })
        .collect();
    format!(r#"{{"models": [{}]}}"#, models.join(","))
}

#[test]
fn price_update_states_apply_and_recheck() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-price-ui-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());
    let shots = std::env::var_os("PIKATOK_SHOT_DIR").map(PathBuf::from);
    if let Some(shots) = &shots {
        fs::create_dir_all(shots).unwrap();
    }

    // 已保存过一次更新，之后的下载内容使其中两个模型“变化”
    let existing = [
        "example-existing".to_owned(),
        "example-existing-with-a-very-long-model-identifier-20261208".to_owned(),
    ];
    fs::write(dir.join(UPDATE_FILE), prices(&existing, "2026-01-01")).unwrap();
    let mut incoming = existing.to_vec();
    incoming.extend((1..=30).map(|index| format!("example-new-model-{index:02}")));
    let published = prices(&incoming, "2026-02-01");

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
    window.global::<Theme>().set_mode(ThemeMode::Light);

    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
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
            db_path,
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );
    let http = Arc::new(FakeHttp {
        reply: Mutex::new(Ok((404, String::new()))),
        calls: Mutex::new(0),
    });
    let reprices = Rc::new(Cell::new(0));
    {
        let mut pricing = views.pricing().borrow_mut();
        pricing.set_http_client(http.clone());
        let count = Rc::clone(&reprices);
        pricing.set_reprice_trigger(Box::new(move || count.set(count.get() + 1)));
    }
    let screen = Screen {
        window,
        adapter,
        tasks,
        shots,
    };
    let data = screen.data();

    views.window_shown();
    screen.window.invoke_switch_view(MainView::Pricing);
    screen.window.set_active_view(MainView::Pricing);
    screen.pump_until("价格表读取", || screen.lists("example-existing"));
    assert_eq!(data.get_update_state(), PricingUpdateState::Idle);
    assert_eq!(http.calls(), 0, "未点击时不联网");
    screen.shot("price-update-idle");

    // 按钮位于左栏底部，鼠标点击发起检查
    screen.click(130.0, 640.0 - 26.0);
    assert_eq!(data.get_update_state(), PricingUpdateState::Checking);
    screen.shot("price-update-checking");
    screen.pump_until("暂无发布", || {
        data.get_update_state() == PricingUpdateState::NotPublished
    });
    assert_eq!(http.calls(), 1);
    screen.shot("price-update-not-published");

    http.serve(Err(QuotaErrorKind::Network));
    screen.check(PricingUpdateState::Failed);
    assert_eq!(data.get_update_failure(), PricingUpdateFailure::Network);
    screen.shot("price-update-failed-network");
    http.serve(Ok((503, String::new())));
    screen.check(PricingUpdateState::Failed);
    assert_eq!(data.get_update_failure(), PricingUpdateFailure::Status);
    assert_eq!(data.get_update_status(), 503);
    screen.shot("price-update-failed-status");
    http.serve(Ok((200, "不是价格表".into())));
    screen.check(PricingUpdateState::Failed);
    assert_eq!(data.get_update_failure(), PricingUpdateFailure::Response);

    http.serve(Ok((200, prices(&existing, "2026-01-01"))));
    screen.check(PricingUpdateState::NoChanges);
    screen.shot("price-update-no-changes");

    // 长列表与取消
    http.serve(Ok((200, published.clone())));
    screen.check(PricingUpdateState::Available);
    let changes = screen.changes();
    assert_eq!(changes.len(), 32);
    assert_eq!(changes[0], ("Display example-existing".into(), false));
    assert_eq!(changes[2], ("Display example-new-model-01".into(), true));
    screen.shot("price-update-available");
    screen.scroll(330.0, 460.0, -2000.0);
    screen.shot("price-update-available-scrolled");
    data.invoke_cancel_update();
    assert_eq!(data.get_update_state(), PricingUpdateState::Idle);
    assert!(screen.changes().is_empty());
    assert!(!screen.lists("example-new-model-01"));

    // 确认前内置层变化：丢弃并重新检查
    screen.check(PricingUpdateState::Available);
    let calls = http.calls();
    fs::write(dir.join(UPDATE_FILE), prices(&existing, "2026-03-01")).unwrap();
    data.invoke_apply_update();
    assert_eq!(data.get_update_state(), PricingUpdateState::Applying);
    screen.shot("price-update-applying");
    screen.pump_until("重新检查", || {
        data.get_update_state() == PricingUpdateState::Available && http.calls() == calls + 1
    });
    assert_eq!(screen.changes().len(), 30);
    assert_eq!(reprices.get(), 0);

    // 保存失败：保留待确认列表
    let file = dir.join(UPDATE_FILE);
    fs::remove_file(&file).unwrap();
    fs::write(&file, prices(&existing, "2026-03-01")).unwrap();
    let mut permissions = fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&file, permissions.clone()).unwrap();
    data.invoke_apply_update();
    screen.pump_until("保存结束", || {
        data.get_update_state() != PricingUpdateState::Applying
    });
    let save_failed = data.get_update_apply_failed();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    if file.exists() {
        fs::set_permissions(&file, permissions).unwrap();
    }
    if cfg!(windows) {
        assert!(save_failed, "只读文件不可被替换");
        assert_eq!(data.get_update_state(), PricingUpdateState::Available);
        assert_eq!(reprices.get(), 0);
        screen.shot("price-update-save-failed");

        data.invoke_apply_update();
        screen.pump_until("应用完成", || {
            data.get_update_state() == PricingUpdateState::Idle
        });
    }

    // 应用后保存、重载列表并触发一次后台重算
    screen.pump_until("列表重载", || screen.lists("example-new-model-01"));
    assert_eq!(reprices.get(), 1);
    assert!(
        fs::read_to_string(&file)
            .unwrap()
            .contains("example-new-model-30")
    );
    screen.shot("price-update-applied");

    // 更新文件无效：报告错误并忽略该文件
    fs::write(&file, "[[model]\nid = broken").unwrap();
    screen.window.invoke_switch_view(MainView::Overview);
    screen.window.invoke_switch_view(MainView::Pricing);
    screen.pump_until("更新文件错误", || !data.get_update_error().is_empty());
    assert!(!screen.lists("example-new-model-01"));
    assert!(data.get_override_error().is_empty());
    screen.shot("price-update-file-invalid");

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop(signals_tx);
    drop(writes);
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
