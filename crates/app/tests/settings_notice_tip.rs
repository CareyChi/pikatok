//! 设置页插件行“特别提示”悬停、提示框动效、图标对齐与“有数据”标注离屏测试（ui.md §4.6）。
//! 数据全部为虚构。

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::OnceLock,
    time::{Duration, Instant},
};

use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, ModelRc, PhysicalSize, Rgb8Pixel, VecModel,
    platform::{
        Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]
    import { Theme, ThemeMode } from "../ui/theme.slint";
    import { HoverTip, HoverTipText } from "../ui/widgets/hover_tip.slint";
    import { SettingsView } from "../ui/views/settings.slint";
    import {
        PluginsData, PluginRow, PluginGroup, PluginOrigin, PluginDragPreview, PluginList
    } from "../ui/views/settings/plugins.slint";

    export { Theme, ThemeMode, PluginsData, PluginRow, PluginGroup, PluginOrigin }

    export component SettingsTipHarness inherits Window {
        width: 960px;
        height: 600px;
        background: Theme.surface;

        i-settings := SettingsView {
            width: root.width;
            height: root.height;
        }
    }

    export component SettingsReenterHarness inherits Window {
        in-out property <bool> settings_open: true;
        width: 960px;
        height: 600px;
        background: Theme.surface;

        if root.settings_open : SettingsView {
            width: root.width;
            height: root.height;
        }
    }

    export component HoverTipHarness inherits Window {
        in property <bool> tip_shown: false;
        in property <length> tip_max_width: 220px;
        in property <string> tip_text: "";
        out property <length> actual_width: i-tip.width;
        out property <length> actual_height: i-tip.height;
        out property <float> actual_opacity: i-tip.opacity;
        out property <bool> actual_visible: i-tip.visible;

        width: 480px;
        height: 300px;
        background: Theme.bg;

        i-tip := HoverTip {
            x: 16px;
            y: 16px;
            shown: root.tip_shown;
            tip_max_width: root.tip_max_width;

            HoverTipText {
                text: root.tip_text;
            }
        }
    }

    export component DragPreviewHarness inherits Window {
        width: 800px;
        height: 120px;
        background: Theme.bg;

        PluginDragPreview {
            viewport_x: 0px;
            viewport_y: 0px;
            viewport_width: root.width;
        }
    }

    export component PluginHoverHarness inherits Window {
        width: 800px;
        height: 200px;
        background: Theme.surface;

        PluginList {
            x: 0px;
            y: 0px;
            width: root.width;
            height: self.preferred-height;
            rows: PluginsData.rows;
            visible_top: 0px;
            visible_bottom: root.height;
            list_id: 0;
        }
    }
}

struct Offscreen;

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        ADAPTER.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&adapter)));
        Ok(adapter)
    }

    fn duration_since_start(&self) -> Duration {
        if let Some(now) = FROZEN_CLOCK.get() {
            return now;
        }
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed()
    }
}

thread_local! {
    static FROZEN_CLOCK: Cell<Option<Duration>> = const { Cell::new(None) };
    static FROZEN_HIGH_WATER: Cell<Duration> = const { Cell::new(Duration::from_secs(10)) };
    static ADAPTER: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

fn install_platform() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        slint::platform::set_platform(Box::new(Offscreen)).expect("安装离屏软件渲染平台");
    });
}

/// 切到内置英文词条：测试环境可能没有中文字体，标签与提示文字用 ASCII 才有字形。
/// 须在窗口创建之后调用。
fn use_english() {
    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    app::i18n::apply(Some(english.messages));
}

fn adapter() -> Rc<MinimalSoftwareWindow> {
    ADAPTER.with(|cell| cell.borrow().clone().expect("离屏窗口尚未创建"))
}

fn render_pixels(width: usize, height: usize) -> Vec<Rgb8Pixel> {
    let win = adapter();
    let mut buffer = vec![Rgb8Pixel::default(); width * height];
    slint::platform::update_timers_and_animations();
    win.request_redraw();
    win.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width);
    });
    buffer
}

fn with_frozen_clock<R>(f: impl FnOnce(&mut dyn FnMut(u64)) -> R) -> R {
    // 单调递增：避免前一个用例结束后的全局动画时钟大于下一个用例起点
    let start = FROZEN_HIGH_WATER.get();
    let prev = FROZEN_CLOCK.replace(Some(start));
    let mut advance = |ms: u64| {
        let cur = FROZEN_CLOCK.get().unwrap() + Duration::from_millis(ms);
        FROZEN_CLOCK.set(Some(cur));
        if cur > FROZEN_HIGH_WATER.get() {
            FROZEN_HIGH_WATER.set(cur);
        }
        slint::platform::update_timers_and_animations();
    };
    let result = f(&mut advance);
    if let Some(end) = FROZEN_CLOCK.get() {
        let next = end + Duration::from_millis(1);
        if next > FROZEN_HIGH_WATER.get() {
            FROZEN_HIGH_WATER.set(next);
        }
    }
    FROZEN_CLOCK.set(prev);
    result
}

fn rgb(c: slint::Color) -> [u8; 3] {
    [c.red(), c.green(), c.blue()]
}

fn dist(p: Rgb8Pixel, c: [u8; 3]) -> i32 {
    (p.r as i32 - c[0] as i32).abs()
        + (p.g as i32 - c[1] as i32).abs()
        + (p.b as i32 - c[2] as i32).abs()
}

