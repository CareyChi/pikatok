#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::{
    cell::{Cell, RefCell},
    error::Error,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
    rc::{Rc, Weak},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use app::accounts::split_account_signals;
use app::bridge::{
    Bridge, SettingsFile,
    main_window::{
        DailySeriesLoader, LogicalDimensions, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, RangeRulerState,
        RangeSeries, WindowGeometry,
        accounts::AccountsTarget,
        clamp_window_size,
        date_range::{format_local_minute, parse_local_minute},
        effective_min_window_size,
        plugins::PluginsChanged,
        range_chart::{apply_chart_metric, sync_chart},
        range_model::{RangeSelection, RangeSnapshot},
        range_series_reader_at, ruler_error_text,
        ui::{
            MainWindow, PanelWindow, PluginIcons, RangePreset, ResizeEdge, StartupData, Theme,
            ThemeMode,
        },
        update_ui,
        views::{MainViews, Navigation, SharedSettings, ViewEnv},
        work_area_logical_size,
    },
    panel::{PanelController, PanelFrame, PanelSignal, database_query},
    panel_quota::{self, QuotaUiConfig},
    plugin_icons::{self, PluginIconCache},
};
use app::data_dir::{Platform, resolve_data_dir};
use app::logging::{Logger, log_update};
use app::platform::{
    PanelHover, PhysicalRect, apply_window_frame, install_resize_frame, reduce_motion_enabled,
};
use app::pricing_service::{
    PricingService, PricingServiceConfig, spawn_pricing_service, split_pricing_signals,
};
use app::pricing_sync::{initial_pricer, sync_pricing};
use app::profiles::split_profile_signals;
#[cfg(all(test, windows))]
use app::quota_service::spawn_quota_service;
use app::quota_service::{
    QuotaControl, QuotaIo, QuotaService, QuotaServiceConfig, spawn_quota_service_with_refresh,
};
use app::rates::{RatesService, RatesServiceConfig, spawn_rates_service};
use app::resources;
use app::secrets::SystemSecretStore;
use app::settings::{Settings, Theme as SettingsTheme};
use app::single_instance::{SingleInstance, Stopper};
use app::tray::{TrayAction, TrayStartup, create_tray};
use app::update_service::{UpdateHandle, UpdateServiceConfig, spawn as spawn_update_service};
use app::usage::{StartupReport, UsageConfig, UsageThread, load_usage_plugins};
#[cfg(windows)]
use app::{
    update_check::apply::{self, Handoff},
    update_service::{
        AutoUpdateBlock, AutoUpdateGateOutcome, AutoUpdateSnapshot, RestartPage,
        RestartPresentation, StartupHandoff,
    },
};
use crossbeam_channel::{Receiver, Sender, unbounded};
use ingest::IngestError;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{
    CloseRequestResponse, ComponentHandle, LogicalSize, ModelRc, PhysicalPosition, VecModel,
    WindowPosition, WindowSize,
};
use store::{ChangeSignal, StoreError};

enum PricingEvent {
    FetchStarted,
    Sources(app::price_sources::FetchReport),
    Progress(u64, u64),
    Finished(Result<(), String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PluginWrite {
    Settings,
    Detection,
    Other,
}

struct WriteForwarder {
    sender: Sender<model::WriteRequest>,
    ui_sender: Sender<model::WriteRequest>,
    plugin_requests: Receiver<PluginWrite>,
    thread: JoinHandle<()>,
}

/// 所有写请求经此转发，以写入顺序关联插件设置的提交确认。
fn forward_writes(writer: Sender<model::WriteRequest>) -> io::Result<WriteForwarder> {
    let (sender, mut requests) = unbounded();
    let (ui_sender, mut ui_requests) = unbounded();
    let (plugin_tx, plugin_requests) = unbounded();
    let thread = thread::Builder::new()
        .name("pikatok-write-forwarder".into())
        .spawn(move || {
            let mut open = 2;
            while open > 0 {
                let (request, ui) = crossbeam_channel::select! {
                    recv(requests) -> request => (request, false),
                    recv(ui_requests) -> request => (request, true),
                };
                match request {
                    Ok(request) => {
                        // 保留用量导入的写队列背压，避免转发器把批次堆到写线程队列。
                        while !writer.is_empty() {
                            thread::sleep(Duration::from_millis(1));
                        }
                        let origin = match &request {
                            model::WriteRequest::PluginState { .. } => Some(if ui {
                                PluginWrite::Settings
                            } else {
                                PluginWrite::Other
                            }),
                            model::WriteRequest::PluginRegistered { .. }
                            | model::WriteRequest::PluginUsageDiscovered { .. } => {
                                Some(PluginWrite::Detection)
                            }
                            _ => None,
                        };
                        if let Some(origin) = origin {
                            let _ = plugin_tx.send(origin);
                        }
                        if writer.send(request).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        if ui {
                            ui_requests = crossbeam_channel::never();
                        } else {
                            requests = crossbeam_channel::never();
                        }
                        open -= 1;
                    }
                }
            }
        })?;
    Ok(WriteForwarder {
        sender,
        ui_sender,
        plugin_requests,
        thread,
    })
}

fn split_plugin_signals(
    signals: Receiver<ChangeSignal>,
    plugin_requests: Receiver<PluginWrite>,
) -> io::Result<(Receiver<ChangeSignal>, Receiver<PluginWrite>)> {
    let (forward, forwarded) = unbounded();
    let (confirmed, confirmations) = unbounded();
    thread::Builder::new()
        .name("pikatok-plugin-signals".into())
        .spawn(move || {
            for signal in signals {
                if matches!(signal, ChangeSignal::PluginChanged { .. })
                    && let Ok(origin @ (PluginWrite::Settings | PluginWrite::Detection)) =
                        plugin_requests.recv()
                {
                    let _ = confirmed.send(origin);
                    wake_ui();
                }
                let _ = forward.send(signal);
            }
        })?;
    Ok((forwarded, confirmations))
}

/// 写线程只在请求通道关闭或处理出错时退出，两者都会使变更信号通道断开。
/// 正常关闭时界面循环已结束，此处的断开只在界面运行中才表示写线程意外退出。
fn watch_writer_signals(
    signals: Receiver<ChangeSignal>,
    wake: impl Fn() + Send + 'static,
) -> io::Result<(Receiver<ChangeSignal>, Receiver<()>)> {
    let (forward, forwarded) = unbounded();
    let (closed_tx, closed) = unbounded();
    thread::Builder::new()
        .name("pikatok-writer-watch".into())
        .spawn(move || {
            for signal in signals {
                // 接收端随界面退出释放。
                let _ = forward.send(signal);
            }
            let _ = closed_tx.send(());
            wake();
        })?;
    Ok((forwarded, closed))
}

const GEOMETRY_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
/// 面板可见时读取扫描进度、更新倒计时与判定指针离开的间隔。
const PANEL_TICK: Duration = Duration::from_millis(100);
/// 电量面板渐显渐隐的时长与帧间隔（ui.md §2.3）。
const PANEL_FADE_IN: Duration = Duration::from_millis(100);
const PANEL_FADE_OUT: Duration = Duration::from_millis(160);
const PANEL_FADE_FRAME: Duration = Duration::from_millis(16);
/// 主窗口遮蔽后等待首帧的上限。
#[cfg(target_os = "windows")]
const MAIN_WINDOW_FIRST_PAINT_TIMEOUT: Duration = Duration::from_millis(300);

struct UpdateNotice {
    pending: Option<String>,
    writer: Sender<Option<String>>,
    /// 待提示的静默更新失败版本号（仅存内存，不写 app_state）。
    pending_failure: Option<String>,
    /// 本次运行已提示过的失败版本号（每个版本只提示一次）。
    notified_failures: std::collections::HashSet<String>,
    /// 显示前复核失败记录是否仍在内存中。
    read_failure: Option<Box<dyn Fn() -> Option<app::update_service::AutoUpdateFailure>>>,
    generation: u64,
    showing: bool,
}

impl UpdateNotice {
    fn save(&self) {
        if let Err(error) = self.writer.send(self.pending.clone()) {
            eprintln!("提交自动升级提示标记失败：{error}");
        }
    }

    fn has_pending(&self) -> bool {
        self.pending.is_some() || (!self.showing && self.pending_failure.is_some())
    }

    fn record_failure(&mut self, failure: Option<&app::update_service::AutoUpdateFailure>) -> bool {
        match failure {
            Some(failure) if !self.notified_failures.contains(&failure.version) => {
                let changed = self.pending_failure.as_deref() != Some(failure.version.as_str());
                self.pending_failure = Some(failure.version.clone());
                changed
            }
            Some(_) => false,
            None => {
                self.pending_failure = None;
                false
            }
        }
    }

    fn apply_step(
        &mut self,
        window: &app::update_service::NoticeWindow,
        show: impl FnOnce(String, bool),
    ) {
        use app::update_service::NoticeAction;
        match window.consume(&mut self.pending) {
            NoticeAction::Show(version) => {
                show(version, false);
                self.showing = true;
                self.save();
                return;
            }
            NoticeAction::Delete => {
                self.save();
            }
            NoticeAction::Wait => {}
        }
        if self.showing
            || !window.visible
            || window.minimized
            || !window.focused
            || !window.painted
            || window.card_mode
        {
            return;
        }
        if let Some(read) = &self.read_failure {
            let current = read();
            if self.pending_failure.as_deref() != current.as_ref().map(|f| f.version.as_str()) {
                self.pending_failure = None;
            }
        }
        let Some(version) = self.pending_failure.take() else {
            return;
        };
        if self.notified_failures.insert(version.clone()) {
            show(version, true);
            self.showing = true;
        }
    }
}

fn sync_auto_failure_notice(
    main: &MainWindow,
    failure: Option<&app::update_service::AutoUpdateFailure>,
) {
    let request = UPDATE_NOTICE.with_borrow_mut(|state| {
        state
            .as_mut()
            .is_some_and(|state| state.record_failure(failure))
    });
    if request {
        request_notice_frame(main);
    }
}

fn request_notice_frame(main: &MainWindow) {
    if UPDATE_NOTICE.with_borrow(|state| state.as_ref().is_some_and(UpdateNotice::has_pending)) {
        main.window().request_redraw();
    }
}

fn dismiss_notice(main: &MainWindow) {
    UPDATE_NOTICE.with_borrow_mut(|state| {
        let Some(state) = state else { return };
        state.generation = state.generation.wrapping_add(1);
        if std::mem::take(&mut state.showing) {
            let data = main.global::<app::bridge::main_window::ui::UpdateNoticeData>();
            data.set_dismiss_serial(data.get_dismiss_serial().wrapping_add(1));
        }
    });
}

// 与面板揭幕一致，等 RedrawRequested 返回、Slint 绘制后再检查前台状态。
fn notice_after_paint(main: &slint::Weak<MainWindow>) {
    use app::update_service::NoticeWindow;
    #[cfg(windows)]
    if UPDATE_HANDOFF_BUSY.get() {
        return;
    }
    let Some(generation) = UPDATE_NOTICE.with_borrow(|state| {
        let state = state.as_ref()?;
        state.has_pending().then_some(state.generation)
    }) else {
        return;
    };
    let main = main.clone();
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(main) = main.upgrade() else { return };
        let Some((minimized, focused)) = main
            .window()
            .with_winit_window(|w| (w.is_minimized() == Some(true), w.has_focus()))
        else {
            return;
        };
        UPDATE_NOTICE.with_borrow_mut(|state| {
            let Some(state) = state else { return };
            let window = NoticeWindow {
                visible: main.window().is_visible(),
                minimized,
                focused,
                painted: generation == state.generation,
                card_mode: main.get_update_card_mode(),
            };
            state.apply_step(&window, |version, failed| {
                let data = main.global::<app::bridge::main_window::ui::UpdateNoticeData>();
                data.set_failed(failed);
                data.set_version(version.into());
                data.set_show_serial(data.get_show_serial().wrapping_add(1));
            });
        });
    });
}

thread_local! {
    static UPDATE_NOTICE: RefCell<Option<UpdateNotice>> = const { RefCell::new(None) };
    /// 界面线程的事件处理：各事件源把数据放进通道后唤醒它。
    static UI_PUMP: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
    /// 界面线程持有的共享设置弱引用，供跨线程事件投递回事件循环时读取。
    static UI_SETTINGS: RefCell<Weak<SharedSettings>> = const { RefCell::new(Weak::new()) };
    /// 正在创建电量面板：它的原生窗口显示时不抢焦点（ui.md §3.2）。
    static CREATING_PANEL: Cell<bool> = const { Cell::new(false) };
    #[cfg(windows)]
    static HANDOFF_PLATFORM_READY: RefCell<Option<HandoffPlatformReady>> = const { RefCell::new(None) };
    #[cfg(windows)]
    static HANDOFF_STARTUP_ERROR: RefCell<Option<Box<dyn Error>>> = const { RefCell::new(None) };
    #[cfg(windows)]
    static LAST_UI_ACTIVITY: Cell<Option<Instant>> = const { Cell::new(None) };
    #[cfg(windows)]
    static MAIN_WINDOW_FOCUSED: Cell<bool> = const { Cell::new(false) };
    #[cfg(windows)]
    static CREATING_SILENT_MAIN: Cell<bool> = const { Cell::new(false) };
    #[cfg(windows)]
    static UPDATE_HANDOFF_BUSY: Cell<bool> = const { Cell::new(false) };
    #[cfg(windows)]
    static AUTO_UPDATE_POLICY: RefCell<Option<AutoUpdatePolicy>> = const { RefCell::new(None) };
}

#[cfg(windows)]
type AutoUpdatePolicy = Box<dyn Fn(app::settings::UpdateChannel) -> AutoUpdateGateOutcome>;

#[cfg(windows)]
fn note_activity() {
    LAST_UI_ACTIVITY.set(Some(Instant::now()));
}

#[cfg(windows)]
fn note_window_activity(event: &winit::event::WindowEvent) {
    use winit::event::WindowEvent;
    if matches!(
        event,
        WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::KeyboardInput { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::Ime(_)
    ) {
        note_activity();
    }
}

fn run_ui_pump() {
    UI_PUMP.with_borrow_mut(|pump| {
        if let Some(pump) = pump {
            pump();
        }
    });
}

/// 让界面线程处理一次待办事件，任意线程可调用。
fn wake_ui() {
    // 只在事件循环结束后失败，此时没有界面事件需要处理。
    let _ = slint::invoke_from_event_loop(run_ui_pump);
}

enum UsageEvent {
    Ready(StartupReport),
    Failed(IngestError),
    /// 用量线程已退出。
    Closed,
}

/// 在后台线程阻塞等待用量线程的输出，转给界面线程。
fn forward_usage_events(
    ready: Receiver<StartupReport>,
    errors: Receiver<IngestError>,
    events: Sender<UsageEvent>,
    wake: impl Fn() + Send + 'static,
) -> io::Result<()> {
    thread::Builder::new()
        .name("pikatok-usage-events".into())
        .spawn(move || {
            let forward = |event| {
                // 接收端随界面退出释放。
                let _ = events.send(event);
                wake();
            };
            // 启动结果先于运行中的错误；启动失败时两个通道直接断开。
            if let Ok(report) = ready.recv() {
                forward(UsageEvent::Ready(report));
            }
            for error in errors {
                forward(UsageEvent::Failed(error));
            }
            forward(UsageEvent::Closed);
        })?;
    Ok(())
}

/// 电量面板的显隐状态（ui.md §3.2）。
#[derive(Default)]
struct PanelPopup {
    /// 渐隐开始即为 `false`。
    visible: bool,
    opacity: f32,
    fade: slint::Timer,
    hover: PanelHover,
    #[cfg(windows)]
    reveal: PanelReveal,
}

/// 打开请求在启动扫描期间也立即处理；读数、额度区与窗口定位使用同一次托盘事件。
struct TrayPanel {
    panel: slint::Weak<PanelWindow>,
    main: slint::Weak<MainWindow>,
    popup: Rc<RefCell<PanelPopup>>,
    controller: Rc<RefCell<PanelController>>,
    quota_ui: Rc<RefCell<Option<panel_quota::QuotaUi>>>,
    quota: QuotaControl,
    shown: PanelFrame,
}

impl TrayPanel {
    fn open(&mut self, action: TrayAction, startup_done: bool, progress: &ingest::ScanProgress) {
        let anchor = match action {
            TrayAction::HoverEnter(icon) => {
                if !self.popup.borrow_mut().hover.enter(icon) {
                    return;
                }
                Some(icon)
            }
            TrayAction::OpenPanel => None,
            _ => return,
        };
        if self.popup.borrow().visible {
            return;
        }
        if let (Some(panel), Some(main)) = (self.panel.upgrade(), self.main.upgrade()) {
            let mut controller = self.controller.borrow_mut();
            controller.state.set_scan(startup_done, progress);
            controller.reload();
            sync_panel(&panel, &mut self.shown, &controller);
            // 额度区按当前时间排版，面板据此定高，须先于 show_panel 完成。
            if let Some(quota_ui) = self.quota_ui.borrow().as_ref() {
                quota_ui.panel_shown(anchor);
            }
            show_panel(&panel, &main, &self.popup, anchor, &self.quota);
        }
    }
}

fn set_reduce_motion(theme: &Theme<'_>, reduce_motion: bool) {
    if theme.get_reduce_motion() != reduce_motion {
        theme.set_reduce_motion(reduce_motion);
    }
}

fn apply_winit_theme_to_panel(panel: &PanelWindow, theme: Option<winit::window::Theme>) {
    if let Some(t) = theme {
        let dark = matches!(t, winit::window::Theme::Dark);
        let global = panel.global::<Theme>();
        if global.get_system_dark() != dark {
            global.set_system_dark(dark);
        }
    }
}

fn apply_winit_theme_to_main(main_window: &MainWindow, theme: Option<winit::window::Theme>) {
    if let Some(t) = theme {
        let dark = matches!(t, winit::window::Theme::Dark);
        let global = main_window.global::<Theme>();
        if global.get_system_dark() != dark {
            global.set_system_dark(dark);
        }
    }
}

fn apply_winit_theme(
    panel: &PanelWindow,
    main_window: Option<&MainWindow>,
    theme: Option<winit::window::Theme>,
) {
    apply_winit_theme_to_panel(panel, theme);
    if let Some(main_win) = main_window {
        apply_winit_theme_to_main(main_win, theme);
    }
}

fn apply_frame_now(window: &slint::Window, border: slint::Color) -> bool {
    apply_window_frame(window, border).unwrap_or_else(|error| {
        eprintln!("设置窗口圆角与边框失败：{error}");
        false
    })
}

/// 把圆角与边框交给系统合成器；返回 `false`（系统不支持或调用失败）时由界面自画边框（ui.md §4）。
async fn compositor_frame(window: &slint::Window, border: impl FnOnce() -> slint::Color) -> bool {
    match window.winit_window().await {
        Ok(_) => apply_frame_now(window, border()),
        Err(error) => {
            eprintln!("设置窗口圆角与边框失败：{error}");
            false
        }
    }
}

// 两个 `apply_*_frame` 在原生窗口已存在时同步应用，避免退出时在事件循环里遗留未轮询的异步任务；
// 首次显示尚未建出原生窗口时才异步等待。
fn apply_panel_frame(panel: &PanelWindow) {
    if panel.window().has_winit_window() {
        let border = panel.global::<Theme>().get_window_border();
        let handled = apply_frame_now(panel.window(), border);
        if panel.get_compositor_frame() != handled {
            panel.set_compositor_frame(handled);
        }
        return;
    }
    let panel = panel.clone_strong();
    let spawned = slint::spawn_local(async move {
        let handled = compositor_frame(panel.window(), || {
            panel.global::<Theme>().get_window_border()
        })
        .await;
        if panel.get_compositor_frame() != handled {
            panel.set_compositor_frame(handled);
        }
    });
    if let Err(error) = spawned {
        eprintln!("设置面板圆角与边框失败：{error}");
    }
}

fn apply_main_frame(main_window: &MainWindow) {
    if main_window.window().has_winit_window() {
        if let Err(error) = install_resize_frame(main_window.window()) {
            eprintln!("设置主窗口缩放处理失败：{error}");
        }
        let border = main_window.global::<Theme>().get_window_border();
        let handled = apply_frame_now(main_window.window(), border);
        if main_window.get_compositor_frame() != handled {
            main_window.set_compositor_frame(handled);
        }
        return;
    }
    let main_window = main_window.clone_strong();
    let spawned = slint::spawn_local(async move {
        let handled = match main_window.window().winit_window().await {
            Ok(_) => {
                if let Err(error) = install_resize_frame(main_window.window()) {
                    eprintln!("设置主窗口缩放处理失败：{error}");
                }
                apply_frame_now(
                    main_window.window(),
                    main_window.global::<Theme>().get_window_border(),
                )
            }
            Err(error) => {
                eprintln!("设置窗口圆角与边框失败：{error}");
                false
            }
        };
        if main_window.get_compositor_frame() != handled {
            main_window.set_compositor_frame(handled);
        }
    });
    if let Err(error) = spawned {
        eprintln!("设置主窗口圆角与边框失败：{error}");
    }
}

const THEME_FRAME_INTERVAL: Duration = Duration::from_millis(16);

thread_local! {
    static THEME_FRAME_TIMER: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

fn stop_theme_frame_timer() {
    THEME_FRAME_TIMER.with_borrow(|slot| {
        if let Some(timer) = slot.as_ref() {
            timer.stop();
        }
    });
}

fn refresh_frames_now(panel: &PanelWindow, main_window: &MainWindow) {
    if panel.window().has_winit_window() {
        apply_panel_frame(panel);
    }
    if main_window.window().has_winit_window() {
        apply_main_frame(main_window);
    }
}

fn window_frame_settled(window: &slint::Window, theme: &Theme<'_>) -> bool {
    !(window.has_winit_window() && window.is_visible())
        || app::tray::theme_frame_settled(theme.get_shade(), theme.get_dark())
}

fn frames_settled(panel: &PanelWindow, main_window: &MainWindow) -> bool {
    window_frame_settled(panel.window(), &panel.global::<Theme>())
        && window_frame_settled(main_window.window(), &main_window.global::<Theme>())
}

/// 深浅色变化后更新边框颜色；尚未创建原生窗口的窗口在首次显示时应用。
/// 渐变期间按 16 ms 逐帧跟随 `Theme.window_border`，到位后停止定时器。
fn refresh_window_frames(panel: &PanelWindow, main_window: &MainWindow) {
    refresh_frames_now(panel, main_window);
    if frames_settled(panel, main_window) {
        stop_theme_frame_timer();
        return;
    }
    let panel_weak = panel.as_weak();
    let main_weak = main_window.as_weak();
    THEME_FRAME_TIMER.with_borrow_mut(|slot| {
        let timer = slot.get_or_insert_with(slint::Timer::default);
        if timer.running() {
            return;
        }
        timer.start(
            slint::TimerMode::Repeated,
            THEME_FRAME_INTERVAL,
            move || {
                let (Some(panel), Some(main)) = (panel_weak.upgrade(), main_weak.upgrade()) else {
                    stop_theme_frame_timer();
                    return;
                };
                refresh_frames_now(&panel, &main);
                if frames_settled(&panel, &main) {
                    stop_theme_frame_timer();
                }
            },
        );
    });
}

fn to_theme_mode(theme: SettingsTheme) -> ThemeMode {
    match theme {
        SettingsTheme::System => ThemeMode::Auto,
        SettingsTheme::Light => ThemeMode::Light,
        SettingsTheme::Dark => ThemeMode::Dark,
    }
}

fn configure_native_window(panel: &PanelWindow, main_window: Option<&MainWindow>) {
    let theme = panel.window().with_winit_window(|w| {
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowExtWindows;
            w.set_skip_taskbar(true);
        }
        w.theme()
    });
    if let Some(t) = theme {
        apply_winit_theme(panel, main_window, t);
    }
}

/// 把不透明度写到面板：Windows 为整个窗口（含系统画的边框），其他系统为界面内容。
fn apply_panel_opacity(panel: &PanelWindow, opacity: f32) {
    #[cfg(target_os = "windows")]
    if let Err(error) =
        app::platform::set_window_alpha(panel.window(), (opacity * 255.0).round() as u8)
    {
        eprintln!("设置面板不透明度失败：{error}");
    }
    #[cfg(not(target_os = "windows"))]
    panel.set_fade(opacity);
}

fn panel_fade_duration(visible: bool, reduce_motion: bool) -> Duration {
    if reduce_motion {
        Duration::ZERO
    } else if visible {
        PANEL_FADE_IN
    } else {
        PANEL_FADE_OUT
    }
}

/// 线性渐显渐隐一帧；返回 `(不透明度, 是否已结束)`。
fn fade_step_value(from: f32, to: f32, progress: f32) -> (f32, bool) {
    let clamped = progress.clamp(0.0, 1.0);
    (from + (to - from) * clamped, clamped >= 1.0)
}

fn fade_progress(started: Instant, duration: Duration) -> f32 {
    started.elapsed().as_secs_f32() / duration.as_secs_f32()
}

/// 按 `PANEL_FADE_FRAME` 间隔重复推进一次不透明度过渡；`on_step` 收到 `(不透明度, 是否结束)`，
/// 调用方须在 `finished` 为 `true` 时停止 `timer`。
fn start_fade_timer(
    timer: &slint::Timer,
    from: f32,
    to: f32,
    duration: Duration,
    mut on_step: impl FnMut(f32, bool) + 'static,
) {
    let started = Instant::now();
    timer.start(slint::TimerMode::Repeated, PANEL_FADE_FRAME, move || {
        let (opacity, finished) = fade_step_value(from, to, fade_progress(started, duration));
        on_step(opacity, finished);
    });
}

/// 从当前不透明度渐变到显示或隐藏，渐隐结束后撤下窗口；`duration` 为零时直接到终点。
fn fade_panel(
    panel: &PanelWindow,
    popup: &Rc<RefCell<PanelPopup>>,
    visible: bool,
    duration: Duration,
) {
    panel.set_panel_visible(visible);
    let from = {
        let mut popup = popup.borrow_mut();
        popup.visible = visible;
        popup.fade.stop();
        popup.opacity
    };
    let to = if visible { 1.0 } else { 0.0 };
    if duration.is_zero() {
        fade_step(panel, popup, to, to, true);
        return;
    }
    fade_step(panel, popup, to, from, false);
    let panel_weak = panel.as_weak();
    let popup_weak = Rc::downgrade(popup);
    start_fade_timer(
        &popup.borrow().fade,
        from,
        to,
        duration,
        move |opacity, finished| {
            if let (Some(panel), Some(popup)) = (panel_weak.upgrade(), popup_weak.upgrade()) {
                fade_step(&panel, &popup, to, opacity, finished);
            }
        },
    );
}

fn fade_step(
    panel: &PanelWindow,
    popup: &Rc<RefCell<PanelPopup>>,
    to: f32,
    opacity: f32,
    finished: bool,
) {
    {
        let mut popup = popup.borrow_mut();
        popup.opacity = opacity;
        if finished {
            popup.fade.stop();
        }
    }
    apply_panel_opacity(panel, opacity);
    if finished
        && to == 0.0
        && let Err(error) = panel.hide()
    {
        eprintln!("隐藏面板失败：{error}");
    }
}

fn hide_panel(panel: &PanelWindow, popup: &Rc<RefCell<PanelPopup>>, duration: Duration) {
    let on_screen = {
        let popup = popup.borrow();
        popup.visible || popup.fade.running()
    };
    if on_screen {
        #[cfg(windows)]
        popup.borrow_mut().reveal.cancel();
        fade_panel(panel, popup, false, duration);
    }
}

// 回调可能跨过关闭与重开。渐隐时保留尚未解除的遮蔽，重开由新一轮绘制接管。
#[cfg(windows)]
#[derive(Default)]
struct PanelReveal {
    generation: u64,
    cloaked: bool,
    awaiting_paint: bool,
}

#[cfg(windows)]
impl PanelReveal {
    fn open(&mut self, newly_cloaked: bool) {
        self.cloaked |= newly_cloaked;
        self.awaiting_paint = self.cloaked;
        self.generation = self.generation.wrapping_add(1);
    }

    fn cancel(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.awaiting_paint = false;
    }

    fn painted(&mut self) -> Option<u64> {
        std::mem::take(&mut self.awaiting_paint).then_some(self.generation)
    }

    fn complete(&mut self, generation: u64, visible: bool) -> bool {
        if visible && self.generation == generation {
            return std::mem::take(&mut self.cloaked);
        }
        false
    }
}

#[cfg(windows)]
fn set_panel_cloaked(panel: &PanelWindow, cloaked: bool) {
    if let Err(error) = app::platform::set_popup_cloaked(panel.window(), cloaked) {
        eprintln!("设置面板遮蔽失败：{error}");
    }
}

/// RedrawRequested 返回后 Slint 才绘制；只允许当前显示代号的回调揭幕。
#[cfg(windows)]
fn reveal_panel_after_paint(panel: &PanelWindow, popup: &Rc<RefCell<PanelPopup>>) {
    let Some(generation) = popup.borrow_mut().reveal.painted() else {
        return;
    };
    let panel = panel.as_weak();
    let popup = Rc::downgrade(popup);
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let (Some(panel), Some(popup)) = (panel.upgrade(), popup.upgrade()) {
            let mut state = popup.borrow_mut();
            let visible = state.visible && panel.window().is_visible();
            if state.reveal.complete(generation, visible) {
                drop(state);
                set_panel_cloaked(&panel, false);
            }
        }
    });
}

