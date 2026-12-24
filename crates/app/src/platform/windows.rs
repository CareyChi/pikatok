#[cfg(target_os = "windows")]
use std::{fs::File, io, os::windows::io::AsRawHandle, path::Path};

#[cfg(target_os = "windows")]
use windows_sys::Win32::Foundation::{POINT, RECT};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
};
#[cfg(target_os = "windows")]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
};

use super::{PANEL_GAP_LOGICAL, PhysicalPoint, PhysicalRect, PhysicalSize, clamp_axis};

#[cfg(target_os = "windows")]
pub(super) fn initialize() {}

/// 读取当前保存的机器和用户环境；不更新进程环境，也不启动外部程序。
#[cfg(windows)]
pub(super) fn persisted_environment() -> io::Result<std::collections::BTreeMap<String, String>> {
    use std::collections::BTreeMap;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let mut values = BTreeMap::new();
    for (hive, key) in [
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
        (HKEY_CURRENT_USER, "Environment"),
    ] {
        read_environment_key(hive, key, &mut values)?;
    }

    // REG_EXPAND_SZ 以刚读到的值展开，而不是只使用启动时的旧进程环境。
    let mut expanded = BTreeMap::new();
    for key in values.keys() {
        expand_saved(
            key,
            &values,
            &mut expanded,
            &mut std::collections::BTreeSet::new(),
        )?;
    }
    Ok(expanded)
}

#[cfg(windows)]
fn expand_saved<'a>(
    key: &'a str,
    values: &'a std::collections::BTreeMap<String, (String, bool)>,
    expanded: &mut std::collections::BTreeMap<String, String>,
    active: &mut std::collections::BTreeSet<&'a str>,
) -> io::Result<()> {
    if expanded.contains_key(key) {
        return Ok(());
    }
    let (value, expandable) = &values[key];
    if !expandable {
        expanded.insert(key.into(), value.clone());
        return Ok(());
    }
    active.insert(key);
    let mut out = String::new();
    let mut rest = value.as_str();
    while let Some((prefix, tail)) = rest.split_once('%') {
        let Some((name, suffix)) = tail.split_once('%') else {
            break;
        };
        out.push_str(prefix);
        if let Some((saved, _)) = values.get_key_value(&name.to_uppercase())
            && !active.contains(saved.as_str())
        {
            expand_saved(saved, values, expanded, active)?;
            out.push_str(&expanded[saved]);
        } else if let Ok(process_value) = std::env::var(name) {
            out.push_str(&process_value);
        } else {
            out.push('%');
            out.push_str(name);
            out.push('%');
        }
        if out.len() > 32767 * 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "展开后的环境变量过长",
            ));
        }
        rest = suffix;
    }
    out.push_str(rest);
    active.remove(key);
    expanded.insert(key.into(), out);
    Ok(())
}

