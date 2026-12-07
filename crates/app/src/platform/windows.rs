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
    SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
};

use super::{PANEL_GAP_LOGICAL, PhysicalPoint, PhysicalRect, PhysicalSize, clamp_axis};

#[cfg(target_os = "windows")]
pub(super) fn initialize() {}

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

/// 查询托盘图标所在显示器的工作区（不含任务栏），单位为物理像素。
#[cfg(target_os = "windows")]
pub fn query_monitor_work_area(icon_rect: PhysicalRect) -> PhysicalRect {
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
            return PhysicalRect {
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
            };
        }
    }

    PhysicalRect {
        x: 0,
        y: 0,
        width: 1920,
        height: 1040,
    }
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

/// 点是否落在矩形内（右、下边界不含，与 Win32 屏幕坐标一致）。
fn rect_contains(rect: PhysicalRect, point: PhysicalPoint) -> bool {
    point.x >= rect.x && point.x < rect.right() && point.y >= rect.y && point.y < rect.bottom()
}

/// 这次鼠标按下是否应隐藏面板：落在面板外，且不在忽略矩形（托盘图标）内。
pub fn is_dismiss_click(
    panel: PhysicalRect,
    ignore: Option<PhysicalRect>,
    point: PhysicalPoint,
) -> bool {
    !rect_contains(panel, point) && !ignore.is_some_and(|rect| rect_contains(rect, point))
}

