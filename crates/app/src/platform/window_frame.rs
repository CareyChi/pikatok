//! 窗口圆角与外边框（ui.md §4）：Windows 11 交给系统合成器绘制，其他系统由界面绘制；
//! 以及 Windows 上的整窗不透明度与不抢焦点置顶。

use std::io;

#[cfg(target_os = "windows")]
use std::{
    cell::RefCell,
    sync::atomic::{AtomicIsize, Ordering},
};

#[cfg(target_os = "windows")]
static SUPPRESSED_HWND: AtomicIsize = AtomicIsize::new(0);
#[cfg(target_os = "windows")]
static CLOAKED_HWND: AtomicIsize = AtomicIsize::new(0);

#[cfg(target_os = "windows")]
thread_local! {
    /// 记录各窗口已交给 DWM 的边框色（`COLORREF`），值未变时跳过重复系统调用。
    static APPLIED_FRAMES: RefCell<Vec<(isize, u32)>> = const { RefCell::new(Vec::new()) };
}

#[cfg(target_os = "windows")]
pub(super) fn has_cloaked_window() -> bool {
    CLOAKED_HWND.load(Ordering::SeqCst) != 0
}

#[cfg(target_os = "windows")]
fn cached_frame_matches(hwnd: isize, color: u32) -> bool {
    APPLIED_FRAMES.with_borrow(|frames| frames.contains(&(hwnd, color)))
}

#[cfg(target_os = "windows")]
fn record_applied_frame(hwnd: isize, color: u32) {
    APPLIED_FRAMES.with_borrow_mut(|frames| {
        if let Some((_, saved)) = frames.iter_mut().find(|(id, _)| *id == hwnd) {
            *saved = color;
        } else {
            frames.push((hwnd, color));
        }
    });
}

#[cfg(target_os = "windows")]
fn invalidate_applied_frame(hwnd: isize) {
    APPLIED_FRAMES.with_borrow_mut(|frames| frames.retain(|(id, _)| *id != hwnd));
}

/// 将客户区逻辑坐标转换为相对窗口矩形的物理坐标后设置裁剪区域。
#[cfg(target_os = "windows")]
pub fn set_window_region(
    window: &slint::Window,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
) -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::{POINT, RECT},
        Graphics::Gdi::{ClientToScreen, CreateRoundRectRgn, DeleteObject, SetWindowRgn},
        UI::WindowsAndMessaging::GetWindowRect,
    };

    let hwnd = win32_handle(window)?;
    let scale = window.scale_factor();
    let px = |length: f32| (length * scale).round() as i32;
    let mut frame = RECT::default();
    let mut client = POINT::default();
    // SAFETY: 窗口属于当前界面线程，输出指针在调用期间有效。
    unsafe {
        if GetWindowRect(hwnd, &mut frame) == 0 || ClientToScreen(hwnd, &mut client) == 0 {
            return Err(io::Error::last_os_error());
        }
        let dx = client.x - frame.left;
        let dy = client.y - frame.top;
        let diameter = px(2.0 * radius);
        let region = CreateRoundRectRgn(
            dx + px(x),
            dy + px(y),
            dx + px(x + width),
            dy + px(y + height),
            diameter,
            diameter,
        );
        if region.is_null() {
            return Err(io::Error::last_os_error());
        }
        if SetWindowRgn(hwnd, region, 1) == 0 {
            let error = io::Error::last_os_error();
            DeleteObject(region);
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn clear_window_region(window: &slint::Window) -> io::Result<()> {
    use windows_sys::Win32::Graphics::Gdi::SetWindowRgn;

    let hwnd = win32_handle(window)?;
    // SAFETY: 空区域清除窗口裁剪，句柄属于当前界面线程。
    if unsafe { SetWindowRgn(hwnd, std::ptr::null_mut(), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn disable_window_transitions(window: &slint::Window, disabled: bool) -> io::Result<()> {
    use windows::Win32::{
        Foundation::HWND,
        Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute},
    };

    let hwnd = HWND(win32_handle(window)?);
    let disabled = windows::core::BOOL::from(disabled);
    // SAFETY: 系统只在调用期间读取与指定属性匹配的 BOOL。
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            std::ptr::from_ref(&disabled).cast(),
            size_of_val(&disabled) as u32,
        )
    }
    .map_err(io::Error::other)
}

#[cfg(target_os = "linux")]
pub fn set_window_region(
    _window: &slint::Window,
    _x: f32,
    _y: f32,
    _width: f32,
    _height: f32,
    _radius: f32,
) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn clear_window_region(_window: &slint::Window) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn disable_window_transitions(_window: &slint::Window, _disabled: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(target_os = "windows")]
pub(super) fn win32_handle(window: &slint::Window) -> io::Result<*mut std::ffi::c_void> {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };

    window
        .with_winit_window(
            |w| match w.window_handle().map_err(io::Error::other)?.as_raw() {
                RawWindowHandle::Win32(win32) => Ok(win32.hwnd.get() as *mut _),
                _ => Err(io::Error::other("窗口句柄不是 Win32 类型")),
            },
        )
        .ok_or_else(|| io::Error::other("原生窗口尚未创建"))?
}

/// 设置分层窗口不透明度：电量面板渐变；主窗口用全不透明的分层表面作为合成源（ui.md §2.3）。
///
/// 显示窗口时扩展样式会被重写，须在 `show` 之后调用。
#[cfg(target_os = "windows")]
pub fn set_window_alpha(window: &slint::Window, alpha: u8) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongW,
        WS_EX_LAYERED,
    };

    let hwnd = win32_handle(window)?;
    let layered = WS_EX_LAYERED as i32;
    // SAFETY: 句柄属于界面线程上存活的窗口，调用不涉及指针参数。
    let ok = unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        if style & layered == 0 {
            SetWindowLongW(hwnd, GWL_EXSTYLE, style | layered);
        }
        SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 移除窗口的 `WS_EX_LAYERED` 样式，恢复普通窗口绘制与系统隐藏动画。
