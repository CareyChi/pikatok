//! 标题栏版本号、New 标签、更新浮窗与更新卡片的数据接入（ui.md §4.1、§4.9）。
//!
//! 更新服务的状态回调在后台线程触发，属性写入经 `slint::invoke_from_event_loop` 回到事件循环。

use std::{
    cell::RefCell,
    io,
    process::Command,
    rc::Rc,
    sync::Mutex,
    time::{Duration, Instant},
};

use slint::winit_030::{WinitWindowAccessor, winit};
use slint::{ComponentHandle, LogicalSize, PhysicalPosition, WindowPosition, WindowSize};

use super::ui::{MainWindow, Theme};
use super::{LogicalDimensions, WindowGeometry, clamp_window_size, effective_min_window_size};
use crate::platform::{self, PhysicalRect};
use crate::update_check::UpdateAvailable;
use crate::update_service::{UpdateHandle, UpdateStage, UpdateState, current_version};

/// 更新卡片尺寸（ui.md §4.9）。
pub const UPDATE_CARD_WIDTH: f32 = 380.0;
pub const UPDATE_CARD_HEIGHT: f32 = 160.0;
/// 失败态展开后的卡片高度（完整容纳失败原因与“重试”“关闭”按钮）。
pub const UPDATE_CARD_FAILED_HEIGHT: f32 = 240.0;
/// 窗口收缩与展开动画时长（ui.md §4.9）。
pub const CARD_ANIMATION_DURATION: Duration = Duration::from_millis(700);
/// 失败态高度展开与重试收缩时长。
pub const CARD_FAILED_RESIZE_DURATION: Duration = Duration::from_millis(240);
/// 点击更新后主内容淡出时长（ui.md §4.9）。
pub const CONTENT_FADEOUT_DURATION: Duration = Duration::from_millis(280);
/// 下载进度刷新间隔（ui.md §4.9：每 50 ms 刷新）。
pub const PROGRESS_REFRESH_INTERVAL: Duration = Duration::from_millis(50);
const ANIMATION_FRAME: Duration = Duration::from_millis(16);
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

    pub const fn is_failed(self) -> bool {
        matches!(
            self,
            Self::DownloadFailed | Self::InstallFailed | Self::HandoffFailed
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

/// 窗口物理位置与逻辑尺寸矩形，用于收缩/展开动画插值。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: f32,
    pub height: f32,
}

/// 退出更新卡片模式后恢复的窗口约束（ui.md §4、§4.9）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RestoredConstraints {
    /// 还原后的窗口矩形（物理位置 + 逻辑宽高）。
    pub rect: WindowRect,
    /// 还原后写入窗口的最小尺寸（逻辑宽高）。
    pub min_size: LogicalDimensions,
}

/// 退出更新卡片模式后写入窗口的最小尺寸（逻辑宽高，ui.md §4）。
///
/// 取工作区约束后的有效最小尺寸：工作区小于 1085 × 678 时取工作区对应轴，
/// 否则最小宽大于屏幕，窗口无法缩回屏幕内；工作区未知时取默认最小尺寸。
pub fn restored_min_size(work_area: Option<LogicalDimensions>) -> LogicalDimensions {
    effective_min_window_size(work_area)
}

/// 按当前工作区计算退出更新卡片模式后的窗口约束（ui.md §4、§4.9）。
///
/// 还原的窗口尺寸收束到工作区内，最小尺寸取工作区约束后的有效值。
pub fn restored_constraints(
    saved: WindowRect,
    work_area: Option<LogicalDimensions>,
) -> RestoredConstraints {
    let clamped = clamp_window_size(
        saved.width.round() as u32,
        saved.height.round() as u32,
        work_area,
    );
    RestoredConstraints {
        rect: WindowRect {
            x: saved.x,
            y: saved.y,
            width: clamped.width as f32,
            height: clamped.height as f32,
        },
        min_size: restored_min_size(work_area),
    }
}

/// 三次缓入缓出曲线（ui.md §4.9：`CubicEase InOut`）。
pub fn cubic_ease_in_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let f = -2.0 * t + 2.0;
        1.0 - (f * f * f) / 2.0
    }
}