fn show_panel(
    panel: &PanelWindow,
    main_window: &MainWindow,
    popup: &Rc<RefCell<PanelPopup>>,
    anchor: Option<PhysicalRect>,
    quota: &QuotaControl,
) {
    if let Err(error) = quota.panel_opened() {
        eprintln!("请求刷新额度失败：{error}");
    }
    let height = panel_quota::measure_panel(panel);
    if let Err(error) = panel_quota::place(panel, anchor, height) {
        eprintln!("定位面板失败：{error}");
        return;
    }

    let reduce_motion = reduce_motion_enabled();
    panel.global::<Theme>().set_reduce_motion(reduce_motion);
    main_window
        .global::<Theme>()
        .set_reduce_motion(reduce_motion);
    #[cfg(windows)]
    if !popup.borrow().visible {
        let newly_cloaked = !panel.window().is_visible() && panel.window().has_winit_window();
        if newly_cloaked {
            set_panel_cloaked(panel, true);
        }
        popup.borrow_mut().reveal.open(newly_cloaked);
    }
    if let Err(error) = panel.show() {
        eprintln!("显示面板失败：{error}");
        return;
    }
    configure_native_window(panel, Some(main_window));
    // 弹出时直接取目标主题，不做渐变；显示期间切换主题仍按渐变过渡。
    panel.global::<Theme>().invoke_enable_theme_motion();
    fade_panel(
        panel,
        popup,
        true,
        panel_fade_duration(true, reduce_motion_enabled()),
    );
    refresh_window_frames(panel, main_window);
    // Windows 上指针停留弹出，不抢焦点；其他系统从菜单打开，靠失焦隐藏。
    #[cfg(target_os = "windows")]
    if let Err(error) = app::platform::raise_window(panel.window()) {
        eprintln!("置顶面板失败：{error}");
    }
    #[cfg(not(target_os = "windows"))]
    panel.window().with_winit_window(|w| w.focus_window());
    // 已画过的窗口再次显示时不保证有重绘事件，解除遮蔽靠它触发。
    #[cfg(windows)]
    panel.window().with_winit_window(|w| w.request_redraw());
}

/// 面板窗口的屏幕物理矩形。
#[cfg(target_os = "windows")]
fn panel_rect(panel: &PanelWindow) -> PhysicalRect {
    let position = panel.window().position();
    let size = panel.window().size();
    PhysicalRect {
        x: position.x,
        y: position.y,
        width: size.width as i32,
        height: size.height as i32,
    }
}

#[cfg(windows)]
fn check_panel_pointer(
    panel: &PanelWindow,
    popup: &Rc<RefCell<PanelPopup>>,
    cursor: Option<app::platform::PhysicalPoint>,
) {
    let rect = popup.borrow().visible.then(|| panel_rect(panel));
    if popup.borrow_mut().hover.tick(rect, cursor) {
        hide_panel(
            panel,
            popup,
            panel_fade_duration(false, reduce_motion_enabled()),
        );
    }
}

/// 事件循环刚启动时创建隐藏的原生面板，不能撤下先于本回调到达的真实悬停。
#[cfg(windows)]
fn prime_hidden_panel(panel: &PanelWindow) {
    if !panel.window().is_visible() {
        let first_native = !panel.window().has_winit_window();
        if !first_native {
            set_panel_cloaked(panel, true);
        }
        match panel.show() {
            Ok(()) => {
                configure_native_window(panel, None);
                if first_native {
                    panel.global::<Theme>().invoke_enable_theme_motion();
                }
                if let Err(error) = panel.hide() {
                    eprintln!("创建面板窗口失败：{error}");
                }
            }
            Err(error) => eprintln!("创建面板窗口失败：{error}"),
        }
    }
}

/// 本次启动的来由，决定是否显示主窗口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchKind {
    /// 用户自己启动（含首次运行）。
    Manual,
    /// 由开机启动项启动。
    Autostart,
    /// 更新交接启动，窗口状态由交接流程恢复。
    Handoff,
}

fn launch_kind(
    args: impl IntoIterator<Item = std::ffi::OsString>,
    from_handoff: bool,
) -> LaunchKind {
    if from_handoff {
        LaunchKind::Handoff
    } else if args
        .into_iter()
        .skip(1)
        .any(|arg| arg.as_os_str() == app::platform::AUTOSTART_ARG)
    {
        LaunchKind::Autostart
    } else {
        LaunchKind::Manual
    }
}

fn should_show_main_window(launch: LaunchKind, tray_available: bool) -> bool {
    match launch {
        LaunchKind::Manual => true,
        LaunchKind::Autostart => !tray_available,
        LaunchKind::Handoff => false,
    }
}

/// 首次运行：普通启动（非更新交接）且启动前数据目录中没有数据库。
fn is_first_run(database_existed: bool, from_handoff: bool) -> bool {
    !database_existed && !from_handoff
}

/// 主窗口图标：预先生成的 48 px 应用图标。
fn window_icon() -> slint::Image {
    const SIZE: u32 = 48;
    let pixels = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        include_bytes!("../assets/icon/window-48.rgba"),
        SIZE,
        SIZE,
    );
    slint::Image::from_rgba8(pixels)
}

/// 把系统主题写入主窗口并直接取目标值，不做渐变。
fn settle_main_theme(main_window: &MainWindow) {
    let system = main_window
        .window()
        .with_winit_window(|w| w.theme())
        .flatten();
    apply_winit_theme_to_main(main_window, system);
    main_window.global::<Theme>().invoke_enable_theme_motion();
}

/// 启动时显示主窗口。排进事件循环执行：此时原生窗口已建出，可在显示前取得系统主题。
fn show_main_window_at_startup(
    main_window: slint::Weak<MainWindow>,
    open_main: impl FnOnce() + 'static,
) -> Result<(), slint::EventLoopError> {
    slint::spawn_local(async move {
        let Some(main_window) = main_window.upgrade() else {
            return;
        };
        // Wayland 上隐藏的窗口没有原生窗口，系统主题只能在显示后取得。
        let had_native = main_window.window().has_winit_window();
        settle_main_theme(&main_window);
        open_main();
        if !had_native {
            match main_window.window().winit_window().await {
                Ok(_) => settle_main_theme(&main_window),
                Err(error) => eprintln!("读取主窗口系统主题失败：{error}"),
            }
        }
    })?;
    Ok(())
}

type AsyncSeriesResult = (u64, Result<RangeSeries, StoreError>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MainShowInput {
    is_windows: bool,
    has_native_window: bool,
    reduce_motion: bool,
    already_visible: bool,
    minimized: bool,
    update_card_mode: bool,
    animation_in_progress: bool,
}

/// 判断本次显示主窗口是否播放出现动画（Windows 上原生窗口已存在且从隐藏变为可见）。
fn should_animate_main_show(input: MainShowInput) -> bool {
    input.is_windows
        && input.has_native_window
        && !input.reduce_motion
        && !input.already_visible
        && !input.minimized
        && !input.update_card_mode
        && !input.animation_in_progress
}

/// 主窗口过渡期间对 `views.window_shown()` 的待执行状态机。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct PendingWindowShown {
    pending: bool,
}

impl PendingWindowShown {
    /// 开始一次显示。返回 `true` 表示调用方应立即执行 `views.window_shown()`。
    fn on_show(&mut self, will_animate: bool, animation_in_progress: bool) -> bool {
        if will_animate {
            self.pending = true;
            false
        } else if animation_in_progress {
            // 过渡途中再次显示：保留待执行状态，等过渡结束执行一次，不重复。
            false
        } else {
            self.pending = false;
            true
        }
    }

    /// 过渡正常结束（含超时兜底后的过渡结束）。返回 `true` 表示应执行 `views.window_shown()`。
    #[cfg(any(target_os = "windows", test))]
    fn on_finished(&mut self) -> bool {
        std::mem::replace(&mut self.pending, false)
    }

