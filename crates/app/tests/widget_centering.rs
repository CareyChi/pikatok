//! 公共组件垂直居中与开关圆点配色离屏测试。
//!
//! 在 1.0、1.25、1.5、2.0 四种缩放下，对按钮、标签、下拉（触发器与选项行）、
//! 输入框、CenterText、NumText 分别渲染中文、英文大写、数字，测量墨迹上下边，
//! 断言可见中心与容器中心偏差 ≤ 0.5 逻辑 px；另断言开关圆点在浅色下为白色并带
//! 1 px 低对比描边，在深色下保持原有颜色。

use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{
    ComponentHandle, PhysicalSize, Rgb8Pixel, SharedPixelBuffer,
    platform::{
        Platform, PlatformError, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]

    import { Theme, ThemeMode } from "../ui/theme.slint";
    import { Button } from "../ui/widgets/button.slint";
    import { CenterText } from "../ui/widgets/center_text.slint";
    import { NumMetricsProbe, NumText } from "../ui/widgets/num_text.slint";
    import { Select } from "../ui/widgets/select.slint";
    import { Tag } from "../ui/widgets/tag.slint";
    import { TextField } from "../ui/widgets/text_field.slint";
    import { Toggle } from "../ui/widgets/toggle.slint";

    export { Theme, ThemeMode }

    export component CenteringRig inherits Window {
        width: 240px;
        height: 120px;
        background: Theme.surface;

        in property <int> active-kind: 0;
        in property <string> sample: "";
        in property <bool> toggle-checked: false;
        in property <bool> toggle-enabled: true;

        NumMetricsProbe { }

        if root.active-kind == 0 : Button {
            x: 20px;
            y: 20px;
            width: 160px;
            text: root.sample;
        }

        if root.active-kind == 1 : Tag {
            x: 20px;
            y: 20px;
            width: 160px;
            text: root.sample;
        }

        if root.active-kind == 2 : Select {
            x: 20px;
            y: 20px;
            width: 160px;
            text: root.sample;
            options: [root.sample];
            selected_index: -1;
            open: true;
        }

        if root.active-kind == 3 : TextField {
            x: 20px;
            y: 20px;
            width: 160px;
            text: root.sample;
        }

        if root.active-kind == 4 : CenterText {
            x: 20px;
            y: 20px;
            width: 160px;
            height: 28px;
            text: root.sample;
            font-size: Theme.font_size_md;
            horizontal-alignment: center;
        }

        if root.active-kind == 5 : NumText {
            x: 20px;
            y: 20px;
            width: 160px;
            height: 28px;
            text: root.sample;
            font-size: Theme.font_size_md;
            horizontal-alignment: center;
        }

        if root.active-kind == 6 : Toggle {
            x: 20px;
            y: 20px;
            checked: root.toggle-checked;
            enabled: root.toggle-enabled;
        }
    }
}

thread_local! {
    static WINDOW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    static TIME_MS: Cell<u64> = const { Cell::new(100) };
}

struct TestPlatform;

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(WINDOW.with(Rc::clone))
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(TIME_MS.with(Cell::get))
    }
}

struct Frame {
    size: PhysicalSize,
    pixels: SharedPixelBuffer<Rgb8Pixel>,
}

impl Frame {
    fn at(&self, x: usize, y: usize) -> Rgb8Pixel {
        self.pixels.as_slice()[y * self.size.width as usize + x]
    }
}

fn install_platform() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
}

fn set_size(window: &slint::Window, scale: f32, width: u32, height: u32) {
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    WINDOW.with(|adapter| {
        adapter.set_size(PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        ));
    });
}

fn draw() -> Frame {
    slint::platform::update_timers_and_animations();
    let (size, pixels) = WINDOW.with(|adapter| {
        let size = adapter.size();
        let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
        adapter.request_redraw();
        adapter.draw_if_needed(|renderer| {
            renderer.render(pixels.make_mut_slice(), size.width as usize);
        });
        (size, pixels)
    });
    Frame { size, pixels }
}

fn px_diff(a: Rgb8Pixel, b: Rgb8Pixel) -> u8 {
    a.r.abs_diff(b.r)
        .max(a.g.abs_diff(b.g))
        .max(a.b.abs_diff(b.b))
}