fn near(p: Rgb8Pixel, c: [u8; 3], tol: i32) -> bool {
    dist(p, c) <= tol
}

fn move_to(window: &impl ComponentHandle, pos: LogicalPosition) {
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
}

fn press_at(window: &impl ComponentHandle, pos: LogicalPosition) {
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button: PointerEventButton::Left,
    });
}

fn release_at(window: &impl ComponentHandle, pos: LogicalPosition) {
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button: PointerEventButton::Left,
        });
}

fn visit_plugins(window: &impl ComponentHandle) {
    let nav = LogicalPosition::new(60., 54.);
    press_at(window, nav);
    release_at(window, nav);
}

fn sample_row(id: &str, name: &str, group: PluginGroup, head: bool) -> PluginRow {
    PluginRow {
        id: id.into(),
        name: name.into(),
        badge: "EX".into(),
        color_index: 0,
        version: "1.0.0".into(),
        origin: PluginOrigin::Builtin,
        usage: true,
        quota: false,
        enabled: true,
        pending: false,
        group,
        group_head: head,
        notice: "".into(),
        language: false,
        has_usage: false,
    }
}

/// 在像素缓冲中找到以 `border` 色描边的圆角矩形（配对上下直线边框，兼容抗锯齿圆角与 1.0/1.5/2.0 缩放）。
fn find_boxes(
    pixels: &[Rgb8Pixel],
    size: (usize, usize),
    border: [u8; 3],
    bg: [u8; 3],
    x_range: std::ops::Range<usize>,
    y_range: std::ops::Range<usize>,
    min_size: (usize, usize),
) -> Vec<(usize, usize, usize, usize)> {
    let (width, height) = size;
    let (min_w, min_h) = min_size;
    let is_border = |x: usize, y: usize| -> bool { near(pixels[y * width + x], border, 55) };
    let y_end = y_range.end.min(height);
    let x_end = x_range.end.min(width);
    // 收集所有足够长的水平边框段（圆角会裁掉两端若干像素）
    let seg_min = (min_w / 2).max(12);
    let mut segs: Vec<(usize, usize, usize)> = Vec::new();
    for y in y_range.start..y_end {
        let mut x = x_range.start;
        while x < x_end {
            if !is_border(x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < x_end && is_border(x, y) {
                x += 1;
            }
            if x - start >= seg_min {
                segs.push((y, start, x - 1));
            }
        }
    }
    // 配对同列范围的上下边，并检查左右竖边框与内部背景色
    let mut boxes: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (i, &(y0, s0, e0)) in segs.iter().enumerate() {
        for &(y1, s1, e1) in segs.iter().skip(i + 1) {
            if y1 + 1 < y0 + min_h {
                continue;
            }
            if y1 - y0 > 320 {
                break;
            }
            let s_diff = s0.abs_diff(s1);
            let e_diff = e0.abs_diff(e1);
            if s_diff > 6 || e_diff > 6 {
                continue;
            }
            let mid_y = (y0 + y1) / 2;
            let mid_s = s0.min(s1);
            let mid_e = e0.max(e1);
            let left_search = mid_s.saturating_sub(14).max(x_range.start)..=mid_s;
            let mut right_search = mid_e..=(mid_e + 14).min(x_end.saturating_sub(1));
            // 从水平边两端向外搜索，避免误命中相邻文字的抗锯齿像素
            let Some(lx) = left_search.rev().find(|&x| is_border(x, mid_y)) else {
                continue;
            };
            let Some(rx) = right_search.find(|&x| is_border(x, mid_y)) else {
                continue;
            };
            if rx - lx + 1 < min_w {
                continue;
            }
            // 内部应存在背景色像素
            let has_bg =
                (lx + 2..rx.saturating_sub(1)).any(|cx| near(pixels[mid_y * width + cx], bg, 25));
            if !has_bg {
                continue;
            }
            // 防止把多条不同行的边框配到一起：同一竖边中段不应断成明显空白
            let third = ((y1 - y0) / 3).max(2);
            let v_ok = (y0 + third..=y1.saturating_sub(third)).all(|vy| {
                ((lx.saturating_sub(1))..=(lx + 1).min(x_end - 1)).any(|vx| is_border(vx, vy))
                    && ((rx.saturating_sub(1))..=(rx + 1).min(x_end - 1))
                        .any(|vx| is_border(vx, vy))
            });
            if !v_ok {
                continue;
            }
            let candidate = (lx, y0, rx, y1);
            if let Some(existing) = boxes.iter_mut().find(|b| {
                b.0.abs_diff(candidate.0) <= 6
                    && b.2.abs_diff(candidate.2) <= 6
                    && b.1.abs_diff(candidate.1) <= 6
                    && b.3.abs_diff(candidate.3) <= 6
            }) {
                existing.0 = existing.0.min(candidate.0);
                existing.1 = existing.1.min(candidate.1);
                existing.2 = existing.2.max(candidate.2);
                existing.3 = existing.3.max(candidate.3);
            } else {
                boxes.push(candidate);
            }
        }
    }
    boxes.sort_by_key(|b| (b.1, b.0));
    boxes
}

/// NoticeTag 图标相对标签框中心的设计下移量（逻辑像素）：图标路径在 16 格里的几何中心为 y=8.8
/// （`M 8 3.3 … 14.3`），格中心为 8，下移 0.8 格（`icon_size` 16px），使图标与中文笔画垂直居中。
const NOTICE_ICON_SHIFT: f64 = 0.8;

/// 测量 NoticeTag 内图标的墨迹垂直中心（物理像素，按像素边计）；图标是标签内最左侧的一段墨迹，
/// 与右侧文字的字体无关。
fn measure_icon_center(
    pixels: &[Rgb8Pixel],
    width: usize,
    rect: (usize, usize, usize, usize),
    bg: [u8; 3],
    fg: [u8; 3],
    scale: f32,
) -> f64 {
    let inset = (scale * 2.0).ceil() as usize;
    let x0 = rect.0 + inset;
    let x1 = rect.2.saturating_sub(inset);
    let y0 = rect.1 + inset;
    let y1 = rect.3.saturating_sub(inset);
    let full_dist = ((fg[0] as f64 - bg[0] as f64).powi(2)
        + (fg[1] as f64 - bg[1] as f64).powi(2)
        + (fg[2] as f64 - bg[2] as f64).powi(2))
    .sqrt();
    let coverage = |p: Rgb8Pixel| -> f64 {
        let d_bg = ((p.r as f64 - bg[0] as f64).powi(2)
            + (p.g as f64 - bg[1] as f64).powi(2)
            + (p.b as f64 - bg[2] as f64).powi(2))
        .sqrt();
        (d_bg / full_dist).clamp(0.0, 1.0)
    };
    let col_has_ink = |x: usize| -> bool {
        (y0..=y1)
            .map(|y| coverage(pixels[y * width + x]))
            .sum::<f64>()
            > 0.15
    };
    let icon_start = (x0..=x1).find(|&x| col_has_ink(x)).expect("未找到图标墨迹");
    let icon_end = (icon_start..=x1)
        .find(|&x| !col_has_ink(x))
        .map(|x| x - 1)
        .expect("未找到图标与文字之间的间隙");
    let (mut min_y, mut max_y) = (usize::MAX, 0usize);
    for y in y0..=y1 {
        for x in icon_start..=icon_end {
            if coverage(pixels[y * width + x]) > 0.15 {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    (min_y as f64 + max_y as f64 + 1.0) / 2.0
}

/// 图标中心应落在标签框（上下边框像素之间）中心下方 `NOTICE_ICON_SHIFT × 缩放` 处，容差 1 物理像素。
fn icon_center_ok(icon_center: f64, rect: (usize, usize, usize, usize), scale: f32) -> bool {
    let box_center = (rect.1 + rect.3 + 1) as f64 / 2.0;
    (icon_center - (box_center + NOTICE_ICON_SHIFT * scale as f64)).abs() <= 1.0
}

fn check_hover_tip_component_wraps_and_animates() {
    install_platform();
    with_frozen_clock(|advance| {
        let window = HoverTipHarness::new().unwrap();
        use_english();
        window.global::<Theme>().set_mode(ThemeMode::Light);
        window.show().unwrap();
        window.window().set_size(LogicalSize::new(480.0, 300.0));
        window.set_tip_max_width(220.0);
        window.set_tip_text("Short tip".into());
        render_pixels(480, 300);

        assert!(!window.get_actual_visible());
        assert_eq!(window.get_actual_opacity(), 0.0);
        let short_w = window.get_actual_width();
        let short_h = window.get_actual_height();
        assert!(
            short_w < 220.0,
            "短文本宽度应小于 tip_max_width：actual={short_w}"
        );

        // 长文本超宽换行，宽度受 tip_max_width 限制且高度增加
        window.set_tip_text(
            "This is a very long special notice text used to verify that HoverTip wraps automatically once it exceeds tip_max_width and that its height grows accordingly.".into(),
        );
        render_pixels(480, 300);
        let long_w = window.get_actual_width();
        let long_h = window.get_actual_height();
        assert!(
            (long_w - 220.0).abs() <= 1.0,
            "长文本宽度应等于 tip_max_width：actual={long_w}"
        );
        assert!(
            long_h > short_h * 1.5,
            "长文本换行后高度应明显增加：short_h={short_h}, long_h={long_h}"
        );

        // 渐显 120ms
        window.set_tip_shown(true);
        render_pixels(480, 300);
        advance(60);
        render_pixels(480, 300);
        let mid_in = window.get_actual_opacity();
        assert!(
            mid_in > 0.1 && mid_in < 0.99,
            "渐显 60ms 时应处于半透明：{mid_in}"
        );
        assert!(window.get_actual_visible());
        advance(60);
        render_pixels(480, 300);
        assert_eq!(window.get_actual_opacity(), 1.0);

        // 渐隐 120ms
        window.set_tip_shown(false);
        render_pixels(480, 300);
        advance(60);
        render_pixels(480, 300);
        let mid_out = window.get_actual_opacity();
        assert!(
            mid_out > 0.01 && mid_out < 0.9,
            "渐隐 60ms 时应处于半透明：{mid_out}"
        );
        assert!(window.get_actual_visible());
        advance(60);
        render_pixels(480, 300);
        assert_eq!(window.get_actual_opacity(), 0.0);
        assert!(!window.get_actual_visible());
    });
}

// 行的悬停淡出与提示框淡出时长不同。用同一帧同一扫描线的框外空白作对照。
fn tip_edge_and_background(
    pixels: &[Rgb8Pixel],
    width: usize,
    tip: (usize, usize, usize, usize),
) -> (Rgb8Pixel, Rgb8Pixel) {
    let row = tip.1 * width;
    (pixels[row + (tip.0 + tip.2) / 2], pixels[row + tip.0 - 6])
}

fn check_settings_notice_tip_interaction_alignment_and_has_usage() {
    install_platform();
    with_frozen_clock(|advance| {
        let window = SettingsTipHarness::new().unwrap();
        use_english();
        let theme = window.global::<Theme>();
        theme.set_mode(ThemeMode::Light);
        theme.set_reduce_motion(false);
        let surface = rgb(theme.get_surface());
        let low = rgb(theme.get_low());
        let low_text = rgb(theme.get_low_text());
        let hairline = rgb(theme.get_hairline());
        let outline_dim = rgb(theme.get_outline_dim());
        let row_hover = rgb(theme.get_row_hover());

        let notice_full = "A fictional special notice used to verify hover popup, fade in and out, and wrapping of over-wide text.";
        let mut r0 = sample_row("example-a", "Alpha", PluginGroup::Found, true);
        r0.notice = notice_full.into();
        r0.has_usage = true;

        let mut r1 = sample_row("example-b", "Beta", PluginGroup::Found, false);
        r1.has_usage = false;

        let mut r2 = sample_row(
            "example-long",
            "A very very very very very very very very very very very very very very very very very very very very very very very very long plugin name used to verify that the ellipsis does not squeeze out the tags",
            PluginGroup::Missing,
            true,
        );
        r2.has_usage = true;
        r2.notice = "Notice of a missing item".into();

        let data = window.global::<PluginsData>();
        data.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![
            r0.clone(),
            r1.clone(),
            r2.clone(),
        ]))));

        let expands = Rc::new(RefCell::new(Vec::<String>::new()));
        let exp_c = Rc::clone(&expands);
        data.on_expand_toggled(move |id| exp_c.borrow_mut().push(id.to_string()));
        let reorders = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        let reo_c = Rc::clone(&reorders);
        data.on_reorder_requested(move |a, b| {
            reo_c.borrow_mut().push((a.to_string(), b.to_string()));
        });

        window.show().unwrap();
        let (lw, lh) = (960.0f32, 600.0f32);
        window.window().set_size(LogicalSize::new(lw, lh));
        adapter().set_size(PhysicalSize::new(lw as u32, lh as u32));
        render_pixels(lw as usize, lh as usize);
        visit_plugins(&window);
        let base_frame = render_pixels(lw as usize, lh as usize);

        // 找到第一行与第三行（未安装）的 NoticeTag
        let notice_boxes = find_boxes(
            &base_frame,
            (lw as usize, lh as usize),
            low,
            surface,
            130..lw as usize,
            60..300,
            (40, 16),
        );
        assert_eq!(
            notice_boxes.len(),
            2,
            "应找到两处 NoticeTag：{notice_boxes:?}"
        );
        let tag0 = notice_boxes[0];
        let tag2 = notice_boxes[1];
        let tag0_center = LogicalPosition::new(
            ((tag0.0 + tag0.2) as f32) / 2.0,
            ((tag0.1 + tag0.3) as f32) / 2.0,
        );

        let mut failures: Vec<String> = Vec::new();

        // 检查“有数据”中性描边标注位置与宽度（在第一行和未安装行均显示，且在 NoticeTag 右侧）
        let neutral_r0 = find_boxes(
            &base_frame,
            (lw as usize, lh as usize),
            hairline,
            surface,
            140..lw as usize,
            tag0.1.saturating_sub(2)..tag0.3 + 2,
            (30, 16),
        );
        let has_usage_r0 = neutral_r0.iter().find(|b| b.0 > tag0.2).copied();
        if neutral_r0.len() < 2 {
            failures.push(format!(
                "第一行应同时包含“有数据”与来源标签：{neutral_r0:?}"
            ));
        }
        let w_has_usage = has_usage_r0.map(|b| b.2 - b.0 + 1).unwrap_or(0);
        if w_has_usage < 40 {
            failures.push(format!("“有数据”标注宽度不应被挤小：w={w_has_usage}"));
        }

        // 未安装长名称行也应显示“有数据”，且在 NoticeTag 右侧、宽度与正常行一致
        let neutral_r2 = find_boxes(
            &base_frame,
            (lw as usize, lh as usize),
            hairline,
            surface,
            140..lw as usize,
            tag2.1.saturating_sub(2)..tag2.3 + 2,
            (30, 16),
        );
        let has_usage_r2 = neutral_r2.iter().find(|b| b.0 > tag2.2).copied();
        match has_usage_r2 {
            Some(b) => {
                let w_r2 = b.2 - b.0 + 1;
                if w_has_usage > 0 && w_r2.abs_diff(w_has_usage) > 2 {
                    failures.push(format!(
                        "长名称不应挤小“有数据”标注：r0={w_has_usage}, r2={w_r2}"
                    ));
                }
            }
            None => failures.push(format!(
                "未安装长名称行也应显示“有数据”且位于“特别提示”右侧：{neutral_r2:?}"
            )),
        }

        // 第二行 has_usage = false，不应有“有数据”标注（仅来源标签一个中性框）
        let r1_y = tag0.1 + 41..tag0.3 + 45;
        let neutral_r1 = find_boxes(
            &base_frame,
            (lw as usize, lh as usize),
            hairline,
            surface,
            140..lw as usize,
            r1_y,
            (30, 16),
        );
        if neutral_r1.len() != 1 {
            failures.push(format!(
                "has_usage 为假的行只应有来源一个中性标注：{neutral_r1:?}"
            ));
        }

        // 1. 悬停在 NoticeTag 上：提示弹出、渐显 120ms、行悬停底色仍在
        move_to(&window, tag0_center);
        render_pixels(lw as usize, lh as usize);
        if data.get_notice_tip().as_str() != notice_full {
            failures.push(format!(
                "悬停 NoticeTag 后 notice_tip 不符：{:?}",
                data.get_notice_tip()
            ));
        }
        // 60ms 提示框渐显中
        advance(60);
        let mid_in = render_pixels(lw as usize, lh as usize);
        // 检查提示框出现并渐显
        advance(60);
        let full_in = render_pixels(lw as usize, lh as usize);
        // 检查行悬停底色：120ms 时取“特别提示”左侧空白行区域采样
        let hover_x = tag0.0 - 12;
        let hover_sample = full_in[tag0.1 * lw as usize + hover_x];
        let surface_px = Rgb8Pixel::new(surface[0], surface[1], surface[2]);
        if !(dist(hover_sample, row_hover) < dist(surface_px, row_hover) / 2
            || near(hover_sample, row_hover, 16))
        {
            failures.push(format!(
                "悬停 NoticeTag 时行悬停底色不应消失：sample={hover_sample:?}, row_hover={row_hover:?}"
            ));
        }
        let tip_boxes = find_boxes(
            &full_in,
            (lw as usize, lh as usize),
            outline_dim,
            surface,
            120..lw as usize,
            tag0.3..(tag0.3 + 120).min(lh as usize),
            (40, 20),
        );
        if tip_boxes.len() != 1 {
            failures.push(format!("悬停 120ms 后应渲染提示框：{tip_boxes:?}"));
        } else {
            let tip_box = tip_boxes[0];
            let mid_box_px = mid_in[tip_box.1 * lw as usize + (tip_box.0 + tip_box.2) / 2];
            if !(dist(mid_box_px, outline_dim) > 5 && dist(mid_box_px, surface) > 5) {
                failures.push(format!(
                    "60ms 渐显途中提示框边框应处于半透明：{mid_box_px:?}"
                ));
            }
            // 移开后：notice_tip 立即清空，60ms 仍保留原位置且半透明，120ms 完全消失
            move_to(&window, LogicalPosition::new(200.0, 400.0));
            render_pixels(lw as usize, lh as usize);
            if data.get_notice_tip().as_str() != "" {
                failures.push(format!(
                    "移开后 notice_tip 未清空：{:?}",
                    data.get_notice_tip()
                ));
            }
            advance(60);
            let mid_out = render_pixels(lw as usize, lh as usize);
            let (mid_out_px, row_px) = tip_edge_and_background(&mid_out, lw as usize, tip_box);
            if dist(mid_out_px, [row_px.r, row_px.g, row_px.b]) <= 5 {
                failures.push(format!(
                    "60ms 渐隐途中提示框仍应保留在原位置：{mid_out_px:?}"
                ));
            }
            advance(60);
            let after_out = render_pixels(lw as usize, lh as usize);
            let (after_out_px, row_px) = tip_edge_and_background(&after_out, lw as usize, tip_box);
            println!("120ms 提示框上边缘 {after_out_px:?}，同一行底色 {row_px:?}");
            if after_out_px != row_px {
                failures.push(format!(
                    "120ms 渐隐结束后提示边框应还原到同一行底色：{after_out_px:?} / {row_px:?}"
                ));
            }
        }

        // 2. 在 NoticeTag 上点击展开行
        move_to(&window, tag0_center);
        render_pixels(lw as usize, lh as usize);
        press_at(&window, tag0_center);
        release_at(&window, tag0_center);
        render_pixels(lw as usize, lh as usize);
        if expands.borrow().as_slice() != ["example-a"] {
            failures.push(format!("点击 NoticeTag 未展开行：{:?}", expands.borrow()));
        }

        // 3. 在 NoticeTag 上长按 180ms 开始拖动，不展开、不显示提示
        expands.borrow_mut().clear();
        press_at(&window, tag0_center);
        render_pixels(lw as usize, lh as usize);
        advance(190);
        render_pixels(lw as usize, lh as usize);
        if data.get_dragging_id().as_str() != "example-a" {
            failures.push(format!(
                "长按 NoticeTag 180ms 未开始拖动：{:?}",
                data.get_dragging_id()
            ));
        }
        if data.get_notice_tip().as_str() != "" {
            failures.push(format!(
                "长按拖动时不应显示提示：{:?}",
                data.get_notice_tip()
            ));
        }
        // 拖动期间移到另一行的 NoticeTag 也不应显示提示
        let tag2_center = LogicalPosition::new(
            ((tag2.0 + tag2.2) as f32) / 2.0,
            ((tag2.1 + tag2.3) as f32) / 2.0,
        );
        move_to(&window, tag2_center);
        render_pixels(lw as usize, lh as usize);
        if data.get_notice_tip().as_str() != "" {
            failures.push(format!(
                "拖动经过另一 NoticeTag 时不应显示提示：{:?}",
                data.get_notice_tip()
            ));
        }
        release_at(&window, tag2_center);
        advance(250);
        render_pixels(lw as usize, lh as usize);
        if !expands.borrow().is_empty() {
            failures.push(format!("长按拖动后不应展开行：{:?}", expands.borrow()));
        }

        // 3b. 从 NoticeTag 按住并拖动到同组另一行应触发重排
        let r1_center = LogicalPosition::new(tag0_center.x, tag0_center.y + 43.0);
        press_at(&window, tag0_center);
        move_to(
            &window,
            LogicalPosition::new(tag0_center.x, tag0_center.y + 12.0),
        );
        render_pixels(lw as usize, lh as usize);
        move_to(&window, r1_center);
        render_pixels(lw as usize, lh as usize);
        if data.get_dragging_id().as_str() != "example-a" {
            failures.push(format!(
                "从 NoticeTag 移动未开始拖动：{:?}",
                data.get_dragging_id()
            ));
        }
        release_at(&window, r1_center);
        advance(250);
        render_pixels(lw as usize, lh as usize);
        if reorders.borrow().as_slice() != [("example-a".to_owned(), "example-b".to_owned())] {
            failures.push(format!(
                "从 NoticeTag 拖动到同组另一行未触发重排：{:?}",
                reorders.borrow()
            ));
        }

        // 4. 在 NoticeTag 上滚轮可滚动列表并收起提示
        let many: Vec<_> = (0..18)
            .map(|i| {
                let mut r = sample_row(
                    &format!("p-{i}"),
                    &format!("Plugin {i}"),
                    PluginGroup::Found,
                    i == 0,
                );
                r.notice = format!("Notice {i}").into();
                r
            })
            .collect();
        data.set_rows(ModelRc::from(Rc::new(VecModel::from(many))));
        render_pixels(lw as usize, lh as usize);
        move_to(&window, tag0_center);
        render_pixels(lw as usize, lh as usize);
        if data.get_notice_tip().is_empty() {
            failures.push("滚轮测试前悬停 NoticeTag 未弹出提示".into());
        }
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: tag0_center,
                delta_x: 0.0,
                delta_y: -160.0,
            });
        render_pixels(lw as usize, lh as usize);
        if data.get_notice_tip().as_str() != "" {
            failures.push("滚动列表时提示应收起".into());
        }

        // 4b. 超出视图下方时翻到标签上方
        move_to(&window, LogicalPosition::new(20.0, 20.0));
        data.set_notice_tip("".into());
        let flip_rows: Vec<_> = (0..12)
            .map(|i| {
                let mut r = sample_row(
                    &format!("f-{i}"),
                    &format!("Flip {i}"),
                    PluginGroup::Found,
                    i == 0,
                );
                if i == 11 {
                    r.notice =
                        "Bottom notice line one\nBottom notice line two\nBottom notice line three"
                            .into();
                }
                r
            })
            .collect();
        data.set_rows(ModelRc::from(Rc::new(VecModel::from(flip_rows))));
        // 直接回到插件锚点；页面顶部现在是常规。
        visit_plugins(&window);
        let flip_base = render_pixels(lw as usize, lh as usize);
        let flip_boxes = find_boxes(
            &flip_base,
            (lw as usize, lh as usize),
            low,
            surface,
            130..lw as usize,
            400..lh as usize,
            (40, 16),
        );
        if let Some(&bottom_tag) = flip_boxes.last() {
            let bottom_pos = LogicalPosition::new(
                ((bottom_tag.0 + bottom_tag.2) as f32) / 2.0,
                ((bottom_tag.1 + bottom_tag.3) as f32) / 2.0,
            );
            move_to(&window, bottom_pos);
            render_pixels(lw as usize, lh as usize);
            advance(120);
            let flip_frame = render_pixels(lw as usize, lh as usize);
            let flipped = find_boxes(
                &flip_frame,
                (lw as usize, lh as usize),
                outline_dim,
                surface,
                120..lw as usize,
                100..bottom_tag.3,
                (40, 20),
            );
            if flipped.is_empty() {
                failures.push("底部行提示框超出视图下方时应翻到标签上方".into());
            }
            move_to(&window, LogicalPosition::new(200.0, 200.0));
            render_pixels(lw as usize, lh as usize);
            advance(120);
            render_pixels(lw as usize, lh as usize);
        } else {
            failures.push("底部行测试未找到位于视口下部的 NoticeTag".into());
        }

        // 5. 图标相对标签框的垂直位置（1.0、1.5、2.0），与字体无关
        move_to(&window, LogicalPosition::new(20.0, 20.0));
        data.set_notice_tip("".into());
        data.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![r0.clone()]))));
        for scale in [1.0f32, 1.5, 2.0] {
            let pw = (lw * scale).round() as usize;
            let ph = (lh * scale).round() as usize;
            window
                .window()
                .dispatch_event(WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
            adapter().set_size(PhysicalSize::new(pw as u32, ph as u32));
            let frame = render_pixels(pw, ph);
            let boxes = find_boxes(
                &frame,
                (pw, ph),
                low,
                surface,
                (130.0 * scale) as usize..pw,
                (60.0 * scale) as usize..(260.0 * scale) as usize,
                ((40.0 * scale) as usize, (16.0 * scale) as usize),
            );
            if boxes.len() != 1 {
                failures.push(format!("scale={scale} 应找到唯一 NoticeTag：{boxes:?}"));
                continue;
            }
            let icon = measure_icon_center(&frame, pw, boxes[0], surface, low_text, scale);
            if !icon_center_ok(icon, boxes[0], scale) {
                failures.push(format!(
                    "scale={scale:.1}: 图标中心 {icon:.2} 偏离标签框 {:?} 中心下方 {NOTICE_ICON_SHIFT}×缩放 超过 1px",
                    boxes[0]
                ));
            }
            // 负例：图标上移 2 逻辑像素时检查必须判失败
            if icon_center_ok(icon - 2.0 * scale as f64, boxes[0], scale) {
                failures.push(format!("scale={scale:.1}: 图标上移 2px 未被判出"));
            }
        }

        // 6. 拖动预览中显示“有数据”且不弹出提示
        window
            .window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
        let preview = DragPreviewHarness::new().unwrap();
        preview.global::<Theme>().set_mode(ThemeMode::Light);
        let pdata = preview.global::<PluginsData>();
        pdata.set_source_width(600.0);
        pdata.set_origin_x(0.0);
        pdata.set_origin_y(20.0);
        pdata.set_grab_y(0.0);
        pdata.set_drag_y(20.0);
        pdata.set_drag_row(r0.clone());
        pdata.set_dragging_id("example-a".into());
        pdata.set_notice_tip("".into());
        preview.show().unwrap();
        preview.window().set_size(LogicalSize::new(800.0, 120.0));
        adapter().set_size(PhysicalSize::new(800, 120));
        let pframe = render_pixels(800, 120);
        let p_notice = find_boxes(&pframe, (800, 120), low, surface, 0..800, 0..120, (40, 16));
        let p_neutral = find_boxes(
            &pframe,
            (800, 120),
            hairline,
            surface,
            0..800,
            0..120,
            (30, 16),
        );
        if p_notice.len() != 1 {
            failures.push(format!("拖动预览应包含 NoticeTag：{p_notice:?}"));
        } else {
            if p_neutral.len() != 2 || p_neutral[0].0 <= p_notice[0].2 {
                failures.push(format!("拖动预览中应显示“有数据”标注：{p_neutral:?}"));
            }
            let p_tip_pos = LogicalPosition::new(
                ((p_notice[0].0 + p_notice[0].2) as f32) / 2.0,
                ((p_notice[0].1 + p_notice[0].3) as f32) / 2.0,
            );
            move_to(&preview, p_tip_pos);
            render_pixels(800, 120);
            if pdata.get_notice_tip().as_str() != "" {
                failures.push("拖动预览悬停不应弹出提示".into());
            }
        }

        assert!(failures.is_empty(), "验证未通过：\n{}", failures.join("\n"));
    });
}