    /// 过渡途中被隐藏或退出：取消待执行状态，不执行。
    #[cfg(any(target_os = "windows", test))]
    fn on_hide_or_quit(&mut self) {
        self.pending = false;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishShow {
    /// 修复前次残留状态，不隐藏当前窗口，也不通知。
    #[cfg(windows)]
    Discard,
    /// 用户隐藏或退出：先隐藏真实窗口，不向屏幕呈现主窗口的交接帧。
    Hide,
    /// 最小化或过渡出错：解除过渡并补执行一次 `views.window_shown()`。
    Flush,
}

#[cfg(target_os = "windows")]
struct DeferredAfterShow {
    panel: slint::Weak<PanelWindow>,
    views: Weak<MainViews>,
}

#[cfg(windows)]
struct MainShow<V> {
    generation: Cell<u64>,
    active: Cell<bool>,
    awaiting_paint: Cell<bool>,
    cloaked: Cell<bool>,
    layered: Cell<bool>,
    revealing: Cell<bool>,
    instant: Cell<bool>,
    pending_shown: Cell<PendingWindowShown>,
    deferred: RefCell<Option<DeferredAfterShow>>,
    visual: RefCell<Option<V>>,
    geometry: Cell<Option<ShowGeometry>>,
    // Slint 会在 SingleShot 的回调返回时销毁该计时器，首帧超时、渐显开始与渐显步进各用独立计时器。
    first_paint_timer: slint::Timer,
    finish_timer: slint::Timer,
    reveal_timer: slint::Timer,
}

#[cfg(windows)]
impl<V> Default for MainShow<V> {
    fn default() -> Self {
        Self {
            generation: Cell::default(),
            active: Cell::default(),
            awaiting_paint: Cell::default(),
            cloaked: Cell::default(),
            layered: Cell::default(),
            revealing: Cell::default(),
            instant: Cell::default(),
            pending_shown: Cell::default(),
            deferred: RefCell::default(),
            visual: RefCell::default(),
            geometry: Cell::default(),
            first_paint_timer: slint::Timer::default(),
            finish_timer: slint::Timer::default(),
            reveal_timer: slint::Timer::default(),
        }
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq)]
struct ShowGeometry {
    position: Option<winit::dpi::PhysicalPosition<i32>>,
    size: winit::dpi::PhysicalSize<u32>,
    scale: f64,
}

#[cfg(windows)]
fn show_geometry(window: &MainWindow) -> Option<ShowGeometry> {
    window.window().with_winit_window(|w| ShowGeometry {
        position: w.outer_position().ok(),
        size: w.inner_size(),
        scale: w.scale_factor(),
    })
}

#[cfg(windows)]
trait ShowOps: 'static {
    type Visual: 'static;
    fn now(&self) -> Instant;
    fn start_visual(&self) -> io::Result<Self::Visual>;
    fn set_source_alpha(&self, alpha: u8) -> io::Result<()>;
    fn hide_source(&self) -> io::Result<()>;
    fn uncloak(&self) -> io::Result<()>;
    fn flush(&self) -> io::Result<()>;
    fn clear_layered(&self) -> io::Result<()>;
    fn apply_after_show(&self, deferred: DeferredAfterShow);
    fn on_window_shown(&self, views: Option<Weak<MainViews>>);
}

#[cfg(windows)]
struct RealShowOps(slint::Weak<MainWindow>);

#[cfg(windows)]
impl ShowOps for RealShowOps {
    type Visual = app::platform::show_animation::ShowAnimation;
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn start_visual(&self) -> io::Result<Self::Visual> {
        let main = self
            .0
            .upgrade()
            .ok_or_else(|| io::Error::other("主窗口已释放"))?;
        let maximized = main
            .window()
            .with_winit_window(|w| w.is_maximized())
            .unwrap_or(false);
        Self::Visual::start(main.window(), main.get_compositor_frame() && !maximized)
    }
    fn set_source_alpha(&self, alpha: u8) -> io::Result<()> {
        match self.0.upgrade() {
            Some(main) => app::platform::set_window_alpha(main.window(), alpha),
            None => Ok(()),
        }
    }
    fn hide_source(&self) -> io::Result<()> {
        match self.0.upgrade() {
            Some(main) => main.hide().map_err(|e| io::Error::other(e.to_string())),
            None => Ok(()),
        }
    }
    fn uncloak(&self) -> io::Result<()> {
        match self.0.upgrade() {
            Some(main) => app::platform::set_window_cloaked(main.window(), false),
            None => Ok(()),
        }
    }
    fn flush(&self) -> io::Result<()> {
        app::platform::show_animation::flush_compositor()
    }
    fn clear_layered(&self) -> io::Result<()> {
        match self.0.upgrade() {
            Some(main) => app::platform::clear_window_alpha(main.window()),
            None => Ok(()),
        }
    }
    fn apply_after_show(&self, deferred: DeferredAfterShow) {
        if let Some(main) = self.0.upgrade() {
            apply_deferred_after_show(&main, &deferred);
        }
    }
    fn on_window_shown(&self, views: Option<Weak<MainViews>>) {
        if let Some(views) = views.and_then(|v| v.upgrade()) {
            views.window_shown();
        }
    }
}

#[cfg(target_os = "windows")]
fn apply_deferred_after_show(main_window: &MainWindow, deferred: &DeferredAfterShow) {
    if let Some(panel) = deferred.panel.upgrade() {
        set_reduce_motion(&panel.global::<Theme>(), reduce_motion_enabled());
        if let Some(theme) = main_window.window().with_winit_window(|w| w.theme()) {
            apply_winit_theme_to_panel(&panel, theme);
        }
        refresh_window_frames(&panel, main_window);
    }
}

#[cfg(windows)]
fn finish_main_show<O: ShowOps>(
    show: &MainShow<O::Visual>,
    ops: &O,
    reason: FinishShow,
) -> (bool, Option<Weak<MainViews>>) {
    show.first_paint_timer.stop();
    show.finish_timer.stop();
    show.reveal_timer.stop();
    show.active.set(false);
    show.awaiting_paint.set(false);
    let revealing = show.revealing.replace(false);
    show.geometry.set(None);
    show.generation.set(show.generation.get().wrapping_add(1));
    let deferred = show.deferred.borrow_mut().take();
    let mut pending = show.pending_shown.get();
    let run_shown = match reason {
        FinishShow::Discard | FinishShow::Hide => {
            pending.on_hide_or_quit();
            false
        }
        FinishShow::Flush => pending.on_finished(),
    };
    show.pending_shown.set(pending);
    let visual = show.visual.borrow_mut().take();
    // 隐藏时若仍遮蔽则保持遮蔽到它离开桌面后才恢复样式。同步窗口消息不能重新武装本次动画。
    if reason == FinishShow::Hide
        && let Err(error) = ops.hide_source()
    {
        eprintln!("隐藏主窗口失败：{error}");
    }
    if reason == FinishShow::Flush
        && revealing
        && let Err(error) = ops.set_source_alpha(255)
    {
        eprintln!("恢复主窗口不透明度失败：{error}");
    }
    if show.cloaked.get() {
        match ops.uncloak() {
            Ok(()) => {
                show.cloaked.set(false);
                if reason == FinishShow::Flush
                    && let Err(error) = ops.flush()
                {
                    eprintln!("等待主窗口合成失败：{error}");
                }
            }
            Err(error) => eprintln!("解除主窗口遮蔽失败：{error}"),
        }
    } else if reason == FinishShow::Flush
        && revealing
        && let Err(error) = ops.flush()
    {
        eprintln!("等待主窗口合成失败：{error}");
    }
    // 正常交接已确保真实窗口不透明、解除遮蔽并跨过一次合成；隐藏与丢弃不等待 DWM 呈现。两条路径都先撤辅助层再清分层样式。
    drop(visual);
    if show.layered.get() {
        match ops.clear_layered() {
            Ok(()) => show.layered.set(false),
            Err(error) => eprintln!("清除主窗口分层样式失败：{error}"),
        }
    }
    let views = deferred.and_then(|d| {
        if reason == FinishShow::Flush {
            let views = d.views.clone();
            ops.apply_after_show(d);
            Some(views)
        } else {
            None
        }
    });
    (run_shown, views)
}

#[cfg(windows)]
fn complete_main_show<O: ShowOps>(show: &MainShow<O::Visual>, ops: &O) {
    let (notify, views) = finish_main_show(show, ops, FinishShow::Flush);
    if notify {
        ops.on_window_shown(views);
    }
}

#[cfg(windows)]
fn begin_main_show<O: ShowOps>(show: &Rc<MainShow<O::Visual>>, ops: &Rc<O>, generation: u64) {
    if !show.active.get()
        || show.generation.get() != generation
        || !show.awaiting_paint.replace(false)
    {
        return;
    }
    show.first_paint_timer.stop();
    if show.instant.get() {
        complete_main_show(show, ops.as_ref());
        return;
    }
    match ops.start_visual() {
        Ok(visual) => {
            // 创建原生窗口会同步分派消息，中途取消的这次显示不得重新武装计时器。
            if show.generation.get() != generation {
                return;
            }
            *show.visual.borrow_mut() = Some(visual);
            let weak = Rc::downgrade(show);
            let ops = Rc::clone(ops);
            show.finish_timer.start(
                slint::TimerMode::SingleShot,
                app::platform::show_animation::REVEAL_DELAY,
                move || {
                    let Some(show) = weak.upgrade() else {
                        return;
                    };
                    if show.generation.get() != generation {
                        return;
                    }
                    show.revealing.set(true);
                    if let Err(error) = ops.set_source_alpha(0) {
                        eprintln!("设置主窗口渐显起始不透明度失败：{error}");
                        if show.generation.get() == generation {
                            complete_main_show(&show, ops.as_ref());
                        }
                        return;
                    }
                    if show.generation.get() != generation {
                        return;
                    }
                    match ops.uncloak() {
                        Ok(()) => {
                            if show.generation.get() != generation {
                                return;
                            }
                            show.cloaked.set(false);
                        }
                        Err(error) => {
                            eprintln!("解除主窗口遮蔽失败：{error}");
                            if show.generation.get() == generation {
                                complete_main_show(&show, ops.as_ref());
                            }
                            return;
                        }
                    }
                    let step_weak = Rc::downgrade(&show);
                    let step_ops = Rc::clone(&ops);
                    let started = ops.now();
                    show.reveal_timer.start(
                        slint::TimerMode::Repeated,
                        PANEL_FADE_FRAME,
                        move || {
                            let Some(show) = step_weak.upgrade() else {
                                return;
                            };
                            if show.generation.get() != generation {
                                return;
                            }
                            let progress = step_ops
                                .now()
                                .saturating_duration_since(started)
                                .as_secs_f32()
                                / app::platform::show_animation::REVEAL_DURATION.as_secs_f32();
                            let (opacity, finished) = fade_step_value(0.0, 1.0, progress);
                            if finished {
                                complete_main_show(&show, step_ops.as_ref());
                                return;
                            }
                            let alpha = (opacity * 255.0).round() as u8;
                            if let Err(error) = step_ops.set_source_alpha(alpha) {
                                eprintln!("设置主窗口渐显不透明度失败：{error}");
                                if show.generation.get() == generation {
                                    complete_main_show(&show, step_ops.as_ref());
                                }
                            }
                        },
                    );
                },
            );
        }
        Err(error) => {
            eprintln!("建立主窗口出现动画失败：{error}");
            if show.generation.get() == generation {
                complete_main_show(show, ops.as_ref());
            }
        }
    }
}

#[cfg(windows)]
fn schedule_first_paint_timeout<O: ShowOps>(
    show: &Rc<MainShow<O::Visual>>,
    ops: &Rc<O>,
    generation: u64,
) {
    let weak = Rc::downgrade(show);
    let ops = Rc::clone(ops);
    show.first_paint_timer.start(
        slint::TimerMode::SingleShot,
        MAIN_WINDOW_FIRST_PAINT_TIMEOUT,
        move || {
            if let Some(show) = weak.upgrade() {
                begin_main_show(&show, &ops, generation);
            }
        },
    );
}

struct MainWindowController<R> {
    ruler: RangeRulerState,
    loader: DailySeriesLoader,
    /// 界面线程上直接读取范围柱状图日序列。
    read: R,
    settings: Rc<SharedSettings>,
    geometry: WindowGeometry,
    current_min_size: LogicalDimensions,
    /// 已同步到原生窗口 `set_min_inner_size` 的最小尺寸，未变时不重复调用以免整窗失效。
    min_inner_size_applied: Option<LogicalDimensions>,
    geometry_dirty: bool,
    geometry_applied: bool,
    visible: bool,
    /// 本进程是否经 `show` 显示过主窗口；首次显示须遮蔽到首帧画完。
    shown_before: bool,
    #[cfg(target_os = "windows")]
    show_animation: Rc<MainShow<app::platform::show_animation::ShowAnimation>>,
    async_tx: Sender<AsyncSeriesResult>,
    async_rx: Receiver<AsyncSeriesResult>,
}

/// 查询主窗口当前所在显示器的逻辑工作区（扣除任务栏，按缩放比例换算）。
fn query_main_window_work_area(
    main_window: &MainWindow,
    saved_pos: Option<(i32, i32)>,
    scale_override: Option<f32>,
) -> Option<LogicalDimensions> {
    #[cfg(target_os = "windows")]
    {
        let (anchor, detected_scale) = main_window
            .window()
            .with_winit_window(|w| {
                let anchor = match w.outer_position() {
                    Ok(pos) => {
                        let size = w.outer_size();
                        PhysicalRect {
                            x: pos.x,
                            y: pos.y,
                            width: size.width as i32,
                            height: size.height as i32,
                        }
                    }
                    Err(_) => match saved_pos {
                        Some((x, y)) => PhysicalRect {
                            x,
                            y,
                            width: 0,
                            height: 0,
                        },
                        None => PhysicalRect {
                            x: 0,
                            y: 0,
                            width: 0,
                            height: 0,
                        },
                    },
                };
                (anchor, w.scale_factor() as f32)
            })
            .unwrap_or_else(|| {
                let anchor = match saved_pos {
                    Some((x, y)) => PhysicalRect {
                        x,
                        y,
                        width: 0,
                        height: 0,
                    },
                    None => PhysicalRect {
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                    },
                };
                (anchor, main_window.window().scale_factor())
            });
        let work_px = app::platform::windows::query_monitor_work_area(anchor)?;
        let scale = scale_override.unwrap_or(detected_scale);
        work_area_logical_size(work_px.width, work_px.height, scale)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = saved_pos;
        let (size, mon_scale) = main_window.window().with_winit_window(|w| {
            w.current_monitor()
                .or_else(|| w.primary_monitor())
                .map(|m| (m.size(), m.scale_factor() as f32))
        })??;
        let scale = scale_override.unwrap_or(mon_scale);
        work_area_logical_size(size.width as i32, size.height as i32, scale)
    }
}

impl<R> MainWindowController<R>
where
    R: Fn(RangeSnapshot, Option<&str>) -> Result<RangeSeries, StoreError>,
{
    fn new(db_path: PathBuf, read: R, settings: Rc<SharedSettings>) -> Self {
        let current = settings.get();
        let selection =
            RangeSelection::from_settings(&current.overview).expect("读入的设置已校验过自定义起止");
        let ruler = RangeRulerState::new(selection, &current.money);
        let geometry = WindowGeometry::from_settings(&current.window);
        let (async_tx, async_rx) = unbounded();
        Self {
            ruler,
            loader: DailySeriesLoader::new(Some(db_path)),
            read,
            settings,
            geometry,
            current_min_size: LogicalDimensions {
                width: MIN_WINDOW_WIDTH,
                height: MIN_WINDOW_HEIGHT,
            },
            min_inner_size_applied: None,
            geometry_dirty: false,
            geometry_applied: false,
            visible: false,
            shown_before: false,
            #[cfg(target_os = "windows")]
            show_animation: Rc::new(MainShow::default()),
            async_tx,
            async_rx,
        }
    }

    fn sync_ruler_to_ui(&self, main_window: &MainWindow) {
        sync_chart(main_window, &self.ruler);
        self.sync_ruler_controls_to_ui(main_window);
    }

    fn sync_ruler_controls_to_ui(&self, main_window: &MainWindow) {
        main_window.set_active_preset(match self.ruler.selection() {
            RangeSelection::Today => RangePreset::Today,
            RangeSelection::Last24Hours => RangePreset::Last24h,
            RangeSelection::Last7Days => RangePreset::Last7d,
            RangeSelection::Last30Days => RangePreset::Last30d,
            RangeSelection::ThisMonth => RangePreset::ThisMonth,
            RangeSelection::All => RangePreset::All,
            RangeSelection::Custom { .. } => RangePreset::Custom,
        });
        // 自定义浮层以已保存的起止为初始值，与当前是否选中自定义无关
        let overview = self.settings.get().overview;
        main_window.set_custom_start(
            overview
                .custom_start
                .map(format_local_minute)
                .unwrap_or_default()
                .into(),
        );
        main_window.set_custom_end(
            overview
                .custom_end
                .map(format_local_minute)
                .unwrap_or_default()
                .into(),
        );
        main_window.set_custom_end_now(overview.custom_end_now);
        main_window.set_ruler_loading(self.ruler.is_loading());
        main_window.set_ruler_error(self.ruler.error().unwrap_or("").into());
    }

    fn reload_series(&mut self, main_window: &MainWindow, snapshot: RangeSnapshot) {
        let tx = self.async_tx.clone();
        if let Err(error) = self.loader.load_at(
            main_window,
            &mut self.ruler,
            snapshot,
            &self.read,
            move |req_id, result| {
                let _ = tx.send((req_id, result));
                wake_ui();
            },
        ) {
            eprintln!("查询范围尺序列失败：{error}");
            self.ruler.apply_error(ruler_error_text());
        }
        self.sync_ruler_controls_to_ui(main_window);
    }

    fn drain_async_results(&mut self, main_window: &MainWindow) {
        let mut updated = false;
        for (req_id, result) in self.async_rx.try_iter() {
            if req_id != self.loader.current_request_id() {
                continue;
            }
            match result {
                Ok(series) => self.ruler.apply_series(series),
                Err(error) => {
                    eprintln!("后台查询范围尺日序列失败：{error}");
                    self.ruler.apply_error(ruler_error_text());
                }
            }
            updated = true;
        }
        if updated {
            self.sync_ruler_to_ui(main_window);
        }
    }

    fn mark_geometry_dirty(&mut self) {
        self.geometry_dirty = true;
    }

    fn flush_geometry(&mut self) {
        if !self.geometry_dirty {
            return;
        }
        self.geometry_dirty = false;
        let next = self.geometry.to_settings();
        if self.settings.get().window == next {
            return;
        }
        if let Err(error) = self.settings.save_window(next) {
            eprintln!("保存主窗口尺寸失败：{error}");
        }
    }

    fn apply_min_size(&mut self, main_window: &MainWindow, min_size: LogicalDimensions) {
        if self.current_min_size != min_size {
            self.current_min_size = min_size;
            main_window.set_window_min_width(min_size.width as f32);
            main_window.set_window_min_height(min_size.height as f32);
        }
        if self.min_inner_size_applied != Some(min_size) {
            let applied = main_window
                .window()
                .with_winit_window(|w| {
                    w.set_min_inner_size(Some(winit::dpi::LogicalSize::new(
                        min_size.width,
                        min_size.height,
                    )));
                })
                .is_some();
            if applied {
                self.min_inner_size_applied = Some(min_size);
            }
        }
    }

    fn sync_work_area_constraints(
        &mut self,
        main_window: &MainWindow,
        scale_override: Option<f32>,
        clamp_window: bool,
    ) {
        if main_window.get_update_card_mode() {
            return;
        }
        let saved_pos = self.geometry.x.zip(self.geometry.y);
        let work_area = query_main_window_work_area(main_window, saved_pos, scale_override);
        let min_size = effective_min_window_size(work_area);
        self.apply_min_size(main_window, min_size);
        if !clamp_window {
            return;
        }
        let target = clamp_window_size(self.geometry.width, self.geometry.height, work_area);
        self.geometry.width = target.width;
        self.geometry.height = target.height;
        let current_size = main_window.window().size();
        let scale = scale_override
            .unwrap_or_else(|| main_window.window().scale_factor())
            .max(1.0);
        let current_w = (current_size.width as f32 / scale).round() as u32;
        let current_h = (current_size.height as f32 / scale).round() as u32;
        if current_w != target.width || current_h != target.height {
            main_window
                .window()
                .set_size(WindowSize::Logical(LogicalSize::new(
                    target.width as f32,
                    target.height as f32,
                )));
        }
    }

    fn apply_initial_geometry(&mut self, main_window: &MainWindow) {
        if self.geometry_applied {
            return;
        }
        self.geometry_applied = true;
        if let (Some(x), Some(y)) = (self.geometry.x, self.geometry.y) {
            main_window
                .window()
                .set_position(WindowPosition::Physical(PhysicalPosition::new(x, y)));
        }
        let work_area =
            query_main_window_work_area(main_window, self.geometry.x.zip(self.geometry.y), None);
        let min_size = effective_min_window_size(work_area);
        self.current_min_size = min_size;
        main_window.set_window_min_width(min_size.width as f32);
        main_window.set_window_min_height(min_size.height as f32);
        let clamped = clamp_window_size(self.geometry.width, self.geometry.height, work_area);
        self.geometry.width = clamped.width;
        self.geometry.height = clamped.height;
        main_window
            .window()
            .set_size(WindowSize::Logical(LogicalSize::new(
                clamped.width as f32,
                clamped.height as f32,
            )));
    }

    /// 显示主窗口；返回 `true` 表示调用方应立即执行 `views.window_shown()`。
    fn show(
        &mut self,
        main_window: &MainWindow,
        panel: &PanelWindow,
        #[cfg_attr(not(target_os = "windows"), allow(unused))] views: &Rc<MainViews>,
    ) -> bool {
        let first_show = !self.shown_before;
        self.apply_initial_geometry(main_window);

        let reduce_motion = reduce_motion_enabled();
        set_reduce_motion(&main_window.global::<Theme>(), reduce_motion);

        let has_native_window = main_window.window().has_winit_window();
        let first_native = !has_native_window;
        let card_mode = main_window.get_update_card_mode();
        let minimized = main_window
            .window()
            .with_winit_window(|w| w.is_minimized().unwrap_or(false))
            .unwrap_or(false);
        #[cfg(target_os = "windows")]
        let animation_in_progress = self.show_animation.active.get();
        #[cfg(not(target_os = "windows"))]
        let animation_in_progress = false;
        #[cfg(windows)]
        if animation_in_progress {
            if minimized || card_mode {
                // 本次非动画显示将通知视图，不能在此再通知一次。
                self.cancel_show_animation(main_window, FinishShow::Flush);
            } else {
                main_window.window().with_winit_window(|w| w.focus_window());
                return false;
            }
        }
        let animation_in_progress = animation_in_progress && !minimized && !card_mode;
        let should_animate = should_animate_main_show(MainShowInput {
            is_windows: cfg!(target_os = "windows"),
            has_native_window,
            // 首次显示即使“减少动画”也要遮蔽到首帧画完，避免露出系统底色。
            reduce_motion: reduce_motion && !first_show,
            already_visible: self.visible || main_window.window().is_visible(),
            minimized,
            update_card_mode: card_mode,
            animation_in_progress,
        });
        #[cfg(target_os = "windows")]
        let mut should_animate = should_animate;
        #[cfg(target_os = "windows")]
        let mut cloaked = self.show_animation.cloaked.get();
        #[cfg(target_os = "windows")]
        if should_animate && !cloaked {
            match app::platform::set_window_cloaked(main_window.window(), true) {
                Ok(()) => {
                    cloaked = true;
                    self.show_animation.cloaked.set(true);
                }
                Err(error) => {
                    eprintln!("遮蔽主窗口失败：{error}");
                    should_animate = false;
                }
            }
        }
        if let Err(error) = main_window.show() {
            #[cfg(target_os = "windows")]
            if cloaked {
                match app::platform::set_window_cloaked(main_window.window(), false) {
                    Ok(()) => self.show_animation.cloaked.set(false),
                    Err(uncloak_error) => eprintln!("解除主窗口遮蔽失败：{uncloak_error}"),
                }
            }
            eprintln!("显示主窗口失败：{error}");
            return false;
        }

        if !card_mode {
            self.sync_work_area_constraints(main_window, None, !self.geometry.maximized);
        }
        let theme = main_window.window().with_winit_window(|w| {
            if !card_mode && self.geometry.maximized && !w.is_maximized() {
                w.set_maximized(true);
            }
            if minimized {
                w.set_minimized(false);
            }
            w.focus_window();
            w.theme()
        });
        if let Some(t) = theme {
            apply_winit_theme_to_main(main_window, t);
        }
        #[cfg(target_os = "windows")]
        let mut layered = self.show_animation.layered.get();
        #[cfg(target_os = "windows")]
        if should_animate {
            // winit 调整最大化等窗口状态时会重写 GWL_EXSTYLE，因此必须在状态调整之后再设置分层不透明；真实窗口仍由 DWM 遮蔽。
            match app::platform::set_window_alpha(main_window.window(), 255) {
                Ok(()) => {
                    layered = true;
                    self.show_animation.layered.set(true);
                }
                Err(error) => {
                    eprintln!("设置主窗口不透明度失败：{error}");
                    match app::platform::clear_window_alpha(main_window.window()) {
                        Ok(()) => {
                            layered = false;
                            self.show_animation.layered.set(false);
                        }
                        Err(clear_error) => {
                            layered = true;
                            self.show_animation.layered.set(true);
                            eprintln!("清除主窗口分层样式失败：{clear_error}");
                        }
                    }
                    if cloaked {
                        match app::platform::set_window_cloaked(main_window.window(), false) {
                            Ok(()) => {
                                cloaked = false;
                                self.show_animation.cloaked.set(false);
                            }
                            Err(uncloak_error) => {
                                eprintln!("解除主窗口遮蔽失败：{uncloak_error}");
                            }
                        }
                    }
                    should_animate = false;
                }
            }
        }
        if first_native {
            main_window.global::<Theme>().invoke_enable_theme_motion();
        }
        if should_animate {
            // 首帧先设置主窗口边框与缩放处理；面板和页面刷新延至出现动画收尾。
            apply_main_frame(main_window);
        } else {
            set_reduce_motion(&panel.global::<Theme>(), reduce_motion);
            if let Some(t) = theme {
                apply_winit_theme_to_panel(panel, t);
            }
            refresh_window_frames(panel, main_window);
        }
        if main_window.get_is_maximized() != self.geometry.maximized {
            main_window.set_is_maximized(self.geometry.maximized);
        }
        self.visible = true;
        request_notice_frame(main_window);
        self.shown_before = true;

        #[cfg(target_os = "windows")]
        {
            let mut pending = self.show_animation.pending_shown.get();
            let run_shown_now = pending.on_show(should_animate, animation_in_progress);
            self.show_animation.pending_shown.set(pending);
            if should_animate {
                let generation = self.show_animation.generation.get().wrapping_add(1);
                self.show_animation.generation.set(generation);
                self.show_animation.active.set(true);
                self.show_animation.awaiting_paint.set(true);
                self.show_animation.cloaked.set(cloaked);
                self.show_animation.layered.set(layered);
                self.show_animation.revealing.set(false);
                self.show_animation.instant.set(reduce_motion);
                self.show_animation.geometry.set(show_geometry(main_window));
                *self.show_animation.deferred.borrow_mut() = Some(DeferredAfterShow {
                    panel: panel.as_weak(),
                    views: Rc::downgrade(views),
                });
                let ops = Rc::new(RealShowOps(main_window.as_weak()));
                schedule_first_paint_timeout(&self.show_animation, &ops, generation);
                let paint_ops = Rc::clone(&ops);
                let weak = Rc::downgrade(&self.show_animation);
                app::platform::on_first_handoff_paint(move |paint| {
                    if let Err(error) = paint {
                        eprintln!("等待主窗口首帧呈现失败：{error}");
                    }
                    if let Some(show) = weak.upgrade() {
                        begin_main_show(&show, &paint_ops, generation);
                    }
                });
                let requested = main_window
                    .window()
                    .with_winit_window(|w| w.request_redraw())
                    .is_some();
                if !requested {
                    let (run_shown, _) =
                        finish_main_show(&self.show_animation, ops.as_ref(), FinishShow::Flush);
                    return run_shown;
                }
            } else if self.show_animation.layered.get() || self.show_animation.cloaked.get() {
                self.cancel_show_animation(main_window, FinishShow::Discard);
            }
            run_shown_now
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut pending = PendingWindowShown::default();
            pending.on_show(should_animate, animation_in_progress)
        }
    }

    fn cancel_show_animation(
        &self,
        #[cfg_attr(not(target_os = "windows"), allow(unused))] main_window: &MainWindow,
        #[cfg_attr(not(target_os = "windows"), allow(unused))] reason: FinishShow,
    ) -> bool {
        #[cfg(target_os = "windows")]
        {
            finish_main_show(
                &self.show_animation,
                &RealShowOps(main_window.as_weak()),
                reason,
            )
            .0
        }
        #[cfg(not(target_os = "windows"))]
        {
            if reason == FinishShow::Hide
                && let Err(error) = main_window.hide()
            {
                eprintln!("隐藏主窗口失败：{error}");
            }
            false
        }
    }

    fn hide(&mut self, main_window: &MainWindow) {
        self.flush_geometry();
        self.visible = false;
        dismiss_notice(main_window);
        self.cancel_show_animation(main_window, FinishShow::Hide);
    }
}

/// 把读数写入面板；与上次相同则不写，避免重建小时柱。
fn sync_panel(panel: &PanelWindow, shown: &mut PanelFrame, controller: &PanelController) {
    let frame = controller.state.frame(i32::from(jiff::Zoned::now().hour()));
    if frame == *shown {
        return;
    }
    *shown = frame.clone();
    panel.set_today_value(frame.today_value.into());
    panel.set_hourly_ratios(ModelRc::new(VecModel::from(frame.hourly_ratios)));
    panel.set_highlight_hour(frame.highlight_hour);
    panel.set_error_text(frame.error_text.into());
    panel.set_importing(frame.importing);
    panel.set_import_ratio(frame.import_ratio);
    panel.set_imported_requests(frame.imported_requests.into());
}

/// 窗口缩放事件带来的尺寸读数：物理像素宽高、缩放系数与当前有效最小尺寸。
#[derive(Clone, Copy)]
struct ResizedSize {
    width_px: u32,
    height_px: u32,
    scale: f32,
    min_size: LogicalDimensions,
}

fn apply_resized_event(
    geometry: &mut WindowGeometry,
    visible: bool,
    size: ResizedSize,
    maximized: bool,
    minimized: bool,
) -> bool {
    if !visible || minimized {
        return false;
    }
    let prev = *geometry;
    geometry.maximized = maximized;
    if !maximized && size.width_px > 0 && size.height_px > 0 {
        let scale = if size.scale.is_finite() && size.scale > 0.0 {
            size.scale
        } else {
            1.0
        };
        geometry.width = ((size.width_px as f32 / scale).round() as u32).max(size.min_size.width);
        geometry.height =
            ((size.height_px as f32 / scale).round() as u32).max(size.min_size.height);
    }
    *geometry != prev
}

fn apply_moved_event(
    geometry: &mut WindowGeometry,
    visible: bool,
    x: i32,
    y: i32,
    maximized: bool,
    minimized: bool,
) -> bool {
    if !visible || maximized || minimized {
        return false;
    }
    let prev = *geometry;
    geometry.x = Some(x);
    geometry.y = Some(y);
    *geometry != prev
}

fn to_resize_direction(edge: ResizeEdge) -> winit::window::ResizeDirection {
    use winit::window::ResizeDirection;
    match edge {
        ResizeEdge::North => ResizeDirection::North,
        ResizeEdge::South => ResizeDirection::South,
        ResizeEdge::East => ResizeDirection::East,
        ResizeEdge::West => ResizeDirection::West,
        ResizeEdge::NorthEast => ResizeDirection::NorthEast,
        ResizeEdge::NorthWest => ResizeDirection::NorthWest,
        ResizeEdge::SouthEast => ResizeDirection::SouthEast,
        ResizeEdge::SouthWest => ResizeDirection::SouthWest,
    }
}

struct ActivationThread {
    stopper: Stopper,
    thread: JoinHandle<io::Result<()>>,
}

impl ActivationThread {
    fn start(
        mut instance: SingleInstance,
        open_main_window: impl Fn() + Clone + Send + 'static,
    ) -> io::Result<Self> {
        let stopper = instance.stopper()?;
        let thread = thread::Builder::new()
            .name("pikatok-activation".into())
            .spawn(move || {
                loop {
                    let open_main_window = open_main_window.clone();
                    let mut dispatched = Ok(());
                    let active = instance.wait_for_activation(|| {
                        dispatched = slint::invoke_from_event_loop(open_main_window);
                    })?;
                    if !active {
                        return Ok(());
                    }
                    match dispatched {
                        Ok(()) => {}
                        Err(slint::EventLoopError::EventLoopTerminated) => return Ok(()),
                        Err(error) => return Err(io::Error::other(error)),
                    }
                }
            })?;
        Ok(Self { stopper, thread })
    }

