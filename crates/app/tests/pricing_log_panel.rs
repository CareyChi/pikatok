//! 定价页左栏获取日志浮层与搜索框布局（ui.md §4.5、§2.3；U130）。
//! 只用虚构数据、离屏软件渲染、模拟时钟与窗口事件，验证真实 PricingView。

use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel,
    platform::{
        Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]
    import {
        PriceSourceRow,
        PricingData,
        PricingLoadState,
        PricingModelItem,
        PricingView,
    } from "../ui/views/pricing.slint";
    import { Theme, ThemeMode } from "../ui/theme.slint";
    import { FocusPolicy } from "../ui/widgets/focus_policy.slint";
    import { NumMetricsProbe } from "../ui/widgets/num_text.slint";
    export {
        FocusPolicy,
        PriceSourceRow,
        PricingData,
        PricingLoadState,
        PricingModelItem,
        Theme,
        ThemeMode,
    }
    export component Probe inherits Window {
        width: 320px;
        height: 600px;
        forward-focus: keys;
        // 与主窗口根按键层一致：指针按下释放焦点后，根层接管焦点
        private property <int> seq: FocusPolicy.release_seq;
        changed seq => { keys.focus(); }
        NumMetricsProbe { }
        keys := FocusScope {
            width: 100%;
            height: 100%;
            capture-key-pressed(e) => { return FocusPolicy.blocks_key(e.text) ? accept : reject; }
            PricingView { width: 100%; height: 100%; }
        }
    }
}

const WIDTH: f32 = 320.;
const HEIGHT: f32 = 600.;
const CENTER_X: f32 = 130.;
const SCAN_X: usize = 5;
const THUMB_X: usize = 256;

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

impl Rig {
    fn new() -> Self {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let rig = Self {
            sw,
            time: Rc::new(Cell::new(0)),
        };
        slint::platform::set_platform(Box::new(rig.clone())).unwrap();
        rig
    }

    fn advance(&self, ms: u64) {
        let end = self.time.get() + ms;
        while self.time.get() < end {
            self.time.set((self.time.get() + 8).min(end));
            slint::platform::update_timers_and_animations();
        }
        slint::platform::update_timers_and_animations();
    }

    fn draw(&self) -> Frame {
        let width = self.sw.size().width as usize;
        let mut image =
            vec![PremultipliedRgbaColor::default(); width * self.sw.size().height as usize];
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
            self.sw.request_redraw();
            self.sw.draw_if_needed(|r| {
                r.render(&mut image, width);
            });
        }
        (width, image)
    }

    fn step(&self, ms: u64) -> Frame {
        self.advance(ms);
        self.draw()
    }

    /// 推进到面板展开与滚动条过渡（共 320 ms）全部结束。
    fn settle(&self) -> Frame {
        for _ in 0..8 {
            self.advance(64);
        }
        self.draw()
    }
}

fn rgb(frame: &Frame, x: usize, y: usize) -> [u8; 3] {
    let p = frame.1[y * frame.0 + x];
    [p.red, p.green, p.blue]
}

fn color_dist(a: [u8; 3], b: [u8; 3]) -> u32 {
    a.iter().zip(b).map(|(l, r)| u32::from(l.abs_diff(r))).sum()
}

fn rgb_of(c: slint::Color) -> [u8; 3] {
    [c.red(), c.green(), c.blue()]
}

fn surface(w: &Probe) -> [u8; 3] {
    rgb_of(w.global::<Theme>().get_surface())
}

