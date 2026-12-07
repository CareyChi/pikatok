use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

#[cfg_attr(not(windows), allow(dead_code))]
const POPUP_LOGICAL_WIDTH: f32 = 360.0;
#[cfg_attr(not(windows), allow(dead_code))]
const POPUP_LOGICAL_HEIGHT: f32 = 480.0;
#[cfg_attr(not(windows), allow(dead_code))]
const POPUP_GAP_LOGICAL: f32 = 8.0;
const MEASURE_FRAMES: u32 = 120;

slint::slint! {
    #[edition = "1.19"]
    import { ListView } from "std-widgets.slint";

    export component ProtoPopup inherits Window {
        width: 360px;
        height: 480px;
        no-frame: true;
        always-on-top: true;
        background: #f7f6f3;

        in property <string> chart-path;
        in property <[string]> rows;
        in property <int> frame-tick: 0;

        VerticalLayout {
            padding: 12px;
            spacing: 8px;

            HorizontalLayout {
                height: 24px;
                Text {
                    text: "X01 Proto";
                    color: #1c1b19;
                    font-size: 15px;
                    vertical-alignment: center;
                }
                Rectangle { horizontal-stretch: 1; }
                Text {
                    text: "#" + root.frame-tick;
                    color: #6b675f;
                    font-size: 12px;
                    vertical-alignment: center;
                }
            }

            Rectangle {
                height: 112px;
                background: #ffffff;
                border-width: 1px;
                border-color: #e6e3dc;
                border-radius: 4px;

                Path {
                    x: 4px;
                    y: 8px;
                    width: parent.width - 8px;
                    height: parent.height - 16px;
                    viewbox-x: 0;
                    viewbox-y: 0;
                    viewbox-width: 328;
                    viewbox-height: 96;
                    fill: #e8b400;
                    commands: root.chart-path;
                }
            }

            Rectangle {
                vertical-stretch: 1;
                background: #ffffff;
                border-width: 1px;
                border-color: #e6e3dc;
                border-radius: 4px;

                ListView {
                    x: 0px;
                    y: 0px;
                    width: parent.width;
                    height: parent.height;

                    for row[idx] in root.rows: Rectangle {
                        height: 28px;
                        background: mod(idx, 2) == 0 ? #ffffff : #faf9f6;

                        Text {
                            x: 10px;
                            width: parent.width - 20px;
                            height: parent.height;
                            text: row;
                            color: #1c1b19;
                            font-size: 12px;
                            vertical-alignment: center;
                        }
                    }
                }
            }
        }
    }
}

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

/// 根据托盘图标矩形、显示器工作区、弹窗物理像素尺寸和 DPI 缩放计算弹窗左上角物理坐标。
/// 所有坐标与尺寸均为物理像素，`scale_factor` 仅用于换算弹窗与任务栏之间的视觉间距。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn compute_popup_position(
    icon_rect: PhysicalRect,
    work_area: PhysicalRect,
    popup_size: PhysicalSize,
    scale_factor: f32,
) -> PhysicalPoint {
    let gap = (POPUP_GAP_LOGICAL * scale_factor.max(1.0)).round() as i32;
    let icon_center_x = icon_rect.x + icon_rect.width / 2;
    let icon_center_y = icon_rect.y + icon_rect.height / 2;

    let (raw_x, raw_y) = if icon_rect.y >= work_area.bottom() {
        // 任务栏在底部
        (
            icon_center_x - popup_size.width / 2,
            work_area.bottom() - popup_size.height - gap,
        )
    } else if icon_rect.bottom() <= work_area.y {
        // 任务栏在顶部
        (icon_center_x - popup_size.width / 2, work_area.y + gap)
    } else if icon_rect.right() <= work_area.x {
        // 任务栏在左侧
        (work_area.x + gap, icon_center_y - popup_size.height / 2)
    } else if icon_rect.x >= work_area.right() {
        // 任务栏在右侧
        (
            work_area.right() - popup_size.width - gap,
            icon_center_y - popup_size.height / 2,
        )
    } else {
        // 图标位于工作区内（例如溢出菜单或自动隐藏任务栏）
        let above_y = icon_rect.y - popup_size.height - gap;
        let y = if above_y >= work_area.y {
            above_y
        } else {
            icon_rect.bottom() + gap
        };
        (icon_center_x - popup_size.width / 2, y)
    };

    let x = clamp_axis(raw_x, work_area.x, work_area.width, popup_size.width, gap);
    let y = clamp_axis(raw_y, work_area.y, work_area.height, popup_size.height, gap);

    PhysicalPoint { x, y }
}