/// 计算居中于 `origin` 中心的目标矩形（物理坐标 + 逻辑宽高），适配任意 DPI 缩放。
pub fn centered_target_rect(
    origin: WindowRect,
    target_w: f32,
    target_h: f32,
    scale: f32,
) -> WindowRect {
    let scale = scale.max(1.0);
    let cx = origin.x as f32 + (origin.width * scale) / 2.0;
    let cy = origin.y as f32 + (origin.height * scale) / 2.0;
    WindowRect {
        x: (cx - (target_w * scale) / 2.0).round() as i32,
        y: (cy - (target_h * scale) / 2.0).round() as i32,
        width: target_w,
        height: target_h,
    }
}

/// 按 `CubicEase InOut` 在起止矩形之间插值。
pub fn interpolate_rect(from: WindowRect, to: WindowRect, progress: f32) -> WindowRect {
    let k = cubic_ease_in_out(progress);
    WindowRect {
        x: (from.x as f32 + (to.x - from.x) as f32 * k).round() as i32,
        y: (from.y as f32 + (to.y - from.y) as f32 * k).round() as i32,
        width: from.width + (to.width - from.width) * k,
        height: from.height + (to.height - from.height) * k,
    }
}

fn physical_rect(rect: WindowRect, scale: f32) -> PhysicalRect {
    PhysicalRect {
        x: rect.x,
        y: rect.y,
        width: (rect.width * scale).round() as i32,
        height: (rect.height * scale).round() as i32,
    }
}

fn handoff_saved_rect(geometry: WindowGeometry, position: PhysicalPosition) -> (WindowRect, bool) {
    (
        WindowRect {
            x: geometry.x.unwrap_or(position.x),
            y: geometry.y.unwrap_or(position.y),
            width: geometry.width as f32,
            height: geometry.height as f32,
        },
        geometry.maximized,
    )
}

#[cfg(windows)]
fn handoff_scale(x: i32, y: i32) -> io::Result<f32> {
    use windows_sys::Win32::{
        Foundation::POINT,
        Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromPoint},
    };

    #[link(name = "shcore")]
    unsafe extern "system" {
        fn GetDpiForMonitor(
            monitor: *mut std::ffi::c_void,
            dpi_type: i32,
            x: *mut u32,
            y: *mut u32,
        ) -> i32;
    }

    // SAFETY: 显示器句柄来自系统；输出指针在调用期间有效。
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let (mut dpi_x, mut dpi_y) = (0, 0);
    let result = unsafe { GetDpiForMonitor(monitor, 0, &mut dpi_x, &mut dpi_y) };
    if result < 0 {
        return Err(io::Error::other(format!("查询显示器缩放失败：{result:#x}")));
    }
    Ok(dpi_x as f32 / 96.0)
}

/// 窗口收缩/展开动画控制器（仅在界面线程访问）。
#[derive(Default)]
struct CardAnimator {
    in_card_mode: bool,
    failed_expanded: bool,
    handoff: bool,
    handoff_missing_position: (bool, bool),
    saved_window: Option<(WindowRect, bool)>,
    fade_timer: slint::Timer,
    resize_timer: slint::Timer,
}

thread_local! {
    /// 界面线程持有的更新卡片动画控制器；不持有窗口强引用，避免阻止退出。
    static CARD_ANIMATOR: Rc<RefCell<CardAnimator>> = Rc::new(RefCell::new(CardAnimator::default()));
}

/// 主程序提供的当前工作区查询（逻辑像素，ui.md §4）。
///
/// 退出更新卡片模式时调用一次：主程序按显示器与缩放比例给出工作区，
/// 更新卡片侧据此重算最小尺寸与窗口尺寸。
type WorkAreaQuery = Rc<dyn Fn() -> Option<LogicalDimensions>>;

thread_local! {
    /// 界面线程持有的当前工作区查询；未注册时按工作区未知处理。
    static WORK_AREA_QUERY: RefCell<Option<WorkAreaQuery>> = RefCell::new(None);
}

