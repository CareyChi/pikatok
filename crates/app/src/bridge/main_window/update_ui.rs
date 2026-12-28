//! 标题栏版本号、New 标签、更新浮窗与更新卡片的数据接入（ui.md §4.1、§4.9）。
//!
//! 更新服务的状态回调在后台线程触发，属性写入经 `slint::invoke_from_event_loop` 回到事件循环。

use std::{
    cell::RefCell,
    io,
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, LogicalSize, PhysicalPosition, WindowPosition, WindowSize};

use super::ui::{MainWindow, Theme};
use super::{LogicalDimensions, WindowGeometry, effective_min_window_size};
use crate::update_check::UpdateAvailable;
#[cfg(windows)]
use crate::update_service::UpdateControl;
use crate::update_service::{
    HandoffCardStage, UpdateHandle, UpdateStage, UpdateState, current_version,
};
use crate::{platform, settings::WindowSettings};

const SHAPE_DURATION: Duration = Duration::from_millis(360);
const SHAPE_FRAME_INTERVAL: Duration = Duration::from_millis(16);
/// 下载进度刷新间隔（ui.md §4.9：每 50 ms 刷新）。
pub const PROGRESS_REFRESH_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(any(windows, test))]
const HANDOFF_CARD_DURATION: Duration = Duration::from_millis(600);

/// 更新卡片所处阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCardStage {
    /// 未处于更新卡片流程。
    None,
    /// 下载中。
    Downloading,
    /// 安装中。
    Installing,
    /// 重启中。
    Restarting,
    /// 下载失败。
    DownloadFailed,
    /// 安装失败。
    InstallFailed,
    /// 交接/重启失败。
    HandoffFailed,
}

impl UpdateCardStage {
    /// 转为 `.slint` 侧 `update_stage` 整数码。
    pub const fn to_slint_code(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Downloading => 1,
            Self::Installing => 2,
            Self::Restarting => 3,
            Self::DownloadFailed => 4,
            Self::InstallFailed => 5,
            Self::HandoffFailed => 6,
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(
            self,
            Self::Downloading | Self::Installing | Self::Restarting
        )
    }
}

/// 标题栏与更新卡片要显示的更新数据（ui.md §4.1、§4.9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitlebarUpdate {
    pub current_version: String,
    /// 有新版本时为其版本号；没有时为 `None`，标题栏显示版本号而不显示 New 标签。
    pub new_version: Option<String>,
    pub in_progress: bool,
    /// 更新卡片阶段。
    pub stage: UpdateCardStage,
    /// 发行页地址（Linux 点击“更新”时打开）。
    pub release_url: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    /// 格式化后的进度文字：“已下载 / 总大小”（如 `4.20 MB / 12.50 MB`，ui.md §4.9）；
    /// 总大小未知时只有已下载一项。
    pub bytes_text: String,
    /// 失败时的错误原因；非失败态为空串。
    pub error_message: String,
}

impl TitlebarUpdate {
    /// 进度条比例（0.0..=1.0）。
    pub fn progress_ratio(&self) -> f32 {
        match self.stage {
            UpdateCardStage::Downloading => {
                if self.total_bytes == 0 {
                    0.0
                } else {
                    (self.downloaded_bytes.min(self.total_bytes) as f64 / self.total_bytes as f64)
                        as f32
                }
            }
            UpdateCardStage::Installing | UpdateCardStage::Restarting => 1.0,
            _ => 0.0,
        }
    }
}

/// 按 1024 进制格式化字节大小，保留两位小数（ui.md §4.9：KB/MB/GB）。
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value < MIB {
        format!("{:.2} KB", value / KIB)
    } else if value < GIB {
        format!("{:.2} MB", value / MIB)
    } else {
        format!("{:.2} GB", value / GIB)
    }
}

fn format_progress_bytes(downloaded: u64, total: u64) -> String {
    if total > 0 {
        format!("{} / {}", format_bytes(downloaded), format_bytes(total))
    } else {
        format_bytes(downloaded)
    }
}

/// 把更新服务状态映射为标题栏与更新卡片数据（ui.md §4.1、§4.9）。
///
/// 检查失败不显示标签；下载、安装或交接失败时沿用最近一次发现的新版本，New 标签保留。
pub fn titlebar_update(state: &UpdateState, retained: Option<&UpdateAvailable>) -> TitlebarUpdate {
    let retained_url = retained.map(|available| available.release_url.clone());
    match state {
        UpdateState::Available(available) => TitlebarUpdate {
            current_version: current_version(),
            new_version: Some(available.version.clone()),
            in_progress: false,
            stage: UpdateCardStage::None,
            release_url: Some(available.release_url.clone()),
            downloaded_bytes: 0,
            total_bytes: 0,
            bytes_text: String::new(),
            error_message: String::new(),
        },
        UpdateState::Downloading { version, progress } => TitlebarUpdate {
            current_version: current_version(),
            new_version: Some(version.clone()),
            in_progress: true,
            stage: UpdateCardStage::Downloading,
            release_url: retained_url,
            downloaded_bytes: progress.downloaded,
            total_bytes: progress.total,
            bytes_text: format_progress_bytes(progress.downloaded, progress.total),
            error_message: String::new(),
        },
        UpdateState::Installing { version } => TitlebarUpdate {
            current_version: current_version(),
            new_version: Some(version.clone()),
            in_progress: true,
            stage: UpdateCardStage::Installing,
            release_url: retained_url,
            downloaded_bytes: 0,
            total_bytes: 0,
            bytes_text: String::new(),
            error_message: String::new(),
        },
        UpdateState::Restarting { version } => TitlebarUpdate {
            current_version: current_version(),
            new_version: Some(version.clone()),
            in_progress: true,
            stage: UpdateCardStage::Restarting,
            release_url: retained_url,
            downloaded_bytes: 0,
            total_bytes: 0,
            bytes_text: String::new(),
            error_message: String::new(),
        },
        UpdateState::Failed { stage, message } if *stage != UpdateStage::Check => {
            let card_stage = match stage {
                UpdateStage::Download => UpdateCardStage::DownloadFailed,
                UpdateStage::Install => UpdateCardStage::InstallFailed,
                UpdateStage::Handoff => UpdateCardStage::HandoffFailed,
                UpdateStage::Check => UpdateCardStage::None,
            };
            TitlebarUpdate {
                current_version: current_version(),
                new_version: retained.map(|available| available.version.clone()),
                in_progress: false,
                stage: card_stage,
                release_url: retained_url,
                downloaded_bytes: 0,
                total_bytes: 0,
                bytes_text: String::new(),
                error_message: message.clone(),
            }
        }
        UpdateState::Idle
        | UpdateState::Checking
        | UpdateState::UpToDate { .. }
        | UpdateState::Failed { .. } => TitlebarUpdate {
            current_version: current_version(),
            new_version: None,
            in_progress: false,
            stage: UpdateCardStage::None,
            release_url: None,
            downloaded_bytes: 0,
            total_bytes: 0,
            bytes_text: String::new(),
            error_message: String::new(),
        },
    }
}