    fn stop(self) -> io::Result<()> {
        self.stopper.stop()?;
        self.thread
            .join()
            .map_err(|_| io::Error::other("唤起线程发生 panic"))?
    }
}

/// 托盘退出时先撤下可见窗口；停止事件循环后，窗口将无法再处理输入或重绘。
fn prepare_tray_exit<R>(
    main: Option<&MainWindow>,
    panel: Option<&PanelWindow>,
    popup: &Rc<RefCell<PanelPopup>>,
    ctrl: &RefCell<MainWindowController<R>>,
) where
    R: Fn(RangeSnapshot, Option<&str>) -> Result<RangeSeries, StoreError>,
{
    if let Some(main) = main {
        ctrl.borrow_mut().visible = false;
        dismiss_notice(main);
        ctrl.borrow().cancel_show_animation(main, FinishShow::Hide);
    }
    if let Some(panel) = panel {
        hide_panel(panel, popup, Duration::ZERO);
    }
    ctrl.borrow_mut().flush_geometry();
}

fn request_quit() {
    if let Err(error) = slint::quit_event_loop() {
        eprintln!("退出界面循环失败：{error}");
    }
}

struct UiContext<'a, C> {
    data_dir: &'a Path,
    db_path: &'a Path,
    settings: &'a Settings,
    bridge: &'a Rc<Bridge<C>>,
    usage: &'a UsageThread,
    quota: &'a QuotaService,
    pricing: &'a PricingService,
    rates: &'a RatesService,
    update: &'a UpdateHandle,
    pricing_events_tx: Sender<PricingEvent>,
    pricing_events: Receiver<PricingEvent>,
    quota_attempts: Receiver<jiff::Timestamp>,
    quota_refreshing: Receiver<bool>,
    plugin_confirmations: Receiver<PluginWrite>,
    /// 配置与切换记录的写入确认。
    profile_confirmations: Receiver<()>,
    env: plugin::Environment,
    writer: crossbeam_channel::Sender<model::WriteRequest>,
    /// 写线程意外退出时在界面线程收到通知。
    writer_closed: Receiver<()>,
    logger: Arc<Logger>,
    /// 启动打开数据库之前，数据库文件是否已经存在。
    database_existed: bool,
}

/// 界面语言变化：切换词条并让由 Rust 拼装文字的界面重新推送。
fn register_language_listener<R>(
    shared_settings: &SharedSettings,
    views: &Rc<MainViews>,
    quota_ui: panel_quota::QuotaUi,
    tray: Option<Rc<app::tray::TrayHandle>>,
    main_window: &MainWindow,
    main_ctrl: &Rc<RefCell<MainWindowController<R>>>,
    initial_language: app::settings::Language,
) where
    R: Fn(RangeSnapshot, Option<&str>) -> Result<RangeSeries, StoreError> + 'static,
{
    // 视图模块经 ViewContext 持有 SharedSettings，此处须用弱引用避免循环引用阻止退出。
    let views = Rc::downgrade(views);
    let main_weak = main_window.as_weak();
    let main_ctrl = Rc::downgrade(main_ctrl);
    let applied = RefCell::new(initial_language);
    shared_settings.on_change(move |settings| {
        if *applied.borrow() == settings.general.language {
            return;
        }
        *applied.borrow_mut() = settings.general.language.clone();
        app::i18n::apply_language(settings.general.language.as_str());
        if let Some(views) = views.upgrade() {
            views.language_changed();
        }
        if let (Some(main), Some(ctrl)) = (main_weak.upgrade(), main_ctrl.upgrade()) {
            ctrl.borrow_mut().sync_ruler_to_ui(&main);
        }
        quota_ui.update_language();
        if let Some(tray) = &tray {
            tray.set_language();
        }
        wake_ui();
    });
}

/// 绑定面板与主窗口的交互回调；所有回调对控制器、视图与设置均只持弱引用，
/// 避免事件循环退出后仍有挂起任务持有窗口时拖住写转发与设置线程。
fn register_window_callbacks<R>(
    panel: &PanelWindow,
    main_window: &MainWindow,
    popup: &Rc<RefCell<PanelPopup>>,
    main_ctrl: &Rc<RefCell<MainWindowController<R>>>,
    views: &Rc<MainViews>,
    shared_settings: &Rc<SharedSettings>,
    open_main: impl Fn() + Clone + 'static,
) where
    R: Fn(RangeSnapshot, Option<&str>) -> Result<RangeSeries, StoreError> + 'static,
{
    {
        let open_main = open_main.clone();
        let panel_weak = panel.as_weak();
        let popup = Rc::downgrade(popup);
        let views = Rc::downgrade(views);
        panel.on_add_account_requested(move || {
            if let (Some(panel), Some(popup), Some(views)) =
                (panel_weak.upgrade(), popup.upgrade(), views.upgrade())
            {
                open_main();
                views.navigate(Navigation::Accounts(AccountsTarget::Add));
                hide_panel(
                    &panel,
                    &popup,
                    panel_fade_duration(false, reduce_motion_enabled()),
                );
            }
        });
    }

    {
        let popup = Rc::downgrade(popup);
        let panel_weak = panel.as_weak();
        panel.on_close_requested(move || {
            if let (Some(p), Some(popup)) = (panel_weak.upgrade(), popup.upgrade()) {
                hide_panel(
                    &p,
                    &popup,
                    panel_fade_duration(false, reduce_motion_enabled()),
                );
            }
        });
    }

    {
        let popup = Rc::downgrade(popup);
        let panel_weak = panel.as_weak();
        let main_weak = main_window.as_weak();
        panel.window().on_winit_window_event(move |_win, event| {
            #[cfg(windows)]
            note_window_activity(event);
            match event {
                #[cfg(not(target_os = "windows"))]
                winit::event::WindowEvent::Focused(false) => {
                    if let (Some(p), Some(popup)) = (panel_weak.upgrade(), popup.upgrade()) {
                        hide_panel(
                            &p,
                            &popup,
                            panel_fade_duration(false, reduce_motion_enabled()),
                        );
                    }
                }
                winit::event::WindowEvent::ThemeChanged(theme) => {
                    if let (Some(p), Some(m)) = (panel_weak.upgrade(), main_weak.upgrade()) {
                        apply_winit_theme(&p, Some(&m), Some(*theme));
                        refresh_window_frames(&p, &m);
                    }
                }
                #[cfg(windows)]
                winit::event::WindowEvent::RedrawRequested => {
                    if let (Some(p), Some(popup)) = (panel_weak.upgrade(), popup.upgrade()) {
                        reveal_panel_after_paint(&p, &popup);
                    }
                }
                _ => {}
            }
            EventResult::Propagate
        });
    }

    // 单次定时器随每次尺寸或位置变化重新计时，停止变化后保存一次。
    let schedule_geometry_save = {
        let timer = Rc::new(slint::Timer::default());
        let ctrl = Rc::downgrade(main_ctrl);
        move || {
            let ctrl = ctrl.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                GEOMETRY_SAVE_DEBOUNCE,
                move || {
                    if let Some(ctrl) = ctrl.upgrade() {
                        ctrl.borrow_mut().flush_geometry();
                    }
                },
            );
        }
    };

    // 主窗口自绘标题栏、缩放、关闭即隐藏、范围尺与快捷键回调
    {
        let main_weak = main_window.as_weak();
        main_window.on_drag_window(move || {
            if let Some(m) = main_weak.upgrade()
                && update_ui::window_drag_allowed(&m)
            {
                m.window().with_winit_window(|w| {
                    let _ = w.drag_window();
                });
            }
        });
    }
    {
        let main_weak = main_window.as_weak();
        main_window.on_drag_resize(move |edge| {
            if let Some(m) = main_weak.upgrade() {
                let dir = to_resize_direction(edge);
                m.window().with_winit_window(|w| {
                    let _ = w.drag_resize_window(dir);
                });
            }
        });
    }
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::downgrade(main_ctrl);
        let views = Rc::downgrade(views);
        main_window.on_minimize_requested(move || {
            if let Some(m) = main_weak.upgrade() {
                if let Some(views) = views.upgrade() {
                    if let Some(ctrl) = ctrl.upgrade() {
                        let run_shown = ctrl
                            .borrow_mut()
                            .cancel_show_animation(&m, FinishShow::Flush);
                        if run_shown {
                            views.window_shown();
                        }
                    }
                    views.window_minimized();
                }
                dismiss_notice(&m);
                m.window().with_winit_window(|w| w.set_minimized(true));
            }
        });
    }
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::downgrade(main_ctrl);
        let schedule_save = schedule_geometry_save.clone();
        main_window.on_toggle_maximize_requested(move || {
            if let (Some(m), Some(ctrl)) = (main_weak.upgrade(), ctrl.upgrade()) {
                let next_max = m
                    .window()
                    .with_winit_window(|w| {
                        let next = !w.is_maximized();
                        w.set_maximized(next);
                        next
                    })
                    .unwrap_or(false);
                m.set_is_maximized(next_max);
                let mut c = ctrl.borrow_mut();
                c.geometry.maximized = next_max;
                c.mark_geometry_dirty();
                schedule_save();
            }
        });
    }
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::downgrade(main_ctrl);
        let views = Rc::downgrade(views);
        main_window.on_close_requested(move || {
            if let (Some(m), Some(ctrl), Some(views)) =
                (main_weak.upgrade(), ctrl.upgrade(), views.upgrade())
            {
                if m.get_update_in_progress() || m.get_update_card_mode() {
                    return;
                }
                ctrl.borrow_mut().hide(&m);
                views.window_hidden();
            }
        });
    }
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::downgrade(main_ctrl);
        let views = Rc::downgrade(views);
        main_window.window().on_close_requested(move || {
            if let (Some(m), Some(ctrl), Some(views)) =
                (main_weak.upgrade(), ctrl.upgrade(), views.upgrade())
            {
                if m.get_update_in_progress() || m.get_update_card_mode() {
                    return CloseRequestResponse::KeepWindowShown;
                }
                ctrl.borrow_mut().hide(&m);
                views.window_hidden();
            }
            CloseRequestResponse::KeepWindowShown
        });
    }
    {
        let panel_weak = panel.as_weak();
        let main_weak = main_window.as_weak();
        #[cfg(windows)]
        let show = Rc::downgrade(&main_ctrl.borrow().show_animation);
        let ctrl = Rc::downgrade(main_ctrl);
        let views = Rc::downgrade(views);
        main_window
            .window()
            .on_winit_window_event(move |_win, event| {
                #[cfg(windows)]
                {
                    if matches!(
                        event,
                        winit::event::WindowEvent::Resized(_)
                            | winit::event::WindowEvent::Moved(_)
                            | winit::event::WindowEvent::ScaleFactorChanged { .. }
                    ) && let (Some(show), Some(main)) = (show.upgrade(), main_weak.upgrade())
                        && show.active.get()
                        && show.geometry.get() != show_geometry(&main)
                    {
                        complete_main_show(&show, &RealShowOps(main_weak.clone()));
                    }
                    note_window_activity(event);
                    if let winit::event::WindowEvent::Focused(focused) = event {
                        MAIN_WINDOW_FOCUSED.set(*focused);
                        note_activity();
                    }
                }
                match event {
                    winit::event::WindowEvent::RedrawRequested => notice_after_paint(&main_weak),
                    winit::event::WindowEvent::Focused(true) => {
                        if let Some(m) = main_weak.upgrade() {
                            request_notice_frame(&m);
                        }
                    }
                    winit::event::WindowEvent::ThemeChanged(theme) => {
                        if let (Some(p), Some(m)) = (panel_weak.upgrade(), main_weak.upgrade()) {
                            apply_winit_theme(&p, Some(&m), Some(*theme));
                            refresh_window_frames(&p, &m);
                        }
                    }
                    winit::event::WindowEvent::Resized(size) => {
                        if let (Some(m), Some(ctrl)) = (main_weak.upgrade(), ctrl.upgrade()) {
                            if m.get_update_card_mode() {
                                return EventResult::Propagate;
                            }
                            let (maximized, minimized) = m
                                .window()
                                .with_winit_window(|w| {
                                    (w.is_maximized(), w.is_minimized().unwrap_or(false))
                                })
                                .unwrap_or((false, false));
                            let collapsed = minimized || size.width == 0 || size.height == 0;
                            if collapsed {
                                dismiss_notice(&m);
                            } else {
                                request_notice_frame(&m);
                            }
                            if let Some(views) = views.upgrade() {
                                if collapsed {
                                    let run_shown = ctrl
                                        .borrow_mut()
                                        .cancel_show_animation(&m, FinishShow::Flush);
                                    if run_shown {
                                        views.window_shown();
                                    }
                                    views.window_minimized();
                                } else {
                                    views.window_restored();
                                }
                            }
                            m.set_is_maximized(maximized);
                            let scale = m.window().scale_factor();
                            let mut c = ctrl.borrow_mut();
                            let visible = c.visible;
                            let min_size = c.current_min_size;
                            if apply_resized_event(
                                &mut c.geometry,
                                visible,
                                ResizedSize {
                                    width_px: size.width,
                                    height_px: size.height,
                                    scale,
                                    min_size,
                                },
                                maximized,
                                minimized,
                            ) {
                                c.mark_geometry_dirty();
                                schedule_geometry_save();
                            }
                        }
                    }
                    winit::event::WindowEvent::Moved(pos) => {
                        if let (Some(m), Some(ctrl)) = (main_weak.upgrade(), ctrl.upgrade()) {
                            if m.get_update_card_mode() {
                                return EventResult::Propagate;
                            }
                            let (maximized, minimized) = m
                                .window()
                                .with_winit_window(|w| {
                                    (w.is_maximized(), w.is_minimized().unwrap_or(false))
                                })
                                .unwrap_or((false, false));
                            let mut c = ctrl.borrow_mut();
                            let visible = c.visible;
                            if apply_moved_event(
                                &mut c.geometry,
                                visible,
                                pos.x,
                                pos.y,
                                maximized,
                                minimized,
                            ) {
                                c.mark_geometry_dirty();
                                schedule_geometry_save();
                            }
                            if visible && !minimized {
                                let work_area =
                                    query_main_window_work_area(&m, Some((pos.x, pos.y)), None);
                                let min_size = effective_min_window_size(work_area);
                                if min_size != c.current_min_size {
                                    c.apply_min_size(&m, min_size);
                                }
                            }
                        }
                    }
                    winit::event::WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                        if let (Some(m), Some(ctrl)) = (main_weak.upgrade(), ctrl.upgrade()) {
                            if m.get_update_card_mode() {
                                return EventResult::Propagate;
                            }
                            let (maximized, minimized) = m
                                .window()
                                .with_winit_window(|w| {
                                    (w.is_maximized(), w.is_minimized().unwrap_or(false))
                                })
                                .unwrap_or((false, false));
                            if !minimized {
                                ctrl.borrow_mut().sync_work_area_constraints(
                                    &m,
                                    Some(*scale_factor as f32),
                                    !maximized,
                                );
                            }
                        }
                    }
                    _ => {}
                }
                EventResult::Propagate
            });
    }
    {
        // 选中的时间范围写入设置并重读柱状图
        let main_weak = main_window.as_weak();
        let ctrl = Rc::downgrade(main_ctrl);
        let settings = Rc::downgrade(shared_settings);
        let views = Rc::downgrade(views);
        let select_range = Rc::new(move |selection: RangeSelection| {
            let (Some(m), Some(ctrl), Some(settings), Some(views)) = (
                main_weak.upgrade(),
                ctrl.upgrade(),
                settings.upgrade(),
                views.upgrade(),
            ) else {
                return;
            };
            if !ctrl.borrow_mut().ruler.select(selection) {
                return;
            }
            // 设置监听会借用控制器，写设置期间不能持有借用
            if let Err(error) = settings.update(|s| selection.write_to(&mut s.overview)) {
                eprintln!("保存时间范围失败：{error}");
            }
            ctrl.borrow_mut().reload_series(&m, views.range_snapshot());
        });
        let select = Rc::clone(&select_range);
        main_window.on_preset_selected(move |preset| {
            select(match preset {
                RangePreset::Today => RangeSelection::Today,
                RangePreset::Last24h => RangeSelection::Last24Hours,
                RangePreset::Last7d => RangeSelection::Last7Days,
                RangePreset::Last30d => RangeSelection::Last30Days,
                RangePreset::ThisMonth => RangeSelection::ThisMonth,
                RangePreset::All => RangeSelection::All,
                // “自定义”只经浮层的确定选中
                RangePreset::Custom => return,
            });
        });
        main_window.on_custom_range_applied(move |start, end, end_now| {
            let parse = |text: &str| parse_local_minute(text).expect("浮层只在起止有效时应用");
            select_range(RangeSelection::Custom {
                start: parse(&start),
                end: (!end_now).then(|| parse(&end)),
            });
        });
    }
    {
        // 概览读数点击后切换柱状图指标（ui.md §4.2 第 1 条）
        let main_weak = main_window.as_weak();
        let ctrl = Rc::downgrade(main_ctrl);
        main_window.on_chart_metric_selected(move |metric| {
            if let (Some(m), Some(ctrl)) = (main_weak.upgrade(), ctrl.upgrade()) {
                let mut c = ctrl.borrow_mut();
                apply_chart_metric(&m, &mut c.ruler, metric);
            }
        });
    }
}

#[cfg(windows)]
type HandoffPlatformReady = Box<dyn FnOnce(io::Result<SingleInstance>)>;

enum UiStartup {
    Normal(SingleInstance),
    #[cfg(windows)]
    Handoff {
        handoff: Handoff,
        install_dir: PathBuf,
    },
}