/// 在指定纵向逻辑范围内找出两帧像素差的墨迹上下边（物理像素，含两端）。
fn diff_rows_in_range(
    a: &Frame,
    b: &Frame,
    scale: f32,
    y_min_logical: f32,
    y_max_logical: f32,
    threshold: u8,
) -> Option<(usize, usize)> {
    assert_eq!(a.size, b.size, "两帧尺寸应相同");
    let w = a.size.width as usize;
    let h = a.size.height as usize;
    let y_lo = (y_min_logical * scale).floor().max(0.0) as usize;
    let y_hi = (y_max_logical * scale).ceil().min(h as f32) as usize;
    let (mut min_y, mut max_y) = (usize::MAX, 0);
    for y in y_lo..y_hi {
        for x in 0..w {
            if px_diff(a.at(x, y), b.at(x, y)) >= threshold {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    (min_y <= max_y).then_some((min_y, max_y))
}

const BLANK: &str = " ";
// 用上下闭合的满框字作为中文基准，不把“文”等字的撇捺重心当成字体中心。
const SAMPLES: &[(&str, &str)] = &[("中文", "国"), ("大写", "HHH"), ("数字", "0123")];
const SCALES: &[f32] = &[1.0, 1.25, 1.5, 2.0];
const MAX_CENTER_ERR_LOGICAL: f32 = 0.5;

#[test]
fn widgets_vertical_centering() {
    install_platform();
    let rig = CenteringRig::new().expect("创建 CenteringRig 失败");
    let theme = rig.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);

    let targets: &[(i32, &str, f32, f32)] = &[
        (0, "Button", 20.0, 28.0),
        (1, "Tag", 20.0, 20.0),
        (2, "Select触发器", 20.0, 28.0),
        (2, "Select选项行", 48.0, 42.0),
        (3, "TextField", 20.0, 28.0),
        (4, "CenterText", 20.0, 28.0),
        (5, "NumText", 20.0, 28.0),
    ];

    let mut failures = Vec::new();
    for &scale in SCALES {
        set_size(rig.window(), scale, 240, 120);
        for &(kind, name, top, height) in targets {
            rig.set_active_kind(kind);
            rig.set_sample(BLANK.into());
            let base = draw();

            let expected_center = top + height / 2.0;
            for &(label, text) in SAMPLES {
                rig.set_sample(text.into());
                let frame = draw();
                let (y0, y1) = diff_rows_in_range(&frame, &base, scale, top, top + height, 90)
                    .unwrap_or_else(|| panic!("{name} [{label}] scale={scale} 未检测到墨迹"));
                // 物理像素外缘为 [y0, y1 + 1]，中心取外缘中点。
                let ink_center = (y0 + y1 + 1) as f32 / 2.0 / scale;
                let err = ink_center - expected_center;
                println!(
                    "{name} [{label}] scale={scale:.2}: y={y0}..{y1}, ink_center={ink_center:.2}, expected={expected_center:.2}, err={err:+.2}px"
                );
                if err.abs() > MAX_CENTER_ERR_LOGICAL {
                    failures.push(format!("{name} [{label}] scale={scale:.2} 垂直中心偏差 {err:+.2} 逻辑 px 超出 ±{MAX_CENTER_ERR_LOGICAL}px"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn toggle_knob_colors_light_and_dark() {
    install_platform();
    let rig = CenteringRig::new().expect("创建 CenteringRig 失败");
    let theme = rig.global::<Theme>();
    theme.set_reduce_motion(true);
    rig.set_active_kind(6);
    let scale = 2.0f32;
    set_size(rig.window(), scale, 240, 120);

    let px_at = |frame: &Frame, lx: f32, ly: f32| {
        frame.at((lx * scale).round() as usize, (ly * scale).round() as usize)
    };
    let white = Rgb8Pixel {
        r: 0xFF,
        g: 0xFF,
        b: 0xFF,
    };
    let light_border = Rgb8Pixel {
        r: 0xB8,
        g: 0xB1,
        b: 0xA3,
    };
    let dark_on = Rgb8Pixel {
        r: 0x13,
        g: 0x14,
        b: 0x17,
    };
    let dark_dim = Rgb8Pixel {
        r: 0x94,
        g: 0x98,
        b: 0xA1,
    };

    // 浅色：开、关、不可用三种状态圆点均为白色，且带 1 px 低对比描边。
    theme.set_mode(ThemeMode::Light);
    for (state, enabled, checked, knob_cx) in [
        ("关", true, false, 28.0),
        ("开", true, true, 48.0),
        ("不可用", false, false, 28.0),
    ] {
        rig.set_toggle_enabled(enabled);
        rig.set_toggle_checked(checked);
        let frame = draw();
        assert_eq!(
            px_at(&frame, knob_cx, 30.0),
            white,
            "浅色开关[{state}]圆点中心应为白色"
        );
        assert_eq!(
            px_at(&frame, knob_cx, 23.25),
            light_border,
            "浅色开关[{state}]圆点应有 1 px 低对比描边"
        );
    }

    // 深色：保持原有圆点颜色（开启为 #131417，关闭与不可用为 #9498A1）。
    theme.set_mode(ThemeMode::Dark);
    for (state, enabled, checked, knob_cx, expected) in [
        ("关", true, false, 28.0, dark_dim),
        ("开", true, true, 48.0, dark_on),
        ("不可用", false, false, 28.0, dark_dim),
    ] {
        rig.set_toggle_enabled(enabled);
        rig.set_toggle_checked(checked);
        let frame = draw();
        assert_eq!(
            px_at(&frame, knob_cx, 30.0),
            expected,
            "深色开关[{state}]圆点颜色应与原色一致"
        );
    }
}
