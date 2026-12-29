//! 主窗口的真实控件，虚构数据、软件渲染、可控单调时钟。
//! 设置 PIKATOK_MOTION_SHOTS 保存 2 种主题与 3 种 DPI 的局部像素证据。
#[path = "common/settings_target.rs"]
mod settings_target;

use app::bridge::main_window::ui::{
    ClientBarData, ClientItem, LedgerData, LedgerDimension, LedgerRequestItem, MainView,
    MainWindow, OverviewData, PluginRow, PluginsData, RangePreset, Theme, ThemeMode,
};
use i_slint_core::items::AccessibleRole;
use slint::platform::{
    Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, VecModel};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::Path,
    rc::Rc,
    time::Duration,
};
#[derive(Clone)]
struct Rig {
    win: Rc<MinimalSoftwareWindow>,
    time: Rc<Cell<u64>>,
}
impl Platform for Rig {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.win.clone())
    }
    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.time.get())
    }
}
type Crop = (u32, u32, u32, u32);
impl Rig {
    fn draw(&self, (x, y, w, h): Crop, scale: f32) -> (u32, u32, Vec<u8>) {
        slint::platform::update_timers_and_animations();
        let size = self.win.size();
        let stride = size.width as usize;
        let mut buffer = vec![PremultipliedRgbaColor::default(); stride * size.height as usize];
        self.win.request_redraw();
        self.win.draw_if_needed(|r| {
            r.render(&mut buffer, stride);
        });
        let s = |v| (v as f32 * scale).round() as usize;
        let (x, y, w, h) = (s(x), s(y), s(w), s(h));
        let mut out = Vec::with_capacity(w * h * 3);
        for iy in y..y + h {
            for p in &buffer[iy * stride + x..iy * stride + x + w] {
                out.extend([p.red, p.green, p.blue]);
            }
        }
        (w as u32, h as u32, out)
    }
    fn advance(&self, ms: u64) {
        let end = self.time.get() + ms;
        while self.time.get() < end {
            self.time.set((self.time.get() + 8).min(end));
            slint::platform::update_timers_and_animations();
        }
    }
}
struct Series<'a> {
    rig: &'a Rig,
    scale: f32,
    suffix: String,
    dir: Option<&'a Path>,
    failures: &'a RefCell<Vec<String>>,
}
impl Series<'_> {
    fn record<const N: usize>(&self, name: &str, crop: Crop, samples: [u64; N]) {
        self.record_with(name, crop, samples, |_, _, _| {});
    }
    fn record_with<const N: usize>(
        &self,
        name: &str,
        crop: Crop,
        samples: [u64; N],
        mut check: impl FnMut(u64, u32, &[u8]),
    ) {
        let mut previous = self.rig.draw(crop, self.scale).2;
        let mut last = 0;
        let mut changes = 0;
        for t in samples {
            self.rig.advance(t - last);
            let (w, h, rgb) = self.rig.draw(crop, self.scale);
            check(t, w, &rgb);
            if rgb != previous {
                changes += 1;
            }
            if let Some(dir) = self.dir {
                fs::write(
                    dir.join(format!("{name}-{}-{t:03}ms.png", self.suffix)),
                    png(w, h, &rgb),
                )
                .unwrap();
            }
            previous = rgb;
            last = t;
        }
        if changes < 2 {
            self.failures.borrow_mut().push(format!(
                "{name}-{}: only {changes} frame changes",
                self.suffix
            ));
        }
        self.rig.advance(1000);
    }
}
fn pixel(width: u32, rgb: &[u8], scale: f32, x: f32, y: f32) -> [u8; 3] {
    let i = 3 * ((y * scale) as usize * width as usize + (x * scale) as usize);
    rgb[i..i + 3].try_into().unwrap()
}

fn is_color_like(c: [u8; 3], target: [u8; 3], max_dist: u32) -> bool {
    let dist = u32::from(c[0].abs_diff(target[0]))
        + u32::from(c[1].abs_diff(target[1]))
        + u32::from(c[2].abs_diff(target[2]));
    dist < max_dist
}

fn is_yellow_like(c: [u8; 3], yellow: [u8; 3]) -> bool {
    is_color_like(c, yellow, 140)
}

fn is_hairline_like(c: [u8; 3], hairline: [u8; 3]) -> bool {
    is_color_like(c, hairline, 20)
}

/// 时间范围行的上/下边框与中部物理行号，以及对应的圆角内缩（逻辑像素）。
struct RangeRowGeometry {
    top_row: usize,
    bottom_row: usize,
    mid_row: usize,
    top_inset: f32,
    bottom_inset: f32,
    border_width: f32,
}

