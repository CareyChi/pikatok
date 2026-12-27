//! Windows 主窗口出现动画：合成已绘制的分层窗口，真实窗口不移动也不缩放。
use std::{io, ptr, time::Duration};

use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::{
            DirectComposition::{
                DCompositionCreateDevice, IDCompositionAnimation, IDCompositionDevice,
                IDCompositionTarget,
            },
            Dwm::{
                DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY, DWMWA_TRANSITIONS_FORCEDISABLED,
                DwmFlush,
            },
            Dxgi::IDXGIDevice,
        },
    },
    core::{BOOL, Interface},
};
use windows_sys::Win32::{
    Foundation::{ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND as RawHwnd, RECT},
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDPREV, GWL_EXSTYLE, GWLP_HINSTANCE,
        GetWindow, GetWindowLongPtrW, GetWindowLongW, GetWindowRect, HTTRANSPARENT, HWND_TOP,
        HWND_TOPMOST, MA_NOACTIVATE, RegisterClassW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_NOZORDER, SWP_SHOWWINDOW, SetWindowPos, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    },
};

use super::window_frame::{set_attribute, win32_handle};

pub const DURATION: Duration = Duration::from_millis(260);
const FADE_DURATION: Duration = Duration::from_millis(160);
pub const REVEAL_DELAY: Duration = FADE_DURATION;
pub const REVEAL_DURATION: Duration = DURATION.saturating_sub(REVEAL_DELAY);
const INITIAL_SCALE: f32 = 0.94;
const RISE: f32 = 14.0;
const CORNER_RADIUS: f32 = 8.0;

/// AddCubic 的时间是秒，不是归一化进度。End 单独指定精确末值。
struct Curve {
    duration: Duration,
    end: f32,
    coefficients: [f32; 4],
}

impl Curve {
    fn new(start: f32, end: f32, duration: Duration) -> Self {
        let s = duration.as_secs_f64();
        let delta = f64::from(end) - f64::from(start);
        Self {
            duration,
            end,
            coefficients: [
                start,
                (3.0 * delta / s) as f32,
                (-3.0 * delta / s.powi(2)) as f32,
                (delta / s.powi(3)) as f32,
            ],
        }
    }

    fn animation(
        &self,
        device: &IDCompositionDevice,
    ) -> windows::core::Result<IDCompositionAnimation> {
        let [c0, c1, c2, c3] = self.coefficients;
        // SAFETY: 设备来自当前 UI 线程；只传有界有限数值，时间严格递增。
        unsafe {
            let animation = device.CreateAnimation()?;
            animation.AddCubic(0.0, c0, c1, c2, c3)?;
            animation.End(self.duration.as_secs_f64(), self.end)?;
            Ok(animation)
        }
    }
}

unsafe extern "system" fn overlay_proc(hwnd: RawHwnd, message: u32, wp: usize, lp: isize) -> isize {
    match message {
        WM_NCHITTEST => HTTRANSPARENT as isize,
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        // SAFETY: 原样转交系统送给该 HWND 的消息。
        _ => unsafe { DefWindowProcW(hwnd, message, wp, lp) },
    }
}

/// 无 owner 的辅助 HWND，不继承源窗口的遮蔽状态。
struct Overlay(RawHwnd);