#[cfg(windows)]
fn fail_handoff_startup(error: impl Into<Box<dyn Error>>) {
    HANDOFF_STARTUP_ERROR.set(Some(error.into()));
    request_quit();
}

#[cfg(windows)]
fn notify_handoff_platform(result: io::Result<SingleInstance>) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ready) = HANDOFF_PLATFORM_READY.take() {
            ready(result);
        }
    });
}

#[cfg(windows)]
fn wait_for_handoff_platform(
    handoff: Handoff,
    install_dir: PathBuf,
    on_ready: impl FnOnce(),
) -> io::Result<()> {
    apply::signal_ready(&handoff).map_err(io::Error::other)?;
    on_ready();
    thread::Builder::new()
        .name("pikatok-update-handoff".into())
        .spawn(move || {
            let instance = apply::wait_for_old_exit(&handoff, &install_dir)
                .map_err(io::Error::other)
                .and_then(|()| app::platform::initialize_after_handoff());
            notify_handoff_platform(instance);
        })?;
    Ok(())
}

#[cfg(windows)]
fn automatic_page(window: &MainWindow) -> RestartPage {
    if window.get_settings_open() {
        RestartPage::Settings
    } else if window.get_active_view() == app::bridge::main_window::ui::MainView::Pricing {
        RestartPage::Pricing
    } else {
        RestartPage::Overview
    }
}

#[cfg(windows)]
async fn restore_automatic_window(
    main: &MainWindow,
    panel: &PanelWindow,
    presentation: RestartPresentation,
) -> Result<(), Box<dyn Error>> {
    use app::bridge::main_window::ui::MainView;
    let (page, minimize) = match presentation {
        RestartPresentation::Hidden => return Ok(()),
        RestartPresentation::Minimized { page } => (page, true),
        RestartPresentation::Unfocused { page } => (page, false),
    };
    // Winit 初次显示的 active 标志取原生窗口属性；只有这个窗口禁用激活。
    CREATING_SILENT_MAIN.set(true);
    let native = main.window().winit_window().await;
    CREATING_SILENT_MAIN.set(false);
    let native = native?;
    match page {
        RestartPage::Overview => {}
        RestartPage::Pricing => main.invoke_switch_view(MainView::Pricing),
        RestartPage::Settings => {
            main.set_settings_open(true);
            main.invoke_settings_toggled(true);
        }
    }
    apply_winit_theme(panel, Some(main), native.theme());
    main.global::<Theme>().invoke_enable_theme_motion();
    install_resize_frame(main.window())?;
    let border = main.global::<Theme>().get_window_border();
    main.set_compositor_frame(apply_frame_now(main.window(), border));
    main.show()?;
    if minimize {
        app::platform::show_minimized_without_activation(main.window())?;
    }
    Ok(())
}

#[cfg(windows)]
fn automatic_update_blocked(window: &MainWindow, pricing_dirty: bool) -> Option<AutoUpdateBlock> {
    use app::bridge::main_window::ui::{
        AccountsData, AccountsStep, OverviewData, PluginsData, PricingData, PricingRepriceState,
        ProfileSwitchPhase, ProfilesData, StorageData, StoragePurgeState,
    };
    let accounts = window.global::<AccountsData>();
    let profiles = window.global::<ProfilesData>();
    let plugins = window.global::<PluginsData>();
    let pricing = window.global::<PricingData>();
    let storage = window.global::<StorageData>();
    if UPDATE_HANDOFF_BUSY.get() {
        Some(AutoUpdateBlock::HandoffBusy)
    } else if window.global::<OverviewData>().get_importing() {
        Some(AutoUpdateBlock::Importing)
    } else if accounts.get_step() != AccountsStep::Closed {
        Some(AutoUpdateBlock::AccountForm)
    } else if accounts.get_confirm_id() != 0 {
        Some(AutoUpdateBlock::AccountConfirm)
    } else if profiles.get_form_open() {
        Some(AutoUpdateBlock::ProfileForm)
    } else if profiles.get_confirm_id() != 0 {
        Some(AutoUpdateBlock::ProfileConfirm)
    } else if profiles.get_switching() || profiles.get_switch_phase() != ProfileSwitchPhase::Closed
    {
        Some(AutoUpdateBlock::ProfileSwitching)
    } else if plugins.get_consent_open()
        || plugins.get_clear_prompt_open()
        || plugins.get_choosing_root_id()
        || plugins.get_picking()
    {
        Some(AutoUpdateBlock::PluginDialog)
    } else if pricing_dirty {
        Some(AutoUpdateBlock::PricingEditing)
    } else if pricing.get_reprice_state() == PricingRepriceState::Running {
        Some(AutoUpdateBlock::Repricing)
    } else if matches!(
        storage.get_purge_state(),
        StoragePurgeState::Confirm | StoragePurgeState::Running
    ) {
        Some(AutoUpdateBlock::Purging)
    } else {
        None
    }
}