/// 点击“更新”按钮后的动作决策（区分 Windows 自动更新与 Linux 打开发行页）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateClickAction {
    /// Windows：开始应用内下载与安装。
    StartSelfUpdate,
    /// Linux：在浏览器中打开发行页（ui.md §4.9）。
    OpenReleasePage(String),
    /// 已在更新中或无可用更新时忽略。
    Ignore,
}

pub fn update_click_action(
    allow_self_update: bool,
    state: &UpdateState,
    available: Option<&UpdateAvailable>,
) -> UpdateClickAction {
    if state.is_updating() {
        return UpdateClickAction::Ignore;
    }
    let Some(available) = available else {
        return UpdateClickAction::Ignore;
    };
    if allow_self_update {
        UpdateClickAction::StartSelfUpdate
    } else if available.release_url.starts_with("https://") {
        UpdateClickAction::OpenReleasePage(available.release_url.clone())
    } else {
        UpdateClickAction::Ignore
    }
}

/// 用系统默认浏览器打开发行页链接（仅允许 `https://`）。
pub fn open_release_page(url: &str) -> io::Result<()> {
    if !url.starts_with("https://") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "仅允许打开 HTTPS 发行页地址",
        ));
    }
    let program = if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    Command::new(program).arg(url).spawn()?;
    Ok(())
}

type GeometrySource = Box<dyn Fn(&MainWindow) -> WindowSettings>;

#[derive(Default)]
struct CardAnimator {
    handoff: bool,
    restoring: bool,
    #[cfg(any(windows, test))]
    expand_after: Option<Instant>,
    #[cfg(windows)]
    handoff_restored: Option<Box<dyn FnOnce()>>,
    timer: slint::Timer,
}

thread_local! {
    static CARD_ANIMATOR: RefCell<CardAnimator> = RefCell::default();
    static GEOMETRY_SOURCE: RefCell<Option<GeometrySource>> = const { RefCell::new(None) };
    #[cfg(windows)]
    static MOVE_CONTROL: RefCell<Option<UpdateControl>> = const { RefCell::new(None) };
}

/// Slint 拖动回调以及原生拖动消息均检查此门闩；实际后台状态优先于异步呈现。
pub fn window_drag_allowed(window: &MainWindow) -> bool {
    let stage = window.get_update_stage();
    let locked = window.get_update_card_mode()
        && (stage == UpdateCardStage::Installing.to_slint_code()
            || stage == UpdateCardStage::Restarting.to_slint_code());
    #[cfg(windows)]
    {
        !locked
            && MOVE_CONTROL.with_borrow(|control| {
                control
                    .as_ref()
                    .is_none_or(UpdateControl::allows_window_drag)
            })
    }
    #[cfg(not(windows))]
    {
        !locked
    }
}

pub fn set_geometry_source(
    window: &MainWindow,
    update: &UpdateHandle,
    capture: impl Fn(&MainWindow) -> WindowSettings + 'static,
) {
    GEOMETRY_SOURCE.with(|source| *source.borrow_mut() = Some(Box::new(capture)));

    #[cfg(target_os = "windows")]
    {
        let weak = window.as_weak();
        let control = update.control();
        MOVE_CONTROL.set(Some(control.clone()));
        let drag_window = weak.clone();
        platform::on_update_window_move_allowed(move || {
            drag_window
                .upgrade()
                .is_none_or(|window| window_drag_allowed(&window))
        });

        let handoff_window = Mutex::new(weak.clone());
        control.set_handoff_geometry_source(move || {
            let (reply, answer) = crossbeam_channel::bounded(1);
            let weak = handoff_window
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            slint::invoke_from_event_loop(move || {
                let geometry = weak.upgrade().map(|window| capture_geometry(&window));
                let _ = reply.send(geometry);
            })
            .map_err(|error| error.to_string())?;
            // 更新线程不占用设置文件锁等待 UI；超时不能拿旧几何继续交接。
            answer
                .recv_timeout(Duration::from_secs(30))
                .map_err(|error| error.to_string())?
                .ok_or_else(|| "更新窗口已关闭".into())
        });

        platform::on_update_window_move_finished(move || {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let geometry = capture_geometry(&window);
            if control.state().is_updating()
                && let Err(error) = control.update_window_geometry(geometry)
            {
                eprintln!("发送更新窗口几何失败：{error}");
            }
        });
    }
    #[cfg(target_os = "linux")]
    let _ = (window, update);
}