/// 面板显示期间的“点击面板以外”监听（bugs.md B02）。
///
/// 面板没拿到前台时收不到失去焦点事件，因此在面板显示期间安装低级鼠标钩子；
/// 监听句柄丢弃时卸载钩子并结束监听线程，面板隐藏后不保留钩子与线程。
#[cfg(target_os = "windows")]
mod outside_click {
    use std::{
        io,
        ptr::null_mut,
        sync::{Arc, Mutex, mpsc},
        thread::{self, JoinHandle},
    };

    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        System::Threading::GetCurrentThreadId,
        UI::WindowsAndMessaging::{
            CallNextHookEx, GetMessageW, GetWindowRect, HC_ACTION, MSG, MSLLHOOKSTRUCT,
            PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
            WH_MOUSE_LL, WM_APP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_RBUTTONDOWN,
        },
    };

    use super::{PhysicalPoint, PhysicalRect, is_dismiss_click};

    /// 发给监听线程的结束消息。
    const STOP_MESSAGE: u32 = WM_APP;

    type Callback = Arc<dyn Fn() + Send + Sync>;

    struct Watch {
        panel: isize,
        ignore: Option<PhysicalRect>,
        on_outside: Callback,
    }

    /// 钩子过程没有用户参数，监听参数放在全局；同一时刻只监听一个面板。
    static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

    /// 读取监听参数，判断这次按下是否落在面板外；是则返回回调。
    fn dismiss_callback(lparam: LPARAM) -> Option<Callback> {
        // SAFETY: lparam 指向系统传入的 MSLLHOOKSTRUCT，在本次钩子调用期间有效。
        let point = unsafe { (*(lparam as *const MSLLHOOKSTRUCT)).pt };
        let watch = WATCH.lock().ok()?;
        let watch = watch.as_ref()?;
        let mut rect = RECT::default();
        // SAFETY: 面板窗口在监听期间常驻（隐藏时不销毁），rect 可写。
        if unsafe { GetWindowRect(watch.panel as HWND, &raw mut rect) } == 0 {
            return None;
        }
        let panel = PhysicalRect {
            x: rect.left,
            y: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
        };
        let point = PhysicalPoint {
            x: point.x,
            y: point.y,
        };
        is_dismiss_click(panel, watch.ignore, point).then(|| Arc::clone(&watch.on_outside))
    }

    unsafe extern "system" fn mouse_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32
            && matches!(
                wparam as u32,
                WM_LBUTTONDOWN | WM_MBUTTONDOWN | WM_RBUTTONDOWN
            )
            && let Some(callback) = dismiss_callback(lparam)
        {
            callback();
        }
        // SAFETY: 钩子链上的下一个过程由系统接管，参数原样转交。
        unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
    }

    /// 面板显示期间的监听句柄；丢弃时卸载钩子并结束监听线程。
    pub struct OutsideClickWatch {
        thread_id: u32,
        thread: Option<JoinHandle<()>>,
    }

    impl OutsideClickWatch {
        /// 安装低级鼠标钩子并启动监听线程。
        ///
        /// `panel` 为面板窗口句柄，每次按下时按窗口当前矩形判断；
        /// `ignore` 为不触发隐藏的矩形（托盘图标，它的点击由切换逻辑处理）；
        /// `on_outside` 在监听线程上调用，须立即返回（如投递到界面线程）。
        /// 同一时刻只应存在一个监听句柄。
        pub fn start(
            panel: isize,
            ignore: Option<PhysicalRect>,
            on_outside: impl Fn() + Send + Sync + 'static,
        ) -> io::Result<Self> {
            let (ready, installed) = mpsc::channel::<io::Result<u32>>();
            let thread = thread::Builder::new()
                .name("pikatok-panel-click-watch".into())
                .spawn(move || {
                    // SAFETY: 低级鼠标钩子是全局钩子，模块句柄与线程 id 传 0。
                    let hook =
                        unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), null_mut(), 0) };
                    if hook.is_null() {
                        let _ = ready.send(Err(io::Error::last_os_error()));
                        return;
                    }
                    let Ok(mut watch) = WATCH.lock() else {
                        // SAFETY: 钩子由本线程安装，在本线程卸载。
                        unsafe { UnhookWindowsHookEx(hook) };
                        let _ = ready.send(Err(io::Error::other("面板点击监听状态不可用")));
                        return;
                    };
                    *watch = Some(Watch {
                        panel,
                        ignore,
                        on_outside: Arc::new(on_outside),
                    });
                    drop(watch);
                    // 建立本线程的消息队列，之后的结束消息才能投递到本线程。
                    let mut primed = MSG::default();
                    // SAFETY: primed 可写，PM_NOREMOVE 只查询消息队列。
                    unsafe { PeekMessageW(&raw mut primed, null_mut(), 0, 0, PM_NOREMOVE) };
                    // SAFETY: 查询当前线程 id。
                    let thread_id = unsafe { GetCurrentThreadId() };
                    let _ = ready.send(Ok(thread_id));
                    // 钩子回调在安装线程取消息时触发；线程阻塞在 GetMessageW 上，空闲时不占 CPU。
                    let mut message = MSG::default();
                    loop {
                        // SAFETY: message 可写；本线程没有窗口，取到的消息只用于驱动钩子回调。
                        let status = unsafe { GetMessageW(&raw mut message, null_mut(), 0, 0) };
                        if status <= 0 || message.message == STOP_MESSAGE {
                            break;
                        }
                    }
                    // SAFETY: 钩子由本线程安装，在本线程卸载。
                    unsafe { UnhookWindowsHookEx(hook) };
                    if let Ok(mut watch) = WATCH.lock() {
                        *watch = None;
                    }
                })?;
            let thread_id = installed
                .recv()
                .map_err(|_| io::Error::other("监听线程未返回安装结果"))??;
            Ok(Self {
                thread_id,
                thread: Some(thread),
            })
        }
    }

    impl Drop for OutsideClickWatch {
        fn drop(&mut self) {
            // SAFETY: 线程 id 来自监听线程，且该线程已建立消息队列。
            if unsafe { PostThreadMessageW(self.thread_id, STOP_MESSAGE, 0, 0) } == 0 {
                eprintln!("结束面板点击监听失败：{}", io::Error::last_os_error());
                return;
            }
            if let Some(thread) = self.thread.take()
                && let Err(error) = thread.join()
            {
                eprintln!("面板点击监听线程异常退出：{error:?}");
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use outside_click::OutsideClickWatch;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{PANEL_DEFAULT_LOGICAL_HEIGHT, PANEL_LOGICAL_WIDTH};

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
    fn click_inside_panel_keeps_it_visible() {
        let panel = PhysicalRect {
            x: 1500,
            y: 700,
            width: 360,
            height: 240,
        };
        for point in [
            PhysicalPoint { x: 1500, y: 700 },
            PhysicalPoint { x: 1859, y: 939 },
            PhysicalPoint { x: 1680, y: 820 },
        ] {
            assert!(!is_dismiss_click(panel, None, point), "{point:?}");
        }
    }

    #[test]
    fn click_outside_panel_dismisses_it() {
        let panel = PhysicalRect {
            x: 1500,
            y: 700,
            width: 360,
            height: 240,
        };
        // 右、下边界不含：紧贴面板外侧的点算面板外。
        for point in [
            PhysicalPoint { x: 1499, y: 800 },
            PhysicalPoint { x: 1860, y: 800 },
            PhysicalPoint { x: 1680, y: 699 },
            PhysicalPoint { x: 1680, y: 940 },
            // 副显示器上的负坐标
            PhysicalPoint { x: -1200, y: -400 },
        ] {
            assert!(is_dismiss_click(panel, None, point), "{point:?}");
        }
    }

    #[test]
    fn click_on_tray_icon_is_left_to_toggle() {
        let panel = PhysicalRect {
            x: 1500,
            y: 700,
            width: 360,
            height: 240,
        };
        let icon = PhysicalRect {
            x: 1880,
            y: 1032,
            width: 24,
            height: 48,
        };
        assert!(!is_dismiss_click(
            panel,
            Some(icon),
            PhysicalPoint { x: 1890, y: 1050 }
        ));
        assert!(is_dismiss_click(
            panel,
            Some(icon),
            PhysicalPoint { x: 1879, y: 1050 }
        ));
        // 面板外、图标外仍隐藏
        assert!(is_dismiss_click(
            panel,
            Some(icon),
            PhysicalPoint { x: 400, y: 300 }
        ));
    }

    /// 安装并卸载钩子：面板隐藏时钩子与监听线程都不保留。
    #[cfg(target_os = "windows")]
    #[test]
    fn outside_click_watch_installs_and_unloads() {
        // 句柄 0 不是窗口，GetWindowRect 失败，钩子过程不会触发回调。
        let watch = OutsideClickWatch::start(0, None, || {}).expect("安装低级鼠标钩子");
        drop(watch);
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
