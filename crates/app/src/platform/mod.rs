use std::{io, path::Path, time::Duration};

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

/// 插件生产入口使用的平台环境。测试自行构造环境，不安装注册表读取函数。
pub fn root_environment() -> Result<plugin::Environment, plugin::RootError> {
    let env = plugin::Environment::current()?;
    #[cfg(windows)]
    let env = plugin::Environment {
        persisted: Some(windows::persisted_environment),
        ..env
    };
    Ok(env)
}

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

    /// 右、下边界不含。
    pub const fn contains(self, point: PhysicalPoint) -> bool {
        point.x >= self.x && point.x < self.right() && point.y >= self.y && point.y < self.bottom()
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

/// 面板与托盘图标相对两边之间的空隙；横向跨度取两者的并集（左右分开时纵向同理）。
fn gap_between(panel: PhysicalRect, icon: PhysicalRect) -> Option<PhysicalRect> {
    let x = panel.x.min(icon.x);
    let y = panel.y.min(icon.y);
    let width = panel.right().max(icon.right()) - x;
    let height = panel.bottom().max(icon.bottom()) - y;
    let rows = |top: i32, bottom: i32| PhysicalRect {
        x,
        y: top,
        width,
        height: bottom - top,
    };
    let columns = |left: i32, right: i32| PhysicalRect {
        x: left,
        y,
        width: right - left,
        height,
    };
    if icon.y >= panel.bottom() {
        Some(rows(panel.bottom(), icon.y))
    } else if panel.y >= icon.bottom() {
        Some(rows(icon.bottom(), panel.y))
    } else if icon.x >= panel.right() {
        Some(columns(panel.right(), icon.x))
    } else if panel.x >= icon.right() {
        Some(columns(icon.right(), panel.x))
    } else {
        None
    }
}

/// 指针是否仍在面板、托盘图标或两者之间的空隙内。
pub fn pointer_keeps_panel(panel: PhysicalRect, icon: PhysicalRect, point: PhysicalPoint) -> bool {
    panel.contains(point)
        || icon.contains(point)
        || gap_between(panel, icon).is_some_and(|gap| gap.contains(point))
}

/// 指针停留弹出电量面板的状态（ui.md §3.2）。
#[derive(Debug, Default)]
pub struct PanelHover {
    icon: Option<PhysicalRect>,
    /// 点击图标后置真，指针离开图标之前不再弹出。
    clicked: bool,
}

impl PanelHover {
    /// 指针停在托盘图标上：记下图标位置，返回是否应弹出面板。
    pub fn enter(&mut self, icon: PhysicalRect) -> bool {
        self.icon = Some(icon);
        !self.clicked
    }

    /// 托盘报告指针离开图标。
    pub fn leave(&mut self) {
        self.clicked = false;
    }

    /// 点击了托盘图标。
    pub fn click(&mut self) {
        self.clicked = self.icon.is_some();
    }

    /// 点击后仍在等指针离开图标。
    pub fn awaiting_leave(&self) -> bool {
        self.clicked
    }

    /// 按光标位置推进状态，返回面板是否应收起；`panel` 只在面板可见时给出。
    pub fn tick(&mut self, panel: Option<PhysicalRect>, cursor: Option<PhysicalPoint>) -> bool {
        let Some(icon) = self.icon else {
            return false;
        };
        // 指针只在图标上停一下就离开时托盘不报告离开，按光标位置解除。
        if !cursor.is_some_and(|point| icon.contains(point)) {
            self.clicked = false;
        }
        panel.is_some_and(|panel| {
            !cursor.is_some_and(|point| pointer_keeps_panel(panel, icon, point))
        })
    }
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

/// 交接模式下等待旧进程释放单实例互斥量的上限（D136）。
pub const HANDOFF_INSTANCE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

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

/// 旧进程已退出后，在后台取得单实例监听器（D137）。
///
/// 等待期间不向已存在的实例转发激活；超时或取得失败时返回错误，不静默继续。
pub fn initialize_after_handoff() -> io::Result<crate::single_instance::SingleInstance> {
    use crate::single_instance::{Startup, start};

    instance::wait_for_release(HANDOFF_INSTANCE_WAIT_TIMEOUT)?;
    let instance = match start()? {
        Startup::Primary(instance) => instance,
        Startup::ActivatedExisting => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "单实例互斥量仍被其他进程持有",
            ));
        }
    };

    Ok(instance)
}