fn capture_geometry(window: &MainWindow) -> WindowSettings {
    GEOMETRY_SOURCE
        .with_borrow(|source| source.as_ref().expect("主窗口已注册几何读取")(window))
}

#[cfg(windows)]
fn after(window: &MainWindow, delay: Duration, action: impl Fn(&MainWindow) + 'static) {
    let weak = window.as_weak();
    CARD_ANIMATOR.with_borrow(|state| {
        state
            .timer
            .start(slint::TimerMode::SingleShot, delay, move || {
                if let Some(window) = weak.upgrade() {
                    action(&window);
                }
            });
    });
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct WindowShape {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
}

impl WindowShape {
    fn full(window: &MainWindow) -> Self {
        let w = window.window();
        let size = w.size().to_logical(w.scale_factor());
        Self {
            x: 0.0,
            y: 0.0,
            width: size.width,
            height: size.height,
            radius: if window.get_compositor_frame() {
                8.0
            } else {
                0.0
            },
        }
    }

    fn card(self) -> Self {
        Self {
            x: (self.width - 380.0) / 2.0,
            y: (self.height - 160.0) / 2.0,
            width: 380.0,
            height: 160.0,
            radius: 24.0,
        }
    }

    fn current(window: &MainWindow) -> Self {
        Self {
            x: window.get_update_shape_x(),
            y: window.get_update_shape_y(),
            width: window.get_update_shape_width(),
            height: window.get_update_shape_height(),
            radius: window.get_update_shape_radius(),
        }
    }

    fn interpolate(self, end: Self, t: f32) -> Self {
        let eased = if t < 0.5 {
            4.0 * t * t * t
        } else {
            1.0 - 4.0 * (1.0 - t).powi(3)
        };
        let lerp = |start, end| start + (end - start) * eased;
        Self {
            x: lerp(self.x, end.x),
            y: lerp(self.y, end.y),
            width: lerp(self.width, end.width),
            height: lerp(self.height, end.height),
            radius: lerp(self.radius, end.radius),
        }
    }

    fn update_properties(self, window: &MainWindow) {
        window.set_update_shape_x(self.x);
        window.set_update_shape_y(self.y);
        window.set_update_shape_width(self.width);
        window.set_update_shape_height(self.height);
        window.set_update_shape_radius(self.radius);
    }

    fn apply(self, window: &MainWindow) -> io::Result<()> {
        self.update_properties(window);
        platform::set_window_region(
            window.window(),
            self.x,
            self.y,
            self.width,
            self.height,
            self.radius,
        )
    }
}

// 工作区与 Win32 窗口外框均使用桌面物理坐标，左侧、上方副屏的坐标可以是负数。
#[cfg(any(windows, test))]
fn inside_work_area(
    rect: platform::PhysicalRect,
    work: platform::PhysicalRect,
) -> platform::PhysicalRect {
    let width = rect.width.min(work.width);
    let height = rect.height.min(work.height);
    platform::PhysicalRect {
        x: rect.x.clamp(work.x, work.right() - width),
        y: rect.y.clamp(work.y, work.bottom() - height),
        width,
        height,
    }
}

#[cfg(windows)]
fn expansion_work_area(window: &MainWindow) -> Option<platform::PhysicalRect> {
    use slint::winit_030::{WinitWindowAccessor, winit::dpi};
    window
        .window()
        .with_winit_window(|native| {
            if native.is_maximized() {
                return None;
            }
            let client = native.inner_position().ok()?;
            let inner = native.inner_size();
            let work = platform::windows::query_monitor_work_area(platform::PhysicalRect {
                x: client.x,
                y: client.y,
                width: inner.width as i32,
                height: inner.height as i32,
            })?;
            let outer = native.outer_size();
            if outer.width > work.width as u32 || outer.height > work.height as u32 {
                // 保留窗口边框所占的物理像素。只有原尺寸放不下时才缩小客户区。
                let available = dpi::PhysicalSize::new(
                    (work.width as u32)
                        .saturating_sub(outer.width.saturating_sub(inner.width))
                        .max(1),
                    (work.height as u32)
                        .saturating_sub(outer.height.saturating_sub(inner.height))
                        .max(1),
                );
                let logical = super::work_area_logical_size(
                    available.width as i32,
                    available.height as i32,
                    native.scale_factor() as f32,
                );
                let min = effective_min_window_size(logical);
                window.set_window_min_width(min.width as f32);
                window.set_window_min_height(min.height as f32);
                native.set_min_inner_size(Some(dpi::LogicalSize::new(min.width, min.height)));
                let _ = native.request_inner_size(dpi::PhysicalSize::new(
                    inner.width.min(available.width),
                    inner.height.min(available.height),
                ));
            }
            Some(work)
        })
        .flatten()
}

#[cfg(not(windows))]
fn expansion_work_area(_window: &MainWindow) -> Option<platform::PhysicalRect> {
    None
}

fn keep_expansion_visible(
    window: &MainWindow,
    shape: WindowShape,
    work: Option<platform::PhysicalRect>,
    final_frame: bool,
) {
    #[cfg(windows)]
    if let Some(work) = work {
        use slint::winit_030::{WinitWindowAccessor, winit::dpi};
        window.window().with_winit_window(|native| {
            let Ok(outer) = native.outer_position() else {
                return;
            };
            let rect = if final_frame {
                let size = native.outer_size();
                platform::PhysicalRect {
                    x: outer.x,
                    y: outer.y,
                    width: size.width as i32,
                    height: size.height as i32,
                }
            } else {
                let Ok(client) = native.inner_position() else {
                    return;
                };
                let scale = native.scale_factor() as f32;
                let px = |v: f32| (v * scale).round() as i32;
                platform::PhysicalRect {
                    x: client.x + px(shape.x),
                    y: client.y + px(shape.y),
                    width: px(shape.x + shape.width) - px(shape.x),
                    height: px(shape.y + shape.height) - px(shape.y),
                }
            };
            let fit = inside_work_area(rect, work);
            if fit.x != rect.x || fit.y != rect.y {
                native.set_outer_position(dpi::PhysicalPosition::new(
                    outer.x + (fit.x - rect.x),
                    outer.y + (fit.y - rect.y),
                ));
            }
        });
    }
    #[cfg(not(windows))]
    let _ = (window, shape, work, final_frame);
}

fn animate_shape(
    window: &MainWindow,
    start: WindowShape,
    end: WindowShape,
    restoring: bool,
    work: Option<platform::PhysicalRect>,
) {
    let weak = window.as_weak();
    let started = Instant::now();
    CARD_ANIMATOR.with_borrow(|state| {
        state.timer.start(
            slint::TimerMode::Repeated,
            SHAPE_FRAME_INTERVAL,
            move || {
                let Some(window) = weak.upgrade() else {
                    CARD_ANIMATOR.with_borrow(|state| state.timer.stop());
                    return;
                };
                let elapsed = started.elapsed();
                let t = (elapsed.as_secs_f32() / SHAPE_DURATION.as_secs_f32()).min(1.0);
                let shape = start.interpolate(end, t);
                keep_expansion_visible(&window, shape, work, t == 1.0);
                if let Err(error) = shape.apply(&window) {
                    eprintln!("设置更新窗口裁剪区域失败：{error}");
                }
                if !restoring && t >= 0.5 && !window.get_update_card_visible() {
                    window.set_update_card_visible(true);
                }
                if t == 1.0 {
                    CARD_ANIMATOR.with_borrow(|state| state.timer.stop());
                    if restoring {
                        finish_restore(&window);
                    }
                }
            },
        );
    });
}

fn enter_card(window: &MainWindow) {
    if window.get_update_card_mode() {
        return;
    }
    if let Err(error) = platform::disable_window_transitions(window.window(), true) {
        eprintln!("禁用更新窗口过渡动画失败：{error}");
    }
    platform::lock_main_window_resize(true);
    window.set_update_card_mode(true);
    window.invoke_focus_shortcuts();
    window.set_update_shape_active(true);
    let full = WindowShape::full(window);
    let card = full.card();
    if let Err(error) = platform::set_window_chrome(
        window.window(),
        false,
        window.global::<Theme>().get_window_border(),
    ) {
        eprintln!("关闭更新窗口系统边框失败：{error}");
    }
    if let Err(error) = full.apply(window) {
        eprintln!("设置更新窗口裁剪区域失败：{error}");
    }
    window.set_update_content_fading(true);
    if window.global::<Theme>().get_reduce_motion() {
        if let Err(error) = card.apply(window) {
            eprintln!("设置更新窗口裁剪区域失败：{error}");
        }
        window.set_update_card_visible(true);
    } else {
        animate_shape(window, full, card, false, None);
    }
}

fn finish_restore(window: &MainWindow) {
    let handoff = CARD_ANIMATOR.with_borrow_mut(|state| {
        state.restoring = false;
        std::mem::take(&mut state.handoff)
    });
    if handoff {
        window.set_update_in_progress(false);
        window.set_update_has_new_version(false);
    }
    // 仍由卡片持有边框时先卸下裁剪，避免清除窗口区域时触发默认激活边框。
    if let Err(error) = platform::clear_window_region(window.window()) {
        eprintln!("清除更新窗口裁剪区域失败：{error}");
    }
    if let Err(error) = platform::set_window_chrome(
        window.window(),
        true,
        window.global::<Theme>().get_window_border(),
    ) {
        eprintln!("恢复更新窗口系统边框失败：{error}");
    }
    window.set_update_shape_active(false);
    if let Err(error) = platform::disable_window_transitions(window.window(), false) {
        eprintln!("恢复更新窗口过渡动画失败：{error}");
    }
    platform::lock_main_window_resize(false);
    window.set_update_stage(UpdateCardStage::None.to_slint_code());
    window.set_update_card_mode(false);
    // 卡片模式下原生 Moved/Resized 事件不保存几何，展开完再同步最终外框。
    GEOMETRY_SOURCE.with_borrow(|source| {
        if let Some(capture) = source {
            capture(window);
        }
    });
    window.invoke_focus_shortcuts();
    #[cfg(windows)]
    if let Some(restored) = CARD_ANIMATOR.with_borrow_mut(|state| state.handoff_restored.take()) {
        restored();
    }
}

fn restore_content(window: &MainWindow) {
    if !window.get_update_card_mode() {
        return;
    }
    let already_restoring = CARD_ANIMATOR.with_borrow_mut(|state| {
        if state.restoring {
            return true;
        }
        state.timer.stop();
        state.restoring = true;
        false
    });
    if already_restoring {
        return;
    }

    let work = expansion_work_area(window);
    window.set_update_card_visible(false);
    window.set_update_content_fading(false);
    if window.global::<Theme>().get_reduce_motion() {
        keep_expansion_visible(window, WindowShape::full(window), work, true);
        finish_restore(window);
    } else {
        animate_shape(
            window,
            WindowShape::current(window),
            WindowShape::full(window),
            true,
            work,
        );
    }
}

fn apply(window: &MainWindow, data: &TitlebarUpdate) {
    window.set_update_current_version(data.current_version.clone().into());
    window.set_update_has_new_version(data.new_version.is_some());
    window.set_update_new_version(data.new_version.clone().unwrap_or_default().into());
    window.set_update_in_progress(data.in_progress);
    window.set_update_stage(data.stage.to_slint_code());
    window.set_update_progress(data.progress_ratio());
    window.set_update_bytes_text(data.bytes_text.clone().into());
    window.set_update_error_message(data.error_message.clone().into());
}

/// 节流状态：下载进行中每 50 ms 刷新一次界面，阶段变化或下载满格立即刷新（ui.md §4.9）。
struct ProgressThrottle {
    last_emit: Option<Instant>,
    was_downloading: bool,
}

impl ProgressThrottle {
    const fn new() -> Self {
        Self {
            last_emit: None,
            was_downloading: false,
        }
    }

    fn should_emit(&mut self, state: &UpdateState, now: Instant) -> bool {
        match state {
            UpdateState::Downloading { progress, .. } => {
                let finished = progress.total > 0 && progress.downloaded >= progress.total;
                if !self.was_downloading || finished {
                    self.was_downloading = true;
                    self.last_emit = Some(now);
                    return true;
                }
                if self
                    .last_emit
                    .is_none_or(|prev| now.duration_since(prev) >= PROGRESS_REFRESH_INTERVAL)
                {
                    self.last_emit = Some(now);
                    true
                } else {
                    false
                }
            }
            _ => {
                self.was_downloading = false;
                self.last_emit = None;
                true
            }
        }
    }
}

/// 按设置直接打开窗口，同时准备首次显示的更新卡片。
pub fn prepare_handoff(
    window: &MainWindow,
    settings: &WindowSettings,
    version: &str,
    card_stage: HandoffCardStage,
) -> (WindowGeometry, LogicalDimensions) {
    let mut geometry = WindowGeometry::from_settings(settings);
    // 旧窗口可能已用较小工作区的最小尺寸，交接时保留其实际逻辑宽高。
    geometry.width = settings.width.unwrap_or(geometry.width);
    geometry.height = settings.height.unwrap_or(geometry.height);
    let min_size = effective_min_window_size(Some(LogicalDimensions {
        width: geometry.width,
        height: geometry.height,
    }));
    window.set_window_min_width(min_size.width as f32);
    window.set_window_min_height(min_size.height as f32);
    if let Some((x, y)) = geometry.x.zip(geometry.y) {
        window
            .window()
            .set_position(WindowPosition::Physical(PhysicalPosition::new(x, y)));
    }
    window
        .window()
        .set_size(WindowSize::Logical(LogicalSize::new(
            geometry.width as f32,
            geometry.height as f32,
        )));
    window.window().set_maximized(geometry.maximized);
    window.set_is_maximized(geometry.maximized);

    CARD_ANIMATOR.with_borrow_mut(|state| state.handoff = true);
    platform::lock_main_window_resize(true);
    window.set_update_card_mode(true);
    window.set_update_content_fading(true);
    window.set_update_card_visible(true);
    window.set_update_shape_active(true);
    WindowShape::full(window).card().update_properties(window);
    let initial_state = match card_stage {
        HandoffCardStage::Installing => UpdateState::Installing {
            version: version.to_owned(),
        },
        HandoffCardStage::Restarting => UpdateState::Restarting {
            version: version.to_owned(),
        },
    };
    apply(window, &titlebar_update(&initial_state, None));
    (geometry, min_size)
}

/// 原生窗口已按保存的几何建好，此时用实际客户区尺寸设置首帧区域。
#[cfg(windows)]
pub fn apply_handoff_region(window: &MainWindow) -> io::Result<()> {
    platform::disable_window_transitions(window.window(), true)?;
    platform::set_window_chrome(
        window.window(),
        false,
        window.global::<Theme>().get_window_border(),
    )?;
    use slint::winit_030::WinitWindowAccessor;

    let w = window.window();
    let size = w
        .with_winit_window(|native| {
            native
                .inner_size()
                .to_logical::<f32>(w.scale_factor().into())
        })
        .ok_or_else(|| io::Error::other("原生窗口尚未创建"))?;
    WindowShape {
        width: size.width,
        height: size.height,
        ..WindowShape::full(window)
    }
    .card()
    .apply(window)
}

/// 安装卡片首帧已呈现且已通知旧进程就绪，此时才启动重启标题过渡与展示计时。
#[cfg(any(windows, test))]
pub fn show_handoff_restarting(window: &MainWindow) {
    window.set_update_stage(UpdateCardStage::Restarting.to_slint_code());
    CARD_ANIMATOR
        .with_borrow_mut(|state| state.expand_after = Some(Instant::now() + HANDOFF_CARD_DURATION));
}

/// 重启阶段至少展示 600 ms，且交接必须先完成。
#[cfg(windows)]
pub fn finish_handoff(window: &MainWindow, restored: impl FnOnce() + 'static) {
    let expand_after = CARD_ANIMATOR.with_borrow_mut(|state| {
        state.handoff_restored = Some(Box::new(restored));
        state.expand_after.take().expect("交接窗口已切入重启阶段")
    });
    let remaining = expand_after.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        restore_content(window);
    } else {
        after(window, remaining, restore_content);
    }
}

