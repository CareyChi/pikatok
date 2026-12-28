//! 自动升级提示气泡（ui.md §4.9）：阶段时序、倒计时细条、不拦截鼠标与减少动画。
//! 只用虚构版本号、离屏软件渲染、模拟时钟与窗口事件。

use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, Rgb8Pixel,
    platform::{
        Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]
    import { Theme, ThemeMode } from "../ui/theme.slint";
    import { UpdateNotice, UpdateNoticeData } from "../ui/views/update_notice.slint";
    export { Theme, ThemeMode, UpdateNoticeData }

    export component Probe inherits Window {
        width: 900px;
        height: 300px;
        background: Theme.bg;

        in-out property <int> clicks: 0;
        out property <bool> notice_visible: notice.visible;
        out property <float> notice_opacity: notice.opacity;
        out property <length> notice_x: notice.x;
        out property <length> notice_y: notice.y;
        out property <length> notice_width: notice.width;
        out property <length> notice_height: notice.height;
        out property <string> notice_label: notice.accessible-label;

        // 气泡覆盖区域下方的控件：气泡显示时仍应收到点击
        TouchArea {
            x: 0px;
            y: 0px;
            width: 100%;
            height: 160px;
            clicked => { root.clicks += 1; }
        }

        notice := UpdateNotice {
            x: (parent.width - self.width) / 2;
            notice_max_width: max(Theme.zero, parent.width - Theme.space_24 * 2);
        }
    }
}

const WIDTH: f32 = 900.0;
const HEIGHT: f32 = 300.0;

#[derive(Clone)]
struct Rig {
    sw: Rc<MinimalSoftwareWindow>,
    time: Rc<Cell<u64>>,
}

impl Platform for Rig {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.sw.clone())
    }
    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.time.get())
    }
}

fn paint(rig: &Rig) -> Vec<Rgb8Pixel> {
    let width = rig.sw.size().width as usize;
    let height = rig.sw.size().height as usize;
    let mut buffer = vec![Rgb8Pixel::default(); width * height];
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        rig.sw.request_redraw();
        rig.sw.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, width);
        });
    }
    buffer
}

fn step(rig: &Rig, ms: u64) -> Vec<Rgb8Pixel> {
    let end = rig.time.get() + ms;
    while rig.time.get() < end {
        rig.time.set((rig.time.get() + 8).min(end));
        slint::platform::update_timers_and_animations();
    }
    paint(rig)
}

fn rgb(color: slint::Color) -> [u8; 3] {
    [color.red(), color.green(), color.blue()]
}

fn near(pixel: Rgb8Pixel, target: [u8; 3], tolerance: u8) -> bool {
    pixel.r.abs_diff(target[0]) <= tolerance
        && pixel.g.abs_diff(target[1]) <= tolerance
        && pixel.b.abs_diff(target[2]) <= tolerance
}

/// 气泡顶部 4 行内 Theme.charge 像素的横向跨度（左、右边缘均受圆角裁切）。
fn bar_span(
    frame: &[Rgb8Pixel],
    screen_width: usize,
    x: f32,
    y: f32,
    width: f32,
    charge: [u8; 3],
) -> usize {
    let screen_height = frame.len() / screen_width;
    let x0 = x.floor().max(0.0) as usize;
    let x1 = ((x + width).ceil() as usize).min(screen_width);
    let y0 = y.floor().max(0.0) as usize;
    let y1 = ((y + 4.0).ceil() as usize).min(screen_height);
    let mut left = usize::MAX;
    let mut right = 0usize;
    let mut found = false;
    for yy in y0..y1 {
        for xx in x0..x1 {
            if near(frame[yy * screen_width + xx], charge, 60) {
                found = true;
                left = left.min(xx);
                right = right.max(xx);
            }
        }
    }
    if found { right - left + 1 } else { 0 }
}

fn click(probe: &Probe, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    let window = probe.window();
    window.dispatch_event(WindowEvent::PointerMoved { position });
    window.dispatch_event(WindowEvent::PointerPressed { position, button });
    slint::platform::update_timers_and_animations();
    window.dispatch_event(WindowEvent::PointerReleased { position, button });
    window.dispatch_event(WindowEvent::PointerExited);
    slint::platform::update_timers_and_animations();
}