fn check_notice_tip_cleared_on_reload_and_reenter() {
    install_platform();
    with_frozen_clock(|advance| {
        let window = SettingsReenterHarness::new().unwrap();
        use_english();
        let theme = window.global::<Theme>();
        theme.set_mode(ThemeMode::Light);
        theme.set_reduce_motion(false);
        let surface = rgb(theme.get_surface());
        let low = rgb(theme.get_low());
        let outline_dim = rgb(theme.get_outline_dim());

        let notice_full = "A special notice that must not linger after reloading or re-entering the settings page.";
        let mut r0 = sample_row("reload-a", "Alpha", PluginGroup::Found, true);
        r0.notice = notice_full.into();
        let r1 = sample_row("reload-b", "Beta", PluginGroup::Found, false);

        let data = window.global::<PluginsData>();
        data.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![
            r0.clone(),
            r1.clone(),
        ]))));

        window.show().unwrap();
        let (lw, lh) = (960.0f32, 600.0f32);
        window.window().set_size(LogicalSize::new(lw, lh));
        adapter().set_size(PhysicalSize::new(lw as u32, lh as u32));
        render_pixels(lw as usize, lh as usize);
        visit_plugins(&window);
        let base_frame = render_pixels(lw as usize, lh as usize);

        let notice_boxes = find_boxes(
            &base_frame,
            (lw as usize, lh as usize),
            low,
            surface,
            130..lw as usize,
            60..300,
            (40, 16),
        );
        assert_eq!(notice_boxes.len(), 1, "应找到唯一的 NoticeTag");
        let tag0 = notice_boxes[0];
        let tag0_center = LogicalPosition::new(
            ((tag0.0 + tag0.2) as f32) / 2.0,
            ((tag0.1 + tag0.3) as f32) / 2.0,
        );

        // 1. 弹出提示后重载列表（移除该行），notice_tip 立即清空，渐隐期间保留原位置与文字，结束后消失
        move_to(&window, tag0_center);
        render_pixels(lw as usize, lh as usize);
        assert_eq!(data.get_notice_tip().as_str(), notice_full);
        advance(120);
        let full_in = render_pixels(lw as usize, lh as usize);
        let tip_boxes = find_boxes(
            &full_in,
            (lw as usize, lh as usize),
            outline_dim,
            surface,
            120..lw as usize,
            tag0.3..(tag0.3 + 120).min(lh as usize),
            (40, 20),
        );
        assert_eq!(tip_boxes.len(), 1, "悬停 120ms 后应渲染提示框");
        let tip_box = tip_boxes[0];

        // 移除包含 notice 的行
        let mut r1_head = r1.clone();
        r1_head.group_head = true;
        data.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![r1_head]))));
        render_pixels(lw as usize, lh as usize);
        assert_eq!(
            data.get_notice_tip().as_str(),
            "",
            "重载移除该行后 notice_tip 应立即清空"
        );
        advance(60);
        let mid_out = render_pixels(lw as usize, lh as usize);
        let (mid_out_px, row_px) = tip_edge_and_background(&mid_out, lw as usize, tip_box);
        assert!(
            dist(mid_out_px, [row_px.r, row_px.g, row_px.b]) > 5,
            "60ms 渐隐途中提示框应仍保留在原位置：{mid_out_px:?}"
        );
        advance(60);
        let after_out = render_pixels(lw as usize, lh as usize);
        let (after_out_px, row_px) = tip_edge_and_background(&after_out, lw as usize, tip_box);
        assert!(
            after_out_px == row_px,
            "120ms 渐隐结束后提示边框应还原到同一行底色：{after_out_px:?} / {row_px:?}"
        );

        // 2. 切离设置页并模拟残留 notice_tip，重新进入设置页时应清空且不显示旧提示
        window.set_settings_open(false);
        render_pixels(lw as usize, lh as usize);
        data.set_notice_tip(notice_full.into());
        data.set_notice_tip_x(tag0.0 as f32);
        data.set_notice_tip_y(tag0.3 as f32);
        window.set_settings_open(true);
        render_pixels(lw as usize, lh as usize);
        assert_eq!(
            data.get_notice_tip().as_str(),
            "",
            "重新进入设置页时 init 应清空旧 notice_tip"
        );
        advance(120);
        let reenter_frame = render_pixels(lw as usize, lh as usize);
        let reenter_tips = find_boxes(
            &reenter_frame,
            (lw as usize, lh as usize),
            outline_dim,
            surface,
            120..lw as usize,
            tag0.3..(tag0.3 + 120).min(lh as usize),
            (40, 20),
        );
        assert!(
            reenter_tips.is_empty(),
            "重新进入设置页后不应渲染旧提示框：{reenter_tips:?}"
        );
    });
}