fn clamp_axis(pos: i32, area_start: i32, area_len: i32, popup_len: i32, gap: i32) -> i32 {
    if area_len <= popup_len {
        return area_start;
    }
    let margin = if area_len >= popup_len + gap * 2 {
        gap
    } else {
        0
    };
    let min_pos = area_start + margin;
    let max_pos = area_start + area_len - popup_len - margin;
    pos.clamp(min_pos, max_pos)
}

fn build_chart_path() -> SharedString {
    const BARS: [u32; 30] = [
        18, 42, 65, 31, 78, 90, 54, 24, 48, 83, 61, 37, 72, 95, 44, 29, 53, 88, 67, 40, 22, 58, 76,
        92, 63, 35, 49, 81, 56, 70,
    ];
    let mut path = String::with_capacity(1024);
    let step = 328.0_f32 / BARS.len() as f32;
    let bar_w = (step - 3.0).max(2.0);
    for (i, &val) in BARS.iter().enumerate() {
        let x = i as f32 * step + 1.5;
        let h = (val as f32 / 100.0) * 90.0;
        let y = 96.0 - h;
        let _ = write!(
            path,
            "M {x:.1} {y:.1} L {:.1} {y:.1} L {:.1} 96.0 L {x:.1} 96.0 Z ",
            x + bar_w,
            x + bar_w
        );
    }
    SharedString::from(path)
}

fn build_rows() -> ModelRc<SharedString> {
    let items: Vec<SharedString> = (1..=50)
        .map(|i| {
            SharedString::from(format!(
                "Item {i:02} · sample-model-v1 · 12,345 tok · $0.42"
            ))
        })
        .collect();
    ModelRc::new(VecModel::from(items))
}

enum RunMode {
    Normal,
    Measure,
    HoldHidden,
}

fn parse_mode() -> RunMode {
    for arg in std::env::args().skip(1) {
        if arg == "--measure" {
            return RunMode::Measure;
        }
        if arg == "--hold-hidden" {
            return RunMode::HoldHidden;
        }
    }
    RunMode::Normal
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let process_start = Instant::now();
    let mode = parse_mode();

    slint::BackendSelector::new()
        .backend_name("winit".into())
        .select()?;

    let popup = ProtoPopup::new()?;
    popup.set_chart_path(build_chart_path());
    popup.set_rows(build_rows());

    match mode {
        RunMode::Measure => run_measure(&popup, process_start)?,
        RunMode::HoldHidden => run_hold_hidden(&popup)?,
        RunMode::Normal => run_normal(&popup)?,
    }

    Ok(())
}

struct MeasureState {
    completed: u32,
    total_draw: Duration,
    frame_start: Option<Instant>,
    first_frame_ms: f64,
}

fn run_measure(
    popup: &ProtoPopup,
    process_start: Instant,
) -> Result<(), Box<dyn std::error::Error>> {
    let state = Arc::new(Mutex::new(MeasureState {
        completed: 0,
        total_draw: Duration::ZERO,
        frame_start: None,
        first_frame_ms: 0.0,
    }));
    let popup_weak = popup.as_weak();

    {
        let state = Arc::clone(&state);
        let popup_weak = popup_weak.clone();

        popup.window().on_winit_window_event(move |_win, event| {
            if matches!(event, winit::event::WindowEvent::RedrawRequested) {
                if let Ok(mut st) = state.lock() {
                    st.frame_start = Some(Instant::now());
                }
                let state = Arc::clone(&state);
                let popup_weak = popup_weak.clone();

                let _ = slint::invoke_from_event_loop(move || {
                    let next = {
                        let Ok(mut st) = state.lock() else {
                            return;
                        };
                        let Some(started) = st.frame_start.take() else {
                            return;
                        };
                        st.total_draw += started.elapsed();
                        st.completed += 1;
                        if st.completed >= MEASURE_FRAMES {
                            let avg_ms =
                                st.total_draw.as_secs_f64() * 1000.0 / f64::from(MEASURE_FRAMES);
                            println!("first_frame_ms={:.3}", st.first_frame_ms);
                            println!("avg_frame_ms={avg_ms:.3}");
                            let _ = std::io::stdout().flush();
                            let _ = slint::quit_event_loop();
                            return;
                        }
                        st.completed
                    };

                    if let Some(app) = popup_weak.upgrade() {
                        app.set_frame_tick(next as i32);
                        app.window().request_redraw();
                    }
                });
            }
            EventResult::Propagate
        });
    }

    popup.show()?;

    {
        let state = Arc::clone(&state);
        slint::invoke_from_event_loop(move || {
            if let Ok(mut st) = state.lock() {
                st.first_frame_ms = process_start.elapsed().as_secs_f64() * 1000.0;
            }
            if let Some(app) = popup_weak.upgrade() {
                app.set_frame_tick(1);
                app.window().request_redraw();
            }
        })?;
    }

    slint::run_event_loop_until_quit()?;
    Ok(())
}