#[cfg(target_os = "windows")]
pub fn clear_window_alpha(window: &slint::Window) -> io::Result<()> {
    use windows_sys::Win32::{
        Foundation::SetLastError,
        UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongW, SetWindowLongW, WS_EX_LAYERED},
    };

    let hwnd = win32_handle(window)?;
    let layered = WS_EX_LAYERED as i32;
    // SAFETY: 句柄属于界面线程上存活的窗口，调用不涉及指针参数。
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        if style & layered == 0 {
            return Ok(());
        }
        SetLastError(0);
        if SetWindowLongW(hwnd, GWL_EXSTYLE, style & !layered) == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error().unwrap_or(0) != 0 {
                return Err(error);
            }
        }
    }
    Ok(())
}

/// 通过 DWM 遮蔽或解除遮蔽窗口；合成动画期间真实主窗继续绘制但不直接显示。
#[cfg(target_os = "windows")]
pub fn set_window_cloaked(window: &slint::Window, cloaked: bool) -> io::Result<()> {
    use windows::Win32::{Foundation::HWND, Graphics::Dwm::DWMWA_CLOAK};

    let hwnd = HWND(win32_handle(window)?);
    let cloaked_flag = windows::core::BOOL::from(cloaked);
    let result = set_attribute(hwnd, DWMWA_CLOAK, &cloaked_flag).map_err(io::Error::other);
    if result.is_ok() {
        if cloaked {
            CLOAKED_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        } else {
            let _ = CLOAKED_HWND.compare_exchange(
                hwnd.0 as isize,
                0,
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        }
    }
    result
}

/// 遮蔽或解除遮蔽弹出窗口（托盘菜单、电量面板），内容画完前不在屏幕上出现。
/// 与 `set_window_cloaked` 不同，不记录遮蔽状态，不影响主窗口与更新卡片的首帧等待。
#[cfg(target_os = "windows")]
pub fn set_popup_cloaked(window: &slint::Window, cloaked: bool) -> io::Result<()> {
    use windows::Win32::{Foundation::HWND, Graphics::Dwm::DWMWA_CLOAK};

    let hwnd = HWND(win32_handle(window)?);
    set_attribute(hwnd, DWMWA_CLOAK, &windows::core::BOOL::from(cloaked)).map_err(io::Error::other)
}

/// 在已有 HWND 上以不激活方式恢复最小化。
#[cfg(windows)]
pub fn show_minimized_without_activation(window: &slint::Window) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SW_SHOWMINNOACTIVE, ShowWindow};
    let handle = win32_handle(window)?;
    // SAFETY: 句柄属于界面线程上的窗口；ShowWindow 返回此前的可见状态。
    unsafe {
        ShowWindow(handle, SW_SHOWMINNOACTIVE);
    }
    Ok(())
}

/// 把置顶窗口提到最上层，不改变焦点。
#[cfg(target_os = "windows")]
pub fn raise_window(window: &slint::Window) -> io::Result<()> {
    set_window_topmost(window, true)
}

