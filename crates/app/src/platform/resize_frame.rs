//! 主窗口缩放时限制系统复制旧客户区。

use std::io;

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicIsize, Ordering};
#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    UI::WindowsAndMessaging::{
        CallWindowProcW, GWLP_WNDPROC, NCCALCSIZE_PARAMS, SetWindowLongPtrW, WM_NCCALCSIZE,
        WVR_VALIDRECTS,
    },
};

#[cfg(target_os = "windows")]
static ORIGINAL_PROC: AtomicIsize = AtomicIsize::new(0);

#[cfg(target_os = "windows")]
pub fn install_resize_frame(window: &slint::Window) -> io::Result<()> {
    if ORIGINAL_PROC.load(Ordering::SeqCst) != 0 {
        return Ok(());
    }
    let hwnd = HWND(super::window_frame::win32_handle(window)?);
    install_on_handle(hwnd)
}

#[cfg(target_os = "windows")]
fn install_on_handle(hwnd: HWND) -> io::Result<()> {
    // SAFETY: 句柄属于界面线程上存活的主窗口，窗口过程具有系统要求的签名。
    let original =
        unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, resize_frame_proc as *const () as isize) };
    if original == 0 {
        return Err(io::Error::last_os_error());
    }
    ORIGINAL_PROC.store(original, Ordering::SeqCst);
    Ok(())
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn resize_frame_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: 安装时保存了该窗口原有的窗口过程，其签名由 Win32 保证。
    let original = unsafe {
        std::mem::transmute::<isize, unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT>(
            ORIGINAL_PROC.load(Ordering::SeqCst),
        )
    };
    // SAFETY: 窗口消息及参数原样传递给原窗口过程。
    let result = unsafe { CallWindowProcW(Some(original), hwnd, msg, wparam, lparam) };
    if msg == WM_NCCALCSIZE && wparam.0 != 0 {
        // SAFETY: 此消息的非零 wParam 保证 lParam 指向可写的 NCCALCSIZE_PARAMS。
        let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
        let client = params.rgrc[0];
        // B10：只复制一个像素，避免旧客户区在软件重绘前偏移跳动。
        let valid = RECT {
            left: client.left,
            top: client.top,
            right: client.left + 1,
            bottom: client.top + 1,
        };
        params.rgrc[1] = valid;
        params.rgrc[2] = valid;
        return LRESULT(WVR_VALIDRECTS as isize);
    }
    result
}

#[cfg(target_os = "linux")]
pub fn install_resize_frame(_window: &slint::Window) -> io::Result<()> {
    Ok(())
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    unsafe extern "system" fn original_proc(
        _hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCALCSIZE && wparam.0 != 0 {
            // SAFETY: 测试传入有效且可写的 NCCALCSIZE_PARAMS。
            let params = unsafe { &mut *(lparam.0 as *mut NCCALCSIZE_PARAMS) };
            params.rgrc[0] = RECT {
                left: -10,
                top: 20,
                right: 300,
                bottom: 400,
            };
        }
        LRESULT(42)
    }

    #[test]
    fn forwards_messages_and_limits_valid_rectangles() {
        assert!(install_on_handle(HWND::default()).is_err());
        ORIGINAL_PROC.store(original_proc as *const () as isize, Ordering::SeqCst);
        let mut params = NCCALCSIZE_PARAMS::default();
        let ptr = LPARAM(std::ptr::from_mut(&mut params) as isize);
        // SAFETY: 测试窗口过程不使用句柄，消息参数符合所测消息的约定。
        unsafe {
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_NCCALCSIZE, WPARAM(0), ptr),
                LRESULT(42)
            );
            assert_eq!(
                resize_frame_proc(HWND::default(), 0, WPARAM(1), ptr),
                LRESULT(42)
            );
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_NCCALCSIZE, WPARAM(1), ptr),
                LRESULT(WVR_VALIDRECTS as isize)
            );
        }
        assert_eq!(
            params.rgrc[0],
            RECT {
                left: -10,
                top: 20,
                right: 300,
                bottom: 400,
            }
        );
        let valid = RECT {
            left: -10,
            top: 20,
            right: -9,
            bottom: 21,
        };
        assert_eq!(params.rgrc[1], valid);
        assert_eq!(params.rgrc[2], valid);
        ORIGINAL_PROC.store(0, Ordering::SeqCst);
    }
}