fn setup(rig: &Rig, models: usize, rows: usize, last_fetch: &str, error: &str) -> Probe {
    let w = Probe::new().unwrap();
    let theme = w.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    let data = w.global::<PricingData>();
    data.set_load_state(PricingLoadState::Ready);
    data.set_last_fetch(last_fetch.into());
    data.set_fetch_error(error.into());
    data.set_fetching(false);
    data.set_source_rows(ModelRc::new(VecModel::from(
        (0..rows)
            .map(|i| PriceSourceRow {
                title: format!("source-{i} · 已获取 1 个模型").into(),
                url: format!(
                    "https://source-{i}.example.com/docs/pricing/very/long/path/that/should/elide"
                )
                .into(),
            })
            .collect::<Vec<_>>(),
    )));
    data.set_models(ModelRc::new(VecModel::from(
        (0..models)
            .map(|i| PricingModelItem {
                name: format!("model-{i}").into(),
                provider: "example".into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));
    rig.sw.set_size(LogicalSize::new(WIDTH, HEIGHT));
    w.show().unwrap();
    w.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    rig.settle();
    w
}

/// 底部按钮上沿与“展开日志”标签中心（二者固定左栏底部）。
fn log_geometry(w: &Probe) -> (f32, f32) {
    let t = w.global::<Theme>();
    let button_top =
        HEIGHT - t.get_space_12() - t.get_space_20() - t.get_space_8() - t.get_control_height();
    let label_y = button_top + t.get_control_height() + t.get_space_8() + t.get_space_20() / 2.;
    (button_top, label_y)
}

fn move_to(w: &Probe, x: f32, y: f32) {
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    slint::platform::update_timers_and_animations();
}

fn exit(w: &Probe) {
    w.window().dispatch_event(WindowEvent::PointerExited);
    slint::platform::update_timers_and_animations();
}

fn click_at(w: &Probe, x: f32, y: f32) {
    move_to(w, x, y);
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    w.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    slint::platform::update_timers_and_animations();
    w.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    slint::platform::update_timers_and_animations();
}

fn drag_from(w: &Probe, x: f32, y: f32, dy: f32) {
    move_to(w, x, y);
    let start = LogicalPosition::new(x, y);
    let end = LogicalPosition::new(x, y + dy);
    let button = PointerEventButton::Left;
    w.window().dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    slint::platform::update_timers_and_animations();
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position: end });
    slint::platform::update_timers_and_animations();
    w.window().dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button,
    });
    slint::platform::update_timers_and_animations();
}

/// 面板顶边分隔线在左栏空白列的像素位置。
fn panel_top(frame: &Frame, surface: [u8; 3], button_top: f32) -> Option<usize> {
    let end = button_top.floor() as usize;
    (54..end).find(|&y| color_dist(rgb(frame, SCAN_X, y), surface) > 40)
}

fn panel_height(frame: &Frame, surface: [u8; 3], button_top: f32) -> i32 {
    panel_top(frame, surface, button_top).map_or(0, |y| (button_top - y as f32).round() as i32)
}

fn scrollbar_thumb_top(
    frame: &Frame,
    surface: [u8; 3],
    track: [u8; 3],
    panel_top: usize,
    panel_bottom: usize,
) -> Option<usize> {
    (panel_top + 2..panel_bottom).find(|&y| {
        let p = rgb(frame, THUMB_X, y);
        color_dist(p, surface) > 30 && color_dist(p, track) > 10
    })
}

#[test]
fn hover_label_expands_and_merged_area_keeps_it_open() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 3, "2026-12-23 10:30", "");
    let (button_top, label_y) = log_geometry(&w);
    let surface = surface(&w);
    assert_eq!(panel_height(&rig.draw(), surface, button_top), 0);

    move_to(&w, CENTER_X, label_y);
    let mut heights = vec![panel_height(&rig.draw(), surface, button_top)];
    for _ in 0..12 {
        heights.push(panel_height(&rig.step(16), surface, button_top));
    }
    assert!(
        heights.windows(2).all(|pair| pair[1] >= pair[0]),
        "展开高度应单调增加: {heights:?}"
    );
    let target = *heights.last().unwrap();
    assert!(target > 20, "悬停标签应展开日志: {heights:?}");
    assert!(
        heights.iter().any(|&h| h > 0 && h < target),
        "展开应有中间帧: {heights:?}"
    );
    let settled = panel_height(&rig.step(200), surface, button_top);
    assert!(
        (settled - target).abs() <= 1,
        "展开终态应稳定: {heights:?}, {settled}"
    );

    let control = w.global::<Theme>().get_control_height();
    move_to(&w, CENTER_X, button_top + control / 2.);
    let over_button = panel_height(&rig.step(200), surface, button_top);
    assert!(
        (over_button - target).abs() <= 2,
        "移到按钮应保持展开: {over_button} vs {target}"
    );

    move_to(&w, CENTER_X, button_top - target as f32 / 2.);
    let over_panel = panel_height(&rig.step(200), surface, button_top);
    assert!(
        (over_panel - target).abs() <= 2,
        "移到面板应保持展开: {over_panel} vs {target}"
    );

    // 移出后立刻开始收回，高度单调减少到 0
    move_to(&w, 300., 100.);
    let first = panel_height(&rig.step(16), surface, button_top);
    assert!(
        first < target,
        "移出应立刻开始收回: target={target}, first={first}"
    );
    let mut down = vec![target, first];
    for _ in 0..12 {
        down.push(panel_height(&rig.step(16), surface, button_top));
    }
    assert!(
        down.windows(2).all(|pair| pair[1] <= pair[0]),
        "收回高度应单调减少: {down:?}"
    );
    assert_eq!(*down.last().unwrap(), 0, "应完全收起: {down:?}");
    assert!(
        down.iter().any(|&h| h > 0 && h < target),
        "收回应有中间帧: {down:?}"
    );
}