#[cfg(windows)]
fn read_environment_key(
    hive: windows_sys::Win32::System::Registry::HKEY,
    path: &str,
    values: &mut std::collections::BTreeMap<String, (String, bool)>,
) -> io::Result<()> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::{
        Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
        },
        System::Registry::{
            HKEY, KEY_QUERY_VALUE, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegEnumValueW,
            RegOpenKeyExW, RegQueryInfoKeyW,
        },
    };
    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: 仅持有本次调用成功打开的句柄。
            unsafe { RegCloseKey(self.0) };
        }
    }
    let path: Vec<_> = path.encode_utf16().chain([0]).collect();
    let mut handle = null_mut();
    // SAFETY: 路径以 NUL 结束，handle 是有效输出地址，只申请读取值的权限。
    match unsafe { RegOpenKeyExW(hive, path.as_ptr(), 0, KEY_QUERY_VALUE, &mut handle) } {
        ERROR_SUCCESS => {}
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(()),
        code => return Err(io::Error::from_raw_os_error(code as i32)),
    }
    let key = Key(handle);
    let (mut max_name, mut max_bytes) = (0, 0);
    // SAFETY: 只取最长名称字符数和最长数据字节数。
    let code = unsafe {
        RegQueryInfoKeyW(
            key.0,
            null_mut(),
            null_mut(),
            null(),
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut max_name,
            &mut max_bytes,
            null_mut(),
            null_mut(),
        )
    };
    if code != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    let mut name = vec![0u16; max_name as usize + 1];
    let mut data = vec![0u16; (max_bytes as usize).div_ceil(2)];
    for i in 0.. {
        let (mut chars, mut bytes, mut ty) = (name.len() as u32, max_bytes, 0);
        // SAFETY: name、data 的容量分别覆盖传入的字符数、字节数；只读取成功返回的前缀。
        match unsafe {
            RegEnumValueW(
                key.0,
                i,
                name.as_mut_ptr(),
                &mut chars,
                null(),
                &mut ty,
                data.as_mut_ptr().cast(),
                &mut bytes,
            )
        } {
            ERROR_NO_MORE_ITEMS => break,
            ERROR_SUCCESS => {}
            code => return Err(io::Error::from_raw_os_error(code as i32)),
        }
        if chars == 0 || !matches!(ty, REG_SZ | REG_EXPAND_SZ) {
            continue;
        }
        if !bytes.is_multiple_of(2) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let name = String::from_utf16(&name[..chars as usize]).map_err(io::Error::other)?;
        let data = &data[..(bytes / 2) as usize];
        let end = data
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(data.len());
        let data = String::from_utf16(&data[..end]).map_err(io::Error::other)?;
        values.insert(name.to_uppercase(), (data, ty == REG_EXPAND_SZ));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(super) fn file_key(path: &Path) -> io::Result<String> {
    let file = File::open(path)?;
    // SAFETY: 全零是该结构体的有效初值，句柄在调用期间由 `file` 持有。
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &raw mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(format!(
        "{:08x}-{:08x}{:08x}",
        info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
    ))
}

/// 根据托盘图标矩形、显示器工作区、面板物理尺寸与 DPI 缩放计算面板左上角物理坐标。
///
/// 覆盖任务栏位于底、顶、左、右四边以及图标在工作区内（如溢出菜单或自动隐藏任务栏）的情形；
/// 所有坐标与尺寸均为物理像素，`scale_factor` 用于换算逻辑间距。
pub fn compute_panel_position(
    icon_rect: PhysicalRect,
    work_area: PhysicalRect,
    panel_size: PhysicalSize,
    scale_factor: f32,
) -> PhysicalPoint {
    let gap = (PANEL_GAP_LOGICAL * scale_factor.max(1.0)).round() as i32;
    let icon_center_x = icon_rect.x + icon_rect.width / 2;
    let icon_center_y = icon_rect.y + icon_rect.height / 2;

    let (raw_x, raw_y) = if icon_rect.y >= work_area.bottom() {
        // 任务栏在底部
        (
            icon_center_x - panel_size.width / 2,
            work_area.bottom() - panel_size.height - gap,
        )
    } else if icon_rect.bottom() <= work_area.y {
        // 任务栏在顶部
        (icon_center_x - panel_size.width / 2, work_area.y + gap)
    } else if icon_rect.right() <= work_area.x {
        // 任务栏在左侧
        (work_area.x + gap, icon_center_y - panel_size.height / 2)
    } else if icon_rect.x >= work_area.right() {
        // 任务栏在右侧
        (
            work_area.right() - panel_size.width - gap,
            icon_center_y - panel_size.height / 2,
        )
    } else {
        // 图标位于工作区内（例如溢出菜单或自动隐藏任务栏）
        let above_y = icon_rect.y - panel_size.height - gap;
        let y = if above_y >= work_area.y {
            above_y
        } else {
            icon_rect.bottom() + gap
        };
        (icon_center_x - panel_size.width / 2, y)
    };

    let x = clamp_axis(raw_x, work_area.x, work_area.width, panel_size.width, gap);
    let y = clamp_axis(raw_y, work_area.y, work_area.height, panel_size.height, gap);

    PhysicalPoint { x, y }
}

/// 小屏上先把窗口缩进可用工作区，再计算锚点；多出的额度行由界面滚动区承载。
pub fn fit_panel_bounds(
    anchor: PhysicalRect,
    work_area: PhysicalRect,
    desired: PhysicalSize,
    scale: f32,
) -> PhysicalRect {
    let margin = (PANEL_GAP_LOGICAL * scale.max(1.0)).round() as i32;
    let size = PhysicalSize {
        width: desired.width.min((work_area.width - 2 * margin).max(1)),
        height: desired.height.min((work_area.height - 2 * margin).max(1)),
    };
    let point = compute_panel_position(anchor, work_area, size, scale);
    PhysicalRect {
        x: point.x,
        y: point.y,
        width: size.width,
        height: size.height,
    }
}

/// 第一次显示前窗口还没有收到 DPI 事件，此时以托盘所在显示器为准。
#[cfg(target_os = "windows")]
pub fn tray_monitor_scale(anchor: PhysicalRect) -> Option<f32> {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let point = POINT {
        x: anchor.x + anchor.width / 2,
        y: anchor.y + anchor.height / 2,
    };
    let (mut x, mut y) = (0, 0);
    // SAFETY: 只查询托盘图标所在显示器；两个输出地址在调用期间有效。
    let result = unsafe {
        GetDpiForMonitor(
            MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST),
            MDT_EFFECTIVE_DPI,
            &raw mut x,
            &raw mut y,
        )
    };
    (result >= 0 && x != 0).then_some(x as f32 / 96.0)
}

