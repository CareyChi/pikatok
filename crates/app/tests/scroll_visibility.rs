//! 只用虚构行、离屏软件渲染、模拟时钟和窗口事件，验证统一 ScrollBar 与各宿主列表/抽屉。
use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel,
    platform::{
        Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};
use std::{cell::Cell, rc::Rc, time::Duration};

slint::slint! {
    #[edition = "1.19"]
    import { ScrollBar } from "../ui/widgets/scroll_bar.slint";
    import { LedgerData, LedgerView, LedgerDimension } from "../ui/views/ledger.slint";
    import { DetailDrawer } from "../ui/views/request_drawer.slint";
    import { SessionData } from "../ui/views/session.slint";
    import { Theme } from "../ui/theme.slint";
    export { LedgerData, LedgerDimension, SessionData, Theme }
    export component Probe inherits Window {
        in property <int> scene: 0;
        in property <bool> reading: false;
        in property <length> excess;
        in property <bool> use_direct_heights: false;
        in property <length> content_h: 100px;
        in property <length> visible_h: 100px;
        in property <length> bar_h: 100px;
        in property <bool> bar_hold: false;
        in property <bool> mounted: true;
        in-out property <length> requested;
        in-out property <int> clicks;
        out property <length> side: table.side;
        out property <length> column: table.columns.cost_x;
        out property <length> scroll: root.scene == 2 ? drawer.scroll_offset : table.scroll_offset;
        out property <length> list-top: Theme.control_height + Theme.space_16
            + (root.reading ? 0px : Theme.row_height_table);
        Rectangle {
            visible: root.scene == 0;
            background: #265979;
            TouchArea { clicked => { root.clicks += 1; } }
            if root.mounted: ScrollBar {
                x: 10px;
                y: 10px;
                height: root.use_direct_heights ? root.bar_h : 100px;
                content_height: root.use_direct_heights ? root.content_h : 100px + root.excess;
                visible_height: root.use_direct_heights ? root.visible_h : 100px;
                offset: root.requested;
                hold: root.bar_hold;
                scroll_to(v) => { root.requested = v; }
            }
        }
        table := LedgerView {
            visible: root.scene == 1;
            reveal: root.reading ? 1 : 0;
        }
        drawer := DetailDrawer { visible: root.scene == 2; }
    }
}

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

type Frame = (usize, Vec<PremultipliedRgbaColor>);

const BG: [u8; 3] = [38, 89, 121];

fn draw(sw: &MinimalSoftwareWindow) -> Frame {
    let width = sw.size().width as usize;
    let mut image = vec![PremultipliedRgbaColor::default(); width * sw.size().height as usize];
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        sw.request_redraw();
        sw.draw_if_needed(|r| {
            r.render(&mut image, width);
        });
    }
    (width, image)
}

fn step(rig: &Rig, ms: u64) -> Frame {
    let end = rig.time.get() + ms;
    while rig.time.get() < end {
        rig.time.set((rig.time.get() + 8).min(end));
        slint::platform::update_timers_and_animations();
    }
    draw(&rig.sw)
}

fn rgb(frame: &Frame, x: usize, y: usize) -> [u8; 3] {
    let p = frame.1[y * frame.0 + x];
    [p.red, p.green, p.blue]
}

fn color_dist(a: [u8; 3], b: [u8; 3]) -> i32 {
    (a[0] as i32 - b[0] as i32).abs()
        + (a[1] as i32 - b[1] as i32).abs()
        + (a[2] as i32 - b[2] as i32).abs()
}

