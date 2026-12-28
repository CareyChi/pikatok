//! 设置的币种、外观、启动、数据、关于分段（U09）：经主窗口装配驱动，离屏渲染，不弹出窗口。
//!
//! 环境变量：
//! - `PIKATOK_SHOT_DIR`：把各分段与各状态的浅色、深色画面写入该目录；
//! - `PIKATOK_AUTOSTART_VERIFY=1`：实机写入当前用户的启动项并在结束时移除，
//!   启动项已存在时中止。

mod common;

use std::{
    cell::{Cell, RefCell},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::general::{
    UpdateCommands, attach_update_settings, refresh_rate_text,
};
use app::bridge::main_window::ui::{
    AboutData, AppearanceData, CurrencyData, DeveloperData, MainWindow, RangePreset, RefreshData,
    StartupData, StorageData, StoragePurgeState, Theme, ThemeMode, UpdateNoticeData,
};
use app::bridge::main_window::views::{MainViews, SharedSettings, ViewEnv};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection};
use app::rates::{ExchangeRates, RatesSnapshot, format_rate_status, set_current_snapshot};
use app::settings::{Currency, Settings, Theme as SettingsTheme, UpdateChannel};
use app::update_service::{UpdateServiceError, UpdateState};
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Account, DuplicatePolicy, FileState, Granularity, ServiceTier, TokenCounts, UsageRecord,
    WriteRequest,
};
use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType, TargetPixel,
};
use slint::platform::{
    EventLoopProxy, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, ModelRc, SharedString,
    VecModel,
};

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

/// 执行排队的界面任务，直到条件成立。
fn pump_until(tasks: &Receiver<Task>, what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    loop {
        if let Ok(task) = tasks.recv_timeout(Duration::from_millis(20)) {
            task();
        }
        slint::platform::update_timers_and_animations();
        if done() {
            return;
        }
        assert!(started.elapsed() < Duration::from_secs(20), "超时：{what}");
    }
}

fn pump_for(tasks: &Receiver<Task>, duration: Duration) {
    let started = Instant::now();
    pump_until(tasks, "等待", || started.elapsed() >= duration);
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

/// 渲染一帧；条件元素与焦点在渲染时才实例化。
fn render(adapter: &MinimalSoftwareWindow) -> (u32, u32, Vec<Rgb>) {
    slint::platform::update_timers_and_animations();
    let size = adapter.size();
    let mut buffer = vec![Rgb::default(); (size.width * size.height) as usize];
    adapter.request_redraw();
    adapter.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, size.width as usize);
    });
    (size.width, size.height, buffer)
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

