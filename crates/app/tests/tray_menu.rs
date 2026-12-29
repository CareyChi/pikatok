//! 托盘右键菜单（ui.md §3.1）：Windows 自绘菜单的尺寸、键盘操作与悬停底色。
//!
//! 离屏平台按线程设置，不创建系统窗口；数据全部虚构。

mod font_support;
#[path = "font_support/glyphs.rs"]
mod glyphs;

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use slint::ComponentHandle;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PlatformError, WindowAdapter, WindowEvent};

slint::slint! {
    #[edition = "1.19"]
    import { Theme } from "../ui/theme.slint";
    import { TrayMenuWindow } from "../ui/tray_menu.slint";
    export { Theme, TrayMenuWindow }

    // 独立读取同字体的度量基准，核对 TrayMenuWindow 根部的 NumMetricsProbe 是否写入 shift。
    export component FontMetricsRef inherits Window {
        width: 1px;
        height: 1px;
        private property <length> sample-size: 100px;
        i-ui := Text {
            font-family: Theme.font_ui;
            font-size: root.sample-size;
            font-weight: Theme.font_weight_regular;
        }
        private property <float> ui-em: (i-ui.font-metrics.ascent - abs(i-ui.font-metrics.descent)) / 2 / root.sample-size;
        private property <float> ui-cap-em: i-ui.font-metrics.cap-height / root.sample-size;
        out property <float> expected-ui-shift-em: root.ui-cap-em > 0 ? root.ui-cap-em / 2 - root.ui-em : 0;
    }
}

/// 菜单逻辑尺寸：宽 160，两项各高 40（ui.md §3.1）。
const WIDTH: usize = 160;
const HEIGHT: usize = 80;

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    time_ms: Rc<Cell<u64>>,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.time_ms.get())
    }
}

fn offscreen_platform() -> (Rc<MinimalSoftwareWindow>, Rc<Cell<u64>>) {
    font_support::install();
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let time_ms = Rc::new(Cell::new(1000));
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&window),
        time_ms: Rc::clone(&time_ms),
    }))
    .unwrap();
    (window, time_ms)
}

fn offscreen_menu() -> (TrayMenuWindow, Rc<MinimalSoftwareWindow>, Rc<Cell<u64>>) {
    let (window, time_ms) = offscreen_platform();
    let menu = TrayMenuWindow::new().unwrap();
    menu.show().unwrap();
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    (menu, window, time_ms)
}

#[test]
fn readability_setting_switches_the_actual_text_palette_in_all_three_windows() {
    use app::bridge::main_window::ui::{MainWindow, PanelWindow, Theme as AppTheme};

    struct Windows;
    impl Platform for Windows {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }
    }
    slint::platform::set_platform(Box::new(Windows)).unwrap();
    let main = MainWindow::new().unwrap();
    let panel = PanelWindow::new().unwrap();
    let menu = TrayMenuWindow::new().unwrap();
    let main_theme = main.global::<AppTheme>();
    let panel_theme = panel.global::<AppTheme>();
    let menu_theme = menu.global::<Theme>();
    for enabled in [false, true] {
        main.set_enhanced_readability(enabled);
        panel.set_enhanced_readability(enabled);
        menu.set_enhanced_readability(enabled);
        for (actual, label, original) in [
            (
                main_theme.get_label_was_dim(),
                main_theme.get_text_label(),
                main_theme.get_outline_dim(),
            ),
            (
                panel_theme.get_label_was_dim(),
                panel_theme.get_text_label(),
                panel_theme.get_outline_dim(),
            ),
            (
                menu_theme.get_label_was_dim(),
                menu_theme.get_text_label(),
                menu_theme.get_outline_dim(),
            ),
        ] {
            assert_eq!(actual, if enabled { label } else { original });
            if enabled {
                assert_ne!(actual, original);
            }
        }
    }
}

fn press(window: &MinimalSoftwareWindow, key: impl Into<slint::SharedString>) {
    let text = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

/// 渲染整窗，返回按行排列的像素。
fn render(window: &MinimalSoftwareWindow) -> Vec<slint::Rgb8Pixel> {
    window.set_size(slint::PhysicalSize::new(WIDTH as u32, HEIGHT as u32));
    window.request_redraw();
    let mut buffer = vec![slint::Rgb8Pixel::default(); WIDTH * HEIGHT];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, WIDTH);
    });
    buffer
}