/// 将无边框面板的位置和大小作为一次原生更新提交，不出现先变高、后上移的画面。
#[cfg(target_os = "windows")]
pub fn set_panel_bounds(window: &slint::Window, bounds: PhysicalRect) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};
    let hwnd = super::window_frame::win32_handle(window)?;
    // SAFETY: 句柄属于当前界面线程；不改 Z 序、不激活。
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            bounds.x,
            bounds.y,
            bounds.width,
            bounds.height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// 查询托盘图标所在显示器的工作区（不含任务栏），单位为物理像素；查询失败返回 `None`。
#[cfg(target_os = "windows")]
pub fn query_monitor_work_area(icon_rect: PhysicalRect) -> Option<PhysicalRect> {
    let pt = POINT {
        x: icon_rect.x + icon_rect.width / 2,
        y: icon_rect.y + icon_rect.height / 2,
    };

    // SAFETY: 调用标准 Win32 GDI 只读查询接口，结构体已完整初始化并设置 cbSize。
    unsafe {
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        if GetMonitorInfoW(monitor, &raw mut info) != 0 {
            let r = info.rcWork;
            return Some(PhysicalRect {
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
            });
        }
    }

    None
}

/// 查询 Windows “显示动画”系统开关；关闭动画时返回 `true`（减少动画）。
#[cfg(target_os = "windows")]
pub(super) fn reduce_motion_enabled() -> bool {
    let mut animations_enabled: i32 = 1;
    // SAFETY: 只读查询系统参数，`animations_enabled` 为有效的 `BOOL`（`i32`）输出缓冲。
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            (&raw mut animations_enabled).cast(),
            0,
        )
    };
    ok != 0 && animations_enabled == 0
}

