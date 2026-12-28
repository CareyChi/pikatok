//! 主窗口缩放时限制系统复制旧客户区。

use std::io;

#[cfg(target_os = "windows")]
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::atomic::{AtomicIsize, Ordering},
};
#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Dwm::DwmFlush,
    UI::WindowsAndMessaging::{
        CallWindowProcW, GWLP_WNDPROC, GetWindowRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
        HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, NCCALCSIZE_PARAMS, SC_MOVE,
        SetWindowLongPtrW, WM_EXITSIZEMOVE, WM_MOVING, WM_NCACTIVATE, WM_NCCALCSIZE, WM_NCHITTEST,
        WM_NCPAINT, WM_PAINT, WM_SYSCOMMAND, WVR_VALIDRECTS,
    },
};

#[cfg(target_os = "windows")]
static ORIGINAL_PROC: AtomicIsize = AtomicIsize::new(0);

#[cfg(target_os = "windows")]
type PaintCallback = Box<dyn FnOnce(io::Result<()>)>;

#[cfg(target_os = "windows")]
struct PaintWaiter {
    callback: PaintCallback,
    skip_dwm_flush: bool,
}

#[cfg(target_os = "windows")]
thread_local! {
    static RESIZE_LOCKED: Cell<bool> = const { Cell::new(false) };
    static LOCK_ENTERED: RefCell<Option<Rc<dyn Fn()>>> = const { RefCell::new(None) };
    static MOVE_FINISHED: RefCell<Option<Box<dyn Fn()>>> = const { RefCell::new(None) };
    static MOVE_ALLOWED: RefCell<Option<Box<dyn Fn() -> bool>>> = const { RefCell::new(None) };
    static FIRST_PAINT: RefCell<Option<PaintWaiter>> = const { RefCell::new(None) };
}

pub fn lock_main_window_resize(locked: bool) {
    #[cfg(target_os = "windows")]
    if !RESIZE_LOCKED.replace(locked) && locked {
        // 先释放借用；收尾时的窗口消息可能重入。
        let callback = LOCK_ENTERED.with_borrow(Clone::clone);
        if let Some(callback) = callback {
            callback();
        }
    }
    #[cfg(target_os = "linux")]
    let _ = locked;
}

#[cfg(target_os = "windows")]
pub fn on_main_resize_locked(callback: impl Fn() + 'static) {
    LOCK_ENTERED.set(Some(Rc::new(callback)));
}

#[cfg(target_os = "windows")]
pub fn on_update_window_move_allowed(callback: impl Fn() -> bool + 'static) {
    MOVE_ALLOWED.set(Some(Box::new(callback)));
}

#[cfg(target_os = "windows")]
pub fn on_update_window_move_finished(callback: impl Fn() + 'static) {
    MOVE_FINISHED.with(|slot| *slot.borrow_mut() = Some(Box::new(callback)));
}

/// 窗口显示并置顶后，等待下一次原生绘制完成。
///
/// 登记时若主窗口正遮蔽等待合成，首帧 `WM_PAINT` 返回后直接回调而跳过 `DwmFlush`；
/// 更新卡片交接未遮蔽窗口，仍保留 `DwmFlush` 与原时序。
#[cfg(target_os = "windows")]
pub fn on_first_handoff_paint(callback: impl FnOnce(io::Result<()>) + 'static) {
    set_first_paint(callback, super::window_frame::has_cloaked_window());
}

#[cfg(target_os = "windows")]
fn set_first_paint(callback: impl FnOnce(io::Result<()>) + 'static, skip_dwm_flush: bool) {
    FIRST_PAINT.set(Some(PaintWaiter {
        callback: Box::new(callback),
        skip_dwm_flush,
    }));
}

#[cfg(target_os = "windows")]
fn take_paint_callback(msg: u32) -> Option<PaintWaiter> {
    if msg == WM_PAINT {
        FIRST_PAINT.take()
    } else {
        None
    }
}