impl Overlay {
    fn new(main: RawHwnd, rect: RECT, extra_height: i32) -> io::Result<Self> {
        let class_name = windows::core::w!("Pikatok.MainWindow.ShowComposition");
        // SAFETY: main 是当前 UI 线程的有效 HWND；类名静态，过程签名符合 Win32 约定。
        let hwnd = unsafe {
            let instance = GetWindowLongPtrW(main, GWLP_HINSTANCE) as *mut _;
            let class = WNDCLASSW {
                hInstance: instance,
                lpfnWndProc: Some(overlay_proc),
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err(io::Error::last_os_error());
            }
            let topmost = GetWindowLongW(main, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST;
            CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | topmost,
                class_name.as_ptr(),
                ptr::null(),
                WS_POPUP,
                rect.left,
                rect.top,
                rect.right - rect.left,
                (rect.bottom - rect.top).saturating_add(extra_height),
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err(io::Error::last_os_error());
        }
        let overlay = Self(hwnd);
        // 防止系统另加一次显示动画、原生阴影或非客户区边框。
        set_attribute(
            HWND(hwnd),
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &BOOL::from(true),
        )
        .map_err(io::Error::other)?;
        set_attribute(HWND(hwnd), DWMWA_NCRENDERING_POLICY, &DWMNCRP_DISABLED)
            .map_err(io::Error::other)?;
        Ok(overlay)
    }

    fn show_above(&self, main: RawHwnd) -> io::Result<()> {
        // SAFETY: 两个 HWND 均由当前 UI 线程持有；不激活、不移动、不调整大小。
        unsafe {
            let previous = GetWindow(main, GW_HWNDPREV);
            let topmost = |hwnd| GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0;
            let mut flags = SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
            let after = if previous == self.0 {
                flags |= SWP_NOZORDER;
                HWND_TOP
            } else if previous.is_null() || topmost(previous) != topmost(main) {
                if topmost(main) {
                    HWND_TOPMOST
                } else {
                    HWND_TOP
                }
            } else {
                previous
            };
            if SetWindowPos(self.0, after, 0, 0, 0, 0, flags) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // SAFETY: 独占本线程创建的 HWND，部分初始化失败也只销毁一次。
        if unsafe { DestroyWindow(self.0) } == 0 {
            eprintln!("销毁出现动画辅助窗口失败：{}", io::Error::last_os_error());
        }
    }
}

/// Target 持有整棵树（含窗口表面、变换、动画）；释放顺序为树、设备、辅助 HWND。
pub struct ShowAnimation {
    _target: IDCompositionTarget,
    _device: IDCompositionDevice,
    _overlay: Overlay,
}

impl ShowAnimation {
    /// 源 HWND 已显示、已绘制、仍遮蔽且以 alpha=255 保持 WS_EX_LAYERED。
    pub fn start(window: &slint::Window, use_rounded_corners: bool) -> io::Result<Self> {
        let main = win32_handle(window)?;
        let mut rect = RECT::default();
        // SAFETY: rect 是调用期间独占、可写的 RECT。
        if unsafe { GetWindowRect(main, &mut rect) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let width = (rect.right - rect.left) as f32;
        let height = (rect.bottom - rect.top) as f32;
        let dpi = window.scale_factor();
        if width <= 0.0 || height <= 0.0 || !dpi.is_finite() || dpi <= 0.0 {
            return Err(io::Error::other("不能合成空窗口或无效缩放比例"));
        }
        let overlay = Overlay::new(main, rect, (RISE * dpi).ceil() as i32)?;
        overlay.show_above(main)?;
        let (device, target) = compose(
            HWND(main),
            HWND(overlay.0),
            width,
            height,
            dpi,
            use_rounded_corners,
        )
        .map_err(io::Error::other)?;
        Ok(Self {
            _target: target,
            _device: device,
            _overlay: overlay,
        })
    }
}

fn compose(
    main: HWND,
    overlay: HWND,
    width: f32,
    height: f32,
    dpi: f32,
    use_rounded_corners: bool,
) -> windows::core::Result<(IDCompositionDevice, IDCompositionTarget)> {
    // SAFETY: 仅在 UI 线程处理有效窗口，所有 COM 引用在相应调用期间有效。
    // 包装已有 HWND 而非分配绘图表面，不需要应用自己创建 DXGI 设备。
    unsafe {
        let device: IDCompositionDevice = DCompositionCreateDevice(None::<&IDXGIDevice>)?;
        let target = device.CreateTargetForHwnd(overlay, true)?;
        let root = device.CreateVisual()?;
        let surface = device.CreateSurfaceFromHwnd(main)?;
        root.SetContent(&surface)?;

        if use_rounded_corners {
            let radius = CORNER_RADIUS * dpi;
            let clip = device.CreateRectangleClip()?;
            clip.SetLeft2(0.0)?;
            clip.SetTop2(0.0)?;
            clip.SetRight2(width)?;
            clip.SetBottom2(height)?;
            clip.SetTopLeftRadiusX2(radius)?;
            clip.SetTopLeftRadiusY2(radius)?;
            clip.SetTopRightRadiusX2(radius)?;
            clip.SetTopRightRadiusY2(radius)?;
            clip.SetBottomLeftRadiusX2(radius)?;
            clip.SetBottomLeftRadiusY2(radius)?;
            clip.SetBottomRightRadiusX2(radius)?;
            clip.SetBottomRightRadiusY2(radius)?;
            root.SetClip(&clip)?;
        }

        let scale = device.CreateScaleTransform()?;
        scale.SetCenterX2(width * 0.5)?;
        scale.SetCenterY2(height * 0.5)?;
        let zoom = Curve::new(INITIAL_SCALE, 1.0, DURATION).animation(&device)?;
        scale.SetScaleX(&zoom)?;
        scale.SetScaleY(&zoom)?;
        let translate = device.CreateTranslateTransform()?;
        let rise = Curve::new(RISE * dpi, 0.0, DURATION).animation(&device)?;
        translate.SetOffsetY(&rise)?;
        let transform =
            device.CreateTransformGroup(&[Some(scale.cast()?), Some(translate.cast()?)])?;
        root.SetTransform(&transform)?;

        let effect = device.CreateEffectGroup()?;
        let fade = Curve::new(0.0, 1.0, FADE_DURATION).animation(&device)?;
        effect.SetOpacity(&fade)?;
        root.SetEffect(&effect)?;
        target.SetRoot(&root)?;
        device.Commit()?;
        Ok((device, target))
    }
}

/// 在真实窗口恢复不透明并解除遮蔽后跨过一次合成边界，再撤掉动画层。
pub fn flush_compositor() -> io::Result<()> {
    // SAFETY: 无指针参数，在窗口所属线程同步合成器。
    unsafe { DwmFlush() }.map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compositor_curves_reach_their_endpoints_without_reversing_or_overshooting() {
        for (from, to, duration) in [
            (INITIAL_SCALE, 1.0, DURATION),
            (RISE * 1.75, 0.0, DURATION),
            (0.0, 1.0, FADE_DURATION),
        ] {
            let curve = Curve::new(from, to, duration);
            let [a, b, c, d] = curve.coefficients.map(f64::from);
            let value = |t| ((d * t + c) * t + b) * t + a;
            let secs = duration.as_secs_f64();
            let (from, to) = (f64::from(from), f64::from(to));
            assert_eq!(value(0.0), from);
            assert_eq!(f64::from(curve.end), to); // 提交给 End 的常值
            let tolerance = (to - from).abs() * 1e-6;
            assert!((value(secs) - to).abs() < tolerance);
            let mut previous = from;
            for step in 1..=100 {
                let t = f64::from(step) / 100.0;
                let current = value(t * secs);
                assert!((current - (to + (from - to) * (1.0 - t).powi(3))).abs() < tolerance);
                assert!((current - previous) * (to - from).signum() >= -tolerance);
                assert!(current >= from.min(to) - tolerance && current <= from.max(to) + tolerance);
                previous = current;
            }
        }
    }
}