/// 把更新服务接到主窗口：写入当前状态、绑定更新交互回调并订阅后续变化（ui.md §4.1、§4.9）。
pub fn attach(window: &MainWindow, update: &UpdateHandle) {
    let control = update.control();
    apply(
        window,
        &titlebar_update(&control.state(), control.available().as_ref()),
    );

    // 点击“更新”按钮：Windows 进入更新卡片并启动更新；Linux 打开发行页（ui.md §4.9）。
    {
        let control = control.clone();
        let weak = window.as_weak();
        window.on_update_requested(move || {
            let action = update_click_action(
                cfg!(windows),
                &control.state(),
                control.available().as_ref(),
            );
            match action {
                UpdateClickAction::StartSelfUpdate => {
                    // 下载状态由后台确认；入队并不意味着候选仍适用于最新设置。
                    if let Some(window) = weak.upgrade()
                        && !window.get_update_card_mode()
                        && let Err(error) =
                            control.start_update_with_geometry(capture_geometry(&window))
                        && !matches!(error, crate::update_service::UpdateServiceError::Busy)
                    {
                        crate::logging::log_update_opt(
                            control.logger().as_deref(),
                            &format!("启动软件更新失败：{error}"),
                        );
                    }
                }
                UpdateClickAction::OpenReleasePage(url) => {
                    if let Err(error) = open_release_page(&url) {
                        crate::logging::log_update_opt(
                            control.logger().as_deref(),
                            &format!("打开发行页失败：{error}"),
                        );
                    }
                }
                UpdateClickAction::Ignore => {}
            }
        });
    }

    // 下载中点击“取消”。
    {
        let control = control.clone();
        window.on_update_cancel_requested(move || {
            control.cancel();
        });
    }

    let weak = window.as_weak();
    let throttle = Mutex::new(ProgressThrottle::new());
    update.on_change(Box::new(move |state| {
        let should_emit = throttle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .should_emit(&state, Instant::now());
        if !should_emit {
            return;
        }
        let control = control.clone();
        let weak = weak.clone();
        // 回调在后台线程触发，属性写入须回到事件循环；事件循环已结束时只丢弃这一次更新。
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                if CARD_ANIMATOR.with_borrow(|state| state.handoff) {
                    return;
                }
                let data = titlebar_update(&state, control.available().as_ref());
                if window.get_update_card_mode() && !data.stage.is_active() {
                    // 淡出时沿用卡片最后一帧的阶段，失败消息随主内容显示。
                    window.set_update_in_progress(false);
                    window.set_update_has_new_version(data.new_version.is_some());
                    window.set_update_error_message(data.error_message.into());
                    restore_content(&window);
                } else {
                    apply(&window, &data);
                    if data.stage.is_active() {
                        enter_card(&window);
                    }
                }
            }
        });
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        settings::UpdateChannel,
        update_check::{UpdateAsset, download::Progress},
    };

    #[test]
    fn expanded_frame_stays_on_the_card_monitor_without_covering_the_taskbar() {
        use platform::PhysicalRect;
        let work = PhysicalRect {
            x: -1920,
            y: -880,
            width: 1920,
            height: 840,
        };
        for (x, y, expected) in [
            (-2260, -1190, (-1920, -880)),
            (-700, -570, (-1085, -772)),
            (-1800, -820, (-1800, -820)),
        ] {
            let fit = inside_work_area(
                PhysicalRect {
                    x,
                    y,
                    width: 1085,
                    height: 732,
                },
                work,
            );
            assert_eq!((fit.x, fit.y), expected);
            assert_eq!((fit.width, fit.height), (1085, 732));
        }
        let oversized = PhysicalRect {
            x: -2100,
            y: -1030,
            width: 2304,
            height: 1464,
        };
        assert_eq!(inside_work_area(oversized, work), work);
    }

    fn available(version: &str) -> UpdateAvailable {
        UpdateAvailable {
            version: version.into(),
            tag: format!("v{version}"),
            channel: UpdateChannel::Release,
            release_url: format!("https://example.com/releases/tag/v{version}"),
            asset: Some(UpdateAsset {
                name: format!("pikatok-{version}-windows-x64.zip"),
                download_url: format!("https://example.com/download/v{version}.zip"),
                size: 1000,
                sha256: "a".repeat(64),
            }),
        }
    }

    #[test]
    fn states_without_a_new_version_show_only_the_current_version() {
        for state in [
            UpdateState::Idle,
            UpdateState::Checking,
            UpdateState::UpToDate {
                checked_at: jiff::Timestamp::now(),
                no_release: false,
            },
        ] {
            let data = titlebar_update(&state, None);
            assert_eq!(data.current_version, current_version());
            assert_eq!(data.new_version, None);
            assert!(!data.in_progress);
            assert_eq!(data.stage, UpdateCardStage::None);
            assert!(data.bytes_text.is_empty());
            assert!(data.error_message.is_empty());
        }
    }

    #[test]
    fn available_and_updating_states_carry_the_new_version_and_progress() {
        let found = available("0.2.0");
        let data = titlebar_update(&UpdateState::Available(found.clone()), Some(&found));
        assert_eq!(data.new_version.as_deref(), Some("0.2.0"));
        assert!(!data.in_progress);
        assert_eq!(data.stage, UpdateCardStage::None);
        assert_eq!(
            data.release_url.as_deref(),
            Some("https://example.com/releases/tag/v0.2.0")
        );

        let data = titlebar_update(
            &UpdateState::Downloading {
                version: "0.2.0".into(),
                progress: Progress {
                    downloaded: 512 * 1024,
                    total: 2 * 1024 * 1024,
                },
            },
            Some(&found),
        );
        assert_eq!(data.new_version.as_deref(), Some("0.2.0"));
        assert!(data.in_progress);
        assert_eq!(data.stage, UpdateCardStage::Downloading);
        assert!((data.progress_ratio() - 0.25).abs() < 1e-6);
        assert_eq!(data.bytes_text, "512.00 KB / 2.00 MB");

        let installing = titlebar_update(
            &UpdateState::Installing {
                version: "0.2.0".into(),
            },
            Some(&found),
        );
        assert_eq!(installing.new_version.as_deref(), Some("0.2.0"));
        assert!(installing.in_progress);
        assert_eq!(installing.stage, UpdateCardStage::Installing);
        assert_eq!(installing.progress_ratio(), 1.0);

        let restarting = titlebar_update(
            &UpdateState::Restarting {
                version: "0.2.0".into(),
            },
            Some(&found),
        );
        assert_eq!(restarting.new_version.as_deref(), Some("0.2.0"));
        assert!(restarting.in_progress);
        assert_eq!(restarting.stage, UpdateCardStage::Restarting);
        assert_eq!(restarting.progress_ratio(), 1.0);
    }

    #[test]
    fn failed_check_hides_the_badge_and_failed_update_keeps_it_with_stage_and_reason() {
        let found = available("0.2.0");

        let data = titlebar_update(
            &UpdateState::Failed {
                stage: UpdateStage::Check,
                message: "网络请求失败".into(),
            },
            Some(&found),
        );
        assert_eq!(data.new_version, None);
        assert!(!data.in_progress);
        assert_eq!(data.stage, UpdateCardStage::None);
        assert!(data.error_message.is_empty());

        for (stage, expected_card) in [
            (UpdateStage::Download, UpdateCardStage::DownloadFailed),
            (UpdateStage::Install, UpdateCardStage::InstallFailed),
            (UpdateStage::Handoff, UpdateCardStage::HandoffFailed),
        ] {
            let data = titlebar_update(
                &UpdateState::Failed {
                    stage,
                    message: "更新包校验失败".into(),
                },
                Some(&found),
            );
            assert_eq!(data.new_version.as_deref(), Some("0.2.0"));
            assert!(!data.in_progress);
            assert_eq!(data.stage, expected_card);
            assert_eq!(data.error_message, "更新包校验失败");
        }
    }

    #[test]
    fn format_bytes_uses_1024_base_with_two_decimals() {
        assert_eq!(format_bytes(0), "0.00 KB");
        assert_eq!(format_bytes(512), "0.50 KB");
        assert_eq!(format_bytes(1024), "1.00 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.00 MB");
        assert_eq!(format_bytes(1536 * 1024), "1.50 MB");
        assert_eq!(format_bytes(1024 * 1024 * 1024), "1.00 GB");
    }

    #[test]
    fn update_click_action_handles_windows_linux_and_busy_states() {
        let found = available("0.2.0");
        let avail_state = UpdateState::Available(found.clone());

        assert_eq!(
            update_click_action(true, &avail_state, Some(&found)),
            UpdateClickAction::StartSelfUpdate
        );
        assert_eq!(
            update_click_action(false, &avail_state, Some(&found)),
            UpdateClickAction::OpenReleasePage("https://example.com/releases/tag/v0.2.0".into())
        );
        // 更新中再次点击忽略
        let downloading = UpdateState::Downloading {
            version: "0.2.0".into(),
            progress: Progress {
                downloaded: 100,
                total: 1000,
            },
        };
        assert_eq!(
            update_click_action(true, &downloading, Some(&found)),
            UpdateClickAction::Ignore
        );
        assert_eq!(
            update_click_action(false, &downloading, Some(&found)),
            UpdateClickAction::Ignore
        );
        // 无可用更新时忽略
        assert_eq!(
            update_click_action(true, &UpdateState::Idle, None),
            UpdateClickAction::Ignore
        );
    }

    #[test]
    fn shape_interpolation_preserves_endpoints_and_moves_toward_center() {
        for radius in [0.0, 8.0] {
            let full = WindowShape {
                x: 0.0,
                y: 0.0,
                width: 900.0,
                height: 600.0,
                radius,
            };
            let card = WindowShape {
                x: 260.0,
                y: 220.0,
                width: 380.0,
                height: 160.0,
                radius: 24.0,
            };
            assert_eq!(full.card(), card);
            assert_eq!(full.interpolate(card, 0.0), full);
            assert_eq!(full.interpolate(card, 1.0), card);
            let middle = full.interpolate(card, 0.5);
            assert_eq!(middle.x, 130.0);
            assert_eq!(middle.y, 110.0);
            assert_eq!(middle.width, 640.0);
            assert_eq!(middle.height, 380.0);
            assert_eq!(middle.radius, (radius + 24.0) / 2.0);
            let before = full.interpolate(card, 0.25);
            let after = full.interpolate(card, 0.75);
            assert!(before.x < middle.x && middle.x < after.x);
            assert!(before.width > middle.width && middle.width > after.width);
            assert!(before.radius < middle.radius && middle.radius < after.radius);
            assert_eq!(card.interpolate(full, 0.5), middle);
        }
    }

    #[test]
    fn handoff_restores_saved_geometry_and_maximized_state() {
        use std::{cell::Cell, rc::Rc};

        use slint::platform::{
            Platform, PlatformError, Renderer, WindowAdapter, WindowEvent,
            software_renderer::{RepaintBufferType, SoftwareRenderer},
        };

        struct TestWindow {
            window: slint::Window,
            renderer: SoftwareRenderer,
            position: Cell<PhysicalPosition>,
            size: Cell<slint::PhysicalSize>,
        }

        impl WindowAdapter for TestWindow {
            fn window(&self) -> &slint::Window {
                &self.window
            }

            fn renderer(&self) -> &dyn Renderer {
                &self.renderer
            }

            fn position(&self) -> Option<PhysicalPosition> {
                Some(self.position.get())
            }

            fn set_position(&self, position: WindowPosition) {
                self.position
                    .set(position.to_physical(self.window.scale_factor()));
            }

            fn size(&self) -> slint::PhysicalSize {
                self.size.get()
            }

            fn set_size(&self, size: WindowSize) {
                let scale = self.window.scale_factor();
                self.size.set(size.to_physical(scale));
                self.window.dispatch_event(WindowEvent::Resized {
                    size: size.to_logical(scale),
                });
            }
        }

        struct Offscreen(Rc<TestWindow>);

        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }
        }

        let adapter = Rc::new_cyclic(|weak: &std::rc::Weak<TestWindow>| TestWindow {
            window: slint::Window::new(weak.clone()),
            renderer: SoftwareRenderer::new_with_repaint_buffer_type(RepaintBufferType::NewBuffer),
            position: Cell::default(),
            size: Cell::default(),
        });
        slint::platform::set_platform(Box::new(Offscreen(adapter))).unwrap();
        let window = MainWindow::new().unwrap();
        window
            .window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.5 });
        let settings = WindowSettings {
            x: Some(-1200),
            y: Some(40),
            width: Some(910),
            height: Some(480),
            maximized: true,
        };

        let (geometry, _) =
            prepare_handoff(&window, &settings, "0.2.0", HandoffCardStage::Installing);
        assert_eq!(geometry.to_settings(), settings);
        let expected_position = PhysicalPosition::new(-1200, 40);
        let expected_size = slint::PhysicalSize::new(1365, 720);
        assert_eq!(window.window().position(), expected_position);
        assert_eq!(window.window().size(), expected_size);
        assert!(window.window().is_maximized());
        assert!(window.get_update_card_mode());
        assert!(window.get_update_card_visible());
        assert!(window.get_update_content_fading());
        assert!(window.get_update_shape_active());
        assert_eq!(
            WindowShape::current(&window),
            WindowShape::full(&window).card()
        );
        assert_eq!(
            window.get_update_stage(),
            UpdateCardStage::Installing.to_slint_code()
        );
        assert!(window.get_update_in_progress());
        assert_eq!(window.get_update_progress(), 1.0);
        assert!(!window_drag_allowed(&window));
        assert_eq!(window.get_update_new_version().as_str(), "0.2.0");
        assert!(CARD_ANIMATOR.with_borrow(|state| state.expand_after.is_none()));

        let ready = Instant::now();
        show_handoff_restarting(&window);
        let switched = Instant::now();
        let hold = Duration::from_millis(600);
        let deadline = CARD_ANIMATOR.with_borrow(|state| state.expand_after.unwrap());
        assert!((ready + hold..=switched + hold).contains(&deadline));
        assert_eq!(
            window.get_update_stage(),
            UpdateCardStage::Restarting.to_slint_code()
        );
        assert!(window.get_update_in_progress());
        assert_eq!(window.get_update_progress(), 1.0);

        window.global::<Theme>().set_reduce_motion(true);
        restore_content(&window);
        assert_eq!(window.window().position(), expected_position);
        assert_eq!(window.window().size(), expected_size);
        assert!(window.window().is_maximized());
        assert!(!window.get_update_card_mode());
        assert!(!window.get_update_card_visible());
        assert!(!window.get_update_content_fading());
        assert!(!window.get_update_shape_active());
        assert!(window_drag_allowed(&window));

        // 老版本已呈现重启首帧，不能在接管时倒退到安装阶段。
        prepare_handoff(&window, &settings, "0.2.0", HandoffCardStage::Restarting);
        assert_eq!(
            window.get_update_stage(),
            UpdateCardStage::Restarting.to_slint_code()
        );
        assert_eq!(window.get_update_progress(), 1.0);
        assert!(!window_drag_allowed(&window));
        show_handoff_restarting(&window);
        assert_eq!(
            window.get_update_stage(),
            UpdateCardStage::Restarting.to_slint_code()
        );
        restore_content(&window);

        // 普通下载以及失败恢复可拖；禁止安装、重启两个阶段。
        window.set_update_card_mode(true);
        for (stage, allowed) in [
            (UpdateCardStage::Downloading, true),
            (UpdateCardStage::Installing, false),
            (UpdateCardStage::Restarting, false),
            (UpdateCardStage::DownloadFailed, true),
            (UpdateCardStage::InstallFailed, true),
            (UpdateCardStage::HandoffFailed, true),
        ] {
            window.set_update_stage(stage.to_slint_code());
            assert_eq!(window_drag_allowed(&window), allowed);
        }
        window.set_update_card_mode(false);
    }

    #[test]
    fn progress_throttle_limits_mid_download_updates_but_allows_edges() {
        let mut throttle = ProgressThrottle::new();
        let t0 = Instant::now();
        let p1 = UpdateState::Downloading {
            version: "0.2.0".into(),
            progress: Progress {
                downloaded: 100,
                total: 1000,
            },
        };
        let p2 = UpdateState::Downloading {
            version: "0.2.0".into(),
            progress: Progress {
                downloaded: 200,
                total: 1000,
            },
        };
        let p_done = UpdateState::Downloading {
            version: "0.2.0".into(),
            progress: Progress {
                downloaded: 1000,
                total: 1000,
            },
        };
        assert!(throttle.should_emit(&p1, t0));
        assert!(!throttle.should_emit(&p2, t0 + Duration::from_millis(20)));
        assert!(throttle.should_emit(&p2, t0 + Duration::from_millis(50)));
        // 下载满格立即发出
        assert!(throttle.should_emit(&p_done, t0 + Duration::from_millis(55)));
        // 切阶段立即发出
        assert!(throttle.should_emit(
            &UpdateState::Installing {
                version: "0.2.0".into(),
            },
            t0 + Duration::from_millis(56)
        ));
    }
}