/// 注册当前工作区查询（主程序在界面线程调用一次）。
pub fn set_work_area_query(query: impl Fn() -> Option<LogicalDimensions> + 'static) {
    WORK_AREA_QUERY.with(|cell| *cell.borrow_mut() = Some(Rc::new(query)));
}

/// 查询当前工作区（未注册查询时返回 None）。
fn current_work_area() -> Option<LogicalDimensions> {
    let query = WORK_AREA_QUERY.with(|cell| cell.borrow().as_ref().cloned())?;
    query()
}

fn with_animator<R>(f: impl FnOnce(&Rc<RefCell<CardAnimator>>) -> R) -> R {
    CARD_ANIMATOR.with(f)
}

impl CardAnimator {
    fn current_rect(window: &MainWindow) -> (WindowRect, f32) {
        let scale = window.window().scale_factor().max(1.0);
        let pos = window.window().position();
        let size = window.window().size();
        let rect = WindowRect {
            x: pos.x,
            y: pos.y,
            width: (size.width as f32 / scale).max(UPDATE_CARD_WIDTH),
            height: (size.height as f32 / scale).max(UPDATE_CARD_HEIGHT),
        };
        (rect, scale)
    }

    fn apply_rect(window: &MainWindow, rect: WindowRect) {
        let scale = window.window().scale_factor().max(1.0);
        if let Err(error) = platform::set_window_rect(window.window(), physical_rect(rect, scale)) {
            eprintln!("设置更新窗口位置与尺寸失败：{error}");
        }
    }

    fn set_min_size(window: &MainWindow, width: f32, height: f32) {
        window.window().with_winit_window(|w| {
            w.set_min_inner_size(Some(winit::dpi::LogicalSize::new(width, height)));
        });
    }

    fn animate_rect(
        animator: &Rc<RefCell<Self>>,
        window: &MainWindow,
        from: WindowRect,
        to: WindowRect,
        duration: Duration,
        on_finished: impl FnOnce(&MainWindow) + 'static,
    ) {
        let reduce_motion = window.global::<Theme>().get_reduce_motion();
        animator.borrow_mut().resize_timer.stop();
        if reduce_motion || duration.is_zero() {
            Self::apply_rect(window, to);
            on_finished(window);
            return;
        }
        let started = Instant::now();
        let win_weak = window.as_weak();
        let anim_weak = Rc::downgrade(animator);
        let on_finished = RefCell::new(Some(on_finished));
        animator.borrow().resize_timer.start(
            slint::TimerMode::Repeated,
            ANIMATION_FRAME,
            move || {
                let (Some(win), Some(anim)) = (win_weak.upgrade(), anim_weak.upgrade()) else {
                    return;
                };
                let progress = (started.elapsed().as_secs_f32() / duration.as_secs_f32()).min(1.0);
                let rect = interpolate_rect(from, to, progress);
                Self::apply_rect(&win, rect);
                if progress >= 1.0 {
                    anim.borrow_mut().resize_timer.stop();
                    if let Some(cb) = on_finished.borrow_mut().take() {
                        cb(&win);
                    }
                }
            },
        );
    }

