use std::{io, path::Path};

#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(any(target_os = "windows", test))]
pub mod windows;

#[cfg(target_os = "linux")]
#[path = "linux_instance.rs"]
pub(crate) mod instance;
#[cfg(target_os = "windows")]
#[path = "windows_instance.rs"]
pub(crate) mod instance;

/// 电量面板逻辑宽度（ui.md §3.2）。
pub const PANEL_LOGICAL_WIDTH: f32 = 360.0;
/// 面板定位单测使用的示例逻辑高度；实际高度由面板内容决定。
pub const PANEL_DEFAULT_LOGICAL_HEIGHT: f32 = 240.0;
/// 电量面板与任务栏/屏幕边缘的逻辑像素间距。
pub const PANEL_GAP_LOGICAL: f32 = 8.0;

/// 物理像素矩形（屏幕坐标，副显示器可为负）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl PhysicalRect {
    pub const fn right(self) -> i32 {
        self.x + self.width
    }

    pub const fn bottom(self) -> i32 {
        self.y + self.height
    }
}

/// 物理像素尺寸。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalSize {
    pub width: i32,
    pub height: i32,
}

/// 物理像素坐标点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalPoint {
    pub x: i32,
    pub y: i32,
}

pub(crate) fn clamp_axis(
    pos: i32,
    area_start: i32,
    area_len: i32,
    panel_len: i32,
    gap: i32,
) -> i32 {
    if area_len <= panel_len {
        return area_start;
    }
    let margin = if area_len >= panel_len + gap * 2 {
        gap
    } else {
        0
    };
    let min_pos = area_start + margin;
    let max_pos = area_start + area_len - panel_len - margin;
    pos.clamp(min_pos, max_pos)
}

pub fn initialize() -> Option<crate::single_instance::SingleInstance> {
    use crate::single_instance::{Startup, start};

    let instance = match start() {
        Ok(Startup::Primary(instance)) => instance,
        Ok(Startup::ActivatedExisting) => return None,
        Err(error) => {
            eprintln!("初始化单实例失败：{error}");
            std::process::exit(1);
        }
    };

    #[cfg(target_os = "linux")]
    linux::initialize();

    #[cfg(target_os = "windows")]
    windows::initialize();

    Some(instance)
}

/// 文件标识：Windows 为卷序列号与文件索引号，Unix 为设备号与 inode。
/// 同一文件被重命名后不变，路径被新文件替换后改变。
pub fn file_key(path: &Path) -> io::Result<String> {
    #[cfg(target_os = "linux")]
    {
        linux::file_key(path)
    }
    #[cfg(target_os = "windows")]
    {
        windows::file_key(path)
    }
}

/// 系统是否开启“减少动画”偏好（ui.md §2.3）。
pub fn reduce_motion_enabled() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::reduce_motion_enabled()
    }
    #[cfg(target_os = "windows")]
    {
        windows::reduce_motion_enabled()
    }
}

/// 根据托盘点击矩形计算电量面板的物理坐标。
/// `window` 为面板窗口，Linux 经它查询显示器几何。
/// 返回 `None` 表示当前平台/合成器不支持应用自定位置（如 Linux Wayland），
/// 或查不到点击点所在的显示器。
pub fn resolve_panel_position(
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))] window: &slint::Window,
    anchor: Option<PhysicalRect>,
    panel_size: PhysicalSize,
    scale_factor: f32,
) -> Option<PhysicalPoint> {
    #[cfg(target_os = "windows")]
    {
        let icon_rect = anchor?;
        let work_area = windows::query_monitor_work_area(icon_rect);
        Some(windows::compute_panel_position(
            icon_rect,
            work_area,
            panel_size,
            scale_factor,
        ))
    }
    #[cfg(target_os = "linux")]
    {
        let click_rect = anchor?;
        let display_server = linux::detect_display_server();
        let monitors = linux::query_monitors(window)?;
        let monitor = linux::monitor_at(click_rect, &monitors)?;
        linux::compute_panel_position(
            display_server,
            click_rect,
            monitor,
            panel_size,
            scale_factor,
        )
    }
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod autostart;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod folder_picker;

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use autostart::{autostart_enabled, disable_autostart, enable_autostart};
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use folder_picker::pick_folder;

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod notify;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use notify::send_notification;

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod window_frame;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use window_frame::apply_window_frame;