#[test]
fn reenter_label_during_collapse_resumes_from_current_height() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 3, "2026-12-23 10:30", "");
    let (button_top, label_y) = log_geometry(&w);
    let surface = surface(&w);

    move_to(&w, CENTER_X, label_y);
    let full = panel_height(&rig.step(500), surface, button_top);
    assert!(full > 20, "标签悬停应展开日志: {full}");

    move_to(&w, 300., 100.);
    let mid = panel_height(&rig.step(32), surface, button_top);
    assert!(
        mid > 0 && mid < full,
        "收回途中应在中间高度: full={full}, mid={mid}"
    );

    move_to(&w, CENTER_X, label_y);
    let resumed = panel_height(&rig.draw(), surface, button_top);
    assert!(
        (resumed - mid).abs() <= 3,
        "再进标签应从当前高度继续: mid={mid}, resumed={resumed}"
    );
    let mut heights = vec![resumed];
    for _ in 0..12 {
        heights.push(panel_height(&rig.step(16), surface, button_top));
    }
    assert!(
        heights.windows(2).all(|pair| pair[1] >= pair[0]),
        "中途反向应继续展开: {heights:?}"
    );
    assert!(
        heights.iter().any(|&h| h > resumed && h < full + 2),
        "应从当前高度平滑增加: full={full}, {heights:?}"
    );
    assert!(
        (*heights.last().unwrap() - full).abs() <= 2,
        "应回到原展开高度: full={full}, heights={heights:?}"
    );
}

#[test]
fn hovering_button_directly_does_not_expand() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 2, "2026-12-23 10:30", "");
    let (button_top, _) = log_geometry(&w);
    let surface = surface(&w);
    let control = w.global::<Theme>().get_control_height();
    move_to(&w, CENTER_X, button_top + control / 2.);
    let frame = rig.step(500);
    assert_eq!(
        panel_height(&frame, surface, button_top),
        0,
        "直接悬停按钮不应展开"
    );
}

#[test]
fn covered_rows_ignore_clicks_until_collapsed() {
    let rig = Rig::new();
    let w = setup(&rig, 12, 30, "2026-12-23 10:30", "");
    let (button_top, label_y) = log_geometry(&w);
    let surface = surface(&w);
    let selected = Rc::new(Cell::new(0));
    let hit = selected.clone();
    w.global::<PricingData>().on_select_model(move |_| {
        hit.set(hit.get() + 1);
    });

    // 收起状态找到一条可点击的模型行
    let mut row_y = None;
    for y in (200..500).step_by(12) {
        click_at(&w, 100., y as f32);
        exit(&w);
        if selected.get() > 0 {
            row_y = Some(y as f32);
            break;
        }
    }
    let row_y = row_y.expect("应在列表中找到模型行");
    selected.set(0);

    move_to(&w, CENTER_X, label_y);
    let frame = rig.step(500);
    let height = panel_height(&frame, surface, button_top);
    assert!(height >= 300, "30 条来源应展开到上限附近: {height}");
    let top = panel_top(&frame, surface, button_top).expect("面板应可见");
    assert!(
        row_y > top as f32 + 4.,
        "所选行应被面板盖住: row_y={row_y}, panel_top={top}"
    );

    click_at(&w, 100., row_y);
    assert_eq!(selected.get(), 0, "被盖住的列表行不应响应点击");
    let still_open = panel_height(&rig.draw(), surface, button_top);
    assert!(
        still_open >= 300,
        "点击被盖住的行后日志应保持展开: {still_open}"
    );

    move_to(&w, 300., 100.);
    let closed = rig.step(500);
    assert_eq!(
        panel_height(&closed, surface, button_top),
        0,
        "移出应完全收起"
    );
    click_at(&w, 100., row_y);
    assert_eq!(selected.get(), 1, "收起后同一位置应可选择行");
}