#[cfg(target_os = "windows")]
pub fn set_window_topmost(window: &slint::Window, topmost: bool) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };

    let hwnd = win32_handle(window)?;
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    let order = if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    // SAFETY: 句柄属于界面线程上存活的窗口，调用不涉及指针参数。
    if unsafe { SetWindowPos(hwnd, order, 0, 0, 0, 0, flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(super) fn set_attribute<T>(
    hwnd: windows::Win32::Foundation::HWND,
    attribute: windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE,
    value: &T,
) -> windows::core::Result<()> {
    // SAFETY: 指针与长度来自同一个存活的引用，系统只在调用期间读取。
    unsafe {
        windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            attribute,
            std::ptr::from_ref(value).cast(),
            size_of::<T>() as u32,
        )
    }
}

#[cfg(target_os = "windows")]
pub fn set_window_chrome(
    window: &slint::Window,
    enabled: bool,
    border: slint::Color,
) -> io::Result<()> {
    use windows::Win32::{
        Foundation::{E_INVALIDARG, HWND},
        Graphics::Dwm::{
            DWMNCRP_DISABLED, DWMNCRP_USEWINDOWSTYLE, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE,
            DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
        },
    };

    let hwnd = HWND(win32_handle(window)?);
    invalidate_applied_frame(hwnd.0 as isize);
    if enabled {
        SUPPRESSED_HWND.store(0, Ordering::SeqCst);
        // 先指定主题边框与圆角，再让合成器接管，不暴露默认激活色。
        let frame = apply_window_frame(window, border);
        set_attribute(hwnd, DWMWA_NCRENDERING_POLICY, &DWMNCRP_USEWINDOWSTYLE)
            .map_err(io::Error::other)?;
        frame?;
    } else {
        // Windows 10 没有边框色与圆角属性，设置返回 E_INVALIDARG 时忽略。
        match set_attribute(hwnd, DWMWA_BORDER_COLOR, &DWMWA_COLOR_NONE) {
            Err(error) if error.code() == E_INVALIDARG => {}
            result => result.map_err(io::Error::other)?,
        }
        match set_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_DONOTROUND) {
            Err(error) if error.code() == E_INVALIDARG => {}
            result => result.map_err(io::Error::other)?,
        }
        set_attribute(hwnd, DWMWA_NCRENDERING_POLICY, &DWMNCRP_DISABLED)
            .map_err(io::Error::other)?;
        SUPPRESSED_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn set_window_chrome(
    _window: &slint::Window,
    _enabled: bool,
    _border: slint::Color,
) -> io::Result<()> {
    Ok(())
}

/// 让系统合成器给窗口画圆角和 `border` 色的 1 px 外边框；`border` 的透明度不生效。
///
/// 返回 `Ok(true)` 表示合成器已接管，界面不再自画边框；`Ok(false)` 表示当前系统版本
/// 不支持（Windows 10），由界面画 1 px 直角边框。主题切换后再次调用即可更新颜色。
/// 须在界面线程、原生窗口创建之后调用，取不到窗口句柄时返回错误。
#[cfg(target_os = "windows")]
pub fn apply_window_frame(window: &slint::Window, border: slint::Color) -> io::Result<bool> {
    use windows::Win32::{
        Foundation::{E_INVALIDARG, HWND},
        Graphics::Dwm::{DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND},
    };

    let hwnd = HWND(win32_handle(window)?);
    let hwnd_key = hwnd.0 as isize;
    if hwnd_key == SUPPRESSED_HWND.load(Ordering::SeqCst) {
        return Ok(true);
    }
    let color = colorref(border);
    if cached_frame_matches(hwnd_key, color) {
        return Ok(true);
    }

    // Windows 11 之前的系统不认识圆角与边框色属性，对有效窗口返回 E_INVALIDARG。
    match set_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND) {
        Err(error) if error.code() == E_INVALIDARG => return Ok(false),
        result => result.map_err(io::Error::other)?,
    }
    set_attribute(hwnd, DWMWA_BORDER_COLOR, &color).map_err(io::Error::other)?;
    record_applied_frame(hwnd_key, color);
    Ok(true)
}

/// Linux 没有该能力：恒返回 `Ok(false)`，由界面画 1 px 直角边框。
#[cfg(target_os = "linux")]
pub fn apply_window_frame(_window: &slint::Window, _border: slint::Color) -> io::Result<bool> {
    Ok(false)
}

/// Win32 `COLORREF` 的字节布局为 `0x00BBGGRR`。
#[cfg(any(target_os = "windows", test))]
fn colorref(color: slint::Color) -> u32 {
    u32::from_le_bytes([color.red(), color.green(), color.blue(), 0])
}

#[cfg(test)]
mod tests {
    use super::colorref;

    #[test]
    fn colorref_orders_channels_as_bgr_and_drops_alpha() {
        let color = slint::Color::from_argb_u8(0x80, 0x9C, 0x92, 0x84);
        assert_eq!(colorref(color), 0x0084_929C);
    }
}