fn run_ui<C: 'static>(
    context: UiContext<'_, C>,
    startup: UiStartup,
    activation: &mut Option<ActivationThread>,
) -> Result<(), Box<dyn Error>> {
    let UiContext {
        data_dir,
        db_path,
        settings,
        bridge,
        usage,
        quota,
        pricing,
        rates,
        update,
        pricing_events_tx,
        pricing_events,
        quota_attempts,
        quota_refreshing,
        plugin_confirmations,
        profile_confirmations,
        env,
        writer,
        writer_closed,
        logger,
        database_existed,
    } = context;
    CREATING_PANEL.set(true);
    let panel = PanelWindow::new()?;
    CREATING_PANEL.set(false);
    let main_window = MainWindow::new()?;
    main_window.set_app_icon(window_icon());
    app::bridge::main_window::attach_update_ui(&main_window, update);
    app::bridge::main_window::attach_select_ui(&main_window);
    let reduce_motion = reduce_motion_enabled();
    let theme_mode = to_theme_mode(settings.general.theme);

    panel.global::<Theme>().set_reduce_motion(reduce_motion);
    panel.global::<Theme>().set_mode(theme_mode);
    main_window
        .global::<Theme>()
        .set_reduce_motion(reduce_motion);
    main_window.global::<Theme>().set_mode(theme_mode);

    // 插件图标：主窗口与电量面板各接一次，两个窗口各有自己的全局单例实例。
    let icons = Rc::new(PluginIconCache::new(data_dir.to_path_buf()));
    plugin_icons::attach(&main_window.global::<PluginIcons>(), Rc::clone(&icons));
    plugin_icons::attach(&panel.global::<PluginIcons>(), Rc::clone(&icons));
    // 插件清单重新加载后：图标缓存作废，两个窗口的图标重新取。
    let refresh_icons = {
        let icons = Rc::clone(&icons);
        let main_weak = main_window.as_weak();
        let panel_weak = panel.as_weak();
        move || {
            if let Some(main) = main_weak.upgrade() {
                plugin_icons::invalidate(&main.global::<PluginIcons>(), &icons);
            }
            if let Some(panel) = panel_weak.upgrade() {
                plugin_icons::invalidate(&panel.global::<PluginIcons>(), &icons);
            }
        }
    };
    let refresh_icons_pump = refresh_icons.clone();

    // 界面语言：外部翻译器须在平台与首个组件创建之后设置
    match app::i18n::load_language_plugins(data_dir, db_path) {
        Ok(plugins) => app::i18n::set_plugins(plugins),
        Err(error) => eprintln!("读取语言插件失败：{error}"),
    }
    app::i18n::apply_language(settings.general.language.as_str());

    let popup = Rc::new(RefCell::new(PanelPopup::default()));
    let shared_settings = SharedSettings::new(settings.clone(), bridge.settings_saver());
    main_window.set_tab_focus_enabled(settings.developer.tab_focus);
    main_window.set_enhanced_readability(settings.developer.enhanced_readability);
    panel.set_tab_focus_enabled(settings.developer.tab_focus);
    panel.set_enhanced_readability(settings.developer.enhanced_readability);
    let main_ctrl = Rc::new(RefCell::new(MainWindowController::new(
        db_path.to_path_buf(),
        range_series_reader_at(db_path)?,
        Rc::clone(&shared_settings),
    )));
    let handoff = update.startup_handoff();
    if let Some(handoff) = &handoff
        && handoff.restore.is_none()
    {
        let (geometry, min_size) = update_ui::prepare_handoff(
            &main_window,
            &settings.window,
            &handoff.new_version,
            handoff.card_stage,
        );
        let mut ctrl = main_ctrl.borrow_mut();
        ctrl.geometry = geometry;
        ctrl.current_min_size = min_size;
        ctrl.geometry_applied = true;
    } else {
        main_ctrl.borrow_mut().apply_initial_geometry(&main_window);
    }
    {
        let ctrl = Rc::downgrade(&main_ctrl);
        app::bridge::main_window::update_ui::set_geometry_source(
            &main_window,
            update,
            move |window| {
                let ctrl = ctrl
                    .upgrade()
                    .expect("几何回调与主窗口控制器在同一事件循环中");
                let mut ctrl = ctrl.borrow_mut();
                let previous = ctrl.geometry;
                let w = window.window();
                let (size, maximized) = w
                    .with_winit_window(|native| {
                        (
                            native.inner_size().to_logical::<u32>(native.scale_factor()),
                            native.is_maximized(),
                        )
                    })
                    .expect("点击更新或结束拖动时原生主窗口已创建");
                window.set_is_maximized(maximized);
                ctrl.geometry.maximized = maximized;
                // 最大化时保留恢复到普通窗口所需的位置及逻辑尺寸。
                if !maximized {
                    let position = w.position();
                    ctrl.geometry.x = Some(position.x);
                    ctrl.geometry.y = Some(position.y);
                    ctrl.geometry.width = size.width;
                    ctrl.geometry.height = size.height;
                }
                if ctrl.geometry != previous {
                    ctrl.mark_geometry_dirty();
                }
                ctrl.geometry.to_settings()
            },
        );
    }

    let panel_ctrl = Rc::new(RefCell::new(
        PanelController::new(
            &settings.money,
            database_query(db_path.to_path_buf(), jiff::tz::TimeZone::system()),
        )
        .with_notify(wake_ui),
    ));
    let views = Rc::new(MainViews::attach(
        &main_window,
        bridge.as_ref(),
        ViewEnv {
            data_dir: data_dir.to_path_buf(),
            db_path: db_path.to_path_buf(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&shared_settings),
        &mut main_ctrl.borrow_mut().ruler,
    ));
    views.set_quota_control(quota.control.clone());
    views.set_logger(Arc::clone(&logger));
    // Shell 分发同一快照之前，先把客户端筛选交给柱状图。
    {
        let ctrl = Rc::downgrade(&main_ctrl);
        views.on_plugin_changed(move |plugin| {
            if let Some(ctrl) = ctrl.upgrade() {
                ctrl.borrow_mut()
                    .ruler
                    .set_plugin_id(plugin.map(str::to_owned));
            }
        });
    }
    {
        let control = pricing.control.clone();
        let events = pricing_events_tx;
        pricing.bind_settings(&shared_settings);
        if let Some(sources) = &pricing.sources {
            views
                .pricing()
                .borrow_mut()
                .set_source_control(sources.control.clone());
        }
        let weak = Rc::downgrade(&views);
        views
            .pricing()
            .borrow_mut()
            .set_reprice_trigger(Box::new(move || {
                if let Some(views) = weak.upgrade() {
                    views.invalidate_ledger_metadata();
                }
                if let Err(error) = control.request_reprice() {
                    eprintln!("请求价格重算失败：{error}");
                    let _ = events.send(PricingEvent::Finished(Err(error.to_string())));
                    wake_ui();
                }
            }));
        let control = usage.control.clone();
        let pricing_control = pricing.control.clone();
        let weak = Rc::downgrade(&views);
        // `Saved` 只表示写请求已发出，重新加载由写线程的 `PluginChanged` 确认触发（见事件循环中的 `plugin_confirmations`）。
        views
            .plugin_settings()
            .borrow_mut()
            .on_changed(move |change| {
                if matches!(change, PluginsChanged::Reload) {
                    if let Some(views) = weak.upgrade() {
                        views.invalidate_ledger_metadata();
                    }
                    refresh_icons();
                    if let Err(error) = control.reload_plugins() {
                        eprintln!("请求重新加载插件失败：{error}");
                    }
                    if let Err(error) = pricing_control.request_reprice() {
                        eprintln!("请求价格重算失败：{error}");
                    }
                }
            });
    }
    {
        let main_weak = main_window.as_weak();
        let panel_weak = panel.as_weak();
        let main_ctrl = Rc::downgrade(&main_ctrl);
        let panel_ctrl = Rc::downgrade(&panel_ctrl);
        let quota = quota.control.clone();
        let usage = usage.control.clone();
        let update = update.control();
        shared_settings.on_change(move |settings| {
            let mode = to_theme_mode(settings.general.theme);
            if let Some(main) = main_weak.upgrade() {
                main.global::<Theme>().set_mode(mode);
                main.set_tab_focus_enabled(settings.developer.tab_focus);
                main.set_enhanced_readability(settings.developer.enhanced_readability);
                if let Some(ctrl) = main_ctrl.upgrade() {
                    let mut ctrl = ctrl.borrow_mut();
                    ctrl.ruler.update_money_settings(&settings.money);
                    ctrl.sync_ruler_to_ui(&main);
                }
            }
            if let Some(panel) = panel_weak.upgrade() {
                panel.global::<Theme>().set_mode(mode);
                panel.set_tab_focus_enabled(settings.developer.tab_focus);
                panel.set_enhanced_readability(settings.developer.enhanced_readability);
                if let Some(ctrl) = panel_ctrl.upgrade() {
                    ctrl.borrow_mut()
                        .state
                        .update_money_settings(&settings.money);
                    wake_ui();
                }
            }
            // 设置里切换主题与标题栏深浅色按钮都走到这里
            if let (Some(panel), Some(main)) = (panel_weak.upgrade(), main_weak.upgrade()) {
                refresh_window_frames(&panel, &main);
            }
            if let Err(error) = quota.apply_settings(settings) {
                eprintln!("更新额度设置失败：{error}");
            }
            let interval = Duration::from_secs(settings.general.usage_refresh_secs);
            if let Err(error) = usage.set_refresh_interval(interval) {
                eprintln!("更新用量刷新间隔失败：{error}");
            }
            if let Err(error) =
                update.apply_settings(settings.update.clone(), settings.developer.simulate_update)
            {
                eprintln!("更新软件更新设置失败：{error}");
            }
        });
    }
    // 放在设置同步订阅之后，确保切换通道时先执行 apply_settings 再发起 check_now。
    UI_SETTINGS.set(Rc::downgrade(&shared_settings));
    app::bridge::main_window::general::attach_update_settings(
        &main_window,
        Rc::new(update.control()),
        &shared_settings,
    );
    main_window
        .global::<app::bridge::main_window::ui::UpdateNoticeData>()
        .on_finished({
            let weak = main_window.as_weak();
            move || {
                UPDATE_NOTICE.with_borrow_mut(|state| {
                    if let Some(state) = state {
                        state.showing = false;
                    }
                });
                if let Some(main) = weak.upgrade() {
                    request_notice_frame(&main);
                }
            }
        });
    {
        let weak = main_window.as_weak();
        let control = update.control();
        UPDATE_NOTICE.with_borrow_mut(|state| {
            if let Some(state) = state {
                let reader = control.clone();
                state.read_failure = Some(Box::new(move || reader.auto_failure()));
            }
        });
        sync_auto_failure_notice(&main_window, control.auto_failure().as_ref());
        let listener_control = control.clone();
        control.on_change(Box::new(move |_| {
            let weak = weak.clone();
            let control = listener_control.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(main) = weak.upgrade() {
                    sync_auto_failure_notice(&main, control.auto_failure().as_ref());
                }
            });
        }));
    }
    {
        let weak = main_window.as_weak();
        rates.on_change(Box::new(move || {
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade()
                    && let Some(settings) = UI_SETTINGS.with_borrow(Weak::upgrade)
                {
                    app::bridge::main_window::general::refresh_rate_text(&window, &settings);
                    window
                        .global::<app::bridge::main_window::ui::LedgerData>()
                        .invoke_refresh_money();
                    window
                        .global::<app::bridge::main_window::ui::OverviewData>()
                        .invoke_quota_redraw();
                }
            });
        }));
    }

    // 托盘、单实例唤起与面板“添加账户”共用主窗口打开动作；窗口回调统一只持弱引用，
    // 避免事件循环退出后仍有挂起任务持有窗口时拖住视图与设置线程。
    let open_main_tx = {
        let main_weak = main_window.as_weak();
        let panel_weak = panel.as_weak();
        let ctrl = Rc::downgrade(&main_ctrl);
        let views = Rc::downgrade(&views);
        move || {
            if let (Some(main_win), Some(panel), Some(ctrl), Some(views)) = (
                main_weak.upgrade(),
                panel_weak.upgrade(),
                ctrl.upgrade(),
                views.upgrade(),
            ) {
                let run_shown_now = ctrl.borrow_mut().show(&main_win, &panel, &views);
                if run_shown_now {
                    views.window_shown();
                }
            }
        }
    };

    #[cfg(windows)]
    {
        let replay = open_main_tx.clone();
        let main = main_window.as_weak();
        let ctrl = Rc::downgrade(&main_ctrl);
        let views = Rc::downgrade(&views);
        main_window
            .global::<app::bridge::main_window::ui::DeveloperData>()
            .on_replay_show_animation(move || {
                if let (Some(main), Some(ctrl), Some(views)) =
                    (main.upgrade(), ctrl.upgrade(), views.upgrade())
                {
                    ctrl.borrow_mut().hide(&main);
                    views.window_hidden();
                    slint::Timer::single_shot(Duration::from_millis(400), replay.clone());
                }
            });
        let main = main_window.as_weak();
        let show = Rc::downgrade(&main_ctrl.borrow().show_animation);
        app::platform::on_main_resize_locked(move || {
            if let Some(show) = show.upgrade()
                && show.active.get()
            {
                complete_main_show(&show, &RealShowOps(main.clone()));
            }
        });
    }

    #[cfg(windows)]
    let auto_timer = {
        note_activity();
        MAIN_WINDOW_FOCUSED.set(false);
        UPDATE_HANDOFF_BUSY.set(matches!(&startup, UiStartup::Handoff { .. }));
        let weak = main_window.as_weak();
        let ctrl = Rc::downgrade(&main_ctrl);
        let popup = Rc::downgrade(&popup);
        let pricing = Rc::downgrade(views.pricing());
        let settings = Rc::downgrade(&shared_settings);
        let version = app::update_service::current_version();
        AUTO_UPDATE_POLICY.set(Some(Box::new(move |channel| {
            let (Some(window), Some(ctrl), Some(popup), Some(pricing), Some(settings)) = (
                weak.upgrade(),
                ctrl.upgrade(),
                popup.upgrade(),
                pricing.upgrade(),
                settings.upgrade(),
            ) else {
                return AutoUpdateGateOutcome::Unavailable;
            };
            let settings = settings.get();
            if settings.developer.simulate_update
                || settings.update.channel_for(&version) != channel
            {
                return AutoUpdateGateOutcome::Unavailable;
            }
            if !settings.update.automatic_for(&version) {
                return AutoUpdateGateOutcome::Blocked(AutoUpdateBlock::Disabled);
            }
            let Ok(ctrl) = ctrl.try_borrow() else {
                return AutoUpdateGateOutcome::Unavailable;
            };
            let presentation = if !ctrl.visible {
                RestartPresentation::Hidden
            } else {
                let page = automatic_page(&window);
                let Some((minimized, focused)) = window
                    .window()
                    .with_winit_window(|native| (native.is_minimized(), native.has_focus()))
                else {
                    return AutoUpdateGateOutcome::Unavailable;
                };
                if minimized == Some(true) {
                    RestartPresentation::Minimized { page }
                } else if !focused && !MAIN_WINDOW_FOCUSED.get() {
                    RestartPresentation::Unfocused { page }
                } else {
                    return AutoUpdateGateOutcome::Blocked(AutoUpdateBlock::Foreground);
                }
            };
            let Ok(popup) = popup.try_borrow() else {
                return AutoUpdateGateOutcome::Unavailable;
            };
            let Ok(pricing) = pricing.try_borrow() else {
                return AutoUpdateGateOutcome::Unavailable;
            };
            let Some(last_activity) = LAST_UI_ACTIVITY.get() else {
                return AutoUpdateGateOutcome::Unavailable;
            };
            let blocked = if popup.visible {
                Some(AutoUpdateBlock::PanelOpen)
            } else if app::tray::menu_is_open() {
                Some(AutoUpdateBlock::TrayMenuOpen)
            } else {
                automatic_update_blocked(&window, pricing.has_unsaved_edit())
            };
            let geometry = ctrl.geometry.to_settings();
            AutoUpdateGateOutcome::Ready(AutoUpdateSnapshot {
                presentation,
                geometry,
                idle_for: last_activity.elapsed(),
                blocked,
            })
        })));
        let control = update.control();
        control.set_auto_gate(move |channel| {
            let (reply, answer) = crossbeam_channel::bounded(1);
            if slint::invoke_from_event_loop(move || {
                let state = AUTO_UPDATE_POLICY.with_borrow(|policy| {
                    policy
                        .as_ref()
                        .map_or(AutoUpdateGateOutcome::Unavailable, |p| p(channel))
                });
                let _ = reply.send(state);
            })
            .is_err()
            {
                return AutoUpdateGateOutcome::Unavailable;
            }
            answer
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or(AutoUpdateGateOutcome::Unavailable)
        });
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                control.try_automatic();
            },
        );
        timer
    };

    register_window_callbacks(
        &panel,
        &main_window,
        &popup,
        &main_ctrl,
        &views,
        &shared_settings,
        open_main_tx.clone(),
    );
    {
        let control = usage.control.clone();
        let quota = quota.control.clone();
        main_window.on_refresh_requested(move || {
            if let Err(error) = control.scan_now() {
                eprintln!("请求立即刷新失败：{error}");
            }
            if let Err(error) = quota.refresh_all() {
                eprintln!("请求刷新额度失败：{error}");
            }
        });
    }

    // 与读数、客户端按钮和账本同一次分发。慢的柱查询仍在后台使用这次快照。
    {
        let window = main_window.as_weak();
        let ctrl = Rc::downgrade(&main_ctrl);
        views.on_chart_refresh(move |snapshot| {
            if let (Some(main), Some(ctrl)) = (window.upgrade(), ctrl.upgrade()) {
                let mut ctrl = ctrl.borrow_mut();
                if ctrl.visible {
                    ctrl.reload_series(&main, snapshot);
                }
            }
        });
    }
    let (panel_signals_tx, panel_signals_rx) = unbounded::<PanelSignal>();
    bridge.on_refresh(move |signal| {
        if let Some(signal) = PanelSignal::from_change(signal) {
            let _ = panel_signals_tx.send(signal);
        }
        wake_ui();
    });

    let (actions_tx, actions) = unbounded();
    let attention_tx = actions_tx.clone();
    #[cfg(target_os = "windows")]
    let menu_actions_tx = actions_tx.clone();
    {
        let mut profiles = views.profiles().borrow_mut();
        // 托盘发起的切换需要用户决定时打开主窗口。
        profiles.on_attention(move || {
            let _ = attention_tx.send(TrayAction::OpenMainWindow);
            wake_ui();
        });
        profiles.start(profile_confirmations, Box::new(SystemSecretStore), env);
    }

    let quota_ui = Rc::new(RefCell::new(None::<panel_quota::QuotaUi>));
    let activation_thread = Rc::new(RefCell::new(None));
    let (activate_tx, activate_rx) = unbounded::<()>();
    let finish_platform = {
        let main_window = main_window.clone_strong();
        let panel = panel.clone_strong();
        let main_ctrl = Rc::clone(&main_ctrl);
        let views = Rc::clone(&views);
        let shared_settings = Rc::clone(&shared_settings);
        let bridge = Rc::clone(bridge);
        let quota_ui = Rc::clone(&quota_ui);
        let activation_thread = Rc::clone(&activation_thread);
        let update = update.control();
        let settings = settings.clone();
        let logger = Arc::clone(&logger);
        let open_main = open_main_tx.clone();
        let config = QuotaUiConfig {
            data_dir: data_dir.to_path_buf(),
            db_path: db_path.to_path_buf(),
            money: settings.money.clone(),
        };
        move |instance, from_handoff| -> Result<(), Box<dyn Error>> {
            let autostart_logger = Arc::clone(&logger);
            let shortcut_logger = Arc::clone(&logger);
            let check_logger = Arc::clone(&logger);
            #[cfg(windows)]
            if from_handoff {
                app::platform::finish_handoff_initialization();
                app::platform::user_env::start_system(logger)?;
            }
            #[cfg(not(windows))]
            let _ = logger;

            let tray = match create_tray(move |action| {
                // 界面退出后接收端随之释放。
                let _ = actions_tx.send(action);
                wake_ui();
            })? {
                TrayStartup::Available(handle) => {
                    handle.set_theme(settings.general.theme);
                    handle.set_tab_focus_enabled(settings.developer.tab_focus);
                    handle.set_enhanced_readability(settings.developer.enhanced_readability);
                    Some(Rc::new(handle))
                }
                TrayStartup::Unavailable => {
                    main_window
                        .global::<StartupData>()
                        .set_tray_unavailable(true);
                    None
                }
            };
            let launch = launch_kind(std::env::args_os(), from_handoff);
            if launch == LaunchKind::Handoff {
                if main_ctrl.borrow().visible {
                    views.window_shown();
                }
            } else if should_show_main_window(launch, tray.is_some()) {
                show_main_window_at_startup(main_window.as_weak(), open_main)?;
            }
            // 旧版本为本程序写入的启动项缺少参数时补写；指向其他位置的不动，写入不占界面线程。
            thread::Builder::new()
                .name("pikatok-autostart".into())
                .spawn(move || {
                    if let Err(error) = app::platform::refresh_autostart()
                        && let Err(log_error) = autostart_logger.write_line(&format!(
                            "更新启动项失败：{}",
                            error.to_string().replace(['\r', '\n'], " ")
                        ))
                    {
                        eprintln!("写入应用日志失败：{log_error}");
                    }
                })?;

            let quota_panel = panel_quota::attach(&panel, tray.clone(), bridge.as_ref(), config)?;
            quota_panel.update_order(settings.quota.order);
            quota_panel.update_tray_icon(settings.developer.tray_icon);
            {
                let quota_panel = quota_panel.clone();
                let tray_theme = tray.clone();
                shared_settings.on_change(move |settings| {
                    quota_panel.update_money(&settings.money);
                    quota_panel.update_order(settings.quota.order);
                    quota_panel.update_tray_icon(settings.developer.tray_icon);
                    if let Some(tray) = &tray_theme {
                        tray.set_theme(settings.general.theme);
                        tray.set_tab_focus_enabled(settings.developer.tab_focus);
                        tray.set_enhanced_readability(settings.developer.enhanced_readability);
                    }
                });
            }
            register_language_listener(
                &shared_settings,
                &views,
                quota_panel.clone(),
                tray,
                &main_window,
                &main_ctrl,
                settings.general.language,
            );
            quota_ui.replace(Some(quota_panel));
            activation_thread.replace(Some(ActivationThread::start(instance, move || {
                let _ = activate_tx.send(());
                wake_ui();
            })?));
            if !from_handoff {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Err(error) = update.trigger_auto_check() {
                        log_update(&check_logger, &format!("触发自动检查更新失败：{error}"));
                    }
                });
            }
            // 首次运行创建一次桌面快捷方式，写入不占界面线程。
            if is_first_run(database_existed, from_handoff) {
                thread::Builder::new()
                    .name("pikatok-shortcut".into())
                    .spawn(move || {
                        if let Err(error) = app::platform::create_desktop_shortcut()
                            && let Err(log_error) = shortcut_logger.write_line(&format!(
                                "创建桌面快捷方式失败：{}",
                                error.to_string().replace(['\r', '\n'], " ")
                            ))
                        {
                            eprintln!("写入应用日志失败：{log_error}");
                        }
                    })?;
            }
            Ok(())
        }
    };

    match startup {
        UiStartup::Normal(instance) => finish_platform(instance, false)?,
        #[cfg(windows)]
        UiStartup::Handoff {
            handoff,
            install_dir,
        } => {
            let restore = handoff.restore;
            let notice_main = main_window.as_weak();
            let handoff_backup = handoff.clone();
            let handoff_old_version = handoff.old_version.clone();
            let handoff_new_version = handoff.new_version.clone();
            let backup_install_dir = install_dir.clone();
            let cleanup_logger = Arc::clone(&logger);
            let handoff_logger = Arc::clone(&logger);
            let async_handoff_logger = Arc::clone(&logger);
            let main = main_window.as_weak();
            let update = update.control();
            HANDOFF_PLATFORM_READY.set(Some(Box::new(move |instance| {
                let result = (|| -> Result<(), Box<dyn Error>> {
                    finish_platform(instance?, true)?;
                    thread::Builder::new()
                        .name("pikatok-update-cleanup".into())
                        .spawn(move || {
                            if let Err(error) =
                                apply::cleanup_backup(&handoff_backup, &backup_install_dir)
                            {
                                log_update(
                                    &cleanup_logger,
                                    &format!("更新交接清理备份目录失败：{error}"),
                                );
                            }
                            if restore.is_some() {
                                let trigger_logger = Arc::clone(&cleanup_logger);
                                let _ = slint::invoke_from_event_loop(move || {
                                    UPDATE_HANDOFF_BUSY.set(false);
                                    if let Some(main) = notice_main.upgrade() {
                                        request_notice_frame(&main);
                                    }
                                    if let Err(error) = update.trigger_auto_check() {
                                        log_update(
                                            &trigger_logger,
                                            &format!("触发启动检查更新失败：{error}"),
                                        );
                                    }
                                });
                                return;
                            }
                            let _ = main.upgrade_in_event_loop(move |main| {
                                UPDATE_HANDOFF_BUSY.set(false);
                                if let Err(error) =
                                    app::platform::set_window_topmost(main.window(), false)
                                {
                                    log_update(
                                        &cleanup_logger,
                                        &format!("新进程交接失败：{error}"),
                                    );
                                    fail_handoff_startup(error);
                                    return;
                                }
                                let trigger_logger = Arc::clone(&cleanup_logger);
                                update_ui::finish_handoff(&main, move || {
                                    if let Err(error) = update.trigger_auto_check() {
                                        log_update(
                                            &trigger_logger,
                                            &format!("触发自动检查更新失败：{error}"),
                                        );
                                    }
                                });
                            });
                        })?;
                    Ok(())
                })();
                // 旧进程退出且平台初始化成功后才提交标记。
                let version = app::update_service::handoff_notice(restore, result.is_ok());
                if let Err(error) = result {
                    log_update(&handoff_logger, &format!("新进程交接失败：{error}"));
                    fail_handoff_startup(error);
                    return;
                }
                log_update(
                    &handoff_logger,
                    &format!("新进程交接成功：{handoff_old_version} -> {handoff_new_version}"),
                );
                UPDATE_NOTICE.with_borrow_mut(|state| {
                    if let Some(state) = state {
                        state.pending = version;
                        state.save();
                    }
                });
            })));

            if let Some(presentation) = restore {
                let main = main_window.clone_strong();
                let panel = panel.clone_strong();
                let ctrl = Rc::clone(&main_ctrl);
                slint::spawn_local(async move {
                    let result = async {
                        restore_automatic_window(&main, &panel, presentation).await?;
                        ctrl.borrow_mut().visible = presentation != RestartPresentation::Hidden;
                        wait_for_handoff_platform(handoff, install_dir, || {})?;
                        Ok::<(), Box<dyn Error>>(())
                    }
                    .await;
                    if let Err(error) = result {
                        log_update(&async_handoff_logger, &format!("新进程交接失败：{error}"));
                        fail_handoff_startup(error);
                    }
                })?;
            } else {
                let main = main_window.clone_strong();
                let panel = panel.clone_strong();
                let ctrl = Rc::clone(&main_ctrl);
                slint::spawn_local(async move {
                    let result = async {
                        let native = main.window().winit_window().await?;
                        apply_winit_theme(&panel, Some(&main), native.theme());
                        main.global::<Theme>().invoke_enable_theme_motion();
                        install_resize_frame(main.window())?;
                        let border = main.global::<Theme>().get_window_border();
                        main.set_compositor_frame(apply_frame_now(main.window(), border));
                        update_ui::apply_handoff_region(&main)?;
                        main.show()?;
                        app::platform::set_window_topmost(main.window(), true)?;
                        ctrl.borrow_mut().visible = true;
                        let card = main.clone_strong();
                        app::platform::on_first_handoff_paint(move |paint| {
                            if let Err(error) = paint.and_then(|()| {
                                wait_for_handoff_platform(handoff, install_dir, || {
                                    update_ui::show_handoff_restarting(&card);
                                })
                            }) {
                                notify_handoff_platform(Err(error));
                            }
                        });
                        native.request_redraw();
                        Ok::<(), Box<dyn Error>>(())
                    }
                    .await;
                    if let Err(error) = result {
                        log_update(&async_handoff_logger, &format!("新进程交接失败：{error}"));
                        fail_handoff_startup(error);
                    }
                })?;
            }
        }
    }

    let (usage_events_tx, usage_events) = unbounded();
    forward_usage_events(
        usage.ready.clone(),
        usage.errors.clone(),
        usage_events_tx,
        wake_ui,
    )?;
    let (quota_closed_tx, quota_closed) = unbounded::<()>();
    let writer_logger = Arc::clone(&logger);
    let warnings = quota.warnings.clone();
    thread::Builder::new()
        .name("pikatok-quota-warnings".into())
        .spawn(move || {
            for warning in warnings {
                if let Err(error) = logger.write_line(&format!(
                    "额度服务警告：{}",
                    warning.to_string().replace(['\r', '\n'], " ")
                )) {
                    eprintln!("写入应用日志失败：{error}");
                }
            }
            let _ = quota_closed_tx.send(());
            wake_ui();
        })?;

    let panel_timer = slint::Timer::default();
    let control = usage.control.clone();
    let pricing_control = pricing.control.clone();
    let panel_weak = panel.as_weak();
    let main_weak = main_window.as_weak();
    let ctrl_pump = Rc::clone(&main_ctrl);
    let progress = usage.progress.clone();
    bridge.monitor_scan(Arc::clone(&progress));
    let pricing_view = Rc::clone(views.pricing());
    let views_pump = Rc::clone(&views);
    let settings_pump = Rc::clone(&shared_settings);
    let mut startup_done = false;
    let mut tray_panel = TrayPanel {
        panel: panel.as_weak(),
        main: main_window.as_weak(),
        popup: Rc::clone(&popup),
        controller: Rc::clone(&panel_ctrl),
        quota_ui: Rc::clone(&quota_ui),
        quota: quota.control.clone(),
        shown: PanelFrame::default(),
    };
    let pump = move || {
        for at in quota_attempts.try_iter() {
            if let Err(error) = settings_pump.record_quota_attempt(at) {
                eprintln!("保存额度查询时间失败：{error}");
            }
        }
        for event in pricing_events.try_iter() {
            let mut pricing = pricing_view.borrow_mut();
            match event {
                PricingEvent::FetchStarted => pricing.report_fetch_started(),
                PricingEvent::Sources(report) => pricing.report_sources(report),
                PricingEvent::Progress(done, total) => pricing.report_reprice_progress(done, total),
                PricingEvent::Finished(result) => pricing.report_reprice_finished(result),
            }
        }
        let mut plugins_changed = false;
        for origin in plugin_confirmations.try_iter() {
            // 安装检测的提交不是界面写入，不能消费用户设置的待确认队列。
            if origin == PluginWrite::Settings {
                views_pump.plugin_settings().borrow_mut().write_confirmed();
            }
            plugins_changed = true;
        }
        if plugins_changed {
            refresh_icons_pump();
            if let Err(error) = control.reload_plugins() {
                eprintln!("请求重新加载插件失败：{error}");
            }
            if let Err(error) = pricing_control.request_reprice() {
                eprintln!("请求价格重算失败：{error}");
            }
        }
        if quota_closed.try_recv().is_ok() {
            request_quit();
            return;
        }
        if writer_closed.try_recv().is_ok() {
            // 界面运行中写线程已退出，不会再有写入结果；错误由关闭流程的 join 取回并报告。
            if let Err(error) = writer_logger.write_line("写线程意外退出，应用即将关闭")
            {
                eprintln!("写入应用日志失败：{error}");
            }
            request_quit();
            return;
        }
        for event in usage_events.try_iter() {
            match event {
                UsageEvent::Ready(report) => {
                    startup_done = true;
                    for failure in report.scan.failures {
                        eprintln!(
                            "读取用量文件失败（{} / {}）：{}",
                            failure.plugin_id, failure.stream_id, failure.error
                        );
                    }
                    for (id, error) in report.reread_failures {
                        eprintln!("重读插件 {id} 失败：{error}");
                    }
                }
                UsageEvent::Failed(error) => eprintln!("读取用量失败：{error}"),
                UsageEvent::Closed => {
                    // 退出原因由用量线程的 stop 取回。
                    request_quit();
                    return;
                }
            }
        }
        if let Some(main_win) = main_weak.upgrade() {
            let data = main_win.global::<app::bridge::main_window::ui::OverviewData>();
            for refreshing in quota_refreshing.try_iter() {
                data.set_quota_refreshing(refreshing);
            }
            let active = !startup_done
                || progress
                    .importing
                    .load(std::sync::atomic::Ordering::Acquire);
            let total = progress
                .bytes_total
                .load(std::sync::atomic::Ordering::Relaxed);
            let done = progress
                .bytes_done
                .load(std::sync::atomic::Ordering::Relaxed);
            let percent = if total == 0 {
                0
            } else {
                ((u128::from(done) * 100 / u128::from(total)).min(99)) as i32
            };
            if data.get_importing() != active {
                data.set_importing(active);
            }
            if data.get_import_percent() != percent {
                data.set_import_percent(percent);
            }
            let mut c = ctrl_pump.borrow_mut();
            c.drain_async_results(&main_win);
        }
        while activate_rx.try_recv().is_ok() {
            #[cfg(windows)]
            note_activity();
            open_main_tx();
        }
        for action in actions.try_iter() {
            #[cfg(windows)]
            if !matches!(action, TrayAction::HoverLeave) {
                note_activity();
            }
            match action {
                TrayAction::HoverEnter(_) | TrayAction::OpenPanel => {
                    tray_panel.open(action, startup_done, &progress);
                }
                TrayAction::HoverLeave => popup.borrow_mut().hover.leave(),
                TrayAction::DismissPanel => {
                    popup.borrow_mut().hover.click();
                    // 右键菜单是模态循环，渐隐定时器在其中不推进，直接撤下。
                    if let Some(panel) = panel_weak.upgrade() {
                        hide_panel(&panel, &popup, Duration::ZERO);
                    }
                }
                TrayAction::ToggleMainWindow => {
                    popup.borrow_mut().hover.click();
                    if let (Some(panel), Some(main_win)) =
                        (panel_weak.upgrade(), main_weak.upgrade())
                    {
                        hide_panel(
                            &panel,
                            &popup,
                            panel_fade_duration(false, reduce_motion_enabled()),
                        );
                        // 主窗口可见且未最小化时隐藏，否则显示到前台。
                        let minimized = main_win
                            .window()
                            .with_winit_window(|w| w.is_minimized())
                            .flatten();
                        if ctrl_pump.borrow().visible && minimized != Some(true) {
                            ctrl_pump.borrow_mut().hide(&main_win);
                            views_pump.window_hidden();
                        } else {
                            open_main_tx();
                        }
                    }
                }
                TrayAction::OpenMainWindow => open_main_tx(),
                TrayAction::Quit => {
                    prepare_tray_exit(
                        main_weak.upgrade().as_ref(),
                        panel_weak.upgrade().as_ref(),
                        &popup,
                        &ctrl_pump,
                    );
                    request_quit();
                    return;
                }
            }
        }
        // 面板：扫描进度、后台查询结果与变更信号
        if let Some(panel_win) = panel_weak.upgrade() {
            // 指针离开面板与托盘图标一段时间后收起。
            #[cfg(target_os = "windows")]
            check_panel_pointer(
                &panel_win,
                &popup,
                app::platform::windows::cursor_position(),
            );
            let (visible, awaiting_leave) = {
                let popup = popup.borrow();
                (popup.visible, popup.hover.awaiting_leave())
            };
            let mut p = tray_panel.controller.borrow_mut();
            p.state.set_scan(startup_done, &progress);
            p.poll();
            if visible {
                p.on_signals(panel_signals_rx.try_iter(), jiff::Zoned::now().date());
                sync_panel(&panel_win, &mut tray_panel.shown, &p);
                if let Some(quota_ui) = tray_panel.quota_ui.borrow().as_ref() {
                    quota_ui.sync();
                }
            } else {
                // 面板显示前会重新读取，隐藏期间的变更信号丢弃。
                for _ in panel_signals_rx.try_iter() {}
            }
            if !(visible || awaiting_leave) {
                panel_timer.stop();
            } else if !panel_timer.running() {
                panel_timer.start(slint::TimerMode::Repeated, PANEL_TICK, run_ui_pump);
            }
        }
    };
    UI_PUMP.set(Some(Box::new(pump)));
    // 面板与托盘菜单的原生窗口提前建好，避免首次弹出闪烁与焦点异常。
    #[cfg(target_os = "windows")]
    {
        // 菜单须在事件循环启动前创建组件，原生窗口才会早于任何托盘事件建出。
        let prev = CREATING_PANEL.replace(true);
        app::tray::prime_menu(move |action| {
            // 界面退出后接收端随之释放。
            let _ = menu_actions_tx.send(action);
            wake_ui();
        });
        CREATING_PANEL.set(prev);
        let panel_weak = panel.as_weak();
        slint::invoke_from_event_loop(move || {
            if let Some(panel) = panel_weak.upgrade() {
                prime_hidden_panel(&panel);
            }
        })?;
    }
    let result = slint::run_event_loop_until_quit();
    // 释放处理闭包持有的托盘与设置保存句柄，设置线程才能退出。
    drop(UI_PUMP.take());
    #[cfg(windows)]
    {
        drop(AUTO_UPDATE_POLICY.take());
        drop(auto_timer);
    }
    UI_SETTINGS.set(Weak::new());
    *activation = activation_thread.take();
    #[cfg(windows)]
    {
        drop(HANDOFF_PLATFORM_READY.take());
        if let Some(error) = HANDOFF_STARTUP_ERROR.take() {
            return Err(error);
        }
    }
    result?;
    #[cfg(windows)]
    {
        let ctrl = main_ctrl.borrow();
        let show = &ctrl.show_animation;
        if show.active.get() || show.cloaked.get() || show.layered.get() {
            ctrl.cancel_show_animation(&main_window, FinishShow::Hide);
        }
    }
    main_ctrl.borrow_mut().flush_geometry();
    Ok(())
}

enum StartupMode {
    Normal(SingleInstance),
    #[cfg(windows)]
    Handoff(PathBuf),
}