fn dist_to_segment(p: [u8; 3], a: [u8; 3], b: [u8; 3]) -> f32 {
    let ab = [
        b[0] as f32 - a[0] as f32,
        b[1] as f32 - a[1] as f32,
        b[2] as f32 - a[2] as f32,
    ];
    let ap = [
        p[0] as f32 - a[0] as f32,
        p[1] as f32 - a[1] as f32,
        p[2] as f32 - a[2] as f32,
    ];
    let denom = ab[0] * ab[0] + ab[1] * ab[1] + ab[2] * ab[2];
    let t = if denom > 0.0 {
        ((ap[0] * ab[0] + ap[1] * ab[1] + ap[2] * ab[2]) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = ap[0] - ab[0] * t;
    let dy = ap[1] - ab[1] * t;
    let dz = ap[2] - ab[2] * t;
    (dx * dx + dy * dy + dz * dz).sqrt()
}

fn gesture(w: &Probe, x: f32, y: f32, dy: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    let win = w.window();
    win.dispatch_event(WindowEvent::PointerMoved { position });
    win.dispatch_event(WindowEvent::PointerPressed { position, button });
    let position = LogicalPosition::new(x, y + dy);
    if dy != 0. {
        win.dispatch_event(WindowEvent::PointerMoved { position });
    }
    win.dispatch_event(WindowEvent::PointerReleased { position, button });
    win.dispatch_event(WindowEvent::PointerExited);
}

#[derive(Clone, Copy, Debug)]
struct BarMetrics {
    track_right: Option<usize>,
    track_width: usize,
    thumb_top: Option<usize>,
    thumb_bottom: Option<usize>,
    thumb_len: usize,
}

fn measure_bar(
    frame: &Frame,
    scale: f32,
    bar_h: f32,
    track: [u8; 3],
    thumb: [u8; 3],
) -> BarMetrics {
    let x0 = (10.0 * scale).floor() as usize;
    let x1 = (18.0 * scale).ceil() as usize;
    let y0 = (10.0 * scale).floor() as usize;
    let y1 = ((10.0 + bar_h) * scale).ceil() as usize;
    let inset = (5.0 * scale).ceil() as usize;

    let mut track_left: Option<usize> = None;
    let mut track_right: Option<usize> = None;
    for y in (y0 + inset)..(y1.saturating_sub(inset)) {
        for x in x0..x1 {
            let p = rgb(frame, x, y);
            if color_dist(p, BG) > 15 {
                track_left = Some(track_left.map_or(x, |m| m.min(x)));
                track_right = Some(track_right.map_or(x, |m| m.max(x)));
            }
        }
    }

    let mut thumb_top: Option<usize> = None;
    let mut thumb_bottom: Option<usize> = None;
    for y in y0..y1 {
        let mut hit = false;
        for x in x0..x1 {
            let p = rgb(frame, x, y);
            let dt = color_dist(p, thumb);
            let dk = color_dist(p, track);
            let db = color_dist(p, BG);
            // 排除底条圆角与背景抗锯齿混合产生的中间色像素（落在 BG–track 线段附近）
            if dt < dk && dt < db && db > 15 && dist_to_segment(p, BG, track) > 12.0 {
                hit = true;
                break;
            }
        }
        if hit {
            thumb_top = Some(thumb_top.map_or(y, |m| m.min(y)));
            thumb_bottom = Some(thumb_bottom.map_or(y, |m| m.max(y)));
        }
    }

    let track_width = match (track_left, track_right) {
        (Some(l), Some(r)) => r - l + 1,
        _ => 0,
    };
    let thumb_len = match (thumb_top, thumb_bottom) {
        (Some(t), Some(b)) => b - t + 1,
        _ => 0,
    };
    BarMetrics {
        track_right,
        track_width,
        thumb_top,
        thumb_bottom,
        thumb_len,
    }
}

fn measure_ledger_thumb(
    frame: &Frame,
    edge_x: usize,
    top_y: usize,
    bottom_y: usize,
    track: [u8; 3],
    thumb: [u8; 3],
) -> usize {
    let mut top: Option<usize> = None;
    let mut bottom: Option<usize> = None;
    for y in top_y..bottom_y {
        let p = rgb(frame, edge_x, y);
        if color_dist(p, thumb) < color_dist(p, track) && color_dist(p, thumb) < 60 {
            top = Some(top.map_or(y, |m| m.min(y)));
            bottom = Some(bottom.map_or(y, |m| m.max(y)));
        }
    }
    match (top, bottom) {
        (Some(t), Some(b)) => b - t + 1,
        _ => 0,
    }
}

fn assert_monotonic_non_dec(values: &[usize], label: &str) {
    for pair in values.windows(2) {
        assert!(pair[1] >= pair[0], "{label}: 非单调上升 {values:?}");
    }
}

fn assert_monotonic_non_inc(values: &[usize], label: &str) {
    for pair in values.windows(2) {
        assert!(pair[1] <= pair[0], "{label}: 非单调下降 {values:?}");
    }
}

fn run_motion_tests(rig: &Rig, w: &Probe, track: [u8; 3], thumb: [u8; 3]) {
    w.set_scene(0);
    w.set_use_direct_heights(true);
    w.global::<Theme>().set_reduce_motion(false);
    rig.sw
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    rig.sw.set_size(LogicalSize::new(880., 480.));

    // 条件创建时已在等待数据，内容到达后解除保持才显示。
    w.set_mounted(false);
    step(rig, 16);
    w.set_bar_hold(true);
    w.set_content_h(0.);
    w.set_mounted(true);
    step(rig, 16);
    w.set_content_h(200.);
    let held = measure_bar(&step(rig, 300), 1.0, 100., track, thumb);
    assert_eq!(held.track_width, 0);
    w.set_bar_hold(false);
    let released = measure_bar(&step(rig, 300), 1.0, 100., track, thumb);
    assert_eq!(released.track_width, 8);
    assert!((released.thumb_len as i32 - 50).abs() <= 1);

    // 1. 多→少（仍需滚动）：滑块长度单调增长，160ms ease-out 到位
    w.set_bar_hold(false);
    w.set_bar_h(100.);
    w.set_visible_h(100.);
    w.set_content_h(1000.);
    w.set_requested(0.);
    let start = measure_bar(&step(rig, 300), 1.0, 100., track, thumb);
    assert_eq!(start.thumb_len, 24, "最小滑块长 24px");

    w.set_content_h(200.);
    let mut lens = vec![start.thumb_len];
    for _ in 0..12 {
        lens.push(measure_bar(&step(rig, 16), 1.0, 100., track, thumb).thumb_len);
    }
    assert_monotonic_non_dec(&lens, "多→少滑块长度");
    assert!(
        lens[2] > start.thumb_len && lens[2] < 50,
        "中间帧应平滑过渡: {lens:?}"
    );
    assert!(
        (*lens.last().unwrap() as i32 - 50).abs() <= 1,
        "终态约 50px: {lens:?}"
    );

    // 2. 仅 offset 变化直接跟随（无延迟）
    w.set_content_h(400.);
    w.set_requested(0.);
    let before = measure_bar(&step(rig, 240), 1.0, 100., track, thumb);
    assert_eq!(before.thumb_top, Some(10));
    w.set_requested(300.);
    let after = measure_bar(&step(rig, 0), 1.0, 100., track, thumb);
    assert_eq!(after.thumb_bottom, Some(109), "offset 位移应无延迟到位");

    // 3. 展开与收起行（content_h 增减，仍需滚动）
    w.set_content_h(200.);
    w.set_requested(0.);
    let collapsed = measure_bar(&step(rig, 240), 1.0, 100., track, thumb);
    assert!((collapsed.thumb_len as i32 - 50).abs() <= 1);
    w.set_content_h(500.);
    let mut expand_lens = vec![collapsed.thumb_len];
    for _ in 0..12 {
        expand_lens.push(measure_bar(&step(rig, 16), 1.0, 100., track, thumb).thumb_len);
    }
    assert_monotonic_non_inc(&expand_lens, "展开行滑块长度");
    assert!((*expand_lens.last().unwrap() as i32 - 24).abs() <= 1);

    w.set_content_h(200.);
    let mut collapse_lens = vec![*expand_lens.last().unwrap()];
    for _ in 0..12 {
        collapse_lens.push(measure_bar(&step(rig, 16), 1.0, 100., track, thumb).thumb_len);
    }
    assert_monotonic_non_dec(&collapse_lens, "收起行滑块长度");
    assert!((*collapse_lens.last().unwrap() as i32 - 50).abs() <= 1);

    // 4. 窗口改高
    w.set_bar_h(100.);
    w.set_visible_h(100.);
    w.set_content_h(400.);
    w.set_requested(0.);
    let short_win = measure_bar(&step(rig, 240), 1.0, 100., track, thumb);
    assert!((short_win.thumb_len as i32 - 25).abs() <= 1);
    w.set_bar_h(200.);
    w.set_visible_h(200.);
    let mut resize_lens = vec![short_win.thumb_len];
    for _ in 0..12 {
        resize_lens.push(measure_bar(&step(rig, 16), 1.0, 200., track, thumb).thumb_len);
    }
    assert_monotonic_non_dec(&resize_lens, "窗口改高滑块长度");
    assert!(resize_lens[2] > short_win.thumb_len && resize_lens[2] < 100);
    assert!((*resize_lens.last().unwrap() as i32 - 100).abs() <= 1);
    w.set_bar_h(100.);
    w.set_visible_h(100.);
    let _ = step(rig, 240);

    // 5. 需要→不需要（两段先后次序、上沿固定、右缘固定、消失期间冻结与不拦截指针）、
    //    不需要→需要（两段先后次序、右缘固定、上沿固定），覆盖缩放 1 / 1.25 / 2。
    for scale in [1.0f32, 1.25, 2.0] {
        rig.sw.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        rig.sw.set_size(LogicalSize::new(880., 480.));
        w.set_bar_hold(false);
        w.set_bar_h(100.);
        w.set_visible_h(100.);
        w.set_content_h(400.);
        w.set_requested(150.);
        let full = measure_bar(&step(rig, 300), scale, 100., track, thumb);
        let fixed_right = full.track_right.expect("可见态应有轨道右缘");
        let fixed_top = full.thumb_top.expect("可见态应有滑块上沿");
        let full_w = full.track_width;
        assert!(full.thumb_len > 0 && full_w > 0, "scale={scale}");

        // 触发消失
        w.set_content_h(100.);
        let t40 = measure_bar(&step(rig, 40), scale, 100., track, thumb);
        assert!(
            t40.thumb_len < full.thumb_len && t40.thumb_len > 0,
            "scale={scale}: 消失 40ms 滑块应已开始收缩: {t40:?} vs {full:?}"
        );
        assert_eq!(
            t40.thumb_top,
            Some(fixed_top),
            "scale={scale}: 消失滑块上沿固定"
        );
        assert_eq!(
            t40.track_width, full_w,
            "scale={scale}: 消失前半段底条尚未开始收缩"
        );
        assert_eq!(
            t40.track_right,
            Some(fixed_right),
            "scale={scale}: 底条右缘固定"
        );

        // 消失期间修改输入（仍不需要滚动）：滑块形状锁定在开始消失那一刻
        w.set_content_h(50.);
        w.set_visible_h(80.);
        w.set_requested(0.);
        // 消失期间不拦截指针
        let before_clicks = w.get_clicks();
        gesture(w, 14., 48., 0.);
        assert_eq!(
            w.get_clicks(),
            before_clicks + 1,
            "scale={scale}: 消失期间不得拦截指针"
        );

        let t80 = measure_bar(&step(rig, 40), scale, 100., track, thumb);
        assert_eq!(
            t80.thumb_top,
            Some(fixed_top),
            "scale={scale}: 消失期间改变输入不改变上沿"
        );
        assert!(
            t80.thumb_len <= t40.thumb_len,
            "scale={scale}: 滑块继续单调收缩"
        );
        assert_eq!(
            t80.track_right,
            Some(fixed_right),
            "scale={scale}: 消失 80ms 底条右缘固定"
        );

        let t120 = measure_bar(&step(rig, 40), scale, 100., track, thumb);
        assert!(
            t120.track_width < full_w,
            "scale={scale}: 消失 120ms 底条应已开始从左向右收缩: {t120:?} full={full_w}"
        );
        assert_eq!(
            t120.track_right,
            Some(fixed_right),
            "scale={scale}: 底条收缩右缘固定"
        );

        let t260 = measure_bar(&step(rig, 140), scale, 100., track, thumb);
        assert_eq!(t260.track_width, 0, "scale={scale}: 240ms 后底条应完全消失");
        assert_eq!(t260.thumb_len, 0, "scale={scale}: 240ms 后滑块应完全消失");

        // 触发出现（先底条从右向左展开，一半时滑块从上沿向下延伸）
        w.set_visible_h(100.);
        w.set_content_h(400.);
        w.set_requested(150.);
        let a40 = measure_bar(&step(rig, 40), scale, 100., track, thumb);
        assert!(
            a40.track_width > 0 && a40.track_width <= full_w,
            "scale={scale}: 出现 40ms 底条应展开: {a40:?}"
        );
        assert_eq!(
            a40.track_right,
            Some(fixed_right),
            "scale={scale}: 出现底条右缘固定"
        );
        assert_eq!(
            a40.thumb_len, 0,
            "scale={scale}: 出现前半段滑块尚未开始延伸"
        );

        let a120 = measure_bar(&step(rig, 80), scale, 100., track, thumb);
        assert!(
            a120.thumb_len > 0 && a120.thumb_len <= full.thumb_len,
            "scale={scale}: 出现 120ms 滑块应开始延伸: {a120:?}"
        );
        assert_eq!(
            a120.thumb_top,
            Some(fixed_top),
            "scale={scale}: 出现滑块上沿固定"
        );
        assert_eq!(
            a120.track_right,
            Some(fixed_right),
            "scale={scale}: 出现底条右缘固定"
        );

        let a260 = measure_bar(&step(rig, 140), scale, 100., track, thumb);
        assert_eq!(
            a260.track_width, full_w,
            "scale={scale}: 出现完成底条恢复满宽"
        );
        assert_eq!(
            a260.track_right,
            Some(fixed_right),
            "scale={scale}: 出现完成底条右缘固定"
        );
        assert!(
            (a260.thumb_len as i32 - full.thumb_len as i32).abs() <= 1,
            "scale={scale}: 出现完成滑块恢复终态"
        );
        assert_eq!(
            a260.thumb_top,
            Some(fixed_top),
            "scale={scale}: 出现完成滑块上沿到位"
        );
    }

    rig.sw
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    rig.sw.set_size(LogicalSize::new(880., 480.));

    // 6. 消失中途又需要：从当前形态继续、不跳变且单调恢复
    w.set_content_h(400.);
    w.set_requested(0.);
    let full = measure_bar(&step(rig, 280), 1.0, 100., track, thumb);
    w.set_content_h(100.);
    let mid_hide = measure_bar(&step(rig, 48), 1.0, 100., track, thumb);
    assert!(mid_hide.thumb_len > 0 && mid_hide.thumb_len < full.thumb_len);
    w.set_content_h(400.);
    let rev0 = measure_bar(&step(rig, 0), 1.0, 100., track, thumb);
    assert!(
        (rev0.thumb_len as i32 - mid_hide.thumb_len as i32).abs() <= 1,
        "反向瞬间不得跳变: mid={mid_hide:?} rev0={rev0:?}"
    );
    let mut rev_lens = vec![rev0.thumb_len];
    for _ in 0..12 {
        rev_lens.push(measure_bar(&step(rig, 16), 1.0, 100., track, thumb).thumb_len);
    }
    assert_monotonic_non_dec(&rev_lens, "消失中途反向恢复");
    assert!((*rev_lens.last().unwrap() as i32 - full.thumb_len as i32).abs() <= 1);

    // 7. 连续快速切换：不跳变，最终收束到目标态
    w.set_content_h(1000.);
    let _ = step(rig, 240);
    w.set_content_h(200.);
    let _ = step(rig, 24);
    w.set_content_h(500.);
    let _ = step(rig, 24);
    w.set_content_h(100.);
    let _ = step(rig, 24);
    w.set_content_h(300.);
    let _ = step(rig, 24);
    w.set_content_h(100.);
    let settled_hide = measure_bar(&step(rig, 280), 1.0, 100., track, thumb);
    assert_eq!(settled_hide.track_width, 0, "连续切换最终应隐藏轨道");
    assert_eq!(settled_hide.thumb_len, 0, "连续切换最终应隐藏滑块");
    w.set_content_h(400.);
    let settled_show = measure_bar(&step(rig, 280), 1.0, 100., track, thumb);
    assert_eq!(settled_show.track_width, 8);
    assert!((settled_show.thumb_len as i32 - 25).abs() <= 1);

    // 8. hold 保持原形态 + LedgerView 过渡期间不闪烁
    w.set_bar_hold(true);
    w.set_content_h(100.);
    let held = measure_bar(&step(rig, 260), 1.0, 100., track, thumb);
    assert_eq!(held.track_width, 8, "hold 期间轨道保持不变");
    assert_eq!(
        held.thumb_len, settled_show.thumb_len,
        "hold 期间滑块保持不变"
    );
    w.set_bar_hold(false);
    let released = measure_bar(&step(rig, 260), 1.0, 100., track, thumb);
    assert_eq!(released.track_width, 0, "解除 hold 后应完成消失");
    assert_eq!(released.thumb_len, 0, "解除 hold 后滑块应完全消失");

    // 模拟 50 行切到 1 行，界面还留着 18 条过渡行。滚动条只消费最终行数。
    w.set_scene(1);
    w.set_reading(true);
    w.global::<SessionData>().set_opened(true);
    let data = w.global::<LedgerData>();
    data.set_dimension(LedgerDimension::Session);
    data.set_loading(false);
    data.set_revealing(false);
    let set_rows = |n| data.set_requests(ModelRc::new(VecModel::from(vec![Default::default(); n])));
    set_rows(50);
    let edge = w.get_side() as usize - 4;
    let top = w.get_list_top() as usize;
    let full_ledger = step(rig, 280);
    let initial_len = measure_ledger_thumb(&full_ledger, edge, top, 480, track, thumb);
    assert!(
        initial_len > 0 && initial_len < 120,
        "50 行应为短滑块: {initial_len}"
    );

    let thumb_len = |ms| measure_ledger_thumb(&step(rig, ms), edge, top, 480, track, thumb);
    data.set_loading(true);
    assert_eq!(thumb_len(48), initial_len, "新结果未到，保持已显示的形态");
    set_rows(18);
    data.set_wave_final_rows(1);
    data.set_revealing(true);
    data.set_loading(false);
    assert_eq!(thumb_len(0), initial_len, "首帧从当前形态出发，不跳变");
    let wave_len = thumb_len(48);
    assert!(
        0 < wave_len && wave_len < initial_len,
        "首行开始后滑块就应收缩，不等待退场行：{initial_len} → {wave_len}"
    );

    // 此时再次切换，最终仍不足一屏。等结果时保持半收缩状态，之后应接续至完全隐藏。
    data.set_loading(true);
    data.set_revealing(false);
    assert_eq!(thumb_len(0), wave_len);
    assert_eq!(thumb_len(240), wave_len);
    data.set_wave_final_rows(2);
    data.set_revealing(true);
    data.set_loading(false);
    assert_eq!(
        thumb_len(0),
        wave_len,
        "重选后从冻结的可见形态开始，不跳回旧长度"
    );
    assert!(thumb_len(64) < wave_len);
    assert_eq!(thumb_len(192), 0, "第二轮退场行尚在，也应完成隐藏");

    set_rows(2);
    data.set_revealing(false);
    let hidden_ledger = step(rig, 280);
    assert_eq!(
        measure_ledger_thumb(&hidden_ledger, edge, top, 480, track, thumb),
        0,
        "移除退场行时滑块不应再出现"
    );
    assert_ne!(rgb(&hidden_ledger, edge, 440), track);

    // 反向的同目标中断：底条刚展开、滑块尚未伸出时，再选同为 50 行的结果。
    data.set_wave_final_rows(50);
    data.set_revealing(true);
    assert_eq!(thumb_len(48), 0);
    data.set_loading(true);
    assert_eq!(thumb_len(240), 0);
    data.set_loading(false);
    assert_eq!(thumb_len(280), initial_len, "恢复出现动效不能永久停在半途");

    w.global::<Theme>().set_reduce_motion(true);
    data.set_wave_final_rows(1);
    assert_eq!(thumb_len(0), 0, "减少动画时在首帧到位");
}

#[test]
fn overflow_controls_paint_input_and_geometry() {
    let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let rig = Rig {
        sw: sw.clone(),
        time: Rc::new(Cell::new(100)),
    };
    slint::platform::set_platform(Box::new(rig.clone())).unwrap();
    let w = Probe::new().unwrap();
    w.global::<Theme>().set_reduce_motion(true);
    sw.set_size(LogicalSize::new(880., 480.));
    w.show().unwrap();
    let track = w.global::<Theme>().get_charge_off();
    let track = [track.red(), track.green(), track.blue()];
    let thumb = w.global::<Theme>().get_outline_dim();
    let thumb = [thumb.red(), thumb.green(), thumb.blue()];

    // 在同一点击点检验真实滑块把事件交还给底层；同时检查不足 1 物理像素的溢出。
    for scale in [1., 1.25, 2.] {
        sw.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        sw.set_size(LogicalSize::new(880., 480.));
        let x = (14.0 * scale) as usize;
        let y = (32.0 * scale) as usize;
        for excess in [-20., 0., 0.4] {
            w.set_excess(excess);
            let frame = draw(&sw);
            assert_eq!(rgb(&frame, x, y), BG, "{scale}x, {excess}");
            assert_eq!(rgb(&frame, x, (104. * scale) as usize), BG);
            let before = w.get_clicks();
            gesture(&w, 14., 32., 0.);
            assert_eq!(w.get_clicks(), before + 1);
        }
        w.set_excess(if scale == 2. { 0.5 } else { 1.0 });
        assert_ne!(rgb(&draw(&sw), x, y), BG);
    }
    sw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });
    sw.set_size(LogicalSize::new(880., 480.));
    w.set_scene(1);
    let data = w.global::<LedgerData>();
    let calls = Rc::new(Cell::new(0));
    let changed = calls.clone();
    data.on_group_toggled(move |_| changed.set(changed.get() + 1));
    for reading in [false, true] {
        w.set_reading(reading);
        w.global::<SessionData>().set_opened(reading);
        data.set_dimension(if reading {
            LedgerDimension::Session
        } else {
            LedgerDimension::Model
        });
        let set_rows =
            |n| data.set_requests(ModelRc::new(VecModel::from(vec![Default::default(); n])));
        set_rows(if reading { 3 } else { 6 });
        let fit = draw(&sw);
        let edge = (if reading { w.get_side() } else { 880. }) as usize - 4;
        let top = w.get_list_top() as usize;
        let columns = (w.get_column(), w.get_side());
        assert_eq!(rgb(&fit, edge, top + 12), rgb(&fit, edge - 6, top + 12));
        let before = calls.get();
        gesture(&w, edge as f32, top as f32 + 12., 0.);
        assert_eq!(calls.get(), before + 1, "短列表右缘应能选择行");
        set_rows(50);
        let full = draw(&sw);
        assert_eq!(rgb(&full, edge, 440), track, "长列表应显示轨道");
        assert_eq!((w.get_column(), w.get_side()), columns);
        gesture(&w, edge as f32, top as f32 + 8., 75.);
        assert!(w.get_scroll() > 0., "长列表滑块可拖动");
        set_rows(3);
        let fit = draw(&sw);
        assert_ne!(rgb(&fit, edge, 440), track);
        assert_eq!((w.get_column(), w.get_side()), columns);
    }
    w.set_scene(2);
    sw.set_size(LogicalSize::new(880., 1300.));
    let tall = draw(&sw);
    assert_eq!(rgb(&tall, 876, 62), rgb(&tall, 870, 62));
    assert_eq!(rgb(&tall, 876, 950), rgb(&tall, 870, 950));
    let initial_drawer_scroll = w.get_scroll();
    gesture(&w, 876., 62., 0.);
    assert_eq!(
        w.get_scroll(),
        initial_drawer_scroll,
        "抽屉不溢出时点击原滑块区不能改变偏移"
    );
    gesture(&w, 876., 62., 65.);
    assert_eq!(
        w.get_scroll(),
        initial_drawer_scroll,
        "抽屉不溢出时拖动原滑块区不能改变偏移"
    );
    sw.set_size(LogicalSize::new(880., 250.));
    let short = draw(&sw);
    assert_eq!(rgb(&short, 876, 230), track, "抽屉溢出时显示轨道");
    // 比较内容区左上方整个切片，确保显示轨道后原有内容未横移。
    for y in 40..76 {
        for x in 0..300 {
            assert_eq!(rgb(&tall, x, y), rgb(&short, x, y), "({x}, {y})");
        }
    }
    gesture(&w, 876., 46., 65.);
    assert!(w.get_scroll() > 0., "抽屉滑块可拖动");

    run_motion_tests(&rig, &w, track, thumb);
    w.hide().unwrap();
}