impl RangeRowGeometry {
    fn from_theme(theme: &Theme<'_>, crop_y: u32, scale: f32) -> Self {
        let origin_y = theme.get_titlebar_height() + theme.get_client_bar_height();
        let top_y = (theme.get_range_row_height() - theme.get_preset_height()) * 0.5;
        let bottom_y = top_y + theme.get_preset_height();
        let border_width = theme.get_border_width();
        let radius = theme.get_radius_control();
        let crop_top = (crop_y as f32 * scale).round();
        // Slint 渲染器按物理像素对齐边框矩形的上下外边（1.75x 下 192.5 -> 193, 234.5 -> 235）。
        let top_row = ((origin_y + top_y) * scale).round() - crop_top;
        let bottom_row = ((origin_y + bottom_y) * scale).round() - 1.0 - crop_top;
        let mid_row =
            ((origin_y + top_y + theme.get_preset_height() * 0.5) * scale).floor() - crop_top;
        let corner_inset = |y_rel: f32| {
            let dy = (radius - y_rel).max(0.);
            radius - (radius * radius - dy * dy).max(0.).sqrt()
        };
        let half_px_logical = 0.5 / scale;
        Self {
            top_row: top_row as usize,
            bottom_row: bottom_row as usize,
            mid_row: mid_row as usize,
            top_inset: corner_inset(half_px_logical),
            bottom_inset: corner_inset(half_px_logical),
            border_width,
        }
    }
}

fn row_pixel(w: u32, rgb: &[u8], row: usize, px: usize) -> [u8; 3] {
    let i = 3 * (row * w as usize + px);
    [rgb[i], rgb[i + 1], rgb[i + 2]]
}

/// 扫描单个物理行，返回匹配颜色的连续段，并按圆角几何还原为逻辑边界 (left, right)。
fn row_border_runs(
    w: u32,
    rgb: &[u8],
    scale: f32,
    row: usize,
    inset: f32,
    matches: impl Fn([u8; 3]) -> bool,
) -> Vec<(f32, f32)> {
    let mut runs = Vec::new();
    let mut start = None;
    for px in 0..w as usize {
        if matches(row_pixel(w, rgb, row, px)) {
            start.get_or_insert(px);
        } else if let Some(a) = start.take() {
            runs.push((a as f32 / scale - inset, px as f32 / scale + inset));
        }
    }
    if let Some(a) = start {
        runs.push((a as f32 / scale - inset, w as f32 / scale + inset));
    }
    runs
}

/// 从静止画面上/下边框行量出 7 个按钮的左右范围，并要求两行结果一致。
fn measure_range_buttons(
    w: u32,
    rgb: &[u8],
    scale: f32,
    geom: &RangeRowGeometry,
    hairline: [u8; 3],
    yellow: [u8; 3],
) -> Vec<(f32, f32)> {
    let is_border = |c| is_hairline_like(c, hairline) || is_yellow_like(c, yellow);
    let top_runs = row_border_runs(w, rgb, scale, geom.top_row, geom.top_inset, is_border);
    let bottom_runs = row_border_runs(w, rgb, scale, geom.bottom_row, geom.bottom_inset, is_border);
    assert_eq!(
        top_runs.len(),
        7,
        "静止画面上边框行应量出 7 个按钮，实际 {top_runs:?}"
    );
    assert_eq!(
        bottom_runs.len(),
        7,
        "静止画面下边框行应量出 7 个按钮，实际 {bottom_runs:?}"
    );
    for (i, (t, b)) in top_runs.iter().zip(&bottom_runs).enumerate() {
        assert!(
            (t.0 - b.0).abs() <= 1.0 && (t.1 - b.1).abs() <= 1.0,
            "静止画面第 {i} 个按钮上/下边框起止不一致：top={t:?}, bottom={b:?}"
        );
    }
    top_runs
        .into_iter()
        .zip(bottom_runs)
        .map(|(t, b)| ((t.0 + b.0) * 0.5, (t.1 + b.1) * 0.5))
        .collect()
}

