//! 窗口圆角与外边框（ui.md §4）：Windows 11 交给系统合成器绘制，其他系统由界面绘制；
//! 以及 Windows 上的整窗不透明度与不抢焦点置顶。

use std::io;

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

/// 同时设置窗口的物理位置与尺寸。
#[cfg(target_os = "windows")]
pub fn set_window_rect(window: &slint::Window, rect: super::PhysicalRect) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos};

    let hwnd = win32_handle(window)?;
    // SAFETY: 句柄属于界面线程上存活的窗口，调用不涉及指针参数。
    if unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            rect.x,
            rect.y,
            rect.width,
            rect.height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 非 Windows 平台依次设置物理尺寸与位置。
#[cfg(target_os = "linux")]
pub fn set_window_rect(window: &slint::Window, rect: super::PhysicalRect) -> io::Result<()> {
    window.set_size(slint::WindowSize::Physical(slint::PhysicalSize::new(
        rect.width as u32,
        rect.height as u32,
    )));
    window.set_position(slint::WindowPosition::Physical(
        slint::PhysicalPosition::new(rect.x, rect.y),
    ));
    Ok(())
}

/// 整个窗口（含系统画的边框）的不透明度，用于电量面板渐显渐隐（ui.md §2.3）。
///
/// 显示窗口时扩展样式会被重写，须在 `show` 之后调用。
#[cfg(target_os = "windows")]
pub fn set_window_alpha(window: &slint::Window, alpha: u8) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongW,
        WS_EX_LAYERED,
    };

    let hwnd = win32_handle(window)?;
    // SAFETY: 句柄属于界面线程上存活的窗口，调用不涉及指针参数。
    let ok = unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        SetWindowLongW(hwnd, GWL_EXSTYLE, style | WS_EX_LAYERED as i32);
        SetLayeredWindowAttributes(hwnd, 0, alpha, LWA_ALPHA)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// 把置顶窗口提到最上层，不改变焦点。
#[cfg(target_os = "windows")]
pub fn raise_window(window: &slint::Window) -> io::Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };

    let hwnd = win32_handle(window)?;
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    // SAFETY: 句柄属于界面线程上存活的窗口，调用不涉及指针参数。
    if unsafe { SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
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
        Graphics::Dwm::{
            DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
            DwmSetWindowAttribute,
        },
    };

    fn set_attribute<T>(
        hwnd: HWND,
        attribute: DWMWINDOWATTRIBUTE,
        value: &T,
    ) -> windows::core::Result<()> {
        // SAFETY: 指针与长度来自同一个存活的引用，系统只在调用期间读取。
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute,
                std::ptr::from_ref(value).cast(),
                size_of::<T>() as u32,
            )
        }
    }

    let hwnd = HWND(win32_handle(window)?);

    // Windows 11 之前的系统不认识圆角与边框色属性，对有效窗口返回 E_INVALIDARG。
    match set_attribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND) {
        Err(error) if error.code() == E_INVALIDARG => return Ok(false),
        result => result.map_err(io::Error::other)?,
    }
    set_attribute(hwnd, DWMWA_BORDER_COLOR, &colorref(border)).map_err(io::Error::other)?;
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