    /// 进入更新卡片模式：主内容淡出（280 ms），窗口收缩为 380 × 160（700 ms CubicEase InOut）。
    fn enter_card(animator: &Rc<RefCell<Self>>, window: &MainWindow) {
        let already_in_card = animator.borrow().in_card_mode;
        if already_in_card {
            Self::shrink_for_retry(animator, window);
            return;
        }
        let was_maximized = window
            .window()
            .with_winit_window(|w| {
                let max = w.is_maximized();
                if max {
                    w.set_maximized(false);
                }
                max
            })
            .unwrap_or_else(|| window.get_is_maximized());
        if was_maximized {
            window.set_is_maximized(false);
        }
        let (origin, scale) = Self::current_rect(window);
        let target = centered_target_rect(origin, UPDATE_CARD_WIDTH, UPDATE_CARD_HEIGHT, scale);
        {
            let mut state = animator.borrow_mut();
            state.in_card_mode = true;
            state.failed_expanded = false;
            state.saved_window = Some((origin, was_maximized));
            state.fade_timer.stop();
            state.resize_timer.stop();
        }
        Self::set_min_size(window, UPDATE_CARD_WIDTH, UPDATE_CARD_HEIGHT);

        let reduce_motion = window.global::<Theme>().get_reduce_motion();
        if reduce_motion {
            window.set_update_content_fading(false);
            window.set_update_card_mode(true);
            Self::apply_rect(window, target);
            return;
        }

        window.set_update_content_fading(true);
        let win_weak = window.as_weak();
        let anim_weak = Rc::downgrade(animator);
        animator.borrow().fade_timer.start(
            slint::TimerMode::SingleShot,
            CONTENT_FADEOUT_DURATION,
            move || {
                let (Some(win), Some(anim)) = (win_weak.upgrade(), anim_weak.upgrade()) else {
                    return;
                };
                if !anim.borrow().in_card_mode {
                    return;
                }
                win.set_update_card_mode(true);
                win.set_update_content_fading(false);
                Self::animate_rect(&anim, &win, origin, target, CARD_ANIMATION_DURATION, |_| {});
            },
        );
    }

    /// 交接启动时在首次显示前设置卡片，随后复用窗口展开路径。
    fn prepare_handoff(
        animator: &Rc<RefCell<Self>>,
        window: &MainWindow,
        geometry: WindowGeometry,
        version: &str,
    ) -> io::Result<()> {
        let position = window.window().position();
        #[cfg(windows)]
        let scale = handoff_scale(
            geometry.x.unwrap_or(position.x),
            geometry.y.unwrap_or(position.y),
        )?
        .max(1.0);
        #[cfg(not(windows))]
        let scale = window.window().scale_factor().max(1.0);
        let (origin, maximized) = handoff_saved_rect(geometry, position);
        let target = centered_target_rect(origin, UPDATE_CARD_WIDTH, UPDATE_CARD_HEIGHT, scale);
        {
            let mut state = animator.borrow_mut();
            state.in_card_mode = true;
            state.failed_expanded = false;
            state.handoff = true;
            state.handoff_missing_position = (geometry.x.is_none(), geometry.y.is_none());
            state.saved_window = Some((origin, maximized));
            state.fade_timer.stop();
            state.resize_timer.stop();
        }
        apply(
            window,
            &titlebar_update(
                &UpdateState::Restarting {
                    version: version.to_owned(),
                },
                None,
            ),
        );
        window.set_update_card_mode(true);
        window.set_update_content_fading(false);
        window
            .window()
            .set_size(WindowSize::Logical(LogicalSize::new(
                UPDATE_CARD_WIDTH,
                UPDATE_CARD_HEIGHT,
            )));
        if geometry.x.is_some() && geometry.y.is_some() {
            window
                .window()
                .set_position(WindowPosition::Physical(PhysicalPosition::new(
                    target.x, target.y,
                )));
        }
        Ok(())
    }

    fn show_after_handoff(animator: &Rc<RefCell<Self>>, window: &MainWindow) {
        let win_weak = window.as_weak();
        let anim_weak = Rc::downgrade(animator);
        let spawned = slint::spawn_local(async move {
            let (Some(win), Some(anim)) = (win_weak.upgrade(), anim_weak.upgrade()) else {
                return;
            };
            if let Err(error) = win.window().winit_window().await {
                eprintln!("获取更新窗口失败：{error}");
                return;
            }
            let missing = anim.borrow().handoff_missing_position;
            if missing.0 || missing.1 {
                let position = win.window().position();
                let scale = win.window().scale_factor().max(1.0);
                let origin = {
                    let mut state = anim.borrow_mut();
                    let (origin, _) = state.saved_window.as_mut().expect("交接窗口保存了原始矩形");
                    if missing.0 {
                        origin.x = position.x;
                    }
                    if missing.1 {
                        origin.y = position.y;
                    }
                    *origin
                };
                let target =
                    centered_target_rect(origin, UPDATE_CARD_WIDTH, UPDATE_CARD_HEIGHT, scale);
                Self::apply_rect(&win, target);
            }
            let win_weak = win.as_weak();
            let anim_weak = Rc::downgrade(&anim);
            anim.borrow().fade_timer.start(
                slint::TimerMode::SingleShot,
                HANDOFF_CARD_DURATION,
                move || {
                    if let (Some(win), Some(anim)) = (win_weak.upgrade(), anim_weak.upgrade()) {
                        Self::restore_window(&anim, &win);
                    }
                },
            );
        });
        if let Err(error) = spawned {
            eprintln!("启动更新窗口恢复失败：{error}");
        }
    }