/// 检查时间范围行黄框：上/下边框行各恰有一段连续黄色且起止一致；
/// 推导出的左右边界处在中部高度有竖直黄边；跨过的每个空隙中心上、下两行均为黄色。
/// 返回 (黄框左右边界, 是否跨过至少一个空隙)。
fn check_range_box_frame(
    time: u64,
    w: u32,
    rgb: &[u8],
    scale: f32,
    geom: &RangeRowGeometry,
    yellow: [u8; 3],
    gaps: &[(f32, f32)],
) -> Result<((f32, f32), bool), String> {
    let is_yellow = |c| is_yellow_like(c, yellow);
    let top_runs = row_border_runs(w, rgb, scale, geom.top_row, geom.top_inset, is_yellow);
    let bottom_runs = row_border_runs(w, rgb, scale, geom.bottom_row, geom.bottom_inset, is_yellow);
    if top_runs.len() != 1 || bottom_runs.len() != 1 {
        return Err(format!(
            "第 {time}ms 上/下边框行应各恰有一段连续黄色，实际 top={top_runs:?}, bottom={bottom_runs:?}"
        ));
    }
    let (top_box, bot_box) = (top_runs[0], bottom_runs[0]);
    if (top_box.0 - bot_box.0).abs() > 1.0 || (top_box.1 - bot_box.1).abs() > 1.0 {
        return Err(format!(
            "第 {time}ms 上/下黄框起止不一致：top={top_box:?}, bottom={bot_box:?}"
        ));
    }
    let (left, right) = ((top_box.0 + bot_box.0) * 0.5, (top_box.1 + bot_box.1) * 0.5);
    let h = rgb.len() / 3 / w as usize;
    let has_vertical_yellow_near = |edge: f32| {
        let x0 = ((edge - geom.border_width).max(0.) * scale).floor() as usize;
        let x1 = (((edge + geom.border_width) * scale).ceil() as usize).min(w as usize - 1);
        let y_half = (2.0 * scale).ceil() as usize;
        let y0 = geom.mid_row.saturating_sub(y_half);
        let y1 = (geom.mid_row + y_half).min(h - 1);
        (x0..=x1).any(|px| (y0..=y1).all(|y| is_yellow(row_pixel(w, rgb, y, px))))
    };
    if !has_vertical_yellow_near(left) || !has_vertical_yellow_near(right) {
        return Err(format!(
            "第 {time}ms 黄框边界 [{left:.2}, {right:.2}] 中部高度缺少竖直黄边"
        ));
    }
    let mut crossed_gap = false;
    let margin = geom.top_inset.max(geom.bottom_inset);
    let straight_start = (left + margin) * scale;
    let straight_end = (right - margin) * scale;
    for &(g0, g1) in gaps {
        let mid = (g0 + g1) * 0.5;
        let px = (mid * scale).round() as usize;
        if (px as f32) >= straight_start && (px as f32 + 1.0) <= straight_end {
            crossed_gap = true;
            let top = is_yellow(row_pixel(w, rgb, geom.top_row, px));
            let bottom = is_yellow(row_pixel(w, rgb, geom.bottom_row, px));
            if !top || !bottom {
                return Err(format!(
                    "第 {time}ms 经过空隙 ({g0:.2}..{g1:.2}) 中心 {mid:.2} 时应能看到上、下两条黄边（top={top}, bottom={bottom}）"
                ));
            }
        }
    }
    Ok(((left, right), crossed_gap))
}

/// 列表行悬停（docs/ui.md §2.3）：进入 40 ms、离开 200 ms。
fn verify_ledger_row_hover(rig: &Rig, win: &MainWindow, scale: f32) {
    let theme = win.global::<Theme>();
    let rest = color(theme.get_row_bg());
    let hovered = color(theme.get_row_hover());
    let sample = || {
        let (w, _, rgb) = rig.draw((2, 426, 8, 26), scale);
        pixel(w, &rgb, scale, 4., 12.)
    };
    let distance = |a: [u8; 3], b: [u8; 3]| {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum::<u32>()
    };
    pointer(win, 100., 10.);
    rig.draw((40, 426, 40, 26), scale);
    rig.advance(400);
    assert_eq!(sample(), rest, "静止列表行应为 row_bg 底色");

    pointer(win, 100., 439.);
    rig.draw((40, 426, 40, 26), scale);
    rig.advance(20);
    let enter_mid = sample();
    assert!(
        distance(rest, enter_mid) > 0
            && distance(enter_mid, hovered) > 0
            && distance(rest, enter_mid) + distance(enter_mid, hovered) == distance(rest, hovered),
        "悬停进入 20ms 时列表行底色应处于中间值：{rest:?} -> {enter_mid:?} -> {hovered:?}"
    );
    rig.advance(80);
    assert_eq!(sample(), hovered, "悬停 100ms 后列表行底色应已到终值");

    pointer(win, 100., 10.);
    rig.draw((40, 426, 40, 26), scale);
    rig.advance(100);
    let mid = sample();
    assert!(
        distance(hovered, mid) > 0
            && distance(mid, rest) > 0
            && distance(hovered, mid) + distance(mid, rest) == distance(hovered, rest),
        "移开 100ms 后应处于中间值：{hovered:?} -> {mid:?} -> {rest:?}"
    );
    rig.advance(100);
    assert_eq!(sample(), rest, "移开 200ms 后列表行底色应回到原色");
}
fn color(c: slint::Color) -> [u8; 3] {
    [c.red(), c.green(), c.blue()]
}

/// 对旧行的退出与新行的进入分别比较起点、中间、终点，不接受仅“画面有变化”。
fn verify_hover_crossfade(rig: &Rig, win: &MainWindow, scale: f32, first_y: f32, second_y: f32) {
    let crop_y = (first_y - 10.).floor().max(0.) as u32;
    let crop_bottom = (second_y + 10.).ceil() as u32;
    let crop = (490, crop_y, 30, crop_bottom - crop_y);
    let sample = || {
        let (w, _, rgb) = rig.draw(crop, scale);
        [first_y - crop_y as f32, second_y - crop_y as f32].map(|y| pixel(w, &rgb, scale, 14., y))
    };
    pointer(win, 320., first_y);
    rig.draw(crop, scale);
    rig.advance(200);
    let before = sample();
    assert_eq!(
        before[0],
        color(win.global::<Theme>().get_row_hover()),
        "指针所在行必须取悬停底色"
    );
    pointer(win, 320., second_y);
    rig.draw(crop, scale);
    rig.advance(20);
    let during = sample();
    rig.advance(420);
    let after = sample();
    assert_eq!(
        before[0], after[1],
        "悬停底色应从第 1 行移到第 2 行，{before:?}/{after:?}"
    );
    assert_eq!(before[1], after[0], "两行的静止底色应相同");
    let distance = |a: [u8; 3], b: [u8; 3]| {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum::<u32>()
    };
    for i in 0..2 {
        assert!(
            distance(before[i], during[i]) > 0
                && distance(during[i], after[i]) > 0
                && distance(before[i], during[i]) + distance(during[i], after[i])
                    == distance(before[i], after[i]),
            "第 {i} 行未沿正确方向渐变：{before:?}/{during:?}/{after:?}"
        );
    }
}