#[test]
fn tall_content_caps_at_sixty_percent_and_scrolls() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 30, "2026-12-23 10:30", "");
    let (button_top, label_y) = log_geometry(&w);
    let surface = surface(&w);
    let track = rgb_of(w.global::<Theme>().get_charge_off());

    move_to(&w, CENTER_X, label_y);
    let frame = rig.step(500);
    let height = panel_height(&frame, surface, button_top);
    let cap = (HEIGHT * 0.6).round() as i32;
    assert!(
        (height - cap).abs() <= 2,
        "内容超高时高度应为左栏 60%: height={height}, cap={cap}"
    );
    let top = panel_top(&frame, surface, button_top).expect("面板应可见");
    let bottom = button_top.floor() as usize;
    let before =
        scrollbar_thumb_top(&frame, surface, track, top, bottom).expect("应显示滚动条滑块");
    assert!(
        before <= top + 2,
        "初次展开滑块应在顶部: before={before}, top={top}"
    );

    drag_from(&w, THUMB_X as f32, top as f32 + 30., 80.);
    let scrolled = rig.step(300);
    let after =
        scrollbar_thumb_top(&scrolled, surface, track, top, bottom).expect("滚动后应显示滑块");
    assert!(
        after > before + 20,
        "拖动滚动条应滚动内容: before={before}, after={after}"
    );

    // 收起后重新展开，滚动位置回到顶部
    move_to(&w, 300., 100.);
    let closed = rig.step(500);
    assert_eq!(panel_height(&closed, surface, button_top), 0);
    move_to(&w, CENTER_X, label_y);
    let reopened = rig.step(500);
    let top2 = panel_top(&reopened, surface, button_top).expect("重新展开应可见");
    let reset =
        scrollbar_thumb_top(&reopened, surface, track, top2, bottom).expect("重新展开应显示滑块");
    assert!(
        reset <= top2 + 2,
        "重新展开应回到顶部: reset={reset}, top={top2}"
    );
}

#[test]
fn search_field_fills_width_beside_new_button() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 0, "", "");
    let frame = rig.draw();
    let hairline = rgb_of(w.global::<Theme>().get_hairline());

    // 搜索框与新建按钮的竖直边线（半径 4，取中段避开圆角）
    let columns: Vec<usize> = (0..258)
        .filter(|&x| (18..=34).all(|y| color_dist(rgb(&frame, x, y), hairline) <= 4))
        .collect();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for x in columns {
        if let Some(last) = runs.last_mut()
            && x == last.1 + 1
        {
            last.1 = x;
            continue;
        }
        runs.push((x, x));
    }
    assert_eq!(runs.len(), 4, "搜索框与新建按钮应各两条竖直边线: {runs:?}");
    let (search_left, search_right, new_left, new_right) =
        (runs[0].0, runs[1].1, runs[2].0, runs[3].1);
    let space_8 = w.global::<Theme>().get_space_8().round() as usize;
    let space_12 = w.global::<Theme>().get_space_12().round() as usize;
    let search_width = search_right - search_left + 1;
    let new_width = new_right - new_left + 1;

    assert_eq!(
        new_left - search_right - 1,
        space_8,
        "搜索框右缘与新建左缘应相距 space_8"
    );
    assert_eq!(search_left, space_12, "左侧内边距应保持 space_12");
    assert_eq!(260 - (new_right + 1), space_12, "右侧内边距应保持 space_12");
    assert_eq!(
        search_width,
        260 - space_12 * 2 - space_8 - new_width,
        "搜索框应占满新建左侧剩余宽度"
    );
    assert!(search_width > 100, "搜索框应超出最小宽度: {search_width}");
}

