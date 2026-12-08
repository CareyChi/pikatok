#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::{
    cell::RefCell,
    collections::BTreeSet,
    error::Error,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
    rc::Rc,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use app::accounts::split_account_signals;
use app::bridge::{
    Bridge,
    main_window::{
        DailySeriesLoader, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH, QuickRange, RangeRulerState,
        WindowGeometry,
        accounts::AccountsTarget,
        plugins::PluginsChanged,
        quota::QuotaViewFeed,
        range_chart::{apply_chart_metric, sync_chart},
        ruler_error_text,
        ui::{MainWindow, PanelWindow, RangePreset, ResizeEdge, StartupData, Theme, ThemeMode},
        views::{LedgerFilter, MainViews, Navigation, SharedSettings, ViewEnv},
    },
    panel::{PanelController, PanelFrame, PanelSignal, database_query},
    panel_quota::{self, QuotaFeed, QuotaUiConfig},
};
use app::data_dir::{Platform, resolve_data_dir};
use app::logging::Logger;
use app::platform::{
    PANEL_LOGICAL_WIDTH, PhysicalRect, PhysicalSize, apply_window_frame, reduce_motion_enabled,
    resolve_panel_position,
};
use app::pricing_service::{
    PricingService, PricingServiceConfig, spawn_pricing_service, split_pricing_signals,
};
use app::pricing_sync::{load_builtin, sync_pricing};
use app::profiles::split_profile_signals;
use app::quota_service::{
    QuotaControl, QuotaIo, QuotaService, QuotaServiceConfig, spawn_quota_service,
};
use app::resources;
use app::secrets::SystemSecretStore;
use app::settings::{Settings, Theme as SettingsTheme};
use app::single_instance::{SingleInstance, Stopper};
use app::tray::{TrayAction, TrayStartup, create_tray};
use app::usage::{StartupReport, UsageConfig, UsageThread, load_usage_plugins, spawn_usage};
use crossbeam_channel::{Receiver, Sender, unbounded};
use ingest::IngestError;
use jiff::civil::Date;
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{
    CloseRequestResponse, ComponentHandle, LogicalSize, ModelRc, PhysicalPosition, VecModel,
    WindowPosition, WindowSize,
};
use store::{ChangeSignal, DailySeriesPoint, StoreError};

enum PricingEvent {
    Progress(u64, u64),
    Finished(Result<(), String>),
}