fn run(startup: StartupMode) -> Result<(), Box<dyn Error>> {
    let env = std::env::vars_os().collect();
    let exe = std::env::current_exe()?;
    let platform = if cfg!(windows) {
        Platform::Windows
    } else {
        Platform::Linux
    };
    let program_dir = exe.parent().expect("可执行文件路径含父目录");
    let data_dir = resolve_data_dir(&env, program_dir, platform)?;
    let settings_path = data_dir.join("settings.toml");
    let settings = Settings::load(&settings_path);
    let (log_days, log_max_mb) = match &settings {
        Ok((loaded, _)) => (loaded.developer.log_days, loaded.developer.log_max_mb),
        Err(_) => (
            app::settings::DEFAULT_LOG_DAYS,
            app::settings::DEFAULT_LOG_MAX_MB,
        ),
    };
    let logger = Arc::new(Logger::init_with_limits(&data_dir, log_days, log_max_mb)?);
    let result = (|| {
        let (settings, issue) = settings?;
        if let Some(issue) = issue {
            logger.write_line(&format!(
                "设置文件第 {} 行第 {} 列无效，使用默认设置",
                issue.line, issue.column
            ))?;
        }
        #[cfg(windows)]
        if matches!(&startup, StartupMode::Handoff(_))
            && let Err(error) = apply::verify_current_install(program_dir)
        {
            log_update(&logger, &format!("新进程交接失败：{error}"));
            return Err(error.into());
        }
        let builtin_dir = program_dir.join(resources::BUILTIN_DIR);
        resources::init(
            &builtin_dir.join("plugins"),
            &builtin_dir.join("prices.json"),
        )?;
        #[cfg(windows)]
        if matches!(&startup, StartupMode::Normal(_))
            && let Err(error) = apply::cleanup_stale_update(program_dir)
        {
            logger.write_line(&format!("启动清理更新目录失败：{error}"))?;
        }
        assemble(startup, program_dir, &data_dir, &settings, &logger)
    })();
    if let Err(error) = &result {
        let mut chain: &dyn Error = error.as_ref();
        let mut details = chain.to_string();
        while let Some(source) = chain.source() {
            details.push_str(" / ");
            details.push_str(&source.to_string());
            chain = source;
        }
        if let Err(log_error) =
            logger.write_line(&format!("应用出错：{}", details.replace(['\r', '\n'], " ")))
        {
            eprintln!("写入应用日志失败：{log_error}");
        }
    }
    result
}

fn assemble(
    startup: StartupMode,
    program_dir: &Path,
    data_dir: &Path,
    settings: &Settings,
    logger: &Arc<Logger>,
) -> Result<(), Box<dyn Error>> {
    let db_path = data_dir.join("pikatok.db");
    let env = app::platform::root_environment()?;
    // 打开数据库会建出文件，须在此之前记录。
    let database_existed = db_path.try_exists()?;
    let db = store::open(&db_path)?;
    let installation_baseline = app::usage::initialize_installations(
        &db,
        &db_path,
        resources::builtin_plugins(),
        &data_dir.join("plugins"),
        &env,
    )?;
    let startup = match startup {
        StartupMode::Normal(instance) => UiStartup::Normal(instance),
        #[cfg(windows)]
        StartupMode::Handoff(path) => match apply::read_handoff(&path, program_dir) {
            Ok(handoff) => UiStartup::Handoff {
                handoff,
                install_dir: program_dir.to_path_buf(),
            },
            Err(error) => {
                log_update(logger, &format!("新进程交接失败：{error}"));
                return Err(error.into());
            }
        },
    };
    let handoff = match &startup {
        UiStartup::Normal(_) => None,
        #[cfg(windows)]
        UiStartup::Handoff { handoff, .. } => Some(StartupHandoff {
            restore: handoff.restore,
            old_version: handoff.old_version.clone(),
            new_version: handoff.new_version.clone(),
            card_stage: handoff.initial_card_stage(),
        }),
    };
    let writer = store::spawn_writer(
        db,
        initial_pricer(data_dir, &db_path)?,
        jiff::tz::TimeZone::system(),
    )?;
    let mut bridge = None;
    let mut usage = None;
    let mut quota = None;
    let mut pricing_service = None;
    let mut rates_service = None;
    let mut update_service = None;
    let mut activation = None;
    let mut write_sender = None;
    let mut ui_write_sender = None;
    let mut write_forwarder = None;
    let result = (|| {
        let pricing = sync_pricing(data_dir, &db_path, &writer.sender, &writer.signals)?;
        let WriteForwarder {
            sender,
            ui_sender,
            plugin_requests,
            thread: forwarder,
        } = forward_writes(writer.sender.clone())?;
        let sender = write_sender.insert(sender);
        let ui_sender = ui_write_sender.insert(ui_sender);
        write_forwarder = Some(forwarder);
        let (signals, pricing_confirmations) = split_pricing_signals(writer.signals.clone())?;
        let (signals, account_changes) = split_account_signals(signals)?;
        let (signals, profile_confirmations) = split_profile_signals(signals)?;
        let (signals, plugin_confirmations) = split_plugin_signals(signals, plugin_requests)?;
        let (signals, writer_closed) = watch_writer_signals(signals, wake_ui)?;
        let (pricing_events_tx, pricing_events) = unbounded();
        let progress_tx = pricing_events_tx.clone();
        let finished_tx = pricing_events_tx.clone();
        let pricing_service =
            pricing_service.insert(spawn_pricing_service(PricingServiceConfig {
                data_dir: data_dir.to_path_buf(),
                db_path: db_path.clone(),
                writer: sender.clone(),
                confirmations: pricing_confirmations,
                on_progress: Box::new(move |done, total| {
                    let _ = progress_tx.send(PricingEvent::Progress(done, total));
                    wake_ui();
                }),
                on_finished: Box::new(move |result| {
                    let _ = finished_tx.send(PricingEvent::Finished(result));
                    wake_ui();
                }),
            })?);
        let source_events = pricing_events_tx.clone();
        let source_start = pricing_events_tx.clone();
        let source_reprice = pricing_service.control.clone();
        pricing_service.sources = Some(app::price_sources::SourceService::spawn(
            data_dir.to_path_buf(),
            db_path.clone(),
            move || {
                let _ = source_start.send(PricingEvent::FetchStarted);
                wake_ui();
            },
            move |report| {
                if report.changed {
                    let _ = source_reprice.request_reprice();
                }
                let _ = source_events.send(PricingEvent::Sources(report));
                wake_ui();
            },
        )?);
        let rates_handle = rates_service.insert(spawn_rates_service(RatesServiceConfig {
            data_dir: data_dir.to_path_buf(),
            on_updated: Box::new(wake_ui),
        })?);
        let settings_file = SettingsFile::new(data_dir.join("settings.toml"));
        let update_handle = update_service.insert(spawn_update_service(UpdateServiceConfig {
            settings_file: settings_file.clone(),
            install_dir: program_dir.to_path_buf(),
            temp_dir: app::update_service::update_root_dir(program_dir),
            settings: settings.update.clone(),
            simulate_update: settings.developer.simulate_update,
            handoff,
            logger: Some(Arc::clone(logger)),
            ..UpdateServiceConfig::default()
        })?);
        update_handle.on_handoff_ready(|| {
            let _ = slint::invoke_from_event_loop(request_quit);
        });
        if pricing.override_error.is_some() {
            logger.write_line("价格覆盖文件无效，使用内置价格表")?;
        }
        if pricing.update_error.is_some() {
            logger.write_line("价格更新文件无效，忽略该文件")?;
        }
        for (id, error) in &pricing.plugin_price_errors {
            logger.write_line(&format!("插件 {id} 的价格表无效：{error}"))?;
        }
        let backend = slint::BackendSelector::new().backend_name("winit".into());
        #[cfg(target_os = "windows")]
        let backend = backend.with_winit_window_attributes_hook(|attributes| {
            attributes.with_active(!CREATING_PANEL.get() && !CREATING_SILENT_MAIN.get())
        });
        backend.select()?;
        let bridge_ref = bridge.insert(Rc::new(Bridge::new_with_settings_file(
            store::open_read_only(&db_path)?,
            settings_file,
            pricing.override_error,
            signals,
        )?));
        let mut usage_config = UsageConfig {
            db_path: db_path.clone(),
            builtin: resources::builtin_plugins()
                .iter()
                .map(|&(directory, manifest)| (directory.to_owned(), manifest.to_owned()))
                .collect(),
            user_plugin_dir: data_dir.join("plugins"),
            env: env.clone(),
            sender: sender.clone(),
            passive: None,
        };
        let (plugins, _) = load_usage_plugins(&usage_config)?;
        let (quota_attempts_tx, quota_attempts) = unbounded();
        let (quota_refreshing_tx, quota_refreshing) = unbounded();
        let quota_config = QuotaServiceConfig {
            db_path: db_path.clone(),
            writer: sender.clone(),
            account_changes,
            plugins,
            env: env.clone(),
            settings: settings.clone(),
            io: QuotaIo::system(),
            on_started: Box::new(|_| {}),
            on_attempt: Arc::new(move |at| {
                let _ = quota_attempts_tx.send(at);
                wake_ui();
            }),
        };
        let quota = quota.insert(spawn_quota_service_with_refresh(
            quota_config,
            move |refreshing| {
                let _ = quota_refreshing_tx.send(refreshing);
                wake_ui();
            },
        )?);
        usage_config.passive = Some(quota.control.clone());
        if matches!(&startup, UiStartup::Normal(_)) {
            app::platform::user_env::start_system(Arc::clone(logger))?;
        }
        let usage = usage.insert(app::usage::spawn_usage_after_installation_check(
            usage_config,
            installation_baseline,
        )?);
        usage
            .control
            .set_refresh_interval(Duration::from_secs(settings.general.usage_refresh_secs))?;
        let pending = match &startup {
            UiStartup::Normal(_) => {
                let path = db_path.clone();
                thread::Builder::new()
                    .name("pikatok-update-notice".into())
                    .spawn(move || store::query_update_notice(&store::open_read_only(path)?))?
                    .join()
                    .map_err(|_| io::Error::other("读取自动升级提示标记的线程异常退出"))??
            }
            #[cfg(windows)]
            UiStartup::Handoff { .. } => None,
        };
        UPDATE_NOTICE.set(Some(UpdateNotice {
            pending,
            writer: writer.update_notice.clone(),
            pending_failure: None,
            notified_failures: std::collections::HashSet::new(),
            read_failure: None,
            generation: 0,
            showing: false,
        }));
        run_ui(
            UiContext {
                data_dir,
                db_path: &db_path,
                settings,
                bridge: bridge_ref,
                usage,
                quota,
                pricing: pricing_service,
                rates: rates_handle,
                update: update_handle,
                pricing_events_tx,
                pricing_events,
                quota_attempts,
                quota_refreshing,
                plugin_confirmations,
                profile_confirmations,
                env: env.clone(),
                writer: ui_sender.clone(),
                writer_closed,
                logger: Arc::clone(logger),
                database_existed,
            },
            startup,
            &mut activation,
        )
    })();
    let pricing_result = pricing_service.map(PricingService::stop).transpose();
    let rates_result = rates_service.map(RatesService::stop).transpose();
    let update_result = update_service.map(UpdateHandle::stop).transpose();
    let usage_result = usage.map(UsageThread::stop).transpose();
    let quota_result = quota.map(QuotaService::stop).transpose();
    drop(write_sender);
    drop(ui_write_sender);
    let forwarder_result = write_forwarder
        .map(|thread| {
            thread
                .join()
                .map_err(|_| io::Error::other("写请求转发线程发生 panic"))
        })
        .transpose();
    let writer_result = writer.join();
    let activation_result = activation.map(ActivationThread::stop).transpose();
    let bridge_result = bridge
        .map(|bridge| {
            Rc::into_inner(bridge)
                .expect("界面退出时已释放接入句柄")
                .join()
        })
        .transpose();
    let mut result = result;
    for cleanup in [
        pricing_result.map(|_| ()).map_err(Into::into),
        rates_result.map(|_| ()).map_err(Into::into),
        update_result.map(|_| ()).map_err(Into::into),
        usage_result.map(|_| ()).map_err(Into::into),
        quota_result.map(|_| ()).map_err(Into::into),
        forwarder_result.map(|_| ()).map_err(Into::into),
        writer_result.map_err(Into::into),
        activation_result.map(|_| ()).map_err(Into::into),
        bridge_result.map(|_| ()),
    ] {
        if let Err(error) = cleanup {
            if result.is_ok() {
                result = Err(error);
            } else {
                eprintln!("后台线程退出失败：{error}");
            }
        }
    }
    result
}