    /// 更新失败时展开卡片至 380 × 240。
    fn expand_for_failure(animator: &Rc<RefCell<Self>>, window: &MainWindow) {
        let should_expand = {
            let mut state = animator.borrow_mut();
            if !state.in_card_mode || state.failed_expanded {
                false
            } else {
                state.failed_expanded = true;
                state.fade_timer.stop();
                true
            }
        };
        if !should_expand {
            return;
        }
        window.set_update_content_fading(false);
        window.set_update_card_mode(true);
        let (current, scale) = Self::current_rect(window);
        let target =
            centered_target_rect(current, UPDATE_CARD_WIDTH, UPDATE_CARD_FAILED_HEIGHT, scale);
        Self::animate_rect(
            animator,
            window,
            current,
            target,
            CARD_FAILED_RESIZE_DURATION,
            |_| {},
        );
    }

    /// 失败态点击“重试”时收缩回 380 × 160。
    fn shrink_for_retry(animator: &Rc<RefCell<Self>>, window: &MainWindow) {
        let should_shrink = {
            let mut state = animator.borrow_mut();
            if !state.in_card_mode || !state.failed_expanded {
                false
            } else {
                state.failed_expanded = false;
                true
            }
        };
        if !should_shrink {
            return;
        }
        let (current, scale) = Self::current_rect(window);
        let target = centered_target_rect(current, UPDATE_CARD_WIDTH, UPDATE_CARD_HEIGHT, scale);
        Self::animate_rect(
            animator,
            window,
            current,
            target,
            CARD_FAILED_RESIZE_DURATION,
            |_| {},
        );
    }

    /// 退出卡片模式后恢复窗口最小尺寸：按当前工作区取有效最小尺寸（ui.md §4）。
    fn restore_min_size(window: &MainWindow, min_size: LogicalDimensions) {
        window.set_window_min_width(min_size.width as f32);
        window.set_window_min_height(min_size.height as f32);
        Self::set_min_size(window, min_size.width as f32, min_size.height as f32);
    }