fn press(window: &MainWindow, key: Key) {
    let text = SharedString::from(key);
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

/// 单击左侧锚点目录：0 插件、1 币种、2 外观、3 启动、4 数据、5 关于。
/// 插件与币种之间还有账户、提醒、刷新、配置四项锚点。
fn scroll_to(window: &MainWindow, adapter: &MinimalSoftwareWindow, anchor: u8) {
    render(adapter);
    let row = if anchor == 0 { 0 } else { anchor + 4 };
    let position = LogicalPosition::new(60.0, 80.0 + 8.0 + f32::from(row) * 32.0 + 14.0);
    let button = PointerEventButton::Left;
    window
        .window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    window.window().dispatch_event(WindowEvent::PointerExited);
}

fn click(window: &MainWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window
        .window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    window.window().dispatch_event(WindowEvent::PointerExited);
}

/// 动画结束后的画面。
fn settled(tasks: &Receiver<Task>, adapter: &MinimalSoftwareWindow) -> (u32, u32, Vec<Rgb>) {
    render(adapter);
    pump_for(tasks, Duration::from_millis(400));
    render(adapter)
}

/// 反复取画面，直到连续两帧像素完全相同才返回该帧；最多取 10 次。
fn stable(tasks: &Receiver<Task>, adapter: &MinimalSoftwareWindow) -> (u32, u32, Vec<Rgb>) {
    let mut previous = settled(tasks, adapter);
    for _ in 1..10 {
        let frame = settled(tasks, adapter);
        if frame
            .2
            .iter()
            .map(|p| p.0)
            .eq(previous.2.iter().map(|p| p.0))
        {
            return frame;
        }
        previous = frame;
    }
    panic!("画面未稳定");
}

/// 两帧之间不同像素的外接矩形：左、上、右、下（均含）。
fn changed_box(
    before: &(u32, u32, Vec<Rgb>),
    after: &(u32, u32, Vec<Rgb>),
) -> Option<(u32, u32, u32, u32)> {
    let width = before.0;
    before
        .2
        .iter()
        .zip(&after.2)
        .enumerate()
        .filter(|(_, (a, b))| a.0 != b.0)
        .map(|(index, _)| (index as u32 % width, index as u32 / width))
        .fold(None, |found, (x, y)| {
            Some(match found {
                None => (x, y, x, y),
                Some((left, top, right, bottom)) => {
                    (left.min(x), top.min(y), right.max(x), bottom.max(y))
                }
            })
        })
}

/// 只保留时间筛选行所在的像素行（`top` 起、高 `height`，全宽）；测试窗口缩放为 1。
fn range_row(frame: &(u32, u32, Vec<Rgb>), top: f32, height: f32) -> (u32, u32, Vec<Rgb>) {
    let (top, bottom) = (top.round() as usize, (top + height).round() as usize);
    let width = frame.0 as usize;
    (
        frame.0,
        (bottom - top) as u32,
        frame.2[top * width..bottom * width].to_vec(),
    )
}

/// 切换手动刷新间隔的取值，返回画面中随之变化的区域；控件不存在时为 `None`。
fn usage_select_area(
    window: &MainWindow,
    adapter: &MinimalSoftwareWindow,
    tasks: &Receiver<Task>,
) -> Option<(u32, u32, u32, u32)> {
    let refresh = window.global::<RefreshData>();
    let index = refresh.get_usage_index();
    let before = settled(tasks, adapter);
    refresh.set_usage_index((index + 2) % 5);
    let after = settled(tasks, adapter);
    refresh.set_usage_index(index);
    changed_box(&before, &after)
}

/// 切换定价自动获取间隔的取值，返回画面中随之变化的区域；控件不存在时为 `None`。
fn price_refresh_select_area(
    window: &MainWindow,
    adapter: &MinimalSoftwareWindow,
    tasks: &Receiver<Task>,
) -> Option<(u32, u32, u32, u32)> {
    let developer = window.global::<DeveloperData>();
    let index = developer.get_price_refresh_index();
    let before = settled(tasks, adapter);
    developer.set_price_refresh_index((index + 1) % 4);
    let after = settled(tasks, adapter);
    developer.set_price_refresh_index(index);
    changed_box(&before, &after)
}

/// 切换更新检测频率的取值，返回画面中随之变化的区域；控件不存在时为 `None`。
fn update_check_select_area(
    window: &MainWindow,
    adapter: &MinimalSoftwareWindow,
    tasks: &Receiver<Task>,
) -> Option<(u32, u32, u32, u32)> {
    let developer = window.global::<DeveloperData>();
    let index = developer.get_update_check_index();
    let before = settled(tasks, adapter);
    developer.set_update_check_index((index + 1) % 4);
    let after = settled(tasks, adapter);
    developer.set_update_check_index(index);
    changed_box(&before, &after)
}

/// 切换 Tab 键切换焦点开关，返回画面中随之变化的区域；控件不存在时为 `None`。
fn tab_focus_toggle_area(
    window: &MainWindow,
    adapter: &MinimalSoftwareWindow,
    tasks: &Receiver<Task>,
) -> Option<(u32, u32, u32, u32)> {
    let developer = window.global::<DeveloperData>();
    let enabled = developer.get_tab_focus();
    let before = settled(tasks, adapter);
    developer.set_tab_focus(!enabled);
    let after = settled(tasks, adapter);
    developer.set_tab_focus(enabled);
    changed_box(&before, &after)
}

fn set_settings_open(window: &MainWindow, open: bool) {
    window.set_settings_open(open);
    window.invoke_settings_toggled(open);
}

fn usage_record(dedup: u8, seconds: i64) -> (UsageRecord, DuplicatePolicy) {
    let record = UsageRecord {
        plugin_id: "synthetic-plugin".into(),
        stream_id: "main".into(),
        dedup: [dedup; 32],
        dedup_parts: Vec::new(),
        ts: Timestamp::from_second(seconds).unwrap(),
        model: "synthetic-model".into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: 100,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 10,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    };
    (record, DuplicatePolicy::Ignore)
}

/// 2019-03-01 与 2021-03-01 各一条请求。
fn seed(dir: &Path, db_path: &Path, pricer: &model::Pricer) {
    let mut connection = store::open(db_path).unwrap();
    let read_at = Timestamp::from_second(1_614_600_000).unwrap();
    let file = FileState {
        plugin_id: "synthetic-plugin".into(),
        stream_id: "main".into(),
        path: dir.join("synthetic.jsonl"),
        file_key: "key-1".into(),
        size: 2,
        mtime: read_at,
        offset: 2,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at,
    };
    store::rebuild_rollup(&mut connection, None, &TimeZone::UTC).unwrap();
    store::write_usage(
        &mut connection,
        &[
            usage_record(1, 1_551_441_600),
            usage_record(2, 1_614_600_000),
        ],
        store::UsageFile::State(&file),
        pricer,
        &TimeZone::UTC,
    )
    .unwrap();
}

fn requests(db_path: &Path) -> u64 {
    let range = store::DateRange {
        start: date(2000, 1, 1),
        end: date(2030, 1, 1),
    };
    store::query_usage_totals(&store::open_read_only(db_path).unwrap(), range, None)
        .unwrap()
        .requests
}

#[test]
fn general_settings_sections() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-general-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    let settings_path = dir.join("settings.toml");
    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));
    seed(&dir, &db_path, &pricer);

    let (tasks_sender, tasks) = unbounded();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: adapter.clone(),
        tasks: tasks_sender,
    }))
    .unwrap();
    let window = MainWindow::new().unwrap();
    window.set_tab_focus_enabled(true);
    window.show().unwrap();
    adapter.set_size(LogicalSize::new(1160.0, 640.0));
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));

    let writer = store::spawn_writer(
        store::open(&db_path).unwrap(),
        pricer.clone(),
        TimeZone::UTC,
    )
    .unwrap();
    let bridge = Bridge::new((), settings_path.clone(), None, writer.signals.clone()).unwrap();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("plugins"),
        env: plugin::Environment::current().unwrap(),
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

    let currency = window.global::<CurrencyData>();
    let appearance = window.global::<AppearanceData>();
    let startup = window.global::<StartupData>();
    let storage = window.global::<StorageData>();
    let developer = window.global::<DeveloperData>();

    // —— 三个新增设置的默认值 ——
    assert!(window.get_peak_pricing());
    assert!(settings.get().pricing.peak_pricing);
    assert_eq!(developer.get_price_refresh_index(), 2);
    assert_eq!(settings.get().pricing.refresh_minutes, 30);
    assert_eq!(developer.get_update_check_index(), 0);
    assert_eq!(settings.get().update.check_minutes, 5);
    assert!(!developer.get_tab_focus());
    assert!(!settings.get().developer.tab_focus);
    assert!(!window.get_tab_focus_enabled());

    // —— 打开设置：整体读取 ——
    window.set_settings_open(true);
    views.window_shown();
    pump_until(&tasks, "首次读取", || {
        !storage.get_hosts_loading() && startup.get_ready()
    });
    assert_eq!(currency.get_display_index(), 0);
    // 从未取得汇率时显示提示（ui.md §4.6）
    assert_eq!(currency.get_rate_text(), "从未取得汇率");

    // 汇率更新后设置页汇率行随之刷新
    let fetched_at = Timestamp::from_millisecond(1_765_355_400_000).unwrap();
    let sample_rates = ExchangeRates::from_usd_rates(
        fetched_at,
        &[
            (Currency::Cny, 7_200_000_000),
            (Currency::Eur, 950_000_000),
            (Currency::Jpy, 150_000_000_000),
            (Currency::Gbp, 780_000_000),
            (Currency::Hkd, 7_800_000_000),
            (Currency::Twd, 32_000_000_000),
            (Currency::Krw, 1_400_000_000_000),
            (Currency::Sgd, 1_340_000_000),
        ],
    )
    .unwrap();
    let snapshot = RatesSnapshot {
        rates: Some(sample_rates),
        last_failed: false,
    };
    set_current_snapshot(snapshot);
    refresh_rate_text(&window, &settings);
    let expected_rate = format_rate_status(Currency::Usd, &snapshot, &TimeZone::system());
    assert_eq!(currency.get_rate_text(), expected_rate);
    assert!(
        currency
            .get_rate_text()
            .starts_with("1 USD = 1.00 USD · 更新于 ")
    );
    set_current_snapshot(RatesSnapshot::default());
    assert_eq!(currency.get_file_error_line(), 0);
    assert!(!currency.get_read_failed());
    assert_eq!(appearance.get_theme_index(), 0);
    assert!(!storage.get_hosts_failed());
    let mut expected_hosts: std::collections::BTreeSet<String> = [
        "api.frankfurter.dev",
        "api.github.com",
        "github.com",
        "release-assets.githubusercontent.com",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let mut declared = app::price_sources::supplemental().unwrap();
    for &(_, manifest) in app::resources::builtin_plugins() {
        let manifest: plugin::Manifest = toml_edit::de::from_str(manifest).unwrap();
        if let Some(pricing) = manifest.pricing {
            declared.extend(pricing.source);
        }
    }
    for source in declared {
        expected_hosts.extend(source.hosts().expect("valid public pricing hosts"));
    }
    assert_eq!(
        storage
            .get_hosts()
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        expected_hosts.iter().cloned().collect::<Vec<_>>()
    );
    let about = window.global::<AboutData>();
    assert_eq!(about.get_version(), env!("CARGO_PKG_VERSION"));
    assert_eq!(about.get_update_text(), "");
    assert!(!about.get_update_busy());
    assert!(!about.get_update_automatic());
    assert_eq!(about.get_update_channel_index(), 0);

    // —— 账户变化后重读出站主机 ——
    let (plugin_id, mut expected) = app::resources::builtin_plugins()
        .iter()
        .find_map(|(_, text)| {
            let manifest = plugin::parse_manifest(text).unwrap();
            manifest.detect.as_ref()?;
            let hosts = manifest.quota?.hosts;
            (!hosts.is_empty()).then_some((manifest.plugin.id, hosts))
        })
        .unwrap();
    expected.extend(expected_hosts);
    expected.sort();
    expected.dedup();
    // 空库不再假设检测型客户端已安装。为这个合成账户先提交确认安装，再验证其出站声明。
    writer
        .sender
        .send(WriteRequest::PluginRegistered {
            id: plugin_id.clone(),
            installed: Some(true),
        })
        .unwrap();
    writer
        .sender
        .send(WriteRequest::AccountSave(Account {
            id: 0,
            plugin_id,
            auto: false,
            label: "示例账户".into(),
            inputs: Default::default(),
            secret_refs: Default::default(),
            refresh_secs: None,
            enabled: true,
            sort: 0,
        }))
        .unwrap();
    pump_until(&tasks, "出站主机", || {
        storage.get_hosts().row_count() == expected.len()
    });
    assert_eq!(
        storage.get_hosts().iter().collect::<Vec<_>>(),
        expected.iter().map(SharedString::from).collect::<Vec<_>>()
    );

    // —— 币种与主题 ——
    currency.set_display_index(2);
    currency.invoke_display_selected(2);
    assert_eq!(settings.get().money.display, Currency::Eur);
    currency.set_display_index(1);
    currency.invoke_display_selected(1);
    assert_eq!(settings.get().money.display, Currency::Cny);

    appearance.set_theme_index(2);
    appearance.invoke_theme_selected(2);
    assert_eq!(settings.get().general.theme, SettingsTheme::Dark);
    assert_eq!(window.global::<Theme>().get_mode(), ThemeMode::Dark);
    assert!(!currency.get_save_failed() && !appearance.get_save_failed());

    // 标题栏深浅色切换：切到与当前显示相反的颜色并写成固定颜色，设置页同步显示
    window.invoke_theme_toggle_requested();
    assert_eq!(settings.get().general.theme, SettingsTheme::Light);
    assert_eq!(window.global::<Theme>().get_mode(), ThemeMode::Light);
    assert_eq!(appearance.get_theme_index(), 1);
    window.invoke_theme_toggle_requested();
    assert_eq!(settings.get().general.theme, SettingsTheme::Dark);
    assert_eq!(window.global::<Theme>().get_mode(), ThemeMode::Dark);
    assert_eq!(appearance.get_theme_index(), 2);

    // —— 刷新间隔：选择即写入设置 ——
    let refresh = window.global::<RefreshData>();
    assert_eq!(refresh.get_usage_index(), 1);
    assert_eq!(refresh.get_quota_index(), 0);
    // 手动刷新间隔、定价自动获取间隔与 Tab 键切换焦点在开发者分段：未解锁时整页都没有这些控件
    assert!(!developer.get_unlocked());
    adapter.set_size(LogicalSize::new(1160.0, 4000.0));
    assert_eq!(usage_select_area(&window, &adapter, &tasks), None);
    assert_eq!(price_refresh_select_area(&window, &adapter, &tasks), None);
    assert_eq!(update_check_select_area(&window, &adapter, &tasks), None);
    assert_eq!(tab_focus_toggle_area(&window, &adapter, &tasks), None);
    adapter.set_size(LogicalSize::new(1160.0, 640.0));
    developer.set_unlocked(true);
    // 开发者锚点排在关于之后
    scroll_to(&window, &adapter, 6);
    assert!(price_refresh_select_area(&window, &adapter, &tasks).is_some());
    assert!(update_check_select_area(&window, &adapter, &tasks).is_some());
    assert!(tab_focus_toggle_area(&window, &adapter, &tasks).is_some());
    // “显示”按钮位于 Tab 键切换焦点开关的下两行，左缘与开关对齐：按开关的像素位置点击
    let (tab_left, tab_top, _, _) =
        tab_focus_toggle_area(&window, &adapter, &tasks).expect("解锁后应有 Tab 键切换焦点开关");
    let theme = window.global::<Theme>();
    let notice = window.global::<UpdateNoticeData>();
    let shown_before = notice.get_show_serial();
    let button_x = tab_left as f32 + theme.get_space_12();
    let row_step = theme.get_control_height() + theme.get_space_8();
    let notice_y = tab_top as f32 + row_step * 2.0 + theme.get_control_height() / 2.0;
    click(&window, button_x, notice_y);
    assert_eq!(notice.get_show_serial(), shown_before + 1);
    assert_eq!(notice.get_version(), about.get_version());
    // 气泡停留 5 秒后会自行收起；这里立即收起，免得它的倒计时细条干扰后续的像素比对
    notice.set_dismiss_serial(notice.get_dismiss_serial() + 1);
    // 在提示按钮下一行点击；只有 Windows 提供重放入口，测试不创建实际动画窗口。
    let replays = Rc::new(Cell::new(0));
    let count = Rc::clone(&replays);
    developer.on_replay_show_animation(move || count.set(count.get() + 1));
    click(&window, button_x, notice_y + row_step);
    assert_eq!(replays.get(), i32::from(cfg!(windows)));
    let (left, top, right, bottom) =
        usage_select_area(&window, &adapter, &tasks).expect("解锁后应有手动刷新间隔");
    let theme = window.global::<Theme>();
    let x = (left + right) as f32 / 2.0;
    let y = (top + bottom) as f32 / 2.0;
    click(&window, x, y);
    settled(&tasks, &adapter);
    // 第三项（10 秒）位于浮层而非布局中；编辑器在屏底时浮层可以向上翻转。
    let height = adapter
        .size()
        .to_logical(window.window().scale_factor())
        .height;
    let above = y - theme.get_control_height() / 2.0;
    let below = height - y - theme.get_control_height() / 2.0;
    let extent = 5.0 * theme.get_row_height_list();
    let top = if below < extent && above > below {
        (above - extent).max(0.0)
    } else {
        height - below
    };
    click(&window, x, top + theme.get_row_height_list() * 2.5);
    render(&adapter);
    assert_eq!(settings.get().general.usage_refresh_secs, 10);
    window.set_peak_pricing(false);
    window.invoke_peak_pricing_toggled(false);
    assert!(!settings.get().pricing.peak_pricing);
    developer.set_price_refresh_index(0);
    developer.invoke_price_refresh_selected(0);
    assert_eq!(settings.get().pricing.refresh_minutes, 5);
    developer.set_update_check_index(2);
    developer.invoke_update_check_selected(2);
    assert_eq!(settings.get().update.check_minutes, 30);
    developer.set_tab_focus(true);
    developer.invoke_tab_focus_toggled(true);
    assert!(settings.get().developer.tab_focus);
    assert!(window.get_tab_focus_enabled());
    refresh.invoke_quota_selected(6);
    assert_eq!(settings.get().quota.quota_refresh_secs, Some(0));
    pump_until(&tasks, "刷新间隔落盘", || {
        fs::read_to_string(&settings_path).is_ok_and(|text| {
            text.contains("usage_refresh_secs = 10")
                && text.contains("quota_refresh_secs = 0")
                && text.contains("peak_pricing = false")
                && text.contains("refresh_minutes = 5")
                && text.contains("check_minutes = 30")
                && text.contains("tab_focus = true")
        })
    });
    let (reloaded, issue) = Settings::load(&settings_path).unwrap();
    assert!(issue.is_none());
    assert!(!reloaded.pricing.peak_pricing);
    assert_eq!(reloaded.pricing.refresh_minutes, 5);
    assert_eq!(reloaded.update.check_minutes, 30);
    assert!(reloaded.developer.tab_focus);
    // 选回缺省：按插件建议，不再写该键
    refresh.invoke_quota_selected(0);
    assert_eq!(settings.get().quota.quota_refresh_secs, None);
    pump_until(&tasks, "清除额度查询间隔", || {
        fs::read_to_string(&settings_path).is_ok_and(|text| !text.contains("quota_refresh_secs"))
    });

    developer.set_unlocked(false);

    // —— 概览页峰谷开关：最小宽度与常用宽度下不与“自定义”重叠且右对齐 ——
    set_settings_open(&window, false);
    let theme = window.global::<Theme>();
    let (top, height) = (
        theme.get_titlebar_height() + theme.get_client_bar_height(),
        theme.get_range_row_height(),
    );
    for width in [window.get_window_min_width(), 1280.0] {
        adapter.set_size(LogicalSize::new(width, 732.0));
        window.set_active_preset(RangePreset::Today);
        let preset_before = range_row(&stable(&tasks, &adapter), top, height);
        window.set_active_preset(RangePreset::Custom);
        let preset_after = range_row(&stable(&tasks, &adapter), top, height);
        let custom_box =
            changed_box(&preset_before, &preset_after).expect("切换自定义范围应有像素变化");

        window.set_peak_pricing(true);
        let peak_before = range_row(&stable(&tasks, &adapter), top, height);
        window.set_peak_pricing(false);
        let peak_after = range_row(&stable(&tasks, &adapter), top, height);
        let peak_box = changed_box(&peak_before, &peak_after).expect("切换峰谷计价应有像素变化");

        assert!(
            peak_box.0 > custom_box.2,
            "宽度 {width} 下峰谷开关左缘 {} 不得与自定义按钮右缘 {} 重叠",
            peak_box.0,
            custom_box.2
        );
        let right_margin = width - peak_box.2 as f32;
        let expected_margin = window.global::<Theme>().get_space_16();
        assert!(
            (right_margin - expected_margin).abs() <= 2.0,
            "宽度 {width} 下峰谷开关右边距 {right_margin} 应与 {expected_margin} 对齐"
        );
    }
    window.set_active_preset(RangePreset::Last7d);
    adapter.set_size(LogicalSize::new(1160.0, 640.0));
    set_settings_open(&window, true);

    // —— 更新设置：自动检查开关与更新通道 ——
    about.set_update_automatic(true);
    about.invoke_automatic_toggled(true);
    assert_eq!(settings.get().update.automatic, cfg!(windows));
    about.set_update_channel_index(1);
    about.invoke_channel_selected(1);
    assert_eq!(settings.get().update.channel, Some(UpdateChannel::Nightly));
    pump_until(&tasks, "更新设置落盘", || {
        fs::read_to_string(&settings_path).is_ok_and(|text| {
            text.contains("channel = \"nightly\"")
                && (!cfg!(windows) || text.contains("automatic = true"))
        })
    });
    if !cfg!(windows) {
        let text = fs::read_to_string(&settings_path).unwrap();
        assert!(
            !text.contains("automatic = true"),
            "非 Windows 平台不应写入 automatic = true: {text}"
        );
    }

    // —— 关于分段：检查更新按钮与通道切换触发 check_now ——
    struct FakeUpdateCommands {
        checks: Rc<RefCell<Vec<UpdateChannel>>>,
    }

    impl UpdateCommands for FakeUpdateCommands {
        fn state(&self) -> UpdateState {
            UpdateState::Idle
        }

        fn check_now(&self, channel: UpdateChannel) -> Result<(), UpdateServiceError> {
            self.checks.borrow_mut().push(channel);
            Ok(())
        }

        fn on_change(&self, _listener: Box<dyn Fn(UpdateState) + Send>) {}
    }

    let checks = Rc::new(RefCell::new(Vec::new()));
    attach_update_settings(
        &window,
        Rc::new(FakeUpdateCommands {
            checks: Rc::clone(&checks),
        }),
        &settings,
    );
    about.invoke_check_requested();
    assert_eq!(*checks.borrow(), vec![UpdateChannel::Nightly]);
    about.set_update_channel_index(0);
    about.invoke_channel_selected(0);
    assert_eq!(settings.get().update.channel, Some(UpdateChannel::Release));
    assert_eq!(
        *checks.borrow(),
        vec![UpdateChannel::Nightly, UpdateChannel::Release]
    );

    // Daily forces auto-update without persisting or losing the stable-channel preference.
    if cfg!(windows) {
        about.set_update_automatic(false);
        about.invoke_automatic_toggled(false);
        assert!(!settings.get().update.automatic);
        about.invoke_channel_selected(1);
        pump_until(&tasks, "daily channel locks auto-update", || {
            about.get_update_automatic_locked() && about.get_update_automatic()
        });
        about.invoke_automatic_toggled(false);
        assert!(!settings.get().update.automatic);
        // 说明文字只在每日构建时出现在开关右侧
        scroll_to(&window, &adapter, 5);
        let forced = settled(&tasks, &adapter);
        about.set_update_automatic_locked(false);
        let unlocked = settled(&tasks, &adapter);
        about.set_update_automatic_locked(true);
        let (left, top, right, bottom) =
            changed_box(&unlocked, &forced).expect("锁定前后画面应不同");
        let theme = window.global::<Theme>();
        assert!((bottom - top) as f32 <= theme.get_control_height());
        // 开关宽 36：其右侧在正式版时只有底色，每日构建时有文字
        let beside = |frame: &(u32, u32, Vec<Rgb>)| {
            let mut colors = Vec::new();
            for y in top..=bottom {
                for x in left + 37..=right {
                    colors.push(frame.2[(y * frame.0 + x) as usize].0);
                }
            }
            colors.sort_unstable();
            colors.dedup();
            colors.len()
        };
        assert!(right > left + 100, "开关右侧应有说明文字");
        assert_eq!(beside(&unlocked), 1);
        assert!(beside(&forced) > 1);
        about.invoke_channel_selected(0);
        pump_until(
            &tasks,
            "stable channel restores the saved off preference",
            || !about.get_update_automatic_locked() && !about.get_update_automatic(),
        );
    }

    // 离开设置并确认币种与主题落盘
    set_settings_open(&window, false);
    pump_until(&tasks, "设置落盘", || {
        fs::read_to_string(&settings_path)
            .is_ok_and(|text| text.contains("CNY") && text.contains("dark"))
    });
    set_settings_open(&window, true);
    pump_until(&tasks, "再次读取", || startup.get_ready());

    // —— 清理：校验、确认与键盘 ——
    storage.set_purge_date("2020-13-01".into());
    storage.invoke_purge_requested();
    assert!(storage.get_date_invalid());
    assert_eq!(storage.get_purge_state(), StoragePurgeState::Idle);

    storage.set_purge_date("2020-01-01".into());
    storage.invoke_purge_requested();
    assert!(!storage.get_date_invalid());
    assert_eq!(storage.get_purge_state(), StoragePurgeState::Confirm);
    assert_eq!(storage.get_confirm_date(), "2020-01-01");
    // 焦点在“取消”上：Esc 只取消确认，再按一次才关闭设置
    scroll_to(&window, &adapter, 4);
    render(&adapter);
    press(&window, Key::Escape);
    assert_eq!(storage.get_purge_state(), StoragePurgeState::Idle);
    assert!(window.get_settings_open());
    render(&adapter);
    press(&window, Key::Escape);
    assert!(!window.get_settings_open());
    set_settings_open(&window, true);

    // 只用键盘确认：Shift+Tab 到“确认清理”后按空格
    storage.invoke_purge_requested();
    scroll_to(&window, &adapter, 4);
    storage.invoke_purge_cancelled();
    render(&adapter);
    storage.invoke_purge_requested();
    render(&adapter);
    press(&window, Key::Backtab);
    press(&window, Key::Space);
    assert_eq!(storage.get_purge_state(), StoragePurgeState::Running);
    pump_until(&tasks, "清理完成", || {
        storage.get_purge_state() == StoragePurgeState::Done
    });
    assert_eq!(requests(&db_path), 1);

    // —— 清理期间离开设置，回来后核对结果 ——
    storage.set_purge_date("2022-01-01".into());
    storage.invoke_purge_requested();
    storage.invoke_purge_confirmed();
    set_settings_open(&window, false);
    pump_until(&tasks, "第二次清理", || requests(&db_path) == 0);
    pump_for(&tasks, Duration::from_millis(300));
    assert_eq!(storage.get_purge_state(), StoragePurgeState::Running);
    set_settings_open(&window, true);
    pump_until(&tasks, "核对清理结果", || {
        storage.get_purge_state() == StoragePurgeState::Done
    });

    // —— 启动项实机写入（仅按需）——
    if std::env::var_os("PIKATOK_AUTOSTART_VERIFY").is_some() {
        pump_until(&tasks, "读取启动项", || startup.get_ready());
        assert!(!app::platform::autostart_enabled().unwrap(), "启动项已存在");
        for enable in [true, false] {
            startup.set_autostart(enable);
            startup.invoke_autostart_toggled(enable);
            assert!(!startup.get_ready());
            pump_until(&tasks, "写入启动项", || startup.get_ready());
            assert_eq!(app::platform::autostart_enabled().unwrap(), enable);
            assert_eq!(settings.get().general.autostart, enable);
            assert!(!startup.get_save_failed());
            println!("启动项写入验证：enable = {enable} 通过");
        }
    }

    // —— 设置文件解析失败：显示位置，保存失败 ——
    set_settings_open(&window, false);
    pump_for(&tasks, Duration::from_millis(300));
    let broken = "[general]\ntheme = ]\n";
    fs::write(&settings_path, broken).unwrap();
    set_settings_open(&window, true);
    pump_until(&tasks, "解析失败位置", || {
        currency.get_file_error_line() == 2
    });
    assert!(currency.get_file_error_column() > 1);
    currency.set_display_index(0);
    currency.invoke_display_selected(0);
    assert!(currency.get_save_failed());
    window.set_peak_pricing(true);
    window.invoke_peak_pricing_toggled(true);
    assert!(!window.get_peak_pricing());
    assert!(developer.get_save_failed());
    pump_for(&tasks, Duration::from_millis(300));
    assert_eq!(fs::read_to_string(&settings_path).unwrap(), broken);

    if let Some(out) = std::env::var_os("PIKATOK_SHOT_DIR") {
        screenshots(&PathBuf::from(out), &window, &adapter, &tasks);
    }

    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    writer.join().unwrap();
    // 信号线程在通道关闭后退出
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

fn screenshots(
    out: &Path,
    window: &MainWindow,
    adapter: &MinimalSoftwareWindow,
    tasks: &Receiver<Task>,
) {
    fs::create_dir_all(out).unwrap();
    let currency = window.global::<CurrencyData>();
    let appearance = window.global::<AppearanceData>();
    let startup = window.global::<StartupData>();
    let storage = window.global::<StorageData>();
    let theme = window.global::<Theme>();

    for (name, mode, index) in [("light", ThemeMode::Light, 1), ("dark", ThemeMode::Dark, 2)] {
        // 重建设置页后只改全局对象，画面内容全部为虚构值
        set_settings_open(window, false);
        pump_for(tasks, Duration::from_millis(200));
        set_settings_open(window, true);
        pump_until(tasks, "截图前读取", || {
            startup.get_ready() && !storage.get_hosts_loading()
        });
        theme.set_mode(mode);
        appearance.set_theme_index(index);
        currency.set_file_error_line(0);
        currency.set_save_failed(false);
        startup.set_autostart(true);
        storage.set_data_dir(r"C:\Users\example\AppData\Roaming\pikatok".into());
        storage.set_purge_state(StoragePurgeState::Idle);
        storage.set_purge_date("".into());
        let hosts: Vec<SharedString> = vec!["api.example.com".into(), "usage.example.com".into()];
        storage.set_hosts(ModelRc::new(VecModel::from(hosts)));

        let shot = |file: &str, anchor: u8| {
            scroll_to(window, adapter, anchor);
            write_png(&out.join(format!("{file}-{name}.png")), render(adapter));
        };
        for (file, anchor) in [
            ("currency", 1),
            ("appearance", 2),
            ("startup", 3),
            ("data", 4),
            ("about", 5),
        ] {
            shot(file, anchor);
        }

        let about = window.global::<AboutData>();
        about.set_open_failed(false);
        if cfg!(windows) {
            about.invoke_channel_selected(0);
            about.set_update_automatic(false);
            about.invoke_automatic_toggled(false);
            about.invoke_channel_selected(1);
            pump_until(tasks, "daily screenshot projection", || {
                about.get_update_automatic_locked() && about.get_update_automatic()
            });
            shot("automatic-daily-forced", 5);
            about.invoke_channel_selected(0);
            pump_until(tasks, "stable screenshot projection", || {
                !about.get_update_automatic_locked() && !about.get_update_automatic()
            });
            shot("automatic-stable-restored", 5);
        }
        for (file, text) in [
            ("about-checking", "正在检查更新…"),
            ("about-latest", "已是最新版本"),
            ("about-available", "发现新版本 0.2.0"),
            ("about-no-release", "暂无可用版本"),
            ("about-failed", "检查更新失败"),
        ] {
            about.set_update_text(text.into());
            shot(file, 5);
        }
        // 更新进行中：检查按钮禁用
        about.set_update_busy(true);
        shot("about-busy", 5);
        about.set_update_busy(false);
        // 没有可安装的更新包时另给“打开发行页”按钮
        about.set_update_release_url(
            "https://github.com/CareyChi/pikatok/releases/tag/v0.2.0".into(),
        );
        shot("about-release-page", 5);
        about.set_update_release_url("".into());
        about.set_open_failed(true);
        adapter.set_size(LogicalSize::new(960.0, 520.0));
        shot("about-open-failed-min", 5);
        adapter.set_size(LogicalSize::new(1160.0, 640.0));

        storage.set_purge_date("2026-06-01".into());
        storage.invoke_purge_requested();
        shot("data-confirm", 4);
        storage.set_purge_state(StoragePurgeState::Running);
        shot("data-running", 4);
        storage.set_purge_state(StoragePurgeState::Done);
        shot("data-done", 4);

        currency.set_read_failed(true);
        currency.set_file_error_line(2);
        currency.set_file_error_column(9);
        currency.set_rate_text("1 USD = 7.20 CNY · 更新于 12-10 08:30".into());
        currency.set_save_failed(true);
        appearance.set_save_failed(true);
        startup.set_ready(false);
        startup.set_read_failed(true);
        startup.set_save_failed(true);
        storage.set_open_failed(true);
        storage.set_purge_state(StoragePurgeState::Idle);
        storage.set_date_invalid(true);
        storage.set_purge_failed(true);
        storage.set_hosts(ModelRc::default());
        storage.set_hosts_failed(true);
        shot("errors", 1);
        shot("errors-data", 4);

        storage.set_open_failed(false);
        storage.set_date_invalid(false);
        storage.set_purge_failed(false);
        storage.set_hosts_failed(false);
        storage.set_data_dir(
            format!(
                r"D:\Example\{}pikatok\data",
                "VeryLongFolderName\\".repeat(10)
            )
            .into(),
        );
        let long = format!("{}.example.com:8443", "very-long-relay-host".repeat(5));
        storage.set_hosts(ModelRc::new(VecModel::from(vec![SharedString::from(long)])));
        shot("data-long", 4);

        // 最小窗口
        adapter.set_size(LogicalSize::new(960.0, 520.0));
        shot("data-long-min", 4);
        adapter.set_size(LogicalSize::new(1160.0, 640.0));
        currency.set_read_failed(false);
        startup.set_read_failed(false);
    }
}