fn press_key(w: &Probe, key: Key) {
    let text: slint::SharedString = key.into();
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
    slint::platform::update_timers_and_animations();
}

/// 按 Tab 直到日志标签获得焦点并展开，返回展开后的高度。
fn tab_to_label(rig: &Rig, w: &Probe, button_top: f32, surface: [u8; 3]) -> i32 {
    for _ in 0..20 {
        press_key(w, Key::Tab);
        let height = panel_height(&rig.step(500), surface, button_top);
        if height > 20 {
            return height;
        }
    }
    panic!("Tab 应能把焦点移到日志标签并展开");
}

#[test]
fn pointer_press_on_label_keeps_hover_expanded() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 3, "2026-12-23 10:30", "");
    let (button_top, label_y) = log_geometry(&w);
    let surface = surface(&w);

    move_to(&w, CENTER_X, label_y);
    let open = panel_height(&rig.step(500), surface, button_top);
    assert!(open > 20, "悬停标签应展开日志: {open}");

    click_at(&w, CENTER_X, label_y);
    let pressed = panel_height(&rig.step(500), surface, button_top);
    assert!(
        (pressed - open).abs() <= 2,
        "在标签上按下并抬起不应收起: open={open}, pressed={pressed}"
    );

    move_to(&w, 300., 100.);
    let closed = panel_height(&rig.step(500), surface, button_top);
    assert_eq!(closed, 0, "移出后应收回");
}

#[test]
fn focus_expanded_panel_survives_pointer_press_inside_then_collapses() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 3, "2026-12-23 10:30", "");
    w.global::<FocusPolicy>().set_tab_enabled(true);
    let (button_top, _) = log_geometry(&w);
    let surface = surface(&w);
    move_to(&w, 300., 100.);
    let open = tab_to_label(&rig, &w, button_top, surface);

    // 指针移入面板并按下：焦点被释放，展开改由悬停维持
    let inside = button_top - open as f32 / 2.;
    click_at(&w, CENTER_X, inside);
    let pressed = panel_height(&rig.step(500), surface, button_top);
    assert!(
        (pressed - open).abs() <= 2,
        "焦点释放后面板应仍展开: open={open}, pressed={pressed}"
    );

    move_to(&w, 300., 100.);
    let closed = panel_height(&rig.step(500), surface, button_top);
    assert_eq!(closed, 0, "焦点已释放且指针移出后应收回");
}

#[test]
fn focus_only_expansion_collapses_when_focus_leaves() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 3, "2026-12-23 10:30", "");
    w.global::<FocusPolicy>().set_tab_enabled(true);
    let (button_top, _) = log_geometry(&w);
    let surface = surface(&w);
    move_to(&w, 300., 100.);
    tab_to_label(&rig, &w, button_top, surface);

    press_key(&w, Key::Tab);
    let left = panel_height(&rig.step(500), surface, button_top);
    assert_eq!(left, 0, "指针不在区域内时焦点离开应收回");
}

#[test]
fn focus_expanded_label_survives_pointer_press_then_collapses_on_leave() {
    let rig = Rig::new();
    let w = setup(&rig, 0, 3, "2026-12-23 10:30", "");
    w.global::<FocusPolicy>().set_tab_enabled(true);
    let (button_top, label_y) = log_geometry(&w);
    let surface = surface(&w);
    move_to(&w, 300., 100.);
    let open = tab_to_label(&rig, &w, button_top, surface);

    // 标签持有焦点时，指针移到标签上按下并抬起：焦点释放，展开改由悬停维持
    move_to(&w, CENTER_X, label_y);
    click_at(&w, CENTER_X, label_y);
    let pressed = panel_height(&rig.step(500), surface, button_top);
    assert!(
        (pressed - open).abs() <= 2,
        "聚焦展开的标签上按下并抬起后应仍展开: open={open}, pressed={pressed}"
    );

    move_to(&w, 300., 100.);
    let closed = panel_height(&rig.step(500), surface, button_top);
    assert_eq!(closed, 0, "焦点已释放且指针移出后应收回");
}