#[cfg(target_os = "windows")]
fn resize_hit_test(result: LRESULT, locked: bool) -> LRESULT {
    if locked
        && matches!(
            result.0 as u32,
            HTLEFT
                | HTRIGHT
                | HTTOP
                | HTTOPLEFT
                | HTTOPRIGHT
                | HTBOTTOM
                | HTBOTTOMLEFT
                | HTBOTTOMRIGHT
        )
    {
        return LRESULT(HTCLIENT as isize);
    }
    result
}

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
    // 安装开始后拒绝新的系统移动命令，并冻结下载期间已经开始的原生拖动，
    // 保证交接前捕获的最终矩形在旧窗口上不再改变。
    if (msg == WM_SYSCOMMAND && wparam.0 & 0xfff0 == SC_MOVE as usize || msg == WM_MOVING)
        && !MOVE_ALLOWED.with_borrow(|allowed| allowed.as_ref().is_none_or(|allowed| allowed()))
    {
        if msg == WM_SYSCOMMAND {
            return LRESULT(0);
        }
        // SAFETY: WM_MOVING 的 lParam 指向系统提供的可写 RECT，返回 TRUE 使用修改后的矩形。
        let rect = unsafe { &mut *(lparam.0 as *mut RECT) };
        // SAFETY: hwnd 是当前窗口句柄，rect 是上述可写的系统矩形。
        if unsafe { GetWindowRect(hwnd, rect) }.is_ok() {
            return LRESULT(1);
        }
    }
    // 原窗口过程可能重入。先取走本次绘制的回调，等它返回后再确认呈现。
    let first_paint = take_paint_callback(msg);
    // 更新卡片自绘边框。切换 DWM 策略 / 窗口区域时，不让经典非客户区抢画激活色。
    // WM_NCACTIVATE 的 -1 仅禁止系统重画非客户区，激活/失焦消息仍交给原过程。
    let lparam = match (RESIZE_LOCKED.get(), msg) {
        (true, WM_NCPAINT) => return LRESULT(0),
        (true, WM_NCACTIVATE) => LPARAM(-1),
        _ => lparam,
    };
    // SAFETY: 除上述 Win32 约定的标志外，窗口消息及参数原样传递。
    let result = unsafe { CallWindowProcW(Some(original), hwnd, msg, wparam, lparam) };
    if let Some(waiter) = first_paint {
        let result = if waiter.skip_dwm_flush {
            Ok(())
        } else {
            // SAFETY: 在绘制线程上同步等待 DWM，调用无指针参数。
            unsafe { DwmFlush() }.map_err(io::Error::other)
        };
        (waiter.callback)(result);
    }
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
    if msg == WM_NCHITTEST {
        return resize_hit_test(result, RESIZE_LOCKED.get());
    }
    if msg == WM_EXITSIZEMOVE && RESIZE_LOCKED.get() {
        MOVE_FINISHED.with(|slot| {
            if let Some(callback) = slot.borrow().as_ref() {
                callback();
            }
        });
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

    thread_local! {
        static ORIGINAL_PAINTS: Cell<u32> = const { Cell::new(0) };
        static READY_CALLBACKS: Cell<u32> = const { Cell::new(0) };
    }
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn hit_test_blocks_only_resize_edges_while_locked() {
        for edge in [
            HTLEFT,
            HTRIGHT,
            HTTOP,
            HTTOPLEFT,
            HTTOPRIGHT,
            HTBOTTOM,
            HTBOTTOMLEFT,
            HTBOTTOMRIGHT,
        ] {
            let edge = LRESULT(edge as isize);
            assert_eq!(resize_hit_test(edge, true), LRESULT(HTCLIENT as isize));
            assert_eq!(resize_hit_test(edge, false), edge);
        }
        let caption = LRESULT(windows::Win32::UI::WindowsAndMessaging::HTCAPTION as isize);
        assert_eq!(resize_hit_test(caption, true), caption);
    }

    unsafe extern "system" fn original_proc(
        _hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_PAINT {
            ORIGINAL_PAINTS.set(ORIGINAL_PAINTS.get() + 1);
        }
        if msg == WM_NCACTIVATE {
            return LRESULT(lparam.0);
        }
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
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ORIGINAL_PAINTS.set(0);
        READY_CALLBACKS.set(0);
        assert!(install_on_handle(HWND::default()).is_err());
        ORIGINAL_PROC.store(original_proc as *const () as isize, Ordering::SeqCst);
        on_first_handoff_paint(|_| {
            assert_eq!(ORIGINAL_PAINTS.get(), 1);
            READY_CALLBACKS.set(READY_CALLBACKS.get() + 1);
        });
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
            lock_main_window_resize(true);
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_NCPAINT, WPARAM(1), LPARAM(0)),
                LRESULT(0)
            );
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_NCACTIVATE, WPARAM(1), LPARAM(0)),
                LRESULT(-1)
            );
            lock_main_window_resize(false);
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_NCPAINT, WPARAM(1), LPARAM(0)),
                LRESULT(42)
            );
            on_update_window_move_allowed(|| false);
            let move_command = WPARAM(SC_MOVE as usize | 2);
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_SYSCOMMAND, move_command, LPARAM(0)),
                LRESULT(0)
            );
            let size_command = WPARAM(windows::Win32::UI::WindowsAndMessaging::SC_SIZE as usize);
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_SYSCOMMAND, size_command, LPARAM(0)),
                LRESULT(42)
            );
            on_update_window_move_allowed(|| true);
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_SYSCOMMAND, move_command, LPARAM(0)),
                LRESULT(42)
            );
            assert_eq!(READY_CALLBACKS.get(), 0);
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_PAINT, WPARAM(0), LPARAM(0)),
                LRESULT(42)
            );
            assert_eq!(READY_CALLBACKS.get(), 1);
            resize_frame_proc(HWND::default(), WM_PAINT, WPARAM(0), LPARAM(0));
            assert_eq!(READY_CALLBACKS.get(), 1);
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

    #[test]
    fn first_paint_skip_flush_invokes_callback_once_after_original_proc() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ORIGINAL_PAINTS.set(0);
        READY_CALLBACKS.set(0);
        ORIGINAL_PROC.store(original_proc as *const () as isize, Ordering::SeqCst);
        set_first_paint(
            |result| {
                assert!(result.is_ok());
                assert_eq!(ORIGINAL_PAINTS.get(), 1);
                READY_CALLBACKS.set(READY_CALLBACKS.get() + 1);
            },
            true,
        );
        // SAFETY: 测试窗口过程不使用句柄，消息参数符合 WM_PAINT 约定。
        unsafe {
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_PAINT, WPARAM(0), LPARAM(0)),
                LRESULT(42)
            );
            assert_eq!(READY_CALLBACKS.get(), 1);
            assert_eq!(
                resize_frame_proc(HWND::default(), WM_PAINT, WPARAM(0), LPARAM(0)),
                LRESULT(42)
            );
            assert_eq!(READY_CALLBACKS.get(), 1);
        }
        ORIGINAL_PROC.store(0, Ordering::SeqCst);
    }
}