fn pixel(color: slint::Color) -> slint::Rgb8Pixel {
    slint::Rgb8Pixel {
        r: color.red(),
        g: color.green(),
        b: color.blue(),
    }
}

/// 菜单项右侧的空白处：取行垂直中线，避开文字与 1 px 外框。
fn item_pixel(buffer: &[slint::Rgb8Pixel], index: usize) -> slint::Rgb8Pixel {
    let y = index * (HEIGHT / 2) + (HEIGHT / 4);
    buffer[y * WIDTH + 150]
}

#[test]
fn menu_is_160_wide_with_two_40px_items() {
    let (menu, _window, _clock) = offscreen_menu();
    assert_eq!(menu.get_menu_width(), 160.0);
    assert_eq!(menu.get_menu_height(), 80.0);
}

#[test]
fn keyboard_activates_each_item_and_escape_closes() {
    let (menu, window, _clock) = offscreen_menu();
    let plain = render(&window);
    let activated = Rc::new(RefCell::new(Vec::<i32>::new()));
    let closed = Rc::new(RefCell::new(0_u32));
    menu.on_activated({
        let activated = Rc::clone(&activated);
        move |index| activated.borrow_mut().push(index)
    });
    menu.on_close_requested({
        let closed = Rc::clone(&closed);
        move || *closed.borrow_mut() += 1
    });

    // 默认关闭：正向与反向 Tab 均不能把回车送到菜单项。
    press(&window, Key::Tab);
    press(&window, Key::Return);
    assert_eq!(render(&window), plain);
    press(&window, Key::Backtab);
    press(&window, Key::Return);
    assert!(activated.borrow().is_empty());
    menu.set_tab_focus_enabled(true);
    press(&window, Key::Tab);
    let focused = render(&window);
    let ring = pixel(menu.global::<Theme>().get_focus_ring());
    assert!(
        plain
            .iter()
            .zip(&focused)
            .any(|(a, b)| a != b && *b == ring),
        "键盘聚焦应绘制主题焦点边框"
    );
    press(&window, Key::Return);
    press(&window, Key::Tab);
    press(&window, Key::Return);
    press(&window, Key::Escape);

    // 0 为“打开主界面”，1 为“退出”。
    assert_eq!(*activated.borrow(), [0, 1]);
    assert_eq!(*closed.borrow(), 1);

    // 指针激活后焦点回到菜单按键层，回车不会重复选择刚点击的项。
    let position = slint::LogicalPosition::new(60.0, 20.0);
    let button = slint::platform::PointerEventButton::Left;
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    slint::platform::update_timers_and_animations();
    press(&window, Key::Return);
    assert_eq!(*activated.borrow(), [0, 1, 0]);
}

fn frame(
    window: &MinimalSoftwareWindow,
    clock: &Cell<u64>,
    delta_ms: u64,
) -> Vec<slint::Rgb8Pixel> {
    clock.set(clock.get() + delta_ms);
    slint::platform::update_timers_and_animations();
    render(window)
}

#[test]
fn hovered_item_blends_to_hover_surface_in_light_and_dark() {
    let (menu, window, clock) = offscreen_menu();
    let mut hover_surface = Vec::new();
    let hover = |y| {
        window.dispatch_event(WindowEvent::PointerMoved {
            position: slint::LogicalPosition::new(143.0, y),
        });
    };

    for dark in [false, true] {
        menu.global::<Theme>().set_system_dark(dark);
        let surface = pixel(menu.global::<Theme>().get_surface());
        let border = pixel(menu.global::<Theme>().get_window_border());
        let expected_hover = pixel(menu.global::<Theme>().get_hover_surface());
        hover_surface.push(expected_hover);

        let plain = frame(&window, &clock, 130);
        assert_eq!(item_pixel(&plain, 0), surface, "{dark}");
        assert_eq!(item_pixel(&plain, 1), surface, "{dark}");
        hover(20.0);
        let start = frame(&window, &clock, 0);
        let middle = frame(&window, &clock, 20);
        let hovered = frame(&window, &clock, 110);
        assert_eq!(item_pixel(&start, 0), surface, "{dark}");
        assert_ne!(item_pixel(&middle, 0), surface, "{dark}");
        assert_ne!(item_pixel(&middle, 0), expected_hover, "{dark}");
        assert_eq!(item_pixel(&hovered, 0), expected_hover, "{dark}");
        assert_eq!(item_pixel(&hovered, 1), surface, "{dark}");
        // 未由合成器接管时仍由窗口绘制上缘。
        assert_eq!(hovered[150], border, "{dark}");

        hover(60.0);
        frame(&window, &clock, 0);
        let middle = frame(&window, &clock, 20);
        for i in 0..2 {
            assert_ne!(item_pixel(&middle, i), surface, "{dark}");
            assert_ne!(item_pixel(&middle, i), expected_hover, "{dark}");
        }
        let hovered_quit = frame(&window, &clock, 300);
        assert_eq!(item_pixel(&hovered_quit, 0), surface, "{dark}");
        assert_eq!(item_pixel(&hovered_quit, 1), expected_hover, "{dark}");

        window.dispatch_event(WindowEvent::PointerExited);
        frame(&window, &clock, 0);
        let plain = frame(&window, &clock, 320);
        assert_eq!(item_pixel(&plain, 0), surface, "{dark}");
        assert_eq!(item_pixel(&plain, 1), surface, "{dark}");
    }

    assert_ne!(hover_surface[0], hover_surface[1]);
}