fn main() -> ExitCode {
    #[cfg(windows)]
    if let Some(handoff_path) = app::update_service::parse_handoff_arg(std::env::args_os()) {
        return match run(StartupMode::Handoff(handoff_path)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("pikatok 运行失败：{error}");
                ExitCode::FAILURE
            }
        };
    }

    let Some(instance) = app::platform::initialize() else {
        return ExitCode::SUCCESS;
    };
    match run(StartupMode::Normal(instance)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("pikatok 运行失败：{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn stale_panel_reveal_cannot_uncloak_reopened_panel() {
        let mut panel = PanelReveal::default();
        panel.open(true);
        let old = panel.painted().unwrap();
        panel.cancel();
        assert!(!panel.complete(old, false), "隐藏后不得揭幕");
        // 渐隐尚未撤下原生窗口就重开：旧窗仍带遮蔽，新一轮也需要等重绘。
        panel.open(false);
        assert!(!panel.complete(old, true), "旧回调不得揭开新代号");
        let new = panel.painted().unwrap();
        assert!(panel.painted().is_none(), "重复重绘不能多排一次回调");
        assert!(panel.complete(new, true), "本次首帧允许揭幕");

        panel.cancel();
        panel.open(true);
        let next = panel.painted().unwrap();
        assert!(!panel.complete(new, true), "完整隐藏后重开也不得使用旧代号");
        assert!(panel.complete(next, true));
    }

    #[test]
    fn usage_events_are_forwarded_until_the_thread_exits() {
        let (ready_tx, ready) = unbounded();
        let (errors_tx, errors) = unbounded();
        let (events_tx, events) = unbounded();
        let (woken_tx, woken) = unbounded();
        forward_usage_events(ready, errors, events_tx, move || {
            woken_tx.send(()).unwrap();
        })
        .unwrap();
        let next = || {
            woken.recv_timeout(Duration::from_secs(5)).unwrap();
            events.try_recv().unwrap()
        };

        ready_tx
            .send(StartupReport {
                scan: Default::default(),
                reread_failures: Vec::new(),
            })
            .unwrap();
        assert!(matches!(next(), UsageEvent::Ready(_)));
        errors_tx
            .send(IngestError::Watch("synthetic".into()))
            .unwrap();
        assert!(matches!(next(), UsageEvent::Failed(_)));
        drop((ready_tx, errors_tx));
        assert!(matches!(next(), UsageEvent::Closed));
    }

    #[test]
    fn writer_signal_closure_is_reported_after_forwarding() {
        let (signals_tx, signals) = unbounded();
        let (woken_tx, woken) = unbounded();
        let (forwarded, closed) = watch_writer_signals(signals, move || {
            woken_tx.send(()).unwrap();
        })
        .unwrap();

        signals_tx.send(ChangeSignal::RollupRebuilt).unwrap();
        let timeout = Duration::from_secs(5);
        assert_eq!(
            forwarded.recv_timeout(timeout).unwrap(),
            ChangeSignal::RollupRebuilt
        );
        assert!(closed.try_recv().is_err());

        drop(signals_tx);
        closed.recv_timeout(timeout).unwrap();
        woken.recv_timeout(timeout).unwrap();
        assert!(forwarded.recv_timeout(timeout).is_err());
    }

    #[test]
    fn hidden_resized_event_preserves_saved_geometry() {
        let mut geo = WindowGeometry {
            width: 1200,
            height: 800,
            x: Some(120),
            y: Some(90),
            maximized: false,
        };
        let min_size = LogicalDimensions {
            width: MIN_WINDOW_WIDTH,
            height: MIN_WINDOW_HEIGHT,
        };
        let dirty = apply_resized_event(
            &mut geo,
            false,
            ResizedSize {
                width_px: 1680,
                height_px: 1120,
                scale: 1.75,
                min_size,
            },
            false,
            false,
        );
        assert!(!dirty);
        assert_eq!(geo.width, 1200);
        assert_eq!(geo.height, 800);
        assert!(!geo.maximized);
    }

    #[test]
    fn visible_resized_matching_saved_size_is_not_dirty() {
        let mut geo = WindowGeometry {
            width: 1200,
            height: 800,
            x: Some(120),
            y: Some(90),
            maximized: false,
        };
        let min_size = LogicalDimensions {
            width: MIN_WINDOW_WIDTH,
            height: MIN_WINDOW_HEIGHT,
        };
        let dirty = apply_resized_event(
            &mut geo,
            true,
            ResizedSize {
                width_px: 2100,
                height_px: 1400,
                scale: 1.75,
                min_size,
            },
            false,
            false,
        );
        assert!(!dirty);
        assert_eq!(geo.width, 1200);
        assert_eq!(geo.height, 800);
    }

    #[test]
    fn visible_user_resize_and_move_update_geometry_ignoring_minimized() {
        let mut geo = WindowGeometry {
            width: 1200,
            height: 800,
            x: Some(120),
            y: Some(90),
            maximized: false,
        };
        let min_size = LogicalDimensions {
            width: MIN_WINDOW_WIDTH,
            height: MIN_WINDOW_HEIGHT,
        };
        assert!(!apply_resized_event(
            &mut geo,
            true,
            ResizedSize {
                width_px: 0,
                height_px: 0,
                scale: 1.75,
                min_size,
            },
            false,
            true,
        ));
        assert!(!apply_moved_event(
            &mut geo, true, -32000, -32000, false, true
        ));
        assert_eq!(geo.width, 1200);
        assert_eq!(geo.height, 800);
        assert_eq!(geo.x, Some(120));
        assert_eq!(geo.y, Some(90));

        // 1960 / 1.75 = 1120, 1260 / 1.75 = 720，抬升到最小高度 732
        assert!(apply_resized_event(
            &mut geo,
            true,
            ResizedSize {
                width_px: 1960,
                height_px: 1260,
                scale: 1.75,
                min_size,
            },
            false,
            false,
        ));
        assert_eq!(geo.width, 1120);
        assert_eq!(geo.height, 732);

        assert!(apply_moved_event(&mut geo, true, 200, 150, false, false));
        assert_eq!(geo.x, Some(200));
        assert_eq!(geo.y, Some(150));

        // 最大化保留还原尺寸，还原后按有效最小尺寸记录
        assert!(apply_resized_event(
            &mut geo,
            true,
            ResizedSize {
                width_px: 3360,
                height_px: 2100,
                scale: 1.75,
                min_size,
            },
            true,
            false,
        ));
        assert!(geo.maximized);
        assert_eq!(geo.width, 1120);
        assert_eq!(geo.height, 732);

        assert!(apply_resized_event(
            &mut geo,
            true,
            ResizedSize {
                width_px: 1960,
                height_px: 1260,
                scale: 1.75,
                min_size,
            },
            false,
            false,
        ));
        assert!(!geo.maximized);
        assert_eq!(geo.width, 1120);
        assert_eq!(geo.height, 732);

        // 小于最小尺寸的缩放事件抬升到有效最小尺寸（1085 × 678）
        assert!(apply_resized_event(
            &mut geo,
            true,
            ResizedSize {
                width_px: 1500,
                height_px: 900,
                scale: 1.5,
                min_size,
            },
            false,
            false,
        ));
        assert_eq!(geo.width, MIN_WINDOW_WIDTH);
        assert_eq!(geo.height, MIN_WINDOW_HEIGHT);
    }

    #[test]
    fn main_window_is_shown_for_manual_start_and_when_tray_is_unavailable() {
        let kind = |args: &[&str], from_handoff: bool| {
            launch_kind(args.iter().map(std::ffi::OsString::from), from_handoff)
        };
        assert_eq!(kind(&["pikatok"], false), LaunchKind::Manual);
        assert_eq!(
            kind(&["pikatok", "--autostart"], false),
            LaunchKind::Autostart
        );
        // 第一个参数是程序路径，不参与判定
        assert_eq!(kind(&["--autostart"], false), LaunchKind::Manual);
        assert_eq!(
            kind(&["pikatok", "--update-handoff", "handoff.json"], true),
            LaunchKind::Handoff
        );

        // 手动启动
        assert!(should_show_main_window(LaunchKind::Manual, true));
        // 开机启动
        assert!(!should_show_main_window(LaunchKind::Autostart, true));
        // 更新交接
        assert!(!should_show_main_window(LaunchKind::Handoff, true));
        assert!(!should_show_main_window(LaunchKind::Handoff, false));
        // 托盘不可用
        assert!(should_show_main_window(LaunchKind::Manual, false));
        assert!(should_show_main_window(LaunchKind::Autostart, false));
    }

    #[test]
    fn first_run_requires_a_missing_database_and_a_normal_start() {
        assert!(is_first_run(false, false));
        assert!(!is_first_run(true, false));
        assert!(!is_first_run(false, true));
    }

    #[test]
    fn main_show_decision_covers_all_skip_conditions() {
        let base = MainShowInput {
            is_windows: true,
            has_native_window: true,
            reduce_motion: false,
            already_visible: false,
            minimized: false,
            update_card_mode: false,
            animation_in_progress: false,
        };
        assert!(should_animate_main_show(base));
        assert!(!should_animate_main_show(MainShowInput {
            is_windows: false,
            ..base
        }));
        assert!(!should_animate_main_show(MainShowInput {
            has_native_window: false,
            ..base
        }));
        assert!(!should_animate_main_show(MainShowInput {
            reduce_motion: true,
            ..base
        }));
        assert!(!should_animate_main_show(MainShowInput {
            already_visible: true,
            ..base
        }));
        assert!(!should_animate_main_show(MainShowInput {
            minimized: true,
            ..base
        }));
        assert!(!should_animate_main_show(MainShowInput {
            update_card_mode: true,
            ..base
        }));
        assert!(!should_animate_main_show(MainShowInput {
            animation_in_progress: true,
            ..base
        }));
    }

    #[test]
    fn panel_fade_durations_and_reversal() {
        assert_eq!(panel_fade_duration(true, false), Duration::from_millis(100));
        assert_eq!(
            panel_fade_duration(false, false),
            Duration::from_millis(160)
        );
        assert_eq!(panel_fade_duration(true, true), Duration::ZERO);
        assert_eq!(panel_fade_duration(false, true), Duration::ZERO);
        let appearing = fade_step_value(0.0, 1.0, 0.5).0;
        assert_eq!(fade_step_value(appearing, 0.0, 0.0).0, appearing);
        let disappearing = fade_step_value(1.0, 0.0, 0.25).0;
        assert_eq!(fade_step_value(disappearing, 1.0, 0.0).0, disappearing);
    }

    #[test]
    fn fade_step_value_clamps_progress_and_marks_completion() {
        assert_eq!(fade_step_value(0.0, 1.0, -0.2), (0.0, false));
        assert_eq!(fade_step_value(0.0, 1.0, 0.0), (0.0, false));
        assert_eq!(fade_step_value(0.0, 1.0, 0.5), (0.5, false));
        assert_eq!(fade_step_value(0.0, 1.0, 1.0), (1.0, true));
        assert_eq!(fade_step_value(0.0, 1.0, 1.4), (1.0, true));
        assert_eq!(fade_step_value(1.0, 0.0, 0.25), (0.75, false));
        assert_eq!(fade_step_value(1.0, 0.0, 1.0), (0.0, true));
    }

    #[test]
    fn pending_window_shown_handles_finish_hide_repeat_timeout_and_direct_show() {
        // 正常过渡结束执行一次，重复回调不重复执行
        let mut state = PendingWindowShown::default();
        assert!(!state.on_show(true, false));
        assert!(state.on_finished());
        assert!(!state.on_finished());

        // 过渡途中隐藏取消待执行调用
        assert!(!state.on_show(true, false));
        state.on_hide_or_quit();
        assert!(!state.on_finished());

        // 过渡途中再次显示不重复执行
        assert!(!state.on_show(true, false));
        assert!(!state.on_show(false, true));
        assert!(state.on_finished());
        assert!(!state.on_finished());

        // 超时兜底仍走过渡结束，执行一次
        assert!(!state.on_show(true, false));
        assert!(state.on_finished());
        assert!(!state.on_finished());

        // 非过渡路径立即执行
        assert!(state.on_show(false, false));
        assert!(!state.on_finished());

        // 最小化/错误中断补执行一次，不重复
        assert!(!state.on_show(true, false));
        assert!(state.on_finished());
        assert!(!state.on_finished());
    }

    #[cfg(windows)]
    mod show_timer_tests {
        use super::*;
        use slint::platform::{Platform, PlatformError, WindowAdapter};

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Event {
            Start,
            Alpha(u8),
            Hide,
            Uncloak,
            Flush,
            DropVisual,
            ClearLayered,
            ApplyAfterShow,
            WindowShown,
        }
        struct MockClock(Rc<Cell<Duration>>);
        impl Platform for MockClock {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Err(PlatformError::Other("定时器测试不创建窗口".into()))
            }
            fn duration_since_start(&self) -> Duration {
                self.0.get()
            }
        }
        struct FakeVisual(Rc<RefCell<Vec<Event>>>);
        impl Drop for FakeVisual {
            fn drop(&mut self) {
                self.0.borrow_mut().push(Event::DropVisual);
            }
        }
        struct FakeOps {
            origin: Instant,
            now: Rc<Cell<Duration>>,
            events: Rc<RefCell<Vec<Event>>>,
            fail_start: Cell<bool>,
            fail_alpha: Cell<bool>,
            fail_cleanup: Cell<bool>,
        }
        impl ShowOps for FakeOps {
            type Visual = FakeVisual;
            fn now(&self) -> Instant {
                self.origin + self.now.get()
            }
            fn start_visual(&self) -> io::Result<FakeVisual> {
                self.events.borrow_mut().push(Event::Start);
                if self.fail_start.get() {
                    Err(io::Error::other("模拟合成建立失败"))
                } else {
                    Ok(FakeVisual(self.events.clone()))
                }
            }
            fn set_source_alpha(&self, alpha: u8) -> io::Result<()> {
                self.events.borrow_mut().push(Event::Alpha(alpha));
                if self.fail_alpha.get() {
                    Err(io::Error::other("模拟设置不透明度失败"))
                } else {
                    Ok(())
                }
            }
            fn hide_source(&self) -> io::Result<()> {
                self.events.borrow_mut().push(Event::Hide);
                Ok(())
            }
            fn uncloak(&self) -> io::Result<()> {
                self.events.borrow_mut().push(Event::Uncloak);
                if self.fail_cleanup.get() {
                    Err(io::Error::other("模拟解除遮蔽失败"))
                } else {
                    Ok(())
                }
            }
            fn flush(&self) -> io::Result<()> {
                self.events.borrow_mut().push(Event::Flush);
                Ok(())
            }
            fn clear_layered(&self) -> io::Result<()> {
                self.events.borrow_mut().push(Event::ClearLayered);
                if self.fail_cleanup.get() {
                    Err(io::Error::other("模拟清除分层失败"))
                } else {
                    Ok(())
                }
            }
            fn apply_after_show(&self, _deferred: DeferredAfterShow) {
                self.events.borrow_mut().push(Event::ApplyAfterShow);
            }
            fn on_window_shown(&self, _views: Option<Weak<MainViews>>) {
                self.events.borrow_mut().push(Event::WindowShown);
            }
        }
        struct Fixture {
            now: Rc<Cell<Duration>>,
            show: Rc<MainShow<FakeVisual>>,
            ops: Rc<FakeOps>,
        }
        impl Fixture {
            fn new() -> Self {
                let now = Rc::new(Cell::new(Duration::ZERO));
                slint::platform::set_platform(Box::new(MockClock(Rc::clone(&now)))).unwrap();
                let show = Rc::new(MainShow::default());
                show.pending_shown.set(PendingWindowShown { pending: true });
                show.generation.set(1);
                show.active.set(true);
                show.awaiting_paint.set(true);
                show.cloaked.set(true);
                show.layered.set(true);
                *show.deferred.borrow_mut() = Some(DeferredAfterShow {
                    panel: slint::Weak::default(),
                    views: Weak::new(),
                });
                let ops = Rc::new(FakeOps {
                    origin: Instant::now(),
                    now: Rc::clone(&now),
                    events: Rc::default(),
                    fail_start: Cell::new(false),
                    fail_alpha: Cell::new(false),
                    fail_cleanup: Cell::new(false),
                });
                schedule_first_paint_timeout(&show, &ops, 1);
                Self { now, show, ops }
            }
            fn advance_to(&self, ms: u64) {
                self.now.set(Duration::from_millis(ms));
                slint::platform::update_timers_and_animations();
            }
            fn expect(&self, events: &[Event]) {
                assert_eq!(
                    self.ops.events.borrow_mut().drain(..).collect::<Vec<_>>(),
                    events
                );
            }
        }
        #[test]
        fn first_paint_timeout_starts_compositor_then_hands_off_once() {
            use Event::*;
            let f = Fixture::new();
            f.advance_to(299);
            f.expect(&[]);
            f.advance_to(300);
            f.expect(&[Start]);
            assert!(f.show.cloaked.get() && !f.show.revealing.get());
            f.advance_to(459);
            f.expect(&[]);
            f.advance_to(460);
            f.expect(&[Alpha(0), Uncloak]);
            assert!(!f.show.cloaked.get() && f.show.revealing.get());
            f.advance_to(510);
            f.expect(&[Alpha(128)]);
            f.advance_to(560);
            f.expect(&[
                Alpha(255),
                Flush,
                DropVisual,
                ClearLayered,
                ApplyAfterShow,
                WindowShown,
            ]);
            assert!(
                !f.show.active.get()
                    && !f.show.cloaked.get()
                    && !f.show.layered.get()
                    && !f.show.revealing.get()
            );
            begin_main_show(&f.show, &f.ops, 1);
            f.advance_to(860);
            f.expect(&[]);
        }
        #[test]
        fn first_paint_stops_timeout_and_hide_cancels_finish() {
            use Event::*;
            let f = Fixture::new();
            f.advance_to(200);
            begin_main_show(&f.show, &f.ops, 1);
            f.expect(&[Start]);
            f.advance_to(300);
            f.expect(&[]);
            assert!(!finish_main_show(&f.show, f.ops.as_ref(), FinishShow::Hide).0);
            f.expect(&[Hide, Uncloak, DropVisual, ClearLayered]);
            f.advance_to(560);
            f.expect(&[]);
        }
        #[test]
        fn hide_during_reveal_stops_timer_without_flushing() {
            use Event::*;
            let f = Fixture::new();
            begin_main_show(&f.show, &f.ops, 1);
            f.expect(&[Start]);
            f.advance_to(160);
            f.expect(&[Alpha(0), Uncloak]);
            f.advance_to(210);
            f.expect(&[Alpha(128)]);
            assert!(!finish_main_show(&f.show, f.ops.as_ref(), FinishShow::Hide).0);
            f.expect(&[Hide, DropVisual, ClearLayered]);
            assert!(!f.show.active.get() && !f.show.revealing.get() && !f.show.layered.get());
            f.advance_to(400);
            f.expect(&[]);
        }
        #[test]
        fn flush_during_reveal_restores_alpha_and_flushes_before_drop() {
            use Event::*;
            let f = Fixture::new();
            begin_main_show(&f.show, &f.ops, 1);
            f.expect(&[Start]);
            f.advance_to(160);
            f.expect(&[Alpha(0), Uncloak]);
            f.advance_to(210);
            f.expect(&[Alpha(128)]);
            complete_main_show(&f.show, f.ops.as_ref());
            f.expect(&[
                Alpha(255),
                Flush,
                DropVisual,
                ClearLayered,
                ApplyAfterShow,
                WindowShown,
            ]);
            assert!(
                !f.show.active.get()
                    && !f.show.revealing.get()
                    && !f.show.cloaked.get()
                    && !f.show.layered.get()
            );
            f.advance_to(400);
            f.expect(&[]);
        }
        #[test]
        fn alpha_failure_at_reveal_start_completes_immediately() {
            use Event::*;
            let f = Fixture::new();
            f.ops.fail_alpha.set(true);
            begin_main_show(&f.show, &f.ops, 1);
            f.expect(&[Start]);
            f.advance_to(160);
            f.expect(&[
                Alpha(0),
                Alpha(255),
                Uncloak,
                Flush,
                DropVisual,
                ClearLayered,
                ApplyAfterShow,
                WindowShown,
            ]);
            assert!(
                !f.show.active.get()
                    && !f.show.revealing.get()
                    && !f.show.cloaked.get()
                    && !f.show.layered.get()
            );
            f.advance_to(400);
            f.expect(&[]);
        }
        #[test]
        fn alpha_failure_during_reveal_step_completes_immediately() {
            use Event::*;
            let f = Fixture::new();
            begin_main_show(&f.show, &f.ops, 1);
            f.expect(&[Start]);
            f.advance_to(160);
            f.expect(&[Alpha(0), Uncloak]);
            f.ops.fail_alpha.set(true);
            f.advance_to(210);
            f.expect(&[
                Alpha(128),
                Alpha(255),
                Flush,
                DropVisual,
                ClearLayered,
                ApplyAfterShow,
                WindowShown,
            ]);
            assert!(
                !f.show.active.get()
                    && !f.show.revealing.get()
                    && !f.show.cloaked.get()
                    && !f.show.layered.get()
            );
            f.advance_to(400);
            f.expect(&[]);
        }
        #[test]
        fn compositor_failure_shows_immediately_without_replaying() {
            use Event::*;
            let f = Fixture::new();
            f.ops.fail_start.set(true);
            begin_main_show(&f.show, &f.ops, 1);
            f.expect(&[
                Start,
                Uncloak,
                Flush,
                ClearLayered,
                ApplyAfterShow,
                WindowShown,
            ]);
            assert!(!f.show.active.get() && !f.show.cloaked.get());
            f.advance_to(600);
            f.expect(&[]);
        }
        #[test]
        fn failed_cleanup_is_retried_without_notifying_twice() {
            use Event::*;
            let f = Fixture::new();
            f.ops.fail_cleanup.set(true);
            complete_main_show(&f.show, f.ops.as_ref());
            f.expect(&[Uncloak, ClearLayered, ApplyAfterShow, WindowShown]);
            assert!(f.show.cloaked.get() && f.show.layered.get());
            f.ops.fail_cleanup.set(false);
            assert!(!finish_main_show(&f.show, f.ops.as_ref(), FinishShow::Discard).0);
            f.expect(&[Uncloak, ClearLayered]);
            f.advance_to(600);
            f.expect(&[]);
        }
    }

    fn ensure_offscreen_platform() {
        use slint::platform::{
            Platform, PlatformError, WindowAdapter,
            software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        };

        struct Offscreen;

        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
        }

        let _ = slint::platform::set_platform(Box::new(Offscreen));
    }

    #[cfg(windows)]
    #[test]
    fn automatic_update_blocked_uses_form_open_state_instead_of_editing() {
        use app::bridge::main_window::ui::{AccountsData, AccountsStep, PricingData, ProfilesData};

        ensure_offscreen_platform();
        let window = MainWindow::new().unwrap();
        let accounts = window.global::<AccountsData>();
        let profiles = window.global::<ProfilesData>();
        let pricing = window.global::<PricingData>();

        assert_eq!(automatic_update_blocked(&window, false), None);

        // 账户表单关闭后即使残留 editing=true 也不阻止；新增/编辑打开时均阻止。
        accounts.set_editing(true);
        accounts.set_step(AccountsStep::Closed);
        assert_eq!(automatic_update_blocked(&window, false), None);

        accounts.set_editing(false);
        for step in [
            AccountsStep::Choose,
            AccountsStep::Fill,
            AccountsStep::Preview,
        ] {
            accounts.set_step(step);
            assert_eq!(
                automatic_update_blocked(&window, false),
                Some(AutoUpdateBlock::AccountForm)
            );
        }
        accounts.set_editing(true);
        accounts.set_step(AccountsStep::Fill);
        assert_eq!(
            automatic_update_blocked(&window, false),
            Some(AutoUpdateBlock::AccountForm)
        );
        accounts.set_step(AccountsStep::Closed);
        assert_eq!(automatic_update_blocked(&window, false), None);

        // 配置方案表单关闭后即使残留 editing=true 也不阻止；新增/编辑打开时均阻止。
        profiles.set_editing(true);
        profiles.set_form_open(false);
        assert_eq!(automatic_update_blocked(&window, false), None);

        profiles.set_editing(false);
        profiles.set_form_open(true);
        assert_eq!(
            automatic_update_blocked(&window, false),
            Some(AutoUpdateBlock::ProfileForm)
        );
        profiles.set_editing(true);
        assert_eq!(
            automatic_update_blocked(&window, false),
            Some(AutoUpdateBlock::ProfileForm)
        );
        profiles.set_form_open(false);
        assert_eq!(automatic_update_blocked(&window, false), None);

        // 定价编辑打开但无未保存改动时不阻止；有未保存改动时阻止。
        pricing.set_editing(true);
        assert_eq!(automatic_update_blocked(&window, false), None);
        assert_eq!(
            automatic_update_blocked(&window, true),
            Some(AutoUpdateBlock::PricingEditing)
        );
        pricing.set_editing(false);
        assert_eq!(automatic_update_blocked(&window, false), None);
    }

    #[test]
    fn language_listener_does_not_block_shutdown_after_ui_drops() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        resources::init(
            &root.join("../../plugins"),
            &root.join("../pricing/data/prices.json"),
        )
        .unwrap();

        let dir =
            std::env::temp_dir().join(format!("pikatok-main-shutdown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("pikatok.db");
        drop(store::open(&db_path).unwrap());

        ensure_offscreen_platform();

        let (writer_tx, _writer_rx) = unbounded();
        let WriteForwarder {
            sender,
            ui_sender,
            plugin_requests: _plugin_requests,
            thread: forwarder,
        } = forward_writes(writer_tx).unwrap();
        let (signals_tx, signals) = unbounded();
        let bridge = Bridge::new((), dir.join("settings.toml"), None, signals).unwrap();
        let usage = app::usage::spawn_usage(UsageConfig {
            db_path: db_path.clone(),
            builtin: Vec::new(),
            user_plugin_dir: dir.join("plugins"),
            env: plugin::Environment::current().unwrap(),
            sender: sender.clone(),
            passive: None,
        })
        .unwrap();

        // 模拟事件循环退出后仍有挂起任务持有窗口强引用（如 `apply_*_frame` 尚未轮询完）：
        // 窗口回调只持弱引用，不应阻止视图与设置线程释放。
        let (_retained_panel, _retained_main) = {
            let panel = PanelWindow::new().unwrap();
            let main_window = MainWindow::new().unwrap();
            let popup = Rc::new(RefCell::new(PanelPopup::default()));
            let settings = Settings::default();
            let shared_settings = SharedSettings::new(settings.clone(), bridge.settings_saver());
            let main_ctrl = Rc::new(RefCell::new(MainWindowController::new(
                db_path.clone(),
                range_series_reader_at(&db_path).unwrap(),
                Rc::clone(&shared_settings),
            )));
            let views = Rc::new(MainViews::attach(
                &main_window,
                &bridge,
                ViewEnv {
                    data_dir: dir.clone(),
                    db_path: db_path.clone(),
                    writer: ui_sender.clone(),
                    usage: usage.control.clone(),
                },
                Rc::clone(&shared_settings),
                &mut main_ctrl.borrow_mut().ruler,
            ));
            register_window_callbacks(
                &panel,
                &main_window,
                &popup,
                &main_ctrl,
                &views,
                &shared_settings,
                || {},
            );
            let quota_ui = panel_quota::attach(
                &panel,
                None,
                &bridge,
                QuotaUiConfig {
                    data_dir: dir.clone(),
                    db_path: db_path.clone(),
                    money: settings.money.clone(),
                },
            )
            .unwrap();
            register_language_listener(
                &shared_settings,
                &views,
                quota_ui,
                None,
                &main_window,
                &main_ctrl,
                settings.general.language,
            );
            main_window.show().unwrap();
            main_ctrl.borrow_mut().visible = true;
            panel.show().unwrap();
            popup.borrow_mut().visible = true;
            assert!(main_window.window().is_visible() && panel.window().is_visible());
            prepare_tray_exit(Some(&main_window), Some(&panel), &popup, &main_ctrl);
            // 不推进事件循环，也不释放窗口引用；后台清理开始前两窗已经撤下。
            assert!(!main_window.window().is_visible() && !panel.window().is_visible());
            assert!(!main_ctrl.borrow().visible && !popup.borrow().visible);
            (panel.clone_strong(), main_window.clone_strong())
        };

        usage.stop().unwrap();
        drop(sender);
        drop(ui_sender);
        drop(signals_tx);

        let (done_tx, done_rx) = unbounded();
        thread::spawn(move || {
            forwarder.join().unwrap();
            bridge.join().unwrap();
            let _ = done_tx.send(());
        });

        let finished = done_rx.recv_timeout(Duration::from_secs(3));
        let _ = std::fs::remove_dir_all(&dir);
        finished.expect("界面释放后写转发线程与桥接线程应在超时前退出");
    }

    #[test]
    fn auto_failure_notice_shows_once_respects_clear_and_waits_for_upgrade_notice() {
        use app::update_service::{AutoUpdateFailure, NoticeWindow, current_version};
        use std::sync::Arc;
        use std::sync::Mutex;

        let (writer, saved) = unbounded();
        let live_failure = Arc::new(Mutex::new(None::<AutoUpdateFailure>));
        let reader_state = Arc::clone(&live_failure);
        let mut notice = UpdateNotice {
            pending: None,
            writer,
            pending_failure: None,
            notified_failures: std::collections::HashSet::new(),
            read_failure: Some(Box::new(move || reader_state.lock().unwrap().clone())),
            generation: 0,
            showing: false,
        };
        let foreground = NoticeWindow {
            visible: true,
            minimized: false,
            focused: true,
            painted: true,
            card_mode: false,
        };
        let background = NoticeWindow {
            focused: false,
            ..foreground
        };
        let card = NoticeWindow {
            card_mode: true,
            ..foreground
        };

        let failure_v1 = AutoUpdateFailure {
            version: "99.0.0".into(),
            message: "模拟失败".into(),
        };
        *live_failure.lock().unwrap() = Some(failure_v1.clone());
        assert!(notice.record_failure(Some(&failure_v1)));
        // 相同版本重复通知不再次置待提示
        assert!(!notice.record_failure(Some(&failure_v1)));

        // 非前台或更新卡片模式：只等待，不消费、不写入
        let mut shown = Vec::new();
        notice.apply_step(&background, |v, f| shown.push((v, f)));
        notice.apply_step(&card, |v, f| shown.push((v, f)));
        assert!(shown.is_empty());
        assert_eq!(notice.pending_failure.as_deref(), Some("99.0.0"));

        // 提示前失败记录已清除：不提示
        *live_failure.lock().unwrap() = None;
        notice.apply_step(&foreground, |v, f| shown.push((v, f)));
        assert!(shown.is_empty());
        assert_eq!(notice.pending_failure, None);

        // 升级提示与失败提示同时待显示：先显示升级提示，结束后再显示失败提示
        let current = current_version();
        let failure_v2 = AutoUpdateFailure {
            version: "99.0.1".into(),
            message: "模拟失败 2".into(),
        };
        notice.pending = Some(current.clone());
        *live_failure.lock().unwrap() = Some(failure_v2.clone());
        assert!(notice.record_failure(Some(&failure_v2)));
        notice.apply_step(&foreground, |v, f| shown.push((v, f)));
        assert_eq!(shown, vec![(current, false)]);
        assert_eq!(saved.try_recv().unwrap(), None);
        assert!(notice.showing);
        assert_eq!(notice.pending_failure.as_deref(), Some("99.0.1"));

        // 升级提示显示中再次收到重绘：不提前显示失败提示
        notice.apply_step(&foreground, |v, f| shown.push((v, f)));
        assert_eq!(shown.len(), 1);

        // 升级提示结束：显示失败提示，且不写入 app_state
        notice.showing = false;
        notice.apply_step(&foreground, |v, f| shown.push((v, f)));
        assert_eq!(shown.len(), 2);
        assert_eq!(shown[1], ("99.0.1".into(), true));
        assert!(saved.try_recv().is_err());

        // 同一版本本次运行只提示一次
        notice.showing = false;
        assert!(!notice.record_failure(Some(&failure_v2)));
        notice.apply_step(&foreground, |v, f| shown.push((v, f)));
        assert_eq!(shown.len(), 2);
    }
}

#[cfg(all(test, windows))]
mod tray_hover_tests;