    /// 关闭更新卡片并展开恢复原窗口尺寸、位置与布局。
    fn restore_window(animator: &Rc<RefCell<Self>>, window: &MainWindow) {
        let saved = {
            let mut state = animator.borrow_mut();
            state.fade_timer.stop();
            state.resize_timer.stop();
            if !state.in_card_mode {
                return;
            }
            state.in_card_mode = false;
            state.failed_expanded = false;
            state.saved_window.take()
        };
        let handoff = animator.borrow().handoff;
        let work_area = current_work_area();
        window.set_update_content_fading(false);
        let Some((target, was_maximized)) = saved else {
            window.set_update_card_mode(false);
            Self::restore_min_size(window, restored_min_size(work_area));
            return;
        };
        // 还原的窗口尺寸按当前工作区收束，最小尺寸用工作区约束后的有效值（ui.md §4）。
        let restored = restored_constraints(target, work_area);
        let (current, _) = Self::current_rect(window);
        Self::animate_rect(
            animator,
            window,
            current,
            restored.rect,
            CARD_ANIMATION_DURATION,
            move |win| {
                if handoff {
                    win.set_update_in_progress(false);
                    win.set_update_stage(UpdateCardStage::None.to_slint_code());
                    win.set_update_has_new_version(false);
                    with_animator(|anim| anim.borrow_mut().handoff = false);
                }
                win.set_update_card_mode(false);
                Self::restore_min_size(win, restored.min_size);
                if was_maximized {
                    win.window().with_winit_window(|w| w.set_maximized(true));
                    win.set_is_maximized(true);
                }
            },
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

/// 为更新交接启动准备首次显示的卡片。
pub fn prepare_handoff(
    window: &MainWindow,
    geometry: WindowGeometry,
    version: &str,
) -> io::Result<()> {
    with_animator(|animator| CardAnimator::prepare_handoff(animator, window, geometry, version))
}

/// 卡片显示后等待并展开窗口。
pub fn show_after_handoff(window: &MainWindow) {
    with_animator(|animator| CardAnimator::show_after_handoff(animator, window));
}

/// 把更新服务接到主窗口：写入当前状态、绑定更新交互回调并订阅后续变化（ui.md §4.1、§4.9）。
pub fn attach(window: &MainWindow, update: &UpdateHandle) {
    let control = update.control();
    with_animator(|animator| {
        let mut state = animator.borrow_mut();
        state.fade_timer.stop();
        state.resize_timer.stop();
        state.in_card_mode = false;
        state.failed_expanded = false;
        state.handoff = false;
        state.saved_window = None;
    });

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
                UpdateClickAction::StartSelfUpdate => match control.start_update() {
                    Ok(()) => {
                        if let Some(win) = weak.upgrade() {
                            with_animator(|animator| CardAnimator::enter_card(animator, &win));
                        }
                    }
                    Err(error) => {
                        eprintln!("启动软件更新失败：{error}");
                    }
                },
                UpdateClickAction::OpenReleasePage(url) => {
                    if let Err(error) = open_release_page(&url) {
                        eprintln!("打开发行页失败：{error}");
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

    // 失败态点击“重试”。
    {
        let control = control.clone();
        let weak = window.as_weak();
        window.on_update_retry_requested(move || {
            if !cfg!(windows) || control.state().is_updating() {
                return;
            }
            match control.start_update() {
                Ok(()) => {
                    if let Some(win) = weak.upgrade() {
                        with_animator(|animator| CardAnimator::shrink_for_retry(animator, &win));
                    }
                }
                Err(error) => {
                    eprintln!("重试软件更新失败：{error}");
                }
            }
        });
    }

    // 失败态点击“关闭”：恢复原窗口大小与布局，保留标题栏 New 标签。
    {
        let control = control.clone();
        let weak = window.as_weak();
        window.on_update_dismiss_requested(move || {
            if control.state().is_updating() {
                return;
            }
            if let Some(win) = weak.upgrade() {
                win.set_update_stage(UpdateCardStage::None.to_slint_code());
                win.set_update_error_message("".into());
                with_animator(|animator| CardAnimator::restore_window(animator, &win));
            }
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
                if with_animator(|animator| animator.borrow().handoff) {
                    return;
                }
                let data = titlebar_update(&state, control.available().as_ref());
                apply(&window, &data);
                with_animator(|animator| {
                    if data.stage.is_active() {
                        CardAnimator::enter_card(animator, &window);
                    } else if data.stage.is_failed() {
                        CardAnimator::expand_for_failure(animator, &window);
                    } else if animator.borrow().in_card_mode {
                        CardAnimator::restore_window(animator, &window);
                    }
                });
            }
        });
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bridge::main_window::work_area_logical_size,
        settings::UpdateChannel,
        update_check::{UpdateAsset, download::Progress},
    };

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
    fn centered_target_rect_and_easing_handle_high_dpi_and_negative_coords() {
        let origin = WindowRect {
            x: -1600,
            y: 100,
            width: 1085.0,
            height: 678.0,
        };
        // 150% 缩放：原窗口物理宽 1627.5、高 1017；目标物理宽 570、高 240
        let target = centered_target_rect(origin, UPDATE_CARD_WIDTH, UPDATE_CARD_HEIGHT, 1.5);
        assert_eq!(target.width, 380.0);
        assert_eq!(target.height, 160.0);
        let origin_cx = origin.x as f32 + origin.width * 1.5 / 2.0;
        let target_cx = target.x as f32 + target.width * 1.5 / 2.0;
        assert!((origin_cx - target_cx).abs() <= 1.0);

        let origin_cy = origin.y as f32 + origin.height * 1.5 / 2.0;
        let target_cy = target.y as f32 + target.height * 1.5 / 2.0;
        assert!((origin_cy - target_cy).abs() <= 1.0);

        assert_eq!(cubic_ease_in_out(0.0), 0.0);
        assert_eq!(cubic_ease_in_out(0.5), 0.5);
        assert_eq!(cubic_ease_in_out(1.0), 1.0);
        assert_eq!(interpolate_rect(origin, target, 0.0), origin);
        assert_eq!(interpolate_rect(origin, target, 1.0), target);
    }

    #[test]
    fn handoff_restores_saved_geometry_and_maximized_state() {
        let mut geometry = WindowGeometry {
            x: Some(-1200),
            y: Some(40),
            width: 1200,
            height: 800,
            maximized: true,
        };
        let position = PhysicalPosition::new(10, 20);
        let (origin, maximized) = handoff_saved_rect(geometry, position);
        assert_eq!(
            origin,
            WindowRect {
                x: -1200,
                y: 40,
                width: 1200.0,
                height: 800.0
            }
        );
        assert!(maximized);
        let target = centered_target_rect(origin, UPDATE_CARD_WIDTH, UPDATE_CARD_HEIGHT, 1.5);
        assert_eq!((target.x, target.y), (-585, 520));
        geometry.x = None;
        geometry.y = None;
        geometry.maximized = false;
        let (origin, maximized) = handoff_saved_rect(geometry, position);
        assert_eq!((origin.x, origin.y), (10, 20));
        assert!(!maximized);
    }

    #[test]
    fn physical_rect_scales_size_without_changing_screen_position() {
        let rect = WindowRect {
            x: -800,
            y: 35,
            width: 380.0,
            height: 160.0,
        };
        assert_eq!(
            physical_rect(rect, 1.25),
            PhysicalRect {
                x: -800,
                y: 35,
                width: 475,
                height: 200,
            }
        );
        assert_eq!(
            physical_rect(rect, 1.5),
            PhysicalRect {
                x: -800,
                y: 35,
                width: 570,
                height: 240,
            }
        );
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

    #[test]
    fn exiting_card_mode_restores_min_size_constrained_by_work_area() {
        // 150% 缩放、1366 × 728 物理工作区 -> 逻辑 910 × 485（双轴小于 1085 × 678）
        let work = work_area_logical_size(1366, 728, 1.5);
        assert_eq!(
            work,
            Some(LogicalDimensions {
                width: 910,
                height: 485,
            })
        );
        let saved = WindowRect {
            x: 120,
            y: 60,
            width: 1085.0,
            height: 678.0,
        };

        // 退出卡片模式后写入窗口的最小尺寸等于工作区约束值，而不是 1085 × 678
        let restored = restored_constraints(saved, work);
        assert_eq!(
            restored.min_size,
            LogicalDimensions {
                width: 910,
                height: 485,
            }
        );
        assert!(restored.min_size.width < 1085);
        assert!(restored.min_size.height < 678);

        // 还原的窗口尺寸同样收束到工作区内，位置不变
        assert_eq!(restored.rect.x, 120);
        assert_eq!(restored.rect.y, 60);
        assert_eq!(restored.rect.width, 910.0);
        assert_eq!(restored.rect.height, 485.0);

        // 工作区足够大时保持默认最小尺寸与原尺寸
        let large = work_area_logical_size(1920, 1040, 1.0);
        let restored = restored_constraints(saved, large);
        assert_eq!(
            restored.min_size,
            LogicalDimensions {
                width: 1085,
                height: 678,
            }
        );
        assert_eq!(restored.rect.width, 1085.0);
        assert_eq!(restored.rect.height, 678.0);

        // 工作区未知时退回默认最小尺寸
        assert_eq!(
            restored_min_size(None),
            LogicalDimensions {
                width: 1085,
                height: 678,
            }
        );
    }
}
