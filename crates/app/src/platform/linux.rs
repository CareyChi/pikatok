#[cfg(target_os = "linux")]
use std::{fs, io, os::unix::fs::MetadataExt, path::Path};

use super::{PANEL_GAP_LOGICAL, PhysicalPoint, PhysicalRect, PhysicalSize, clamp_axis};

/// Linux 显示服务器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayServer {
    X11,
    Wayland,
}

#[cfg(target_os = "linux")]
pub(super) fn initialize() {}

#[cfg(target_os = "linux")]
pub(super) fn file_key(path: &Path) -> io::Result<String> {
    let metadata = fs::metadata(path)?;
    Ok(format!("{}-{}", metadata.dev(), metadata.ino()))
}

#[cfg(target_os = "linux")]
pub(super) fn reduce_motion_enabled() -> bool {
    false
}

/// 根据环境变量值判断 Linux 显示服务器（纯函数，便于单测）。
pub fn detect_display_server_from_env(
    wayland_display: Option<&str>,
    xdg_session_type: Option<&str>,
) -> DisplayServer {
    if wayland_display.is_some_and(|v| !v.trim().is_empty()) {
        return DisplayServer::Wayland;
    }
    if xdg_session_type.is_some_and(|v| v.eq_ignore_ascii_case("wayland")) {
        return DisplayServer::Wayland;
    }
    DisplayServer::X11
}

/// 读取当前进程环境变量判断 Linux 显示服务器。
pub fn detect_display_server() -> DisplayServer {
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let xdg_session_type = std::env::var("XDG_SESSION_TYPE").ok();
    detect_display_server_from_env(wayland_display.as_deref(), xdg_session_type.as_deref())
}

/// Linux 面板定位纯函数（architecture.md §7.1）：
/// - Wayland 返回 `None`，由合成器放置；
/// - X11 按点击矩形与工作区计算面板左上角物理坐标，并约束在工作区内。
pub fn compute_panel_position(
    display_server: DisplayServer,
    click_rect: PhysicalRect,
    work_area: PhysicalRect,
    panel_size: PhysicalSize,
    scale_factor: f32,
) -> Option<PhysicalPoint> {
    if display_server == DisplayServer::Wayland {
        return None;
    }

    let gap = (PANEL_GAP_LOGICAL * scale_factor.max(1.0)).round() as i32;
    let center_x = click_rect.x + click_rect.width / 2;
    let center_y = click_rect.y + click_rect.height / 2;

    let (raw_x, raw_y) = if click_rect.y >= work_area.bottom() {
        // 底部面板
        (
            center_x - panel_size.width / 2,
            work_area.bottom() - panel_size.height - gap,
        )
    } else if click_rect.bottom() <= work_area.y {
        // 顶部面板
        (center_x - panel_size.width / 2, work_area.y + gap)
    } else if click_rect.right() <= work_area.x {
        // 左侧面板
        (work_area.x + gap, center_y - panel_size.height / 2)
    } else if click_rect.x >= work_area.right() {
        // 右侧面板
        (
            work_area.right() - panel_size.width - gap,
            center_y - panel_size.height / 2,
        )
    } else {
        // 点击坐标位于工作区内（例如 StatusNotifierItem 仅返回点击点 x, y）
        let dist_top = center_y - work_area.y;
        let dist_bottom = work_area.bottom() - center_y;
        let below_y = click_rect.bottom() + gap;
        let above_y = click_rect.y - panel_size.height - gap;
        let y = if dist_top <= dist_bottom {
            if below_y + panel_size.height <= work_area.bottom() {
                below_y
            } else {
                above_y
            }
        } else if above_y >= work_area.y {
            above_y
        } else {
            below_y
        };
        (center_x - panel_size.width / 2, y)
    };

    let x = clamp_axis(raw_x, work_area.x, work_area.width, panel_size.width, gap);
    let y = clamp_axis(raw_y, work_area.y, work_area.height, panel_size.height, gap);
    Some(PhysicalPoint { x, y })
}

/// 取点击矩形中心所在的显示器；没有显示器包含该点时返回 `None`。
pub fn monitor_at(click_rect: PhysicalRect, monitors: &[PhysicalRect]) -> Option<PhysicalRect> {
    let x = click_rect.x + click_rect.width / 2;
    let y = click_rect.y + click_rect.height / 2;
    monitors
        .iter()
        .copied()
        .find(|m| x >= m.x && x < m.right() && y >= m.y && y < m.bottom())
}