/// 浅色→深色主题切换过程：0、60、120、180、260 ms 导出整窗画面，
/// 断言 120 ms 时窗口底色、表格行底色、文字颜色、分隔线均处于两端之间，260 ms 全部到达终值。
fn verify_theme_transition(
    rig: &Rig,
    win: &MainWindow,
    scale: f32,
    dir: Option<&Path>,
    suffix: &str,
) {
    let distance = |a: [u8; 3], b: [u8; 3]| {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum::<u32>()
    };
    let is_between = |start: [u8; 3], mid: [u8; 3], end: [u8; 3]| {
        distance(start, mid) > 0
            && distance(mid, end) > 0
            && distance(start, mid) + distance(mid, end) == distance(start, end)
    };
    let colors = |theme: &Theme<'_>| {
        [
            ("标题栏底色", color(theme.get_surface())),
            ("表格行底色", color(theme.get_row_bg())),
            ("文字颜色", color(theme.get_text())),
            ("分隔线", color(theme.get_hairline())),
        ]
    };

    let crop = (0, 0, 1160, 720);
    let theme = win.global::<Theme>();
    theme.set_reduce_motion(false);
    theme.set_mode(ThemeMode::Light);
    rig.draw(crop, scale);
    rig.advance(300);
    let light = colors(&theme);
    let (w0, h0, rgb0) = rig.draw(crop, scale);

    // 预取深色端点值，便于同时校验主题属性与实际渲染像素
    theme.set_mode(ThemeMode::Dark);
    let dark = colors(&theme);
    let (_, _, rgb_dark) = rig.draw(crop, scale);
    // 在静止浅色/深色整窗画面中定位四处颜色对应的真实像素坐标
    let total_px = (w0 * h0) as usize;
    let px_at =
        |rgb: &[u8], idx: usize| -> [u8; 3] { rgb[idx * 3..idx * 3 + 3].try_into().unwrap() };
    let sample_indices: [usize; 4] = std::array::from_fn(|k| {
        (0..total_px)
            .find(|&idx| px_at(&rgb0, idx) == light[k].1 && px_at(&rgb_dark, idx) == dark[k].1)
            .unwrap_or_else(|| panic!("未在整窗画面中找到 {} 的匹配像素", light[k].0))
    });

    // 切回浅色并稳定，再启用主题过渡动画
    theme.set_mode(ThemeMode::Light);
    rig.draw(crop, scale);
    rig.advance(300);
    theme.invoke_enable_theme_motion();
    rig.draw(crop, scale);

    // 触发浅色 → 深色切换并采样 0、60、120、180、260 ms
    theme.set_mode(ThemeMode::Dark);
    let mut last = 0;
    for t in [0u64, 60, 120, 180, 260] {
        rig.advance(t - last);
        let (w, h, rgb) = rig.draw(crop, scale);
        if let Some(dir) = dir {
            fs::write(
                dir.join(format!("theme-transition-{suffix}-{t:03}ms.png")),
                png(w, h, &rgb),
            )
            .unwrap();
        }
        let current = colors(&theme);
        if t == 120 {
            for k in 0..4 {
                let (name, start) = light[k];
                let end = dark[k].1;
                let mid_prop = current[k].1;
                assert!(
                    is_between(start, mid_prop, end),
                    "120ms 时主题属性 {name} 应处于两端之间：{start:?} -> {mid_prop:?} -> {end:?}"
                );
                let mid_px = px_at(&rgb, sample_indices[k]);
                assert!(
                    is_between(start, mid_px, end),
                    "120ms 时画面像素 {name} 应处于两端之间：{start:?} -> {mid_px:?} -> {end:?}"
                );
            }
        } else if t == 260 {
            for k in 0..4 {
                let (name, end) = dark[k];
                assert_eq!(
                    current[k].1, end,
                    "260ms 时主题属性 {name} 应到达终值 {end:?}"
                );
                assert_eq!(
                    px_at(&rgb, sample_indices[k]),
                    end,
                    "260ms 时画面像素 {name} 应到达终值 {end:?}"
                );
            }
        }
        last = t;
    }
}