/// 新版本已取得单实例监听器，在界面线程完成其余平台初始化（D137）。
#[cfg(target_os = "windows")]
pub fn finish_handoff_initialization() {
    windows::initialize();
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
        let work_area = windows::query_monitor_work_area(icon_rect)?;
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
mod shortcut;

#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use autostart::{
    AUTOSTART_ARG, autostart_enabled, disable_autostart, enable_autostart, refresh_autostart,
};
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use folder_picker::pick_folder;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use shortcut::create_desktop_shortcut;

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod notify;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use notify::send_notification;

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod resize_frame;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use resize_frame::{install_resize_frame, lock_main_window_resize};
#[cfg(target_os = "windows")]
pub use resize_frame::{
    on_first_handoff_paint, on_main_resize_locked, on_update_window_move_allowed,
    on_update_window_move_finished,
};

#[cfg(target_os = "windows")]
pub mod show_animation;

#[cfg(any(target_os = "windows", target_os = "linux"))]
mod window_frame;
#[cfg(any(target_os = "windows", target_os = "linux"))]
pub use window_frame::{
    apply_window_frame, clear_window_region, disable_window_transitions, set_window_chrome,
    set_window_region,
};
#[cfg(target_os = "windows")]
pub use window_frame::{
    clear_window_alpha, raise_window, set_popup_cloaked, set_window_alpha, set_window_cloaked,
    set_window_topmost, show_minimized_without_activation,
};

pub mod user_env;

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(x: i32, y: i32, width: i32, height: i32) -> PhysicalRect {
        PhysicalRect {
            x,
            y,
            width,
            height,
        }
    }

    const fn at(x: i32, y: i32) -> PhysicalPoint {
        PhysicalPoint { x, y }
    }

    /// 底部任务栏：面板右缘 1912、下缘 1032，图标在其下方 8 px。
    const PANEL: PhysicalRect = rect(1552, 792, 360, 240);
    const ICON: PhysicalRect = rect(1700, 1040, 24, 32);

    #[test]
    fn pointer_stays_on_panel_icon_and_the_gap_between_them() {
        for point in [
            at(1552, 792),
            at(1911, 1031),
            at(1700, 1040),
            at(1723, 1071),
            // 空隙：纵向在两者相对的边之间，横向在两者的跨度内
            at(1712, 1032),
            at(1712, 1039),
            at(1560, 1036),
        ] {
            assert!(pointer_keeps_panel(PANEL, ICON, point), "{point:?}");
        }
        for point in [
            at(1712, 791),
            at(1551, 900),
            at(1912, 900),
            // 空隙两侧与图标四周
            at(1551, 1036),
            at(1912, 1036),
            at(1699, 1050),
            at(1724, 1050),
            at(1712, 1072),
        ] {
            assert!(!pointer_keeps_panel(PANEL, ICON, point), "{point:?}");
        }
    }

    #[test]
    fn gap_follows_the_side_the_icon_is_on() {
        let panel = rect(100, 100, 360, 240);
        // (图标, 空隙内的点, 空隙外的点)：图标在上、左、右
        let cases = [
            (rect(260, 60, 24, 24), at(120, 90), at(120, 80)),
            (rect(60, 200, 24, 24), at(90, 110), at(90, 341)),
            (rect(480, 200, 24, 24), at(470, 330), at(470, 99)),
        ];
        for (icon, inside, outside) in cases {
            assert!(pointer_keeps_panel(panel, icon, inside), "{icon:?}");
            assert!(!pointer_keeps_panel(panel, icon, outside), "{icon:?}");
        }
    }

    #[test]
    fn panel_hides_immediately_when_pointer_leaves() {
        let away = Some(at(100, 100));
        let mut hover = PanelHover::default();
        assert!(hover.enter(ICON));
        // 停在面板、图标或两者之间空隙内都不收起
        assert!(!hover.tick(Some(PANEL), Some(at(1600, 900))));
        assert!(!hover.tick(Some(PANEL), Some(at(1712, 1050))));
        assert!(!hover.tick(Some(PANEL), Some(at(1560, 1036))));
        // 离开后第一次检查即收起
        assert!(hover.tick(Some(PANEL), away));
        assert!(hover.tick(Some(PANEL), None));
    }

    #[test]
    fn clicking_the_icon_blocks_the_panel_until_the_pointer_leaves() {
        let mut hover = PanelHover::default();
        assert!(hover.enter(ICON));
        hover.click();
        assert!(!hover.enter(ICON));
        assert!(!hover.tick(None, Some(at(1712, 1050))));
        assert!(hover.awaiting_leave());
        hover.leave();
        assert!(hover.enter(ICON));
        // 托盘没有报告离开时按光标位置解除
        hover.click();
        assert!(!hover.tick(None, Some(at(100, 100))));
        assert!(hover.enter(ICON));
    }
}