/// 在给定行内避开 1 px 外框，找出与底色不同的墨迹上下边（物理像素，含两端）。
fn row_ink_y_bounds(
    buffer: &[slint::Rgb8Pixel],
    row_index: usize,
    bg: slint::Rgb8Pixel,
    threshold: u8,
) -> Option<(usize, usize)> {
    let y_start = row_index * (HEIGHT / 2) + 2;
    let y_end = (row_index + 1) * (HEIGHT / 2) - 2;
    let (mut min_y, mut max_y) = (usize::MAX, 0usize);
    for y in y_start..y_end {
        for x in 2..(WIDTH - 2) {
            let p = buffer[y * WIDTH + x];
            let diff =
                p.r.abs_diff(bg.r)
                    .max(p.g.abs_diff(bg.g))
                    .max(p.b.abs_diff(bg.b));
            if diff >= threshold {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    (min_y <= max_y).then_some((min_y, max_y))
}

#[test]
fn standalone_menu_initializes_font_shift_and_centers_text() {
    let (window, _clock) = offscreen_platform();
    let has_chinese = glyphs::has_simplified_glyphs();
    let menu = TrayMenuWindow::new().unwrap();
    menu.show().unwrap();
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    let _ = render(&window);
    let theme = menu.global::<Theme>();
    let shift = theme.get_shift_ui_em();
    let surface = pixel(theme.get_surface());

    // 用翻译入口替换真实菜单项，不复制菜单布局；空白帧确认测到的确实是替换后的字形。
    for sample in [" ", "H", "国"] {
        if sample == "国" && !has_chinese {
            continue;
        }
        app::i18n::apply(Some(
            ["打开主界面", "退出"]
                .map(|label| (label.to_owned(), sample.to_owned()))
                .into(),
        ));
        let frame = render(&window);
        for (index, expected_center) in [(0, 20.0_f32), (1, 60.0_f32)] {
            let bounds = row_ink_y_bounds(&frame, index, surface, 45);
            if sample == " " {
                assert!(
                    bounds.is_none(),
                    "托盘菜单第 {index} 项替换为空白后仍有墨迹"
                );
                continue;
            }
            let (y0, y1) = bounds.expect("托盘菜单基准字未绘出");
            // 窗口按 1× 渲染，物理像素外缘 [y0, y1 + 1] 的中心也是逻辑坐标。
            let ink_center = (y0 + y1 + 1) as f32 / 2.0;
            let err = ink_center - expected_center;
            assert!(
                err.abs() <= 1.0,
                "托盘菜单第 {index} 项基准字 {sample} 偏差 {err:+.2} 逻辑 px 超出 ±1 \
                 (y={y0}..{y1}, expected={expected_center:.2}, shift_ui_em={shift:.5})"
            );
        }
    }
    app::i18n::apply(None);

    drop(menu);
    let metrics = FontMetricsRef::new().unwrap();
    metrics.show().unwrap();
    let _ = render(&window);
    let expected_shift = metrics.get_expected_ui_shift_em();
    if expected_shift.abs() > 1e-4 {
        assert!(
            shift != 0.0,
            "独立 TrayMenuWindow 的 Theme.shift_ui_em 应已初始化为非零（基准={expected_shift:.5}）"
        );
        assert!(
            (shift - expected_shift).abs() <= 1e-4,
            "独立 TrayMenuWindow 的 shift_ui_em={shift:.5} 与同字体基准={expected_shift:.5} 不一致"
        );
    }
}