fn check_plugin_row_hover_crossfade() {
    install_platform();
    with_frozen_clock(|advance| {
        let window = PluginHoverHarness::new().unwrap();
        use_english();
        let theme = window.global::<Theme>();
        theme.set_mode(ThemeMode::Light);
        theme.set_reduce_motion(false);
        let surface = rgb(theme.get_surface());
        let row_hover = rgb(theme.get_row_hover());

        let r0 = sample_row("hover-a", "Alpha", PluginGroup::Found, false);
        let r1 = sample_row("hover-b", "Beta", PluginGroup::Found, false);
        let data = window.global::<PluginsData>();
        data.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![r0, r1]))));

        window.show().unwrap();
        let (lw, lh) = (800.0f32, 200.0f32);
        window.window().set_size(LogicalSize::new(lw, lh));
        adapter().set_size(PhysicalSize::new(lw as u32, lh as u32));
        let base = render_pixels(lw as usize, lh as usize);
        let px_at = |buf: &[Rgb8Pixel], x: usize, y: usize| buf[y * lw as usize + x];
        let sx = 240usize;
        let y0 = 21usize;
        let y1 = 64usize;
        assert!(near(px_at(&base, sx, y0), surface, 2));
        assert!(near(px_at(&base, sx, y1), surface, 2));

        // 悬停第 1 行并等待渐显到位（40 ms）
        move_to(&window, LogicalPosition::new(sx as f32, y0 as f32));
        render_pixels(lw as usize, lh as usize);
        advance(240);
        let settled0 = render_pixels(lw as usize, lh as usize);
        assert!(near(px_at(&settled0, sx, y0), row_hover, 2));
        assert!(near(px_at(&settled0, sx, y1), surface, 2));

        // 移到第 2 行：20 ms 处两行均处于中间值
        move_to(&window, LogicalPosition::new(sx as f32, y1 as f32));
        render_pixels(lw as usize, lh as usize);
        advance(20);
        let mid = render_pixels(lw as usize, lh as usize);
        let p0_mid = px_at(&mid, sx, y0);
        let p1_mid = px_at(&mid, sx, y1);
        assert!(
            dist(p0_mid, surface) > 2 && dist(p0_mid, row_hover) > 2,
            "20ms 处第 1 行应为中间值：{p0_mid:?}"
        );
        assert!(
            dist(p1_mid, surface) > 2 && dist(p1_mid, row_hover) > 2,
            "20ms 处第 2 行应为中间值：{p1_mid:?}"
        );

        // 再过 120 ms（共 140 ms）：第 2 行到位，第 1 行仍在渐隐
        advance(120);
        let after_in = render_pixels(lw as usize, lh as usize);
        assert!(near(px_at(&after_in, sx, y1), row_hover, 2));
        assert!(dist(px_at(&after_in, sx, y0), surface) > 2);

        // 再过 300 ms（共 440 ms）：第 1 行渐隐到位
        advance(300);
        let after_out = render_pixels(lw as usize, lh as usize);
        assert!(near(px_at(&after_out, sx, y0), surface, 2));
        assert!(near(px_at(&after_out, sx, y1), row_hover, 2));

        // 移到第 2 行右侧开关上：行悬停程度不下降
        move_to(&window, LogicalPosition::new(lw - 26.0, y1 as f32));
        render_pixels(lw as usize, lh as usize);
        advance(240);
        let on_switch = render_pixels(lw as usize, lh as usize);
        assert!(
            near(px_at(&on_switch, sx, y1), row_hover, 2),
            "指针移到行内开关上时该行应保持悬停：{:?}",
            px_at(&on_switch, sx, y1)
        );
    });
}

#[test]
fn settings_notice_tip_all() {
    // Slint 软件渲染后端为进程级单例，按顺序在同一线程中执行。
    check_hover_tip_component_wraps_and_animates();
    check_settings_notice_tip_interaction_alignment_and_has_usage();
    check_notice_tip_cleared_on_reload_and_reenter();
    check_plugin_row_hover_crossfade();
    app::i18n::apply(None);
}