struct WriteForwarder {
    sender: Sender<model::WriteRequest>,
    ui_sender: Sender<model::WriteRequest>,
    plugin_requests: Receiver<bool>,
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
                        if matches!(request, model::WriteRequest::PluginState { .. }) {
                            let _ = plugin_tx.send(ui);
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
    plugin_requests: Receiver<bool>,
) -> io::Result<(Receiver<ChangeSignal>, Receiver<()>)> {
    let (forward, forwarded) = unbounded();
    let (confirmed, confirmations) = unbounded();
    thread::Builder::new()
        .name("pikatok-plugin-signals".into())
        .spawn(move || {
            for signal in signals {
                if matches!(signal, ChangeSignal::PluginChanged { .. })
                    && plugin_requests.recv() == Ok(true)
                {
                    let _ = confirmed.send(());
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

const TOGGLE_DEBOUNCE: Duration = Duration::from_millis(120);
const FOCUS_HIDE_SUPPRESS: Duration = Duration::from_millis(180);
const GEOMETRY_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
/// 面板可见时读取扫描进度与更新相对时间的间隔。
const PANEL_TICK: Duration = Duration::from_millis(100);

thread_local! {
    /// 界面线程的事件处理：各事件源把数据放进通道后唤醒它。
    static UI_PUMP: RefCell<Option<Box<dyn FnMut()>>> = const { RefCell::new(None) };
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

struct PanelState {
    visible: bool,
    last_toggle: Instant,
    last_focus_hide: Option<Instant>,
    /// 面板显示期间的“点击面板以外”监听句柄；隐藏时丢弃以卸载钩子。
    #[cfg(target_os = "windows")]
    click_watch: Option<app::platform::windows::OutsideClickWatch>,
}

impl PanelState {
    fn new() -> Self {
        Self {
            visible: false,
            last_toggle: Instant::now() - Duration::from_secs(1),
            last_focus_hide: None,
            #[cfg(target_os = "windows")]
            click_watch: None,
        }
    }
}

fn apply_winit_theme(
    panel: &PanelWindow,
    main_window: Option<&MainWindow>,
    theme: Option<winit::window::Theme>,
) {
    if let Some(t) = theme {
        let dark = matches!(t, winit::window::Theme::Dark);
        panel.global::<Theme>().set_system_dark(dark);
        if let Some(main_win) = main_window {
            main_win.global::<Theme>().set_system_dark(dark);
        }
    }
}

/// 把圆角与边框交给系统合成器；返回 `false`（系统不支持或调用失败）时由界面自画边框（ui.md §4）。
async fn compositor_frame(window: &slint::Window, border: impl FnOnce() -> slint::Color) -> bool {
    let result = match window.winit_window().await {
        Ok(_) => apply_window_frame(window, border()),
        Err(error) => Err(std::io::Error::other(error.to_string())),
    };
    result.unwrap_or_else(|error| {
        eprintln!("设置窗口圆角与边框失败：{error}");
        false
    })
}

// 两个 `apply_*_frame` 只在 `show` 之后或原生窗口已存在时调用：等待期间持有组件，
// 对从未显示的窗口会一直等下去，使它与其回调持有的资源无法释放。
fn apply_panel_frame(panel: &PanelWindow) {
    let panel = panel.clone_strong();
    let spawned = slint::spawn_local(async move {
        let handled = compositor_frame(panel.window(), || {
            panel.global::<Theme>().get_window_border()
        })
        .await;
        panel.set_compositor_frame(handled);
    });
    if let Err(error) = spawned {
        eprintln!("设置面板圆角与边框失败：{error}");
    }
}

fn apply_main_frame(main_window: &MainWindow) {
    let main_window = main_window.clone_strong();
    let spawned = slint::spawn_local(async move {
        let handled = compositor_frame(main_window.window(), || {
            main_window.global::<Theme>().get_window_border()
        })
        .await;
        main_window.set_compositor_frame(handled);
    });
    if let Err(error) = spawned {
        eprintln!("设置主窗口圆角与边框失败：{error}");
    }
}

/// 深浅色变化后更新边框颜色；尚未创建原生窗口的窗口在首次显示时应用。
fn refresh_window_frames(panel: &PanelWindow, main_window: &MainWindow) {
    if panel.window().has_winit_window() {
        apply_panel_frame(panel);
    }
    if main_window.window().has_winit_window() {
        apply_main_frame(main_window);
    }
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

fn hide_panel(panel: &PanelWindow, state: &Arc<Mutex<PanelState>>, from_focus_loss: bool) {
    let should_hide = {
        let Ok(mut st) = state.lock() else {
            return;
        };
        if !st.visible {
            return;
        }
        st.visible = false;
        // 卸载钩子并结束监听线程；监听线程不取 state 锁，不会死锁。
        #[cfg(target_os = "windows")]
        {
            st.click_watch = None;
        }
        if from_focus_loss {
            st.last_focus_hide = Some(Instant::now());
        }
        true
    };
    if should_hide {
        panel.set_panel_visible(false);
        let _ = panel.hide();
    }
}

fn toggle_panel(
    panel: &PanelWindow,
    main_window: &MainWindow,
    state: &Arc<Mutex<PanelState>>,
    anchor: Option<PhysicalRect>,
    quota: &QuotaControl,
) {
    let action = {
        let Ok(mut st) = state.lock() else {
            return;
        };
        if st.last_toggle.elapsed() < TOGGLE_DEBOUNCE {
            return;
        }
        if !st.visible
            && st
                .last_focus_hide
                .is_some_and(|t| t.elapsed() < FOCUS_HIDE_SUPPRESS)
        {
            st.last_focus_hide = None;
            return;
        }
        st.last_toggle = Instant::now();
        if st.visible {
            st.visible = false;
            // 托盘图标切换隐藏面板时同样卸载钩子。
            #[cfg(target_os = "windows")]
            {
                st.click_watch = None;
            }
            false
        } else {
            st.visible = true;
            true
        }
    };

    if !action {
        panel.set_panel_visible(false);
        let _ = panel.hide();
        return;
    }

    if let Err(error) = quota.panel_opened() {
        eprintln!("请求刷新额度失败：{error}");
    }
    show_panel(panel, main_window, anchor);
    // 面板显示期间监听面板以外的点击（bugs.md B02）；点击托盘图标仍由切换逻辑处理。
    #[cfg(target_os = "windows")]
    if let Ok(mut st) = state.lock() {
        st.click_watch = start_outside_click_watch(panel, anchor, state);
    }
}

fn show_panel(panel: &PanelWindow, main_window: &MainWindow, anchor: Option<PhysicalRect>) {
    let scale = panel.window().scale_factor().max(1.0);
    let panel_size = PhysicalSize {
        width: (PANEL_LOGICAL_WIDTH * scale).round() as i32,
        height: (panel.get_panel_height() * scale).round() as i32,
    };

    if let Some(pos) = resolve_panel_position(panel.window(), anchor, panel_size, scale) {
        panel
            .window()
            .set_position(WindowPosition::Physical(PhysicalPosition::new(
                pos.x, pos.y,
            )));
    }

    let reduce_motion = reduce_motion_enabled();
    panel.global::<Theme>().set_reduce_motion(reduce_motion);
    main_window
        .global::<Theme>()
        .set_reduce_motion(reduce_motion);
    panel.set_panel_visible(false);
    if let Err(error) = panel.show() {
        eprintln!("显示面板失败：{error}");
    }
    configure_native_window(panel, Some(main_window));
    apply_panel_frame(panel);
    panel.set_panel_visible(true);
    panel.window().with_winit_window(|w| w.focus_window());
}

/// 面板显示期间监听面板以外的点击（bugs.md B02）；点击托盘图标仍由切换逻辑处理。
#[cfg(target_os = "windows")]
fn start_outside_click_watch(
    panel: &PanelWindow,
    anchor: Option<PhysicalRect>,
    state: &Arc<Mutex<PanelState>>,
) -> Option<app::platform::windows::OutsideClickWatch> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let hwnd = panel.window().with_winit_window(|w| {
        let handle = w.window_handle().ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        }
    })??;
    let panel_weak = panel.as_weak();
    let state = Arc::clone(state);
    match app::platform::windows::OutsideClickWatch::start(hwnd, anchor, move || {
        let panel_weak = panel_weak.clone();
        let state = Arc::clone(&state);
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(panel) = panel_weak.upgrade() {
                hide_panel(&panel, &state, false);
            }
        });
    }) {
        Ok(watch) => Some(watch),
        Err(error) => {
            eprintln!("安装面板点击监听失败：{error}");
            None
        }
    }
}

enum RulerSignal {
    Days(BTreeSet<Date>),
    Full,
}

type AsyncSeriesResult = (u64, Result<Vec<DailySeriesPoint>, StoreError>);

struct MainWindowController<C> {
    ruler: RangeRulerState,
    loader: DailySeriesLoader,
    read_conn: C,
    settings: Rc<SharedSettings>,
    geometry: WindowGeometry,
    geometry_dirty: bool,
    geometry_applied: bool,
    visible: bool,
    async_tx: Sender<AsyncSeriesResult>,
    async_rx: Receiver<AsyncSeriesResult>,
}

impl<C> MainWindowController<C> {
    fn new(db_path: PathBuf, read_conn: C, settings: Rc<SharedSettings>) -> Self {
        let today = jiff::Zoned::now().date();
        let current = settings.get();
        let ruler = RangeRulerState::new(today, &current.money);
        let geometry = WindowGeometry::from_settings(&current.window);
        let (async_tx, async_rx) = unbounded();
        Self {
            ruler,
            loader: DailySeriesLoader::new(Some(db_path)),
            read_conn,
            settings,
            geometry,
            geometry_dirty: false,
            geometry_applied: false,
            visible: false,
            async_tx,
            async_rx,
        }
    }

    fn sync_ruler_to_ui(&self, main_window: &MainWindow) {
        sync_chart(main_window, &self.ruler);

        main_window.set_active_preset(match self.ruler.active_preset() {
            QuickRange::Today => RangePreset::Today,
            QuickRange::Last7Days => RangePreset::Last7d,
            QuickRange::Last30Days => RangePreset::Last30d,
            QuickRange::ThisMonth => RangePreset::ThisMonth,
        });
        main_window.set_ruler_loading(self.ruler.is_loading());
        main_window.set_ruler_error(self.ruler.error().unwrap_or("").into());
    }

    fn reload_series<F>(&mut self, main_window: &MainWindow, query_fn: F)
    where
        F: FnOnce(&C, store::DateRange, Option<&str>) -> Result<Vec<DailySeriesPoint>, StoreError>,
    {
        let today = jiff::Zoned::now().date();
        let _ = self.ruler.set_today(today);
        let range = self.ruler.selected_range();
        let plugin = self.ruler.plugin_id().map(str::to_owned);

        if self.loader.should_use_background() {
            self.ruler.set_loading(true);
            self.sync_ruler_to_ui(main_window);
            let tx = self.async_tx.clone();
            if let Err(error) =
                self.loader
                    .spawn_background(range, plugin, move |req_id, result| {
                        let _ = tx.send((req_id, result));
                        wake_ui();
                    })
            {
                eprintln!("启动范围尺后台查询失败：{error}");
                self.ruler.apply_error(ruler_error_text());
                self.sync_ruler_to_ui(main_window);
            }
            return;
        }

        let _ = self.loader.bump_request_id();
        let read_conn = &self.read_conn;
        match self
            .loader
            .query_sync(|| query_fn(read_conn, range, plugin.as_deref()))
        {
            Ok((series, _elapsed)) => self.ruler.apply_series(series),
            Err(error) => {
                eprintln!("查询范围尺日序列失败：{error}");
                self.ruler.apply_error(ruler_error_text());
            }
        }
        self.sync_ruler_to_ui(main_window);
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

    fn handle_signal<F>(&mut self, signal: RulerSignal, main_window: &MainWindow, query_fn: F)
    where
        F: FnOnce(&C, store::DateRange, Option<&str>) -> Result<Vec<DailySeriesPoint>, StoreError>,
    {
        let change = match signal {
            RulerSignal::Days(days) => ChangeSignal::Usage {
                plugin_id: String::new(),
                days,
            },
            RulerSignal::Full => ChangeSignal::Repriced,
        };
        if self.ruler.should_refresh(&change) {
            self.reload_series(main_window, query_fn);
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

    fn apply_initial_geometry(&mut self, main_window: &MainWindow) {
        if self.geometry_applied {
            return;
        }
        self.geometry_applied = true;
        main_window
            .window()
            .set_size(WindowSize::Logical(LogicalSize::new(
                self.geometry.width as f32,
                self.geometry.height as f32,
            )));
        if let (Some(x), Some(y)) = (self.geometry.x, self.geometry.y) {
            main_window
                .window()
                .set_position(WindowPosition::Physical(PhysicalPosition::new(x, y)));
        }
    }

    fn show<F>(&mut self, main_window: &MainWindow, panel: &PanelWindow, query_fn: F)
    where
        F: FnOnce(&C, store::DateRange, Option<&str>) -> Result<Vec<DailySeriesPoint>, StoreError>,
    {
        self.apply_initial_geometry(main_window);

        let reduce_motion = reduce_motion_enabled();
        main_window
            .global::<Theme>()
            .set_reduce_motion(reduce_motion);
        panel.global::<Theme>().set_reduce_motion(reduce_motion);

        if let Err(error) = main_window.show() {
            eprintln!("显示主窗口失败：{error}");
            return;
        }

        let theme = main_window.window().with_winit_window(|w| {
            w.set_min_inner_size(Some(winit::dpi::LogicalSize::new(
                MIN_WINDOW_WIDTH,
                MIN_WINDOW_HEIGHT,
            )));
            if self.geometry.maximized && !w.is_maximized() {
                w.set_maximized(true);
            }
            w.set_minimized(false);
            w.focus_window();
            w.theme()
        });
        if let Some(t) = theme {
            apply_winit_theme(panel, Some(main_window), t);
        }
        apply_main_frame(main_window);
        main_window.set_is_maximized(self.geometry.maximized);
        self.visible = true;
        self.reload_series(main_window, query_fn);
    }

    fn hide(&mut self, main_window: &MainWindow) {
        self.flush_geometry();
        self.visible = false;
        let _ = main_window.hide();
    }
}

/// 把读数与底栏状态写入面板；与上次相同则不写，避免重建小时柱。
fn sync_panel(panel: &PanelWindow, shown: &mut PanelFrame, controller: &PanelController) {
    let frame = controller
        .state
        .frame(Instant::now(), i32::from(jiff::Zoned::now().hour()));
    if frame == *shown {
        return;
    }
    *shown = frame.clone();
    panel.set_today_value(frame.today_value.into());
    panel.set_comparison(frame.comparison.into());
    panel.set_hourly_ratios(ModelRc::new(VecModel::from(frame.hourly_ratios)));
    panel.set_highlight_hour(frame.highlight_hour);
    panel.set_error_text(frame.error_text.into());
    panel.set_refreshing(frame.refreshing);
    panel.set_importing(frame.importing);
    panel.set_import_ratio(frame.import_ratio);
    panel.set_imported_requests(frame.imported_requests.into());
    panel.set_unpriced_count(frame.unpriced_count.into());
    panel.set_updated_text(frame.updated_text.into());
    panel.set_updated_absolute(frame.updated_absolute.into());
    panel.set_paused(frame.paused);
}

fn apply_resized_event(
    geometry: &mut WindowGeometry,
    visible: bool,
    width_px: u32,
    height_px: u32,
    scale: f32,
    maximized: bool,
    minimized: bool,
) -> bool {
    if !visible || minimized {
        return false;
    }
    let prev = *geometry;
    geometry.maximized = maximized;
    if !maximized && width_px > 0 && height_px > 0 {
        let scale = scale.max(1.0);
        geometry.width = ((width_px as f32 / scale).round() as u32).max(MIN_WINDOW_WIDTH);
        geometry.height = ((height_px as f32 / scale).round() as u32).max(MIN_WINDOW_HEIGHT);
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

fn request_quit() {
    if let Err(error) = slint::quit_event_loop() {
        eprintln!("退出界面循环失败：{error}");
    }
}

struct UiContext<'a, C> {
    data_dir: &'a Path,
    db_path: &'a Path,
    settings: &'a Settings,
    bridge: &'a Bridge<C>,
    usage: &'a UsageThread,
    quota: &'a QuotaService,
    pricing: &'a PricingService,
    pricing_events_tx: Sender<PricingEvent>,
    pricing_events: Receiver<PricingEvent>,
    plugin_confirmations: Receiver<()>,
    /// 配置与切换记录的写入确认。
    profile_confirmations: Receiver<()>,
    env: plugin::Environment,
    writer: crossbeam_channel::Sender<model::WriteRequest>,
    /// 写线程意外退出时在界面线程收到通知。
    writer_closed: Receiver<()>,
    quota_feed: QuotaFeed,
    quota_view_feed: QuotaViewFeed,
    logger: Arc<Logger>,
}

fn run_ui<C>(
    context: UiContext<'_, C>,
    instance: SingleInstance,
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
        pricing_events_tx,
        pricing_events,
        plugin_confirmations,
        profile_confirmations,
        env,
        writer,
        writer_closed,
        quota_feed,
        quota_view_feed,
        logger,
    } = context;
    let panel = PanelWindow::new()?;
    let main_window = MainWindow::new()?;
    let reduce_motion = reduce_motion_enabled();
    let theme_mode = to_theme_mode(settings.general.theme);

    panel.global::<Theme>().set_reduce_motion(reduce_motion);
    panel.global::<Theme>().set_mode(theme_mode);
    main_window
        .global::<Theme>()
        .set_reduce_motion(reduce_motion);
    main_window.global::<Theme>().set_mode(theme_mode);

    // 界面语言：外部翻译器须在平台与首个组件创建之后设置
    match app::i18n::load_language_plugins(data_dir, db_path) {
        Ok(plugins) => app::i18n::set_plugins(plugins),
        Err(error) => eprintln!("读取语言插件失败：{error}"),
    }
    app::i18n::apply_language(settings.general.language.as_str());

    let state = Arc::new(Mutex::new(PanelState::new()));
    let shared_settings = SharedSettings::new(settings.clone(), bridge.settings_saver());
    let main_ctrl = Rc::new(RefCell::new(MainWindowController::new(
        db_path.to_path_buf(),
        store::open_read_only(db_path)?,
        Rc::clone(&shared_settings),
    )));
    main_ctrl.borrow_mut().apply_initial_geometry(&main_window);

    let panel_ctrl = Rc::new(RefCell::new(
        PanelController::new(
            &settings.money,
            database_query(db_path.to_path_buf(), jiff::tz::TimeZone::system()),
        )
        .with_notify(wake_ui),
    ));
    let views = Rc::new(MainViews::attach(
        &main_window,
        bridge,
        ViewEnv {
            data_dir: data_dir.to_path_buf(),
            db_path: db_path.to_path_buf(),
            writer,
            usage: usage.control.clone(),
        },
        Rc::clone(&shared_settings),
        &mut main_ctrl.borrow_mut().ruler,
    ));
    views
        .quota()
        .borrow_mut()
        .connect_feed(&quota_view_feed, bridge);
    views.set_quota_control(quota.control.clone());
    // 侧边栏所选软件变化后，范围尺按该软件重查日序列（ui.md §4.1）
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::clone(&main_ctrl);
        views.on_plugin_changed(move |plugin| {
            let Some(main) = main_weak.upgrade() else {
                return;
            };
            let mut c = ctrl.borrow_mut();
            if c.ruler.set_plugin_id(plugin.map(str::to_owned)) {
                c.reload_series(&main, |conn, range, plugin| {
                    store::query_daily_series(conn, range, plugin)
                });
            }
        });
    }
    {
        let control = pricing.control.clone();
        let events = pricing_events_tx;
        views
            .pricing()
            .borrow_mut()
            .set_reprice_trigger(Box::new(move || {
                if let Err(error) = control.request_reprice() {
                    eprintln!("请求价格重算失败：{error}");
                    let _ = events.send(PricingEvent::Finished(Err(error.to_string())));
                    wake_ui();
                }
            }));
        let control = usage.control.clone();
        // `Saved` 只表示写请求已发出，重新加载由写线程的 `PluginChanged` 确认触发（见事件循环中的 `plugin_confirmations`）。
        views
            .plugin_settings()
            .borrow_mut()
            .on_changed(move |change| {
                if matches!(change, PluginsChanged::Reload)
                    && let Err(error) = control.reload_plugins()
                {
                    eprintln!("请求重新加载插件失败：{error}");
                }
            });
    }
    {
        let main_weak = main_window.as_weak();
        let panel_weak = panel.as_weak();
        let main_ctrl = Rc::downgrade(&main_ctrl);
        let panel_ctrl = Rc::downgrade(&panel_ctrl);
        let quota = quota.control.clone();
        shared_settings.on_change(move |settings| {
            let mode = to_theme_mode(settings.general.theme);
            if let Some(main) = main_weak.upgrade() {
                main.global::<Theme>().set_mode(mode);
                if let Some(ctrl) = main_ctrl.upgrade() {
                    let mut ctrl = ctrl.borrow_mut();
                    ctrl.ruler.update_money_settings(&settings.money);
                    ctrl.sync_ruler_to_ui(&main);
                }
            }
            if let Some(panel) = panel_weak.upgrade() {
                panel.global::<Theme>().set_mode(mode);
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
        });
    }

    // 托盘“打开主窗口”、单实例唤起与面板“展开”共用主窗口打开动作
    let open_main_tx = {
        let main_weak = main_window.as_weak();
        let panel_weak = panel.as_weak();
        let ctrl = Rc::clone(&main_ctrl);
        let views = Rc::clone(&views);
        move || {
            if let (Some(main_win), Some(panel)) = (main_weak.upgrade(), panel_weak.upgrade()) {
                ctrl.borrow_mut()
                    .show(&main_win, &panel, |conn, range, plugin| {
                        store::query_daily_series(conn, range, plugin)
                    });
                let visible = ctrl.borrow().visible;
                if visible {
                    views.window_shown();
                }
            }
        }
    };

    // 面板底栏动作（ui.md 3.2 底栏）
    {
        let ctrl = Rc::clone(&panel_ctrl);
        let control = usage.control.clone();
        let quota = quota.control.clone();
        panel.on_refresh_requested(move || {
            if let Err(error) = control.scan_now() {
                eprintln!("请求立即刷新失败：{error}");
            }
            if let Err(error) = quota.refresh_all() {
                eprintln!("请求刷新额度失败：{error}");
            }
            ctrl.borrow_mut().reload();
            wake_ui();
        });
    }
    {
        let open_main = open_main_tx.clone();
        let main_weak = main_window.as_weak();
        let panel_weak = panel.as_weak();
        let ctrl = Rc::clone(&panel_ctrl);
        let state = Arc::clone(&state);
        panel.on_expand_requested(move || {
            if let (Some(main_win), Some(panel)) = (main_weak.upgrade(), panel_weak.upgrade()) {
                // 没有插件发现数据时打开设置（插件是首个分段）。
                if ctrl.borrow().state.has_no_data() {
                    main_win.set_settings_open(true);
                }
                open_main();
                hide_panel(&panel, &state, false);
            }
        });
    }
    {
        let open_main = open_main_tx.clone();
        let panel_weak = panel.as_weak();
        let state = Arc::clone(&state);
        let views = Rc::clone(&views);
        panel.on_unpriced_requested(move || {
            // 未计价请求在账本视图里核对。
            if let Some(panel) = panel_weak.upgrade() {
                open_main();
                views.navigate(Navigation::Ledger(LedgerFilter::Unpriced));
                hide_panel(&panel, &state, false);
            }
        });
    }
    {
        let open_main = open_main_tx.clone();
        let panel_weak = panel.as_weak();
        let state = Arc::clone(&state);
        let views = Rc::clone(&views);
        panel.on_add_account_requested(move || {
            if let Some(panel) = panel_weak.upgrade() {
                open_main();
                views.navigate(Navigation::Accounts(AccountsTarget::Add));
                hide_panel(&panel, &state, false);
            }
        });
    }

    {
        let state = Arc::clone(&state);
        let panel_weak = panel.as_weak();
        panel.on_close_requested(move || {
            if let Some(p) = panel_weak.upgrade() {
                hide_panel(&p, &state, false);
            }
        });
    }

    {
        let state = Arc::clone(&state);
        let panel_weak = panel.as_weak();
        let main_weak = main_window.as_weak();
        panel.window().on_winit_window_event(move |_win, event| {
            match event {
                winit::event::WindowEvent::Focused(false) => {
                    if let Some(p) = panel_weak.upgrade() {
                        hide_panel(&p, &state, true);
                    }
                }
                winit::event::WindowEvent::ThemeChanged(theme) => {
                    if let (Some(p), Some(m)) = (panel_weak.upgrade(), main_weak.upgrade()) {
                        apply_winit_theme(&p, Some(&m), Some(*theme));
                        refresh_window_frames(&p, &m);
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
        let ctrl = Rc::downgrade(&main_ctrl);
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
            if let Some(m) = main_weak.upgrade() {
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
        main_window.on_minimize_requested(move || {
            if let Some(m) = main_weak.upgrade() {
                m.window().with_winit_window(|w| w.set_minimized(true));
            }
        });
    }
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::clone(&main_ctrl);
        let schedule_save = schedule_geometry_save.clone();
        main_window.on_toggle_maximize_requested(move || {
            if let Some(m) = main_weak.upgrade() {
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
        let ctrl = Rc::clone(&main_ctrl);
        let views = Rc::clone(&views);
        main_window.on_close_requested(move || {
            if let Some(m) = main_weak.upgrade() {
                ctrl.borrow_mut().hide(&m);
                views.window_hidden();
            }
        });
    }
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::clone(&main_ctrl);
        let views = Rc::clone(&views);
        main_window.window().on_close_requested(move || {
            if let Some(m) = main_weak.upgrade() {
                ctrl.borrow_mut().hide(&m);
                views.window_hidden();
            }
            CloseRequestResponse::KeepWindowShown
        });
    }
    {
        let panel_weak = panel.as_weak();
        let main_weak = main_window.as_weak();
        let ctrl = Rc::clone(&main_ctrl);
        main_window
            .window()
            .on_winit_window_event(move |_win, event| {
                match event {
                    winit::event::WindowEvent::ThemeChanged(theme) => {
                        if let (Some(p), Some(m)) = (panel_weak.upgrade(), main_weak.upgrade()) {
                            apply_winit_theme(&p, Some(&m), Some(*theme));
                            refresh_window_frames(&p, &m);
                        }
                    }
                    winit::event::WindowEvent::Resized(size) => {
                        if let Some(m) = main_weak.upgrade() {
                            let (maximized, minimized) = m
                                .window()
                                .with_winit_window(|w| {
                                    (w.is_maximized(), w.is_minimized().unwrap_or(false))
                                })
                                .unwrap_or((false, false));
                            m.set_is_maximized(maximized);
                            let scale = m.window().scale_factor().max(1.0);
                            let mut c = ctrl.borrow_mut();
                            let visible = c.visible;
                            if apply_resized_event(
                                &mut c.geometry,
                                visible,
                                size.width,
                                size.height,
                                scale,
                                maximized,
                                minimized,
                            ) {
                                c.mark_geometry_dirty();
                                schedule_geometry_save();
                            }
                        }
                    }
                    winit::event::WindowEvent::Moved(pos) => {
                        if let Some(m) = main_weak.upgrade() {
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
                        }
                    }
                    _ => {}
                }
                EventResult::Propagate
            });
    }
    {
        let main_weak = main_window.as_weak();
        let ctrl = Rc::clone(&main_ctrl);
        main_window.on_preset_selected(move |preset| {
            let quick = match preset {
                RangePreset::Today => QuickRange::Today,
                RangePreset::Last7d => QuickRange::Last7Days,
                RangePreset::Last30d => QuickRange::Last30Days,
                RangePreset::ThisMonth => QuickRange::ThisMonth,
            };
            if let Some(m) = main_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                if c.ruler.select_preset(quick) {
                    c.reload_series(&m, |conn, range, plugin| {
                        store::query_daily_series(conn, range, plugin)
                    });
                } else {
                    c.sync_ruler_to_ui(&m);
                }
            }
        });
    }
    {
        // 概览读数点击后切换柱状图指标（ui.md §4.2 第 1 条）
        let main_weak = main_window.as_weak();
        let ctrl = Rc::clone(&main_ctrl);
        main_window.on_chart_metric_selected(move |metric| {
            if let Some(m) = main_weak.upgrade() {
                let mut c = ctrl.borrow_mut();
                apply_chart_metric(&m, &mut c.ruler, metric);
            }
        });
    }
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

    // 写线程变更信号转发至范围尺与面板的刷新通道
    let (ruler_signals_tx, ruler_signals_rx) = unbounded();
    let (panel_signals_tx, panel_signals_rx) = unbounded::<PanelSignal>();
    bridge.on_refresh(move |signal| {
        if let Some(signal) = PanelSignal::from_change(signal) {
            let _ = panel_signals_tx.send(signal);
        }
        match signal {
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => {
                let _ = ruler_signals_tx.send(RulerSignal::Days(days.clone()));
            }
            ChangeSignal::PricerApplied | ChangeSignal::Repriced | ChangeSignal::RollupRebuilt => {
                let _ = ruler_signals_tx.send(RulerSignal::Full);
            }
            _ => {}
        }
        wake_ui();
    });

    let (actions_tx, actions) = unbounded();
    let attention_tx = actions_tx.clone();
    let tray = match create_tray(move |action| {
        // 界面已退出时接收端随之释放。
        let _ = actions_tx.send(action);
        wake_ui();
    })? {
        TrayStartup::Available(handle) => Some(Rc::new(handle)),
        TrayStartup::Unavailable => {
            // 托盘不可用时以主窗口启动，并在设置页提示（architecture.md §7.1）。
            main_window
                .global::<StartupData>()
                .set_tray_unavailable(true);
            main_ctrl
                .borrow_mut()
                .show(&main_window, &panel, |conn, range, plugin| {
                    store::query_daily_series(conn, range, plugin)
                });
            let visible = main_ctrl.borrow().visible;
            if visible {
                views.window_shown();
            }
            None
        }
    };

    {
        let mut profiles = views.profiles().borrow_mut();
        if let Some(tray) = &tray {
            let tray = Rc::clone(tray);
            profiles.on_menu(move |groups| {
                if let Err(error) = tray.set_profiles(&groups) {
                    eprintln!("更新切换配置菜单失败：{error}");
                }
            });
        }
        // 托盘发起的切换需要用户决定时打开主窗口。
        profiles.on_attention(move || {
            let _ = attention_tx.send(TrayAction::OpenMainWindow);
            wake_ui();
        });
        profiles.start(profile_confirmations, Box::new(SystemSecretStore), env);
    }

    let quota_ui = panel_quota::attach(
        &panel,
        tray.clone(),
        bridge,
        quota_feed,
        QuotaUiConfig {
            data_dir: data_dir.to_path_buf(),
            db_path: db_path.to_path_buf(),
            money: settings.money.clone(),
        },
    )?;
    quota_ui.update_order(settings.quota.order);
    {
        let quota_ui = quota_ui.clone();
        shared_settings.on_change(move |settings| {
            quota_ui.update_money(&settings.money);
            quota_ui.update_order(settings.quota.order);
        });
    }
    {
        // 界面语言变化：切换词条并让由 Rust 拼装文字的界面重新推送
        let views = Rc::clone(&views);
        let quota_ui = quota_ui.clone();
        let tray = tray.clone();
        let main_weak = main_window.as_weak();
        let main_ctrl = Rc::downgrade(&main_ctrl);
        let applied = RefCell::new(settings.general.language.clone());
        shared_settings.on_change(move |settings| {
            if *applied.borrow() == settings.general.language {
                return;
            }
            *applied.borrow_mut() = settings.general.language.clone();
            app::i18n::apply_language(settings.general.language.as_str());
            views.language_changed();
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

    let (activate_tx, activate_rx) = unbounded::<()>();
    *activation = Some(ActivationThread::start(instance, move || {
        let _ = activate_tx.send(());
        wake_ui();
    })?);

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
    let quota_control = quota.control.clone();
    let panel_weak = panel.as_weak();
    let main_weak = main_window.as_weak();
    let ctrl_pump = Rc::clone(&main_ctrl);
    let panel_ctrl_pump = Rc::clone(&panel_ctrl);
    let progress = usage.progress.clone();
    let pricing_view = Rc::clone(views.pricing());
    let profiles_view = Rc::clone(views.profiles());
    let quota_ui_pump = quota_ui.clone();
    let mut paused = false;
    let mut startup_done = false;
    let mut panel_shown = PanelFrame::default();
    let pump = move || {
        for event in pricing_events.try_iter() {
            let mut pricing = pricing_view.borrow_mut();
            match event {
                PricingEvent::Progress(done, total) => pricing.report_reprice_progress(done, total),
                PricingEvent::Finished(result) => pricing.report_reprice_finished(result),
            }
        }
        for () in plugin_confirmations.try_iter() {
            if let Err(error) = control.reload_plugins() {
                eprintln!("请求重新加载插件失败：{error}");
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
            let mut c = ctrl_pump.borrow_mut();
            c.drain_async_results(&main_win);
            for signal in ruler_signals_rx.try_iter() {
                if c.visible {
                    c.handle_signal(signal, &main_win, |conn, range, plugin| {
                        store::query_daily_series(conn, range, plugin)
                    });
                }
            }
        }
        while activate_rx.try_recv().is_ok() {
            open_main_tx();
        }
        for action in actions.try_iter() {
            match action {
                TrayAction::TogglePanel(anchor) => {
                    if let (Some(panel), Some(main_win)) =
                        (panel_weak.upgrade(), main_weak.upgrade())
                    {
                        // 显示前读取并写入界面，面板出现时即为最新读数。
                        if !state.lock().map(|st| st.visible).unwrap_or(false) {
                            let mut p = panel_ctrl_pump.borrow_mut();
                            p.state.set_scan(startup_done, &progress);
                            p.reload();
                            sync_panel(&panel, &mut panel_shown, &p);
                            // 额度区按当前时间排版，面板据此定高，须先于 toggle_panel 完成。
                            quota_ui_pump.panel_shown(anchor);
                        }
                        toggle_panel(&panel, &main_win, &state, anchor, &quota_control);
                    }
                }
                TrayAction::OpenMainWindow => open_main_tx(),
                TrayAction::RefreshNow => {
                    if let Err(error) = control.scan_now() {
                        eprintln!("请求立即刷新失败：{error}");
                    }
                    if let Err(error) = quota_control.refresh_all() {
                        eprintln!("请求刷新额度失败：{error}");
                    }
                }
                TrayAction::TogglePauseIngest => {
                    let result = if paused {
                        control.resume()
                    } else {
                        control.pause()
                    };
                    match result {
                        Ok(()) => {
                            paused = !paused;
                            if let Some(tray) = &tray {
                                tray.set_ingest_paused(paused);
                            }
                            panel_ctrl_pump.borrow_mut().state.set_paused(paused);
                        }
                        Err(error) => eprintln!("请求切换采集状态失败：{error}"),
                    }
                }
                TrayAction::SwitchProfile(id) => {
                    profiles_view.borrow_mut().switch_from_tray(id);
                }
                TrayAction::Quit => {
                    ctrl_pump.borrow_mut().flush_geometry();
                    request_quit();
                    return;
                }
            }
        }
        // 面板：扫描进度、后台查询结果与变更信号
        if let Some(panel_win) = panel_weak.upgrade() {
            let visible = state.lock().map(|st| st.visible).unwrap_or(false);
            let mut p = panel_ctrl_pump.borrow_mut();
            p.state.set_scan(startup_done, &progress);
            p.poll();
            if visible {
                p.on_signals(panel_signals_rx.try_iter(), jiff::Zoned::now().date());
                sync_panel(&panel_win, &mut panel_shown, &p);
                quota_ui_pump.sync();
                if !panel_timer.running() {
                    panel_timer.start(slint::TimerMode::Repeated, PANEL_TICK, run_ui_pump);
                }
            } else {
                // 面板显示前会重新读取，隐藏期间的变更信号丢弃。
                for _ in panel_signals_rx.try_iter() {}
                panel_timer.stop();
            }
        }
    };
    UI_PUMP.set(Some(Box::new(pump)));
    let result = slint::run_event_loop_until_quit();
    // 释放处理闭包持有的托盘与设置保存句柄，设置线程才能退出。
    drop(UI_PUMP.take());
    result?;
    main_ctrl.borrow_mut().flush_geometry();
    Ok(())
}

fn run(instance: SingleInstance) -> Result<(), Box<dyn Error>> {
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
    let logger = Arc::new(Logger::init(&data_dir)?);
    let result = (|| {
        let (settings, issue) = settings?;
        if let Some(issue) = issue {
            logger.write_line(&format!(
                "设置文件第 {} 行第 {} 列无效，使用默认设置",
                issue.line, issue.column
            ))?;
        }
        let builtin_dir = program_dir.join(resources::BUILTIN_DIR);
        resources::init(
            &builtin_dir.join("plugins"),
            &builtin_dir.join("prices.json"),
        )?;
        assemble(instance, &data_dir, &settings, &logger)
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
    instance: SingleInstance,
    data_dir: &Path,
    settings: &Settings,
    logger: &Arc<Logger>,
) -> Result<(), Box<dyn Error>> {
    let db_path = data_dir.join("pikatok.db");
    let env = plugin::Environment::current()?;
    let writer = store::spawn_writer(
        store::open(&db_path)?,
        pricing::make_pricer(Arc::new(load_builtin(data_dir).table)),
        jiff::tz::TimeZone::system(),
    )?;
    let mut bridge = None;
    let mut usage = None;
    let mut quota = None;
    let mut pricing_service = None;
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
        let quota_feed = QuotaFeed::new();
        let quota_view_feed = QuotaViewFeed::new();
        let mut panel_started = quota_feed.on_started();
        let mut view_started = quota_view_feed.on_started();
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
        if pricing.override_error.is_some() {
            logger.write_line("价格覆盖文件无效，使用内置价格表")?;
        }
        if pricing.update_error.is_some() {
            logger.write_line("价格更新文件无效，忽略该文件")?;
        }
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .select()?;
        let bridge_ref = bridge.insert(Bridge::new(
            store::open_read_only(&db_path)?,
            data_dir.join("settings.toml"),
            pricing.override_error,
            signals,
        )?);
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
        let quota = quota.insert(spawn_quota_service(QuotaServiceConfig {
            db_path: db_path.clone(),
            writer: sender.clone(),
            account_changes,
            plugins,
            env: env.clone(),
            settings: settings.clone(),
            io: QuotaIo::system(),
            on_started: Box::new(move |account_id| {
                panel_started(account_id);
                view_started(account_id);
            }),
        })?);
        usage_config.passive = Some(quota.control.clone());
        let usage = usage.insert(spawn_usage(usage_config)?);
        run_ui(
            UiContext {
                data_dir,
                db_path: &db_path,
                settings,
                bridge: bridge_ref,
                usage,
                quota,
                pricing: pricing_service,
                pricing_events_tx,
                pricing_events,
                plugin_confirmations,
                profile_confirmations,
                env: env.clone(),
                writer: ui_sender.clone(),
                writer_closed,
                quota_feed,
                quota_view_feed,
                logger: Arc::clone(logger),
            },
            instance,
            &mut activation,
        )
    })();
    let pricing_result = pricing_service.map(PricingService::stop).transpose();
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
    let bridge_result = bridge.map(Bridge::join).transpose();
    let mut result = result;
    for cleanup in [
        pricing_result.map(|_| ()).map_err(Into::into),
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
    let Some(instance) = app::platform::initialize() else {
        return ExitCode::SUCCESS;
    };
    match run(instance) {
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

    #[test]
    fn panel_state_initial_is_hidden_and_ready() {
        let state = PanelState::new();
        assert!(!state.visible);
        assert!(state.last_toggle.elapsed() >= TOGGLE_DEBOUNCE);
        assert!(state.last_focus_hide.is_none());
    }

    #[test]
    fn focus_hide_suppress_window_prevents_immediate_reopen() {
        let mut state = PanelState::new();
        state.visible = false;
        state.last_focus_hide = Some(Instant::now());
        assert!(
            state
                .last_focus_hide
                .is_some_and(|t| t.elapsed() < FOCUS_HIDE_SUPPRESS)
        );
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
        let dirty = apply_resized_event(&mut geo, false, 1680, 1120, 1.75, false, false);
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
        let dirty = apply_resized_event(&mut geo, true, 2100, 1400, 1.75, false, false);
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
        assert!(!apply_resized_event(
            &mut geo, true, 0, 0, 1.75, false, true
        ));
        assert!(!apply_moved_event(
            &mut geo, true, -32000, -32000, false, true
        ));
        assert_eq!(geo.width, 1200);
        assert_eq!(geo.height, 800);
        assert_eq!(geo.x, Some(120));
        assert_eq!(geo.y, Some(90));

        assert!(apply_resized_event(
            &mut geo, true, 1890, 1260, 1.75, false, false
        ));
        assert_eq!(geo.width, 1080);
        assert_eq!(geo.height, 720);

        assert!(apply_moved_event(&mut geo, true, 200, 150, false, false));
        assert_eq!(geo.x, Some(200));
        assert_eq!(geo.y, Some(150));

        assert!(apply_resized_event(
            &mut geo, true, 3360, 2100, 1.75, true, false
        ));
        assert!(geo.maximized);
        assert_eq!(geo.width, 1080);
        assert_eq!(geo.height, 720);
    }
}