fn run_hold_hidden(popup: &ProtoPopup) -> Result<(), Box<dyn std::error::Error>> {
    popup.show()?;

    let popup_weak = popup.as_weak();
    slint::invoke_from_event_loop(move || {
        println!("STATE:SHOWN");
        let _ = std::io::stdout().flush();

        let popup_weak = popup_weak.clone();
        slint::Timer::single_shot(Duration::from_secs(2), move || {
            if let Some(app) = popup_weak.upgrade() {
                let _ = app.hide();
            }
            println!("STATE:HIDDEN");
            let _ = std::io::stdout().flush();
        });
    })?;

    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(windows)]
fn run_normal(popup: &ProtoPopup) -> Result<(), Box<dyn std::error::Error>> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let quit_item = MenuItem::new("退出", true, None);
    let quit_id = quit_item.id().clone();
    let menu = Menu::new();
    menu.append(&quit_item)?;

    let icon = build_tray_icon()?;
    let tray = TrayIconBuilder::new()
        .with_tooltip("X01 Proto")
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_menu_on_right_click(true)
        .build()?;

    let visible = Arc::new(AtomicBool::new(false));
    let last_toggle = Arc::new(Mutex::new(Instant::now() - Duration::from_secs(1)));

    {
        let visible = Arc::clone(&visible);
        let popup_weak = popup.as_weak();
        popup.window().on_winit_window_event(move |_win, event| {
            if matches!(event, winit::event::WindowEvent::Focused(false))
                && visible.swap(false, Ordering::SeqCst)
                && let Some(app) = popup_weak.upgrade()
            {
                let _ = app.hide();
            }
            EventResult::Propagate
        });
    }

    let popup_weak_shared = Arc::new(Mutex::new(popup.as_weak()));
    let visible_for_tray = Arc::clone(&visible);
    let last_toggle_for_tray = Arc::clone(&last_toggle);

    // 托盘回调可能运行在非主线程，使用 invoke_from_event_loop 切回界面线程。
    let tray_rect_fallback = tray.rect();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            rect,
            ..
        } = event
        {
            let icon_rect = if rect.size.width > 0 && rect.size.height > 0 {
                PhysicalRect {
                    x: rect.position.x.round() as i32,
                    y: rect.position.y.round() as i32,
                    width: rect.size.width as i32,
                    height: rect.size.height as i32,
                }
            } else if let Some(r) = tray_rect_fallback {
                PhysicalRect {
                    x: r.position.x.round() as i32,
                    y: r.position.y.round() as i32,
                    width: r.size.width as i32,
                    height: r.size.height as i32,
                }
            } else {
                return;
            };

            let Ok(weak_guard) = popup_weak_shared.lock() else {
                return;
            };
            let popup_weak = weak_guard.clone();
            drop(weak_guard);

            let visible = Arc::clone(&visible_for_tray);
            let last_toggle = Arc::clone(&last_toggle_for_tray);
            let _ = slint::invoke_from_event_loop(move || {
                if let Ok(mut guard) = last_toggle.lock() {
                    if guard.elapsed() < Duration::from_millis(120) {
                        return;
                    }
                    *guard = Instant::now();
                }

                let Some(app) = popup_weak.upgrade() else {
                    return;
                };

                if visible.load(Ordering::SeqCst) {
                    visible.store(false, Ordering::SeqCst);
                    let _ = app.hide();
                    return;
                }

                let scale = app.window().scale_factor().max(1.0);
                let win_size = app.window().size();
                let popup_size = if win_size.width > 0 && win_size.height > 0 {
                    PhysicalSize {
                        width: win_size.width as i32,
                        height: win_size.height as i32,
                    }
                } else {
                    PhysicalSize {
                        width: (POPUP_LOGICAL_WIDTH * scale).round() as i32,
                        height: (POPUP_LOGICAL_HEIGHT * scale).round() as i32,
                    }
                };

                let work_area = query_monitor_work_area(icon_rect);
                let pos = compute_popup_position(icon_rect, work_area, popup_size, scale);
                app.window().set_position(slint::WindowPosition::Physical(
                    slint::PhysicalPosition::new(pos.x, pos.y),
                ));
                visible.store(true, Ordering::SeqCst);
                let _ = app.show();
                app.window().with_winit_window(|w| w.focus_window());
            });
        }
    }));

    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if event.id == quit_id {
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
        }
    })));

    let _keep_tray_alive = tray;
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(windows)]
fn build_tray_icon() -> Result<tray_icon::Icon, tray_icon::BadIcon> {
    const SIZE: u32 = 16;
    let mut rgba = vec![0_u8; (SIZE * SIZE * 4) as usize];
    for y in 0..SIZE {
        for x in 0..SIZE {
            let border = x <= 1 || x >= SIZE - 2 || y <= 1 || y >= SIZE - 2;
            let fill = (3..=12).contains(&x) && (4..=11).contains(&y);
            let idx = ((y * SIZE + x) * 4) as usize;
            if border {
                rgba[idx..idx + 4].copy_from_slice(&[0x1c, 0x1b, 0x19, 0xff]);
            } else if fill {
                rgba[idx..idx + 4].copy_from_slice(&[0xe8, 0xb4, 0x00, 0xff]);
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, SIZE, SIZE)
}

#[cfg(windows)]
fn query_monitor_work_area(icon_rect: PhysicalRect) -> PhysicalRect {
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };

    let pt = POINT {
        x: icon_rect.x + icon_rect.width / 2,
        y: icon_rect.y + icon_rect.height / 2,
    };

    // SAFETY: 调用标准 Win32 GDI 只读查询接口，结构体已零初始化并设置 cbSize。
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

#[cfg(not(windows))]
fn run_normal(popup: &ProtoPopup) -> Result<(), Box<dyn std::error::Error>> {
    popup.show()?;
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_inside_work_area(pos: PhysicalPoint, size: PhysicalSize, work: PhysicalRect) {
        assert!(
            pos.x >= work.x,
            "popup left {} < work_area left {}",
            pos.x,
            work.x
        );
        assert!(
            pos.y >= work.y,
            "popup top {} < work_area top {}",
            pos.y,
            work.y
        );
        assert!(
            pos.x + size.width <= work.right(),
            "popup right {} > work_area right {}",
            pos.x + size.width,
            work.right()
        );
        assert!(
            pos.y + size.height <= work.bottom(),
            "popup bottom {} > work_area bottom {}",
            pos.y + size.height,
            work.bottom()
        );
    }

    fn scaled_popup(scale: f32) -> PhysicalSize {
        PhysicalSize {
            width: (POPUP_LOGICAL_WIDTH * scale).round() as i32,
            height: (POPUP_LOGICAL_HEIGHT * scale).round() as i32,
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
            let popup = scaled_popup(scale);
            let gap = (POPUP_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_popup_position(icon, work, popup, scale);
            assert_inside_work_area(pos, popup, work);
            assert_eq!(pos.y, work.bottom() - popup.height - gap);
            assert_eq!(pos.x, work.right() - popup.width - gap);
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
            let popup = scaled_popup(scale);
            let gap = (POPUP_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_popup_position(icon, work, popup, scale);
            assert_inside_work_area(pos, popup, work);
            assert_eq!(pos.y, work.y + gap);
            assert_eq!(pos.x, icon.x + icon.width / 2 - popup.width / 2);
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
                y: work_h - (160.0 * scale) as i32,
                width: bar_w,
                height: (24.0 * scale) as i32,
            };
            let popup = scaled_popup(scale);
            let gap = (POPUP_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_popup_position(icon, work, popup, scale);
            assert_inside_work_area(pos, popup, work);
            assert_eq!(pos.x, work.x + gap);
            assert_eq!(pos.y, work.bottom() - popup.height - gap);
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
            let popup = scaled_popup(scale);
            let gap = (POPUP_GAP_LOGICAL * scale).round() as i32;

            let pos = compute_popup_position(icon, work, popup, scale);
            assert_inside_work_area(pos, popup, work);
            assert_eq!(pos.x, work.right() - popup.width - gap);
            assert_eq!(pos.y, icon.y + icon.height / 2 - popup.height / 2);
        }
    }

    #[test]
    fn secondary_monitor_negative_coordinates_all_edges() {
        let scale = 1.5_f32;
        let popup = scaled_popup(scale);
        let gap = (POPUP_GAP_LOGICAL * scale).round() as i32;

        // 副显示器位于主显示器左上方，工作区坐标均为负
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
        let pos_bottom = compute_popup_position(icon_bottom, work_bottom, popup, scale);
        assert_inside_work_area(pos_bottom, popup, work_bottom);
        assert_eq!(pos_bottom.y, work_bottom.bottom() - popup.height - gap);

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
        let pos_top = compute_popup_position(icon_top, work_top, popup, scale);
        assert_inside_work_area(pos_top, popup, work_top);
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
        let pos_left = compute_popup_position(icon_left, work_left, popup, scale);
        assert_inside_work_area(pos_left, popup, work_left);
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
        let pos_right = compute_popup_position(icon_right, work_right, popup, scale);
        assert_inside_work_area(pos_right, popup, work_right);
        assert_eq!(pos_right.x, work_right.right() - popup.width - gap);
    }
}