fn use_english() {
    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    app::i18n::apply(Some(english.messages));
}

fn show(probe: &Probe, version: &str) {
    show_kind(probe, version, false);
}

fn show_kind(probe: &Probe, version: &str, failed: bool) {
    let data = probe.global::<UpdateNoticeData>();
    data.set_failed(failed);
    data.set_version(version.into());
    data.set_show_serial(data.get_show_serial() + 1);
}

fn dismiss(probe: &Probe) {
    let data = probe.global::<UpdateNoticeData>();
    data.set_dismiss_serial(data.get_dismiss_serial() + 1);
}

#[test]
fn update_notice_all() {
    let sw = Rc::new(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer));
    let rig = Rig {
        sw: Rc::clone(&sw),
        time: Rc::new(Cell::new(100)),
    };
    slint::platform::set_platform(Box::new(rig.clone())).unwrap();

    let probe = Probe::new().unwrap();
    use_english();
    probe.global::<Theme>().set_mode(ThemeMode::Light);
    probe.global::<Theme>().set_reduce_motion(false);
    sw.set_size(LogicalSize::new(WIDTH, HEIGHT));
    probe.show().unwrap();
    let _ = paint(&rig);

    let theme = probe.global::<Theme>();
    let rest_y = theme.get_titlebar_height() + theme.get_space_12();
    let top_y = rest_y - theme.get_space_8();
    let charge = rgb(theme.get_charge());

    // 1. 初始值不触发显示
    let _ = step(&rig, 300);
    assert!(!probe.get_notice_visible(), "初始值不应触发显示");
    assert_eq!(probe.get_notice_opacity(), 0.0);

    // 2. show 后进场 160ms → 停留 2500ms → 离场 160ms
    let start = rig.time.get();
    show(&probe, "0.1.12+dca7e50f");
    let _ = paint(&rig);
    assert!(probe.get_notice_visible(), "show 后应进入进场阶段");
    assert!(probe.get_notice_opacity() <= 0.01, "进场起点不透明度应为 0");
    assert!(
        (probe.get_notice_y() - top_y).abs() <= 0.5,
        "进场起点应在静止位置上方 8px: {}",
        probe.get_notice_y()
    );
    let width = probe.get_notice_width();
    assert!(
        (probe.get_notice_x() - (WIDTH - width) / 2.0).abs() <= 0.5,
        "气泡应水平居中"
    );
    assert!(
        width <= WIDTH - 48.0 + 0.5,
        "宽度不超过窗口宽度减 48px: {width}"
    );
    let single_line_height = probe.get_notice_height();

    let _ = step(&rig, 80);
    let mid_in_opacity = probe.get_notice_opacity();
    let mid_in_y = probe.get_notice_y();
    assert!(probe.get_notice_visible());
    assert!(
        mid_in_opacity > 0.05 && mid_in_opacity < 0.99,
        "进场中途应处于半透明: {mid_in_opacity}"
    );
    assert!(
        mid_in_y > top_y + 0.1 && mid_in_y < rest_y - 0.1,
        "进场中途应从上方 8px 下移到静止位置: {mid_in_y}"
    );

    let _ = step(&rig, 80);
    assert!(probe.get_notice_visible());
    assert!(probe.get_notice_opacity() >= 0.999, "进场结束应完全不透明");
    assert!(
        (probe.get_notice_y() - rest_y).abs() <= 0.5,
        "停留时应位于静止位置: {}",
        probe.get_notice_y()
    );

    // 3. 停留阶段细条：起点满宽，中点约一半且单调缩短；深浅主题一致
    let x = probe.get_notice_x();
    let y = probe.get_notice_y();
    let width = probe.get_notice_width();
    let frame = paint(&rig);
    let full_span = bar_span(&frame, WIDTH as usize, x, y, width, charge);
    let full_inset = width - full_span as f32;
    assert!(full_span > 20, "停留开始细条应满宽: {full_span}");
    assert!(
        (0.0..=13.0).contains(&full_inset),
        "首次满宽与气泡宽度之差应不超过圆角裁切量 13px: full_inset={full_inset}, width={width}, full_span={full_span}"
    );

    probe.global::<Theme>().set_mode(ThemeMode::Dark);
    let dark_frame = paint(&rig);
    let dark_charge = rgb(probe.global::<Theme>().get_charge());
    let dark_span = bar_span(&dark_frame, WIDTH as usize, x, y, width, dark_charge);
    assert!(
        dark_span.abs_diff(full_span) <= 3,
        "深浅主题细条宽度应一致: {dark_span} vs {full_span}"
    );
    probe.global::<Theme>().set_mode(ThemeMode::Light);
    let _ = paint(&rig);

    let mut spans = vec![full_span];
    for _ in 0..20 {
        let frame = step(&rig, 125);
        spans.push(bar_span(&frame, WIDTH as usize, x, y, width, charge));
    }
    for pair in spans.windows(2) {
        assert!(pair[1] <= pair[0], "停留阶段细条应单调缩短: {spans:?}");
    }
    let mid_span = spans[10];
    let half = full_span as f32 / 2.0;
    assert!(
        (mid_span as f32 - half).abs() <= (full_span as f32 * 0.08).max(6.0),
        "停留中点细条应约为满宽一半: {mid_span} vs {full_span}"
    );

    // 停留结束进入离场，反向移动并渐隐，2.82 秒后隐藏
    assert!(probe.get_notice_visible(), "离场阶段开始时仍可见");
    assert!(probe.get_notice_opacity() >= 0.999, "离场起点应完全不透明");
    assert!(
        (probe.get_notice_y() - rest_y).abs() <= 0.5,
        "离场起点应在静止位置"
    );

    let _ = step(&rig, 80);
    let mid_out_opacity = probe.get_notice_opacity();
    let mid_out_y = probe.get_notice_y();
    assert!(probe.get_notice_visible(), "离场中途应仍可见");
    assert!(
        mid_out_opacity > 0.01 && mid_out_opacity < 0.99,
        "离场中途应处于半透明: {mid_out_opacity}"
    );
    assert!(
        mid_out_y > top_y + 0.1 && mid_out_y < rest_y - 0.1,
        "离场中途应向静止位置上方返回: {mid_out_y}"
    );

    let _ = step(&rig, 80);
    assert!(!probe.get_notice_visible(), "2.82 秒后应隐藏");
    assert_eq!(probe.get_notice_opacity(), 0.0);
    assert_eq!(rig.time.get() - start, 2820, "总时长应为 160+2500+160");

    // 4. 停留中再次 show：不重播进场，细条恢复满宽并重新计时
    show(&probe, "0.1.12+dca7e50f");
    let _ = paint(&rig);
    assert!(
        (probe.get_notice_y() - top_y).abs() <= 0.5,
        "隐藏后再次 show 应从进场开始"
    );
    let _ = step(&rig, 160);
    assert!(probe.get_notice_visible());
    assert!(probe.get_notice_opacity() >= 0.999);
    let x = probe.get_notice_x();
    let y = probe.get_notice_y();
    let width = probe.get_notice_width();
    let frame = paint(&rig);
    let full_span = bar_span(&frame, WIDTH as usize, x, y, width, charge);
    let _ = step(&rig, 1500);
    let before_restart = bar_span(&paint(&rig), WIDTH as usize, x, y, width, charge);
    assert!(
        before_restart < full_span,
        "停留中细条应已缩短: {before_restart} vs {full_span}"
    );

    let restart_at = rig.time.get();
    show(&probe, "0.1.13+dca7e50f");
    let frame = paint(&rig);
    assert!(probe.get_notice_visible());
    assert!(
        probe.get_notice_opacity() >= 0.999,
        "停留中再次 show 不应重播进场"
    );
    assert!(
        (probe.get_notice_y() - rest_y).abs() <= 0.5,
        "停留中再次 show 应保持静止位置"
    );
    let x = probe.get_notice_x();
    let y = probe.get_notice_y();
    let width = probe.get_notice_width();
    let reset_span = bar_span(&frame, WIDTH as usize, x, y, width, charge);
    let expected_reset = width - full_inset;
    assert!(
        reset_span > before_restart && (reset_span as f32 - expected_reset).abs() <= 1.0,
        "细条应恢复满宽: {reset_span}, expected={expected_reset}, before={before_restart}, width={width}"
    );

    let _ = step(&rig, 1850);
    assert!(probe.get_notice_visible(), "重新计时后不应按旧时刻隐藏");
    assert!(probe.get_notice_opacity() >= 0.999);
    let _ = step(&rig, 650);
    assert!(probe.get_notice_visible(), "重新停留 2.5 秒后才进入离场");
    let _ = step(&rig, 160);
    assert!(!probe.get_notice_visible(), "重新计时后 2.66 秒应隐藏");
    assert_eq!(rig.time.get() - restart_at, 2660);

    // 5. dismiss 立即隐藏，不播离场
    show(&probe, "0.1.12+dca7e50f");
    let _ = step(&rig, 160);
    assert!(probe.get_notice_visible());
    dismiss(&probe);
    let _ = paint(&rig);
    assert!(!probe.get_notice_visible(), "dismiss 应立即隐藏");
    assert_eq!(probe.get_notice_opacity(), 0.0);
    let _ = step(&rig, 200);
    assert!(!probe.get_notice_visible(), "dismiss 不应播放离场");

    // 6. 气泡显示时其下方 TouchArea 仍能收到点击
    show(&probe, "0.1.12+dca7e50f");
    let _ = step(&rig, 160);
    assert!(probe.get_notice_visible());
    let _ = paint(&rig);
    let center_x = probe.get_notice_x() + probe.get_notice_width() / 2.0;
    let center_y = probe.get_notice_y() + probe.get_notice_height() / 2.0;
    probe.set_clicks(0);
    click(&probe, center_x, center_y);
    assert_eq!(probe.get_clicks(), 1, "气泡下方控件应照常收到点击");
    assert!(probe.get_notice_visible(), "气泡不应响应点击");

    // 7. 减少动画：直接出现，倒计时仍停留 2.5 秒后直接消失
    dismiss(&probe);
    let _ = paint(&rig);
    assert!(!probe.get_notice_visible());
    probe.global::<Theme>().set_reduce_motion(true);
    let reduce_start = rig.time.get();
    show(&probe, "0.1.12+dca7e50f");
    let frame = paint(&rig);
    assert!(probe.get_notice_visible(), "减少动画时应直接出现");
    assert!(
        probe.get_notice_opacity() >= 0.999,
        "减少动画时应直接完全不透明"
    );
    assert!(
        (probe.get_notice_y() - rest_y).abs() <= 0.5,
        "减少动画时应直接在静止位置"
    );
    let x = probe.get_notice_x();
    let y = probe.get_notice_y();
    let width = probe.get_notice_width();
    let full_span = bar_span(&frame, WIDTH as usize, x, y, width, charge);
    let frame = step(&rig, 1250);
    let mid_span = bar_span(&frame, WIDTH as usize, x, y, width, charge);
    assert!(probe.get_notice_visible());
    assert!(
        (mid_span as f32 - full_span as f32 / 2.0).abs() <= (full_span as f32 * 0.08).max(6.0),
        "减少动画时倒计时仍线性缩短: {mid_span} vs {full_span}"
    );
    let _ = step(&rig, 1240);
    assert!(probe.get_notice_visible(), "减少动画时仍停留约 2.5 秒");
    let _ = step(&rig, 10);
    assert!(!probe.get_notice_visible(), "减少动画时 2.5 秒后直接消失");
    assert_eq!(probe.get_notice_opacity(), 0.0);
    assert_eq!(rig.time.get() - reduce_start, 2500);
    probe.global::<Theme>().set_reduce_motion(false);

    // 8. 长版本号：宽度不超过窗口宽度减 48px，保持单行
    probe.global::<Theme>().set_reduce_motion(true);
    let long_version = format!("0.1.12+dca7e50f{}", "0".repeat(160));
    show(&probe, &long_version);
    let _ = paint(&rig);
    assert!(probe.get_notice_visible());
    assert!(
        probe.get_notice_width() <= WIDTH - 48.0 + 0.5,
        "超长版本号宽度应被限制: {}",
        probe.get_notice_width()
    );
    assert!(
        (probe.get_notice_height() - single_line_height).abs() <= 0.5,
        "超长版本号应保持单行"
    );
    dismiss(&probe);
    let _ = paint(&rig);
    probe.global::<Theme>().set_reduce_motion(false);

    // 9. 失败气泡与升级气泡文字互不串用，自然结束时触发 finished 回调
    let finished = Rc::new(Cell::new(0));
    let finished_count = Rc::clone(&finished);
    probe
        .global::<UpdateNoticeData>()
        .on_finished(move || finished_count.set(finished_count.get() + 1));

    show_kind(&probe, "0.2.0", true);
    let _ = paint(&rig);
    assert_eq!(probe.get_notice_label(), "Automatic update to 0.2.0 failed");
    // 分段对齐各阶段终点：step 每次推进 8 ms，分段后进场、停留、离场分别在 160、2660、2820 ms 处采样
    let _ = step(&rig, 160);
    let _ = step(&rig, 2500);
    let _ = step(&rig, 160);
    assert!(!probe.get_notice_visible());
    assert_eq!(finished.get(), 1, "失败气泡自然结束应触发 finished");

    show_kind(&probe, "0.2.1", false);
    let _ = paint(&rig);
    assert_eq!(
        probe.get_notice_label(),
        "Automatically updated to version 0.2.1"
    );
    probe.global::<Theme>().set_reduce_motion(true);
    dismiss(&probe);
    let _ = paint(&rig);
    show_kind(&probe, "0.2.2", true);
    let _ = paint(&rig);
    assert_eq!(probe.get_notice_label(), "Automatic update to 0.2.2 failed");
    let _ = step(&rig, 2500);
    assert!(!probe.get_notice_visible());
    assert_eq!(finished.get(), 2, "减少动画自然结束也应触发 finished");

    let long_fail_version = format!("0.2.3+abcdef12{}", "9".repeat(160));
    show_kind(&probe, &long_fail_version, true);
    let _ = paint(&rig);
    assert!(
        probe.get_notice_width() <= WIDTH - 48.0 + 0.5,
        "超长失败版本号宽度应被限制: {}",
        probe.get_notice_width()
    );
    assert!(
        (probe.get_notice_height() - single_line_height).abs() <= 0.5,
        "超长失败版本号应保持单行"
    );
    dismiss(&probe);
    let _ = paint(&rig);
    probe.global::<Theme>().set_reduce_motion(false);

    // 10. 显示期间改写 UpdateNoticeData 不改变当前文字；再次触发 show 才更新
    show_kind(&probe, "0.2.4", false);
    let _ = paint(&rig);
    assert_eq!(
        probe.get_notice_label(),
        "Automatically updated to version 0.2.4"
    );
    let data = probe.global::<UpdateNoticeData>();
    data.set_failed(true);
    data.set_version("9.9.9".into());
    let _ = step(&rig, 500);
    assert_eq!(
        probe.get_notice_label(),
        "Automatically updated to version 0.2.4",
        "停留期间改写 UpdateNoticeData 不得改变当前文字"
    );
    show_kind(&probe, "0.2.5", true);
    let _ = paint(&rig);
    assert_eq!(probe.get_notice_label(), "Automatic update to 0.2.5 failed");
    let _ = step(&rig, 2500);
    data.set_failed(false);
    data.set_version("8.8.8".into());
    let _ = step(&rig, 80);
    assert!(probe.get_notice_visible());
    assert_eq!(
        probe.get_notice_label(),
        "Automatic update to 0.2.5 failed",
        "离场期间改写 UpdateNoticeData 不得改变当前文字"
    );
    let _ = step(&rig, 80);
    assert!(!probe.get_notice_visible());

    app::i18n::apply(None);
}