/// 光标的屏幕物理坐标；系统取不到时（如锁屏）为 `None`。
#[cfg(target_os = "windows")]
pub fn cursor_position() -> Option<PhysicalPoint> {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` 是调用期间有效的输出缓冲。
    let ok = unsafe { GetCursorPos(&raw mut point) } != 0;
    ok.then_some(PhysicalPoint {
        x: point.x,
        y: point.y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PANEL_DEFAULT_LOGICAL_HEIGHT, PANEL_LOGICAL_WIDTH};

    #[test]
    fn anchored_panel_fits_a_short_high_dpi_work_area() {
        let work = PhysicalRect {
            x: 120,
            y: 80,
            width: 460,
            height: 730,
        };
        let desired = PhysicalSize {
            width: 630,
            height: 980,
        };
        for anchor in [
            PhysicalRect {
                x: 300,
                y: work.bottom(),
                width: 24,
                height: 24,
            },
            PhysicalRect {
                x: 300,
                y: work.y - 24,
                width: 24,
                height: 24,
            },
            PhysicalRect {
                x: work.x - 24,
                y: 300,
                width: 24,
                height: 24,
            },
            PhysicalRect {
                x: work.right(),
                y: 300,
                width: 24,
                height: 24,
            },
        ] {
            let bounds = fit_panel_bounds(anchor, work, desired, 1.75);
            assert_eq!(
                (bounds.x, bounds.y, bounds.width, bounds.height),
                (134, 94, 432, 702)
            );
            assert_inside_work_area(
                PhysicalPoint {
                    x: bounds.x,
                    y: bounds.y,
                },
                PhysicalSize {
                    width: bounds.width,
                    height: bounds.height,
                },
                work,
            );
        }
    }

    fn assert_inside_work_area(pos: PhysicalPoint, size: PhysicalSize, work: PhysicalRect) {
        assert!(
            pos.x >= work.x,
            "panel left {} < work_area left {}",
            pos.x,
            work.x
        );
        assert!(
            pos.y >= work.y,
            "panel top {} < work_area top {}",
            pos.y,
            work.y
        );
        assert!(
            pos.x + size.width <= work.right(),
            "panel right {} > work_area right {}",
            pos.x + size.width,
            work.right()
        );
        assert!(
            pos.y + size.height <= work.bottom(),
            "panel bottom {} > work_area bottom {}",
            pos.y + size.height,
            work.bottom()
        );
    }

    fn scaled_panel(scale: f32) -> PhysicalSize {
        PhysicalSize {
            width: (PANEL_LOGICAL_WIDTH * scale).round() as i32,
            height: (PANEL_DEFAULT_LOGICAL_HEIGHT * scale).round() as i32,
        }
    }

    #[test]
    fn taskbar_bottom_scales_100_150_200() {
        for (scale, work_w, work_h, bar_h) in [
            (1.0_f32, 1920, 1032, 48),
            (1.5_f32, 2880, 1548, 72),
            (2.0_f32, 3840, 2064, 96),
        ] {
            let work = PhysicalRect {
                x: 0,
                y: 0,
                width: work_w,
                height: work_h,
            };
            let icon = PhysicalRect {
                x: work_w - (120.0 * scale) as i32,
                y: work_h,
                width: (24.0 * scale) as i32,
                height: bar_h,
            };
            let panel = scaled_panel(scale);
            let gap = (PANEL_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_panel_position(icon, work, panel, scale);
            assert_inside_work_area(pos, panel, work);
            assert_eq!(pos.y, work.bottom() - panel.height - gap);
            assert_eq!(pos.x, work.right() - panel.width - gap);
        }
    }

    #[test]
    fn taskbar_top_scales_100_150_200() {
        for (scale, work_w, work_h, bar_h) in [
            (1.0_f32, 1920, 1032, 48),
            (1.5_f32, 2880, 1548, 72),
            (2.0_f32, 3840, 2064, 96),
        ] {
            let work = PhysicalRect {
                x: 0,
                y: bar_h,
                width: work_w,
                height: work_h,
            };
            let icon = PhysicalRect {
                x: work_w / 2,
                y: 0,
                width: (24.0 * scale) as i32,
                height: bar_h,
            };
            let panel = scaled_panel(scale);
            let gap = (PANEL_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_panel_position(icon, work, panel, scale);
            assert_inside_work_area(pos, panel, work);
            assert_eq!(pos.y, work.y + gap);
            assert_eq!(pos.x, icon.x + icon.width / 2 - panel.width / 2);
        }
    }

    #[test]
    fn taskbar_left_scales_100_150_200() {
        for (scale, work_w, work_h, bar_w) in [
            (1.0_f32, 1856, 1080, 64),
            (1.5_f32, 2784, 1620, 96),
            (2.0_f32, 3712, 2160, 128),
        ] {
            let work = PhysicalRect {
                x: bar_w,
                y: 0,
                width: work_w,
                height: work_h,
            };
            let icon = PhysicalRect {
                x: 0,
                y: work_h - (60.0 * scale) as i32,
                width: bar_w,
                height: (24.0 * scale) as i32,
            };
            let panel = scaled_panel(scale);
            let gap = (PANEL_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_panel_position(icon, work, panel, scale);
            assert_inside_work_area(pos, panel, work);
            assert_eq!(pos.x, work.x + gap);
            assert_eq!(pos.y, work.bottom() - panel.height - gap);
        }
    }

    #[test]
    fn taskbar_right_scales_100_150_200() {
        for (scale, work_w, work_h, bar_w) in [
            (1.0_f32, 1856, 1080, 64),
            (1.5_f32, 2784, 1620, 96),
            (2.0_f32, 3712, 2160, 128),
        ] {
            let work = PhysicalRect {
                x: 0,
                y: 0,
                width: work_w,
                height: work_h,
            };
            let icon = PhysicalRect {
                x: work_w,
                y: work_h / 2,
                width: bar_w,
                height: (24.0 * scale) as i32,
            };
            let panel = scaled_panel(scale);
            let gap = (PANEL_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_panel_position(icon, work, panel, scale);
            assert_inside_work_area(pos, panel, work);
            assert_eq!(pos.x, work.right() - panel.width - gap);
            assert_eq!(pos.y, icon.y + icon.height / 2 - panel.height / 2);
        }
    }

    #[test]
    fn secondary_monitor_negative_coordinates_all_edges() {
        let scale = 1.5_f32;
        let panel = scaled_panel(scale);
        let gap = (PANEL_GAP_LOGICAL * scale).round() as i32;

        let work_bottom = PhysicalRect {
            x: -2560,
            y: -1440,
            width: 2560,
            height: 1368,
        };
        let icon_bottom = PhysicalRect {
            x: -200,
            y: -72,
            width: 36,
            height: 72,
        };
        let pos_bottom = compute_panel_position(icon_bottom, work_bottom, panel, scale);
        assert_inside_work_area(pos_bottom, panel, work_bottom);
        assert_eq!(pos_bottom.y, work_bottom.bottom() - panel.height - gap);

        let work_top = PhysicalRect {
            x: -2560,
            y: -1368,
            width: 2560,
            height: 1368,
        };
        let icon_top = PhysicalRect {
            x: -1280,
            y: -1440,
            width: 36,
            height: 72,
        };
        let pos_top = compute_panel_position(icon_top, work_top, panel, scale);
        assert_inside_work_area(pos_top, panel, work_top);
        assert_eq!(pos_top.y, work_top.y + gap);

        let work_left = PhysicalRect {
            x: -2464,
            y: -1440,
            width: 2464,
            height: 1440,
        };
        let icon_left = PhysicalRect {
            x: -2560,
            y: -720,
            width: 96,
            height: 36,
        };
        let pos_left = compute_panel_position(icon_left, work_left, panel, scale);
        assert_inside_work_area(pos_left, panel, work_left);
        assert_eq!(pos_left.x, work_left.x + gap);

        let work_right = PhysicalRect {
            x: -2560,
            y: -1440,
            width: 2464,
            height: 1440,
        };
        let icon_right = PhysicalRect {
            x: -96,
            y: -720,
            width: 96,
            height: 36,
        };
        let pos_right = compute_panel_position(icon_right, work_right, panel, scale);
        assert_inside_work_area(pos_right, panel, work_right);
        assert_eq!(pos_right.x, work_right.right() - panel.width - gap);
    }

    #[test]
    fn icon_inside_work_area_places_above_or_below() {
        let work = PhysicalRect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let panel = scaled_panel(1.0);
        let gap = PANEL_GAP_LOGICAL as i32;

        // 溢出菜单在工作区下半部 → 面板放图标上方
        let lower_icon = PhysicalRect {
            x: 1600,
            y: 900,
            width: 24,
            height: 24,
        };
        let pos_lower = compute_panel_position(lower_icon, work, panel, 1.0);
        assert_inside_work_area(pos_lower, panel, work);
        assert_eq!(pos_lower.y, lower_icon.y - panel.height - gap);

        // 图标靠近工作区顶部（上方放不下） → 面板放图标下方
        let upper_icon = PhysicalRect {
            x: 1600,
            y: 20,
            width: 24,
            height: 24,
        };
        let pos_upper = compute_panel_position(upper_icon, work, panel, 1.0);
        assert_inside_work_area(pos_upper, panel, work);
        assert_eq!(pos_upper.y, upper_icon.bottom() + gap);
    }

    #[test]
    fn small_work_area_clamps_without_panic() {
        let work = PhysicalRect {
            x: 100,
            y: 50,
            width: 300,
            height: 200,
        };
        let icon = PhysicalRect {
            x: 200,
            y: 250,
            width: 24,
            height: 40,
        };
        let panel = PhysicalSize {
            width: 360,
            height: 240,
        };

        let pos = compute_panel_position(icon, work, panel, 0.5);
        assert_eq!(pos, PhysicalPoint { x: 100, y: 50 });
    }
}