fn pointer(win: &MainWindow, x: f32, y: f32) {
    win.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
}
fn press(win: &MainWindow, x: f32, y: f32, down: bool) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    win.window().dispatch_event(if down {
        WindowEvent::PointerPressed { position, button }
    } else {
        WindowEvent::PointerReleased { position, button }
    });
}
fn measure_strokes(rig: &Rig, win: &MainWindow, scale: f32, metric: usize) -> (usize, usize) {
    win.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
    rig.win.set_size(PhysicalSize::new(
        (1160. * scale) as u32,
        (720. * scale) as u32,
    ));
    win.set_chart_metric(metric as i32);
    rig.draw((0, 0, 1, 1), scale);
    rig.advance(1000);
    rig.draw((0, 0, 1, 1), scale);
    rig.advance(240);
    let (width, height, pixels) = rig.draw((0, 0, 776, 239), scale);
    let c = win.global::<Theme>().get_charge();
    let rgb = [c.red(), c.green(), c.blue()];
    let matches = |x: usize, y: usize| {
        let i = 3 * (width as usize * y + x);
        pixels[i..i + 3] == rgb
    };
    let l = |p: f32| (p * scale).round() as usize;
    let horizontal = (l(100.)..l(118.)).filter(|&y| matches(l(32.), y)).count();
    let x = 16. + (1160. - 48.) * 2. / 3. * [0., 14., 28., 42., 51.][metric] / 60.;
    let vertical = (l(x - 7.)..l(x + 8.))
        .filter(|&x| matches(x, (height as usize) - l(48.)))
        .count();
    (vertical, horizontal)
}
#[test]
fn production_motion_frames() {
    let rig = Rig {
        win: MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer),
        time: Rc::new(Cell::new(1000)),
    };
    slint::platform::set_platform(Box::new(rig.clone())).unwrap();
    let output = std::env::var_os("PIKATOK_MOTION_SHOTS").map(std::path::PathBuf::from);
    if let Some(p) = &output {
        fs::create_dir_all(p).unwrap();
    }
    let items: Vec<_> = ["", "L", "M", "N", "P"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| ClientItem {
            plugin_id: id.into(),
            name: if i == 0 { "全部" } else { id }.into(),
            badge: id.into(),
            color_idx: i as i32,
            cost: format!("${}", 20 - i).into(),
        })
        .collect();
    let configs: &[(f32, ThemeMode, &str)] = if output.is_some() {
        &[
            (1., ThemeMode::Light, "light"),
            (1.5, ThemeMode::Light, "light"),
            (1.75, ThemeMode::Light, "light"),
            (1., ThemeMode::Dark, "dark"),
            (1.5, ThemeMode::Dark, "dark"),
            (1.75, ThemeMode::Dark, "dark"),
        ]
    } else {
        &[(1., ThemeMode::Light, "light")]
    };
    let failures = RefCell::new(Vec::new());
    for &(scale, mode, tag) in configs {
        let win = MainWindow::new().unwrap();
        win.show().unwrap();
        win.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        rig.win.set_size(PhysicalSize::new(
            (1160. * scale) as u32,
            (720. * scale) as u32,
        ));
        win.global::<Theme>().set_mode(mode);
        let clients = win.global::<ClientBarData>();
        clients.set_items(ModelRc::new(VecModel::from(items.clone())));
        let ledger = win.global::<LedgerData>();
        ledger.set_requests(ModelRc::new(VecModel::from(vec![
            LedgerRequestItem {
                name_text: "分组 A".into(),
                date_text: "12-07 10:30".into(),
                cost_text: "$1.50".into(),
                ..Default::default()
            };
            8
        ])));
        let over = win.global::<OverviewData>();
        over.set_loaded(true);
        over.set_cost("$180.32".into());
        over.set_tokens("5.15M".into());
        over.set_requests("326".into());
        over.set_hit_rate("98.2%".into());
        over.set_output_share("4.0%".into());
        let s = Series {
            rig: &rig,
            scale,
            suffix: format!("{tag}-{}", (scale * 100.) as u32),
            dir: output.as_deref(),
            failures: &failures,
        };
        rig.draw((0, 0, 1, 1), scale);
        rig.advance(1000);
        if (scale - 1.0).abs() < f32::EPSILON {
            let mut evidence = String::from("dpi\tmetric\treadout_px\tclient_px\n");
            for dpi in [100, 125, 150, 175, 200] {
                for metric in 0..5 {
                    let (readout, client) = measure_strokes(&rig, &win, dpi as f32 / 100., metric);
                    evidence.push_str(&format!("{dpi}\t{metric}\t{readout}\t{client}\n"));
                }
            }
            if let Some(dir) = &output {
                fs::write(dir.join(format!("U70-stroke-{tag}.tsv")), &evidence).unwrap();
            }
            for row in evidence.lines().skip(1) {
                let cells: Vec<usize> = row.split('\t').map(|n| n.parse().unwrap()).collect();
                if cells[2] == 0 || cells[2] != cells[3] {
                    failures
                        .borrow_mut()
                        .push(format!("{tag} 像素线宽不一致：{row}"));
                }
            }
            measure_strokes(&rig, &win, scale, 0);
        }
        // 读数的数字变化时直接换成新值，不加过渡（docs/ui.md §2.3、§4.2）。
        for (direction, value) in [
            ("short-long", "$123,456,789,012.34"),
            ("long-short", "$180.32"),
        ] {
            let crop = (23, 196, 165, 40);
            let before = rig.draw(crop, scale).2;
            over.set_cost(value.into());
            let immediate = rig.draw(crop, scale).2;
            rig.advance(65);
            let during = rig.draw(crop, scale).2;
            rig.advance(200);
            let after = rig.draw(crop, scale).2;
            if immediate == before || during != immediate || after != immediate {
                failures
                    .borrow_mut()
                    .push(format!("{} 读数换值 {direction} 未立即稳定", s.suffix));
            }
        }
        pointer(&win, 1138., 20.);
        s.record("U64-hover", (1040, 0, 120, 40), [10, 20, 30, 40]);
        win.window().dispatch_event(WindowEvent::PointerExited);
        win.set_active_view(MainView::Pricing);
        s.record("U65-navigation", (0, 0, 330, 40), [20, 70, 140, 215]);
        win.set_active_view(MainView::Overview);
        rig.draw((0, 0, 1, 1), scale);
        rig.advance(1000);
        let theme = win.global::<Theme>();
        let yellow = color(theme.get_charge());
        let hairline = color(theme.get_date_idle_border());
        let bg = color(theme.get_bg());
        let fill = color(theme.get_select_soft());
        let range_y = (theme.get_titlebar_height() + theme.get_client_bar_height()).round() as u32;
        let range_crop = (0, range_y, 900, 44);
        let geom = RangeRowGeometry::from_theme(&theme, range_y, scale);
        // 切换前的静止画面：从按钮上/下边框行量出 7 个按钮与 6 个空隙。
        let (rest_w, _, rest_rgb) = rig.draw(range_crop, scale);
        let buttons = measure_range_buttons(rest_w, &rest_rgb, scale, &geom, hairline, yellow);
        let gaps: Vec<(f32, f32)> = buttons.windows(2).map(|w| (w[0].1, w[1].0)).collect();
        for &(g0, g1) in &gaps {
            assert!(g0 < g1, "相邻按钮间应有正向空隙，实际 {buttons:?}");
        }
        if output.is_some() {
            println!(
                "U66-range {tag}-{}: buttons={buttons:?}",
                (scale * 100.) as u32
            );
        }
        let target_btn = buttons[4];
        win.set_active_preset(RangePreset::ThisMonth);
        let mut crossed_sample = None;
        let margin = geom.top_inset.max(geom.bottom_inset);
        s.record_with(
            "U66-range",
            range_crop,
            [20, 70, 140, 215],
            |time, w, rgb| {
                let (box_span, crossed) =
                    check_range_box_frame(time, w, rgb, scale, &geom, yellow, &gaps)
                        .unwrap_or_else(|e| panic!("{e}"));
                if [20, 70, 140].contains(&time)
                    && crossed
                    && crossed_sample.is_none()
                    && let Some(&gap) = gaps.iter().find(|&&(g0, g1)| {
                        let px = (((g0 + g1) * 0.5) * scale).round();
                        px >= (box_span.0 + margin) * scale
                            && px + 1.0 <= (box_span.1 - margin) * scale
                    })
                {
                    crossed_sample = Some((time, w, rgb.to_vec(), box_span, gap));
                }
            },
        );
        let (neg_time, neg_w, orig_neg_rgb, neg_box, (g0, g1)) =
            crossed_sample.expect("20/70/140ms 三帧中至少一帧的黄框应跨过某个空隙");
        // 负例 1：在空隙中心抹掉上、下黄边，检查函数必须判失败。
        let mut neg_rgb = orig_neg_rgb.clone();
        let mid_px = (((g0 + g1) * 0.5) * scale).round() as usize;
        let px0 = mid_px.saturating_sub(1);
        let px1 = (mid_px + 1).min(neg_w as usize - 1);
        for row in [geom.top_row, geom.bottom_row] {
            for px in px0..=px1 {
                let i = 3 * (row * neg_w as usize + px);
                neg_rgb[i..i + 3].copy_from_slice(&bg);
            }
        }
        assert!(
            check_range_box_frame(neg_time, neg_w, &neg_rgb, scale, &geom, yellow, &gaps).is_err(),
            "负例：抹掉空隙 ({g0:.2}..{g1:.2}) 处黄边后检查函数必须判失败"
        );
        // 负例 2：在空隙与黄框之外的上/下边框行多画一段黄边，检查函数必须判失败。
        let mut extra_rgb = orig_neg_rgb;
        let ex0 = ((neg_box.1 + 10.0) * scale).ceil() as usize;
        let ex1 = (((neg_box.1 + 20.0) * scale).floor() as usize).min(neg_w as usize - 1);
        for row in [geom.top_row, geom.bottom_row] {
            for px in ex0..=ex1 {
                let i = 3 * (row * neg_w as usize + px);
                extra_rgb[i..i + 3].copy_from_slice(&yellow);
            }
        }
        assert!(
            check_range_box_frame(neg_time, neg_w, &extra_rgb, scale, &geom, yellow, &gaps)
                .is_err(),
            "负例：在黄框外多画一段黄边后检查函数必须判失败"
        );
        // 终点 frame：完整黄框与量出的目标按钮（本月）边界相差不超过 1 逻辑像素。
        let (end_w, _, end_rgb) = rig.draw(range_crop, scale);
        let (end_box, _) =
            check_range_box_frame(1000, end_w, &end_rgb, scale, &geom, yellow, &gaps)
                .unwrap_or_else(|e| panic!("终点黄框检查失败：{e}"));
        assert!(
            (end_box.0 - target_btn.0).abs() <= 1.0 && (end_box.1 - target_btn.1).abs() <= 1.0,
            "终点黄框应与“本月”按钮边界 {target_btn:?} 相差不超过 1 逻辑像素，实际 {end_box:?}"
        );
        clients.set_selected_plugin_id("N".into());
        // 选中切换（docs/ui.md §2.3、client_bar.slint）：强调条 330 ms ease-in-out 从旧按钮滑到新按钮；
        // 选中底随之移动，0–90 ms ease-in 收拢到底，90–330 ms 为零，330–470 ms ease-out 展开到满高。
        s.record_with(
            "U68-client",
            (0, 40, 425, 73),
            [45, 165, 330, 400, 470],
            |time, w, rgb| {
                let at = |x, y| pixel(w, rgb, scale, x, y);
                let line: Vec<usize> = (0..425).filter(|x| at(*x as f32, 71.3) == yellow).collect();
                let ends = (*line.first().expect("底部亮条"), *line.last().unwrap());
                let probe_left = (ends.0 + 2).min(424) as f32;
                let probe_right = ends.1.saturating_sub(2) as f32;
                let fill_height = (0..70)
                    .filter(|&y| {
                        at(probe_left, y as f32) == fill || at(probe_right, y as f32) == fill
                    })
                    .count();
                let fill_row: Vec<_> = (0..425).filter(|x| at(*x as f32, 68.) == fill).collect();
                if let (Some(&fl), Some(&fr)) = (fill_row.first(), fill_row.last()) {
                    assert!(
                        (fl as isize - ends.0 as isize).abs() <= 1
                            && (fr as isize - ends.1 as isize).abs() <= 1,
                        "第 {time}ms 强调条 {ends:?} 与选中底 ({fl}, {fr}) 应保持对齐"
                    );
                }
                // 起止强调条的左右端（逻辑像素，右端为最后一个黄色像素）：全部（下标 0）到 N（下标 3）。
                let (all_w, btn_w) = (clients.get_all_button_width(), clients.get_button_width());
                let start = (0., all_w - 1.);
                let target = (all_w + 2. * btn_w, all_w + 3. * btn_w - 1.);
                let mid = ((start.0 + target.0) * 0.5, (start.1 + target.1) * 0.5);
                match time {
                    45 => {
                        println!("{scale}× 45ms：强调条 {ends:?}，选中底可见高 {fill_height}");
                        assert!(
                            ends.0 > 0 && ends.1 as f32 > start.1,
                            "45ms 时强调条应已开始向右滑动：{ends:?}"
                        );
                        assert!(
                            fill_height > 0 && fill_height < 70,
                            "45ms 时选中底应处于收拢中：{fill_height}"
                        );
                    }
                    165 => {
                        assert!(
                            (ends.0 as f32 - mid.0).abs() <= 3.
                                && (ends.1 as f32 - mid.1).abs() <= 3.,
                            "165ms 时强调条应位于起止中点 {mid:?}：{ends:?}"
                        );
                        assert_eq!(
                            fill_height, 0,
                            "165ms 时选中底应已完全收拢到底：{fill_height}"
                        );
                    }
                    330 => {
                        assert!(
                            (ends.0 as f32 - target.0).abs() <= 1.
                                && (ends.1 as f32 - target.1).abs() <= 1.,
                            "330ms 时强调条应到达目标 {target:?}：{ends:?}"
                        );
                        assert!(
                            fill_height <= 2,
                            "330ms 时选中底应仍在底边（容差 2px）：{fill_height}"
                        );
                    }
                    400 => {
                        assert!(
                            fill_height > 0 && fill_height < 70,
                            "400ms 时选中底应处于展开中：{fill_height}"
                        );
                    }
                    470 => {
                        assert!(fill_height >= 68, "470ms 时选中底应恢复满高：{fill_height}");
                    }
                    _ => unreachable!("未定义的采样时刻 {time}ms"),
                }
            },
        );
        // “全部”宽度随标题栏变化；从实际 L 槽中心拖到 N 槽中心。
        let (all_w, btn_w) = (clients.get_all_button_width(), clients.get_button_width());
        let (source_x, target_x) = (all_w + 0.5 * btn_w, all_w + 2.5 * btn_w);
        let (w, _, rgb) = rig.draw((0, 40, 425, 73), scale);
        assert_eq!(
            pixel(w, &rgb, scale, target_x, 3.),
            fill,
            "最终新项顶边以内必须已填满"
        );
        assert_ne!(pixel(w, &rgb, scale, 4., 60.), fill, "旧项没有残留");
        pointer(&win, source_x, 76.);
        press(&win, source_x, 76., true);
        assert_eq!(clients.get_drag_index(), 1, "应按中 L 按钮");
        pointer(&win, target_x, 76.);
        rig.draw((0, 40, 425, 73), scale);
        if !clients.get_drag_moved() {
            failures
                .borrow_mut()
                .push(format!("{} 真实拖拽未到达阈值", s.suffix));
        } else {
            assert_eq!(clients.get_drop_index(), 3, "应拖到 N 按钮");
        }
        s.record("U69-insert", (0, 40, 425, 73), [16, 52, 108, 162]);
        press(&win, target_x, 76., false);
        win.window().dispatch_event(WindowEvent::PointerExited);
        win.set_chart_metric(3);
        over.set_requests("361".into());
        s.record("U70-readouts", (0, 162, 775, 80), [18, 65, 138, 217]);
        ledger.set_dimension(LedgerDimension::Session);
        ledger.set_status_filter(app::bridge::main_window::ui::LedgerStatusFilter::Unpriced);
        s.record("U65-ledger", (0, 344, 1160, 64), [18, 66, 139, 215]);
        verify_ledger_row_hover(&rig, &win, scale);
        // 启停及相邻让位不构造轨迹；由 client_bar 集成测试驱动真实插件写入并取帧。
        win.set_settings_open(true);
        let plugins = win.global::<PluginsData>();
        plugins.set_loading(false);
        plugins.set_rows(ModelRc::new(VecModel::from(
            ["L", "M", "N", "P"]
                .iter()
                .enumerate()
                .map(|(i, id)| PluginRow {
                    id: (*id).into(),
                    name: format!("Example {id}").into(),
                    badge: (*id).into(),
                    group_head: i == 0,
                    enabled: true,
                    usage: true,
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )));
        rig.draw((0, 0, 1, 1), scale);
        rig.advance(300);
        let plugins_anchor = settings_target::center(&win, AccessibleRole::Button, "插件");
        pointer(&win, plugins_anchor.x, plugins_anchor.y);
        press(&win, plugins_anchor.x, plugins_anchor.y, true);
        press(&win, plugins_anchor.x, plugins_anchor.y, false);
        win.window().dispatch_event(WindowEvent::PointerExited);
        rig.draw((0, 0, 1, 1), scale);
        rig.advance(300);
        let row_l = settings_target::center(&win, AccessibleRole::Button, "Example L");
        let row_m = settings_target::center(&win, AccessibleRole::Button, "Example M");
        let row_n = settings_target::center(&win, AccessibleRole::Button, "Example N");
        verify_hover_crossfade(&rig, &win, scale, row_l.y, row_m.y);
        let drag_crop_y = (row_l.y - 25.).floor().max(0.) as u32;
        let drag_crop_bottom = (row_n.y + 30.).ceil() as u32;
        let drag_crop = (145, drag_crop_y, 440, drag_crop_bottom - drag_crop_y);
        pointer(&win, 320., row_l.y);
        press(&win, 320., row_l.y, true);
        // 先在原行越过拖动阈值，再经过相邻行进入目标行；记录实际命中而不是直接写状态。
        for y in [row_l.y + 9., row_m.y, row_n.y] {
            pointer(&win, 320., y);
            rig.draw(drag_crop, scale);
            rig.advance(8);
        }
        if plugins.get_dragging_id().as_str() != "L" || plugins.get_drop_target_id().as_str() != "N"
        {
            failures.borrow_mut().push(format!(
                "{} 设置拖动目标不符：source={} target={} pointer=({},{})",
                s.suffix,
                plugins.get_dragging_id(),
                plugins.get_drop_target_id(),
                plugins.get_drag_x(),
                plugins.get_drag_y()
            ));
        }
        s.record("U69-settings", drag_crop, [16, 52, 108, 162]);
        press(&win, 320., row_n.y, false);
        rig.advance(220);
        if mode == ThemeMode::Light && (scale - 1.0).abs() < f32::EPSILON {
            verify_theme_transition(&rig, &win, scale, output.as_deref(), &s.suffix);
        }
        win.hide().unwrap();
    }
    let failures = failures.into_inner();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(u32::MAX, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
            crc
        })
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let body = [kind.as_slice(), data].concat();
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    let raw: Vec<u8> = rgb
        .chunks(width as usize * 3)
        .flat_map(|row| std::iter::once(0).chain(row.iter().copied()))
        .collect();
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.chunks(0xFFFF).count();
    for (index, block) in raw.chunks(0xFFFF).enumerate() {
        zlib.push(u8::from(index + 1 == blocks));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(block);
    }
    let (a, b) = raw.iter().fold((1_u32, 0_u32), |(a, b), &byte| {
        let a = (a + u32::from(byte)) % 65_521;
        (a, (b + a) % 65_521)
    });
    zlib.extend(((b << 16) | a).to_be_bytes());

    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}