/// 经面板窗口查询全部显示器的物理边界（winit 不提供扣除面板后的工作区）。
/// 面板的 winit 窗口尚未创建时返回 `None`。
#[cfg(target_os = "linux")]
pub(super) fn query_monitors(window: &slint::Window) -> Option<Vec<PhysicalRect>> {
    use slint::winit_030::WinitWindowAccessor;

    window.with_winit_window(|w| {
        w.available_monitors()
            .map(|monitor| {
                let position = monitor.position();
                let size = monitor.size();
                PhysicalRect {
                    x: position.x,
                    y: position.y,
                    width: size.width as i32,
                    height: size.height as i32,
                }
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PANEL_DEFAULT_LOGICAL_HEIGHT, PANEL_LOGICAL_WIDTH};

    fn scaled_panel(scale: f32) -> PhysicalSize {
        PhysicalSize {
            width: (PANEL_LOGICAL_WIDTH * scale).round() as i32,
            height: (PANEL_DEFAULT_LOGICAL_HEIGHT * scale).round() as i32,
        }
    }

    fn assert_inside_work_area(pos: PhysicalPoint, size: PhysicalSize, work: PhysicalRect) {
        assert!(pos.x >= work.x);
        assert!(pos.y >= work.y);
        assert!(pos.x + size.width <= work.right());
        assert!(pos.y + size.height <= work.bottom());
    }

    #[test]
    fn wayland_always_returns_none() {
        let work = PhysicalRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let click = PhysicalRect {
            x: 1800,
            y: 20,
            width: 0,
            height: 0,
        };
        assert_eq!(
            compute_panel_position(DisplayServer::Wayland, click, work, scaled_panel(1.0), 1.0),
            None
        );
    }

    #[test]
    fn x11_top_and_bottom_point_clicks() {
        let work = PhysicalRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let panel = scaled_panel(1.0);
        let gap = PANEL_GAP_LOGICAL as i32;

        // GNOME 顶栏点点击（上半屏）→ 面板放点击点下方
        let top_click = PhysicalRect {
            x: 1820,
            y: 16,
            width: 0,
            height: 0,
        };
        let top_pos =
            compute_panel_position(DisplayServer::X11, top_click, work, panel, 1.0).unwrap();
        assert_inside_work_area(top_pos, panel, work);
        assert_eq!(top_pos.y, top_click.bottom() + gap);
        assert_eq!(top_pos.x, work.right() - panel.width - gap);

        // KDE 底栏点点击（下半屏）→ 面板放点击点上方
        let bottom_click = PhysicalRect {
            x: 1820,
            y: 1060,
            width: 0,
            height: 0,
        };
        let bottom_pos =
            compute_panel_position(DisplayServer::X11, bottom_click, work, panel, 1.0).unwrap();
        assert_inside_work_area(bottom_pos, panel, work);
        assert_eq!(bottom_pos.y, bottom_click.y - panel.height - gap);
        assert_eq!(bottom_pos.x, work.right() - panel.width - gap);
    }

    #[test]
    fn x11_left_right_and_negative_monitor_coords() {
        let scale = 1.5_f32;
        let panel = scaled_panel(scale);
        let gap = (PANEL_GAP_LOGICAL * scale).round() as i32;

        let work_left = PhysicalRect {
            x: -2464,
            y: -1440,
            width: 2464,
            height: 1440,
        };
        let click_left = PhysicalRect {
            x: -2520,
            y: -720,
            width: 24,
            height: 24,
        };
        let pos_left =
            compute_panel_position(DisplayServer::X11, click_left, work_left, panel, scale)
                .unwrap();
        assert_inside_work_area(pos_left, panel, work_left);
        assert_eq!(pos_left.x, work_left.x + gap);

        let work_right = PhysicalRect {
            x: -2560,
            y: -1440,
            width: 2464,
            height: 1440,
        };
        let click_right = PhysicalRect {
            x: -48,
            y: -720,
            width: 24,
            height: 24,
        };
        let pos_right =
            compute_panel_position(DisplayServer::X11, click_right, work_right, panel, scale)
                .unwrap();
        assert_inside_work_area(pos_right, panel, work_right);
        assert_eq!(pos_right.x, work_right.right() - panel.width - gap);
    }

    #[test]
    fn x11_bottom_right_click_keeps_panel_inside_monitor() {
        let monitors = [PhysicalRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        let click = PhysicalRect {
            x: 1900,
            y: 1070,
            width: 0,
            height: 0,
        };
        let panel = scaled_panel(1.0);
        let monitor = monitor_at(click, &monitors).unwrap();
        let pos = compute_panel_position(DisplayServer::X11, click, monitor, panel, 1.0).unwrap();
        assert_inside_work_area(pos, panel, monitor);
    }

    #[test]
    fn x11_multi_monitor_uses_monitor_under_click() {
        let left = PhysicalRect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let primary = PhysicalRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let right = PhysicalRect {
            x: 1920,
            y: -360,
            width: 2560,
            height: 1440,
        };
        let monitors = [left, primary, right];
        let scale = 1.5_f32;
        let panel = scaled_panel(scale);

        let click_right = PhysicalRect {
            x: 4460,
            y: 1060,
            width: 0,
            height: 0,
        };
        let monitor = monitor_at(click_right, &monitors).unwrap();
        assert_eq!(monitor, right);
        let pos =
            compute_panel_position(DisplayServer::X11, click_right, monitor, panel, scale).unwrap();
        assert_inside_work_area(pos, panel, right);

        let click_left = PhysicalRect {
            x: -20,
            y: 4,
            width: 0,
            height: 0,
        };
        let monitor = monitor_at(click_left, &monitors).unwrap();
        assert_eq!(monitor, left);
        let pos =
            compute_panel_position(DisplayServer::X11, click_left, monitor, panel, scale).unwrap();
        assert_inside_work_area(pos, panel, left);

        let outside = PhysicalRect {
            x: 0,
            y: 2000,
            width: 0,
            height: 0,
        };
        assert_eq!(monitor_at(outside, &monitors), None);
    }

    #[test]
    fn detect_display_server_rules() {
        assert_eq!(
            detect_display_server_from_env(Some("wayland-0"), Some("x11")),
            DisplayServer::Wayland
        );
        assert_eq!(
            detect_display_server_from_env(Some(""), Some("wayland")),
            DisplayServer::Wayland
        );
        assert_eq!(
            detect_display_server_from_env(None, Some("x11")),
            DisplayServer::X11
        );
        assert_eq!(
            detect_display_server_from_env(None, None),
            DisplayServer::X11
        );
    }
}
