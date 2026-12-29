//! 焦点口径与开关过渡：指针点按不留焦点与边框，Tab 遍历受开关控制，开关圆点单向滑动。

#[path = "common/settings_target.rs"]
mod settings_target;

use std::{cell::Cell, rc::Rc, time::Duration};

use app::settings::Settings;
use slint::platform::{
    Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
};
use slint::{ComponentHandle, LogicalPosition, Model, ModelRc, PhysicalSize, VecModel};

slint::slint! {
    #[edition = "1.19"]
    import { PanelWindow } from "../ui/panel.slint";
    import { MainWindow, Theme, AboutData, AccountsData, AlertsData, PluginsData } from "../ui/main.slint";
    import { DetailDrawer } from "../ui/views/request_drawer.slint";
    import { SessionPanel, SessionData } from "../ui/views/session.slint";
    import { LedgerData } from "../ui/views/ledger.slint";
    import { FocusPolicy } from "../ui/widgets/focus_policy.slint";
    import { Select, SelectPopupData, SelectPopupHost } from "../ui/widgets/select.slint";
    export { MainWindow, PanelWindow, Theme, AboutData, AccountsData, AlertsData, PluginsData, SessionData, LedgerData, FocusPolicy, SelectPopupData }
    export component SelectProbe inherits Window {
        preferred-width: 1160px; preferred-height: 640px;
        in property <[string]> rows;
        in-out property <int> index: 19;
        in-out property <int> page: 0;
        in-out property <length> anchor-y: 350px;
        in-out property <int> outside-clicks: 0;
        in-out property <bool> open-second;
        in-out property <bool> show-third;
        in-out property <bool> suspended;
        in-out property <string> row-id: "first";
        in-out property <int> second-index: 1;
        out property <bool> second-focused: second.focused;
        out property <length> below-y: next-row.absolute-position.y;
        out property <bool> mounted: portal.mounted;
        out property <bool> field-focused: field.focused;
        Rectangle { TouchArea { clicked => { root.outside-clicks += 1; } } }
        // 仅允许绘制字段和后一行的父元素，浮层必须在父元素以外仍能滚动、点击。
        Rectangle {
            x: 48px; y: root.anchor-y; width: 160px; height: 52px; clip: true;
            VerticalLayout {
                spacing: 0px;
                field := Select {
                    owner-key: root.row-id;
                    width: 160px;
                    options: root.rows;
                    selected_index: root.index;
                    text: "field";
                    activated(i) => { root.index = i; }
                }
                next-row := Rectangle { height: 24px; }
            }
        }
        second := Select {
            x: 320px; y: 88px; width: 160px;
            options: root.rows; open <=> root.open-second;
            selected_index: root.second-index;
            text: self.options[self.selected_index];
            activated(i) => { root.second-index = i; }
        }
        if root.show-third : Select {
            x: 550px; y: 88px; width: 160px; options: root.rows;
            selected_index: root.index;
        }
        portal := SelectPopupHost {
            width: root.width; height: root.height;
            page-key: root.page;
            suspended: root.suspended;
        }
    }

    export component ReaderKeysProbe inherits Window {
        width: 1160px; height: 640px;
        forward-focus: keys;
        in-out property <bool> reader;
        out property <bool> shortcut-focus: keys.has-focus;
        private property <int> seq: FocusPolicy.release_seq;
        changed seq => { keys.focus(); }
        keys := FocusScope {
            capture-key-pressed(e) => { return FocusPolicy.blocks_key(e.text) ? accept : reject; }
            if !root.reader && LedgerData.drawer_open : DetailDrawer {}
            if root.reader && SessionData.opened : SessionPanel {}
        }
    }
}

const WIDTH: u32 = 1160;
const HEIGHT: u32 = 640;
// 插件行开关的真实点击点（落在开关内部）；渲染检测不依赖该点恰在中心。
const TOGGLE: (f32, f32) = (1113.0, 162.0);

#[derive(Clone)]
struct Rig {
    screen: Rc<MinimalSoftwareWindow>,
    time_ms: Rc<Cell<u64>>,
}

impl Platform for Rig {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.screen.clone())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.time_ms.get())
    }
}

impl Rig {
    fn new() -> Self {
        let screen = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        screen.set_size(PhysicalSize::new(WIDTH, HEIGHT));
        let rig = Self {
            screen,
            time_ms: Rc::new(Cell::new(0)),
        };
        slint::platform::set_platform(Box::new(rig.clone())).unwrap();
        rig
    }

    fn advance(&self, ms: u64) {
        self.time_ms.set(self.time_ms.get() + ms);
        slint::platform::update_timers_and_animations();
    }

    fn draw(&self) -> Vec<[u8; 3]> {
        slint::platform::update_timers_and_animations();
        let mut buffer = vec![PremultipliedRgbaColor::default(); (WIDTH * HEIGHT) as usize];
        self.screen.request_redraw();
        self.screen.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, WIDTH as usize);
        });
        buffer
            .into_iter()
            .map(|p| [p.red, p.green, p.blue])
            .collect()
    }

    /// 渲染到条件元素、`changed` 回调与过渡全部落定。
    fn settle(&self) -> Vec<[u8; 3]> {
        for _ in 0..4 {
            self.draw();
            self.advance(500);
        }
        self.draw()
    }

    /// 按下与松手之间让事件循环走一轮，与真实指针一致；结束后指针离开窗口。
    fn click(&self, window: &impl ComponentHandle, (x, y): (f32, f32)) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        let target = window.window();
        target.dispatch_event(WindowEvent::PointerMoved { position });
        target.dispatch_event(WindowEvent::PointerPressed { position, button });
        slint::platform::update_timers_and_animations();
        target.dispatch_event(WindowEvent::PointerReleased { position, button });
        target.dispatch_event(WindowEvent::PointerExited);
        slint::platform::update_timers_and_animations();
    }

    fn key(&self, window: &impl ComponentHandle, key: impl Into<slint::SharedString>) {
        let text = key.into();
        window
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        window
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        slint::platform::update_timers_and_animations();
    }
}

/// 设置页：一个可开关的插件行；`accept` 为真时像宿主一样回写行数据。
fn settings_window(
    rig: &Rig,
    enabled: bool,
    accept: bool,
) -> (MainWindow, Rc<VecModel<PluginRow>>) {
    let window = MainWindow::new().unwrap();
    window.show().unwrap();
    window
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    window.global::<Theme>().set_reduce_motion(true);
    let rows = Rc::new(VecModel::from(vec![PluginRow {
        id: "example".into(),
        name: "Example".into(),
        badge: "EX".into(),
        enabled,
        group_head: true,
        ..Default::default()
    }]));
    let data = window.global::<PluginsData>();
    data.set_rows(ModelRc::from(rows.clone()));
    let model = rows.clone();
    data.on_enable_toggled(move |_, wanted| {
        if accept {
            let mut row = model.row_data(0).unwrap();
            row.enabled = wanted;
            model.set_row_data(0, row);
        }
    });
    window.set_settings_open(true);
    rig.settle();
    visit_plugins(rig, &window);
    (window, rows)
}

fn visit_plugins(rig: &Rig, window: &MainWindow) {
    rig.click(window, (60., 134.));
    rig.settle();
}

/// 点按后焦点已在根按键层：再显式把焦点交给根，画面不应有任何变化。
fn assert_no_focus_frame(rig: &Rig, window: &MainWindow, what: &str) {
    let clicked = rig.settle();
    window.invoke_focus_shortcuts();
    assert!(clicked == rig.settle(), "{what}点按后仍画着焦点边框");
}

fn assert_escape_closes(rig: &Rig, window: &MainWindow, what: &str) {
    rig.key(window, Key::Escape);
    assert!(!window.get_settings_open(), "{what}点按后 Esc 应关闭设置");
    window.set_settings_open(true);
    rig.settle();
    visit_plugins(rig, window);
}

#[test]
fn clicks_leave_no_focus_and_escape_still_closes_settings() {
    let rig = Rig::new();
    let (window, _rows) = settings_window(&rig, true, true);
    let opened = Rc::new(Cell::new(0));
    let hit = opened.clone();
    window
        .global::<PluginsData>()
        .on_open_folder_requested(move || hit.set(hit.get() + 1));
    for tab_enabled in [false, true] {
        window.set_tab_focus_enabled(tab_enabled);
        for (what, position) in [
            ("开关", TOGGLE),
            ("插件行", (600.0, 162.0)),
            ("按钮", (1095.0, 95.0)),
            ("左侧目录", (60.0, 102.0)),
        ] {
            rig.click(&window, position);
            assert_no_focus_frame(&rig, &window, what);
            rig.click(&window, position);
            assert_escape_closes(&rig, &window, what);
        }

        assert!(opened.get() > 0, "应点中“打开插件文件夹”按钮");

        // 下拉：账户排序，点开后选第二项
        let accounts = window.global::<AccountsData>();
        accounts.set_load_state(AccountsLoadState::Ready);
        let selected = Rc::new(Cell::new(0));
        let hit = selected.clone();
        accounts.on_order_selected(move |_| hit.set(hit.get() + 1));
        rig.click(&window, (60.0, 166.0));
        rig.settle();
        rig.click(&window, (349.0, 130.0));
        rig.settle();
        rig.key(&window, Key::Escape);
        assert!(window.get_settings_open(), "鼠标展开后 Esc 只能收起下拉");
        assert!(!window.global::<SelectPopupData>().get_requested());
        rig.click(&window, (349.0, 130.0));
        rig.settle();
        let popup = window.global::<SelectPopupData>();
        rig.click(&window, (349.0, popup.get_panel_y() + 42.0 * 1.5));
        assert_eq!(selected.get(), 1, "应经下拉选中一项");
        assert_no_focus_frame(&rig, &window, "下拉");
        assert_escape_closes(&rig, &window, "下拉");

        // 分段控件：关于分段在页面底部，自上而下找到第二段
        let about = window.global::<AboutData>();
        let channel = Rc::new(Cell::new(0));
        let hit = channel.clone();
        about.on_channel_selected(move |_| hit.set(hit.get() + 1));
        rig.click(&window, (60.0, 262.0));
        rig.settle();
        let mut segment = None;
        for y in (90..620).step_by(8) {
            rig.click(&window, (434.0, y as f32));
            rig.settle();
            if channel.get() > 0 {
                segment = Some((434.0, y as f32));
                break;
            }
        }
        let segment = segment.expect("找不到更新通道分段控件");
        rig.click(&window, segment);
        assert_no_focus_frame(&rig, &window, "分段控件");
        assert_escape_closes(&rig, &window, "分段控件");
    }
    window.hide().unwrap();
}

#[test]
fn tab_moves_focus_only_when_enabled() {
    let rig = Rig::new();
    let (window, _rows) = settings_window(&rig, true, true);
    assert!(!window.get_tab_focus_enabled());
    let idle = rig.settle();
    for key in [Key::Tab, Key::Backtab] {
        rig.key(&window, key);
        assert!(idle == rig.settle(), "开关关闭时 Tab 不应移动焦点");
    }

    window.set_tab_focus_enabled(true);
    rig.key(&window, Key::Tab);
    assert!(idle != rig.settle(), "开关打开时 Tab 应聚焦并画出边框");
    // 指针点按空白处后边框消失
    rig.click(&window, (900.0, 620.0));
    assert!(idle == rig.settle(), "点按空白处后不应留有焦点边框");
    rig.key(&window, Key::Escape);
    assert!(!window.get_settings_open());
    window.hide().unwrap();
}

fn verify_detail_keyboard(reader: bool) {
    let rig = Rig::new();
    let probe = ReaderKeysProbe::new().unwrap();
    probe.set_reader(reader);
    probe.global::<Theme>().set_reduce_motion(true);
    let closes = Rc::new(Cell::new(0));
    let hit = Rc::clone(&closes);
    probe
        .global::<LedgerData>()
        .on_close_drawer(move || hit.set(hit.get() + 1));
    let hit = Rc::clone(&closes);
    let weak = probe.as_weak();
    probe.global::<SessionData>().on_close_requested(move || {
        hit.set(hit.get() + 1);
        weak.unwrap().global::<SessionData>().set_opened(false);
    });
    let open = || {
        if reader {
            probe.global::<SessionData>().set_opened(true);
        } else {
            probe.global::<LedgerData>().set_selected_request_id(7);
            probe.global::<LedgerData>().set_drawer_open(true);
        }
    };
    let key = |key: Key| {
        let text: slint::SharedString = key.into();
        probe
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        probe
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        slint::platform::update_timers_and_animations();
    };
    open();
    probe.show().unwrap();
    probe
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    let idle = rig.settle();
    key(Key::Tab);
    key(Key::Return);
    assert_eq!(closes.get(), 0, "默认禁用 Tab 时不应触发关闭");
    assert!(idle == rig.draw(), "默认禁用 Tab 时不应画焦点框");
    let ring = probe.global::<Theme>().get_focus_ring();
    let ring = [ring.red(), ring.green(), ring.blue()];
    probe.global::<FocusPolicy>().set_tab_enabled(true);
    for (n, trigger) in [Key::Return, Key::Space].into_iter().enumerate() {
        open();
        let plain = rig.settle();
        // 两个面板的首个可聚焦按钮都是右上角的关闭；只比较按钮旁新增的主题边框像素。
        key(Key::Tab);
        let focused = rig.draw();
        let added = (0..58)
            .flat_map(|y| {
                (WIDTH as usize - 80..WIDTH as usize).map(move |x| y * WIDTH as usize + x)
            })
            .filter(|&i| plain[i] != focused[i] && focused[i] == ring)
            .count();
        assert!(
            added >= 16,
            "右上关闭按钮应可达并画焦点框，实际新边框像素 {added}"
        );
        key(trigger);
        rig.settle();
        assert_eq!(closes.get(), n + 1, "键盘激活应只关闭一次");
        assert!(probe.get_shortcut_focus(), "关闭后应交还快捷键焦点");
    }
    probe.hide().unwrap();
}

#[test]
fn drawer_close_tab_ring_and_both_activation_keys() {
    verify_detail_keyboard(false);
}

#[test]
fn reader_close_tab_ring_and_both_activation_keys() {
    verify_detail_keyboard(true);
}

#[test]
fn text_field_loses_focus_on_blank_click() {
    let rig = Rig::new();
    let (window, _rows) = settings_window(&rig, true, true);
    let alerts = window.global::<AlertsData>();
    rig.click(&window, (60.0, 102.0));
    rig.settle();
    let field = settings_target::center(
        &window,
        i_slint_core::items::AccessibleRole::TextInput,
        "窗口阈值",
    );
    for tab_enabled in [false, true] {
        window.set_tab_focus_enabled(tab_enabled);
        alerts.set_thresholds_text("".into());
        rig.click(&window, (field.x, field.y));
        rig.settle();
        rig.key(&window, "7");
        assert_eq!(alerts.get_thresholds_text(), "7");
        // Tab 关闭时文本框里同样不移动焦点、不插入制表符
        if !tab_enabled {
            rig.key(&window, Key::Tab);
            rig.key(&window, "8");
            assert_eq!(alerts.get_thresholds_text(), "78");
        }
        let typed = alerts.get_thresholds_text();
        rig.click(&window, (900.0, field.y));
        rig.settle();
        rig.key(&window, "9");
        assert_eq!(alerts.get_thresholds_text(), typed);
    }
    rig.key(&window, Key::Escape);
    assert!(!window.get_settings_open());
    window.hide().unwrap();
}

// 从点击点定位实际轨道和中线，测圆点相对轨道的位移，不把固定边框当作圆点。
fn knob_left(frame: &[[u8; 3]]) -> Option<usize> {
    let (cx, cy) = (TOGGLE.0 as usize, TOGGLE.1 as usize);
    let pixel = |x, y| frame[y * WIDTH as usize + x];
    // 取轨道正上方的行底色，以边框为种子追踪实际相连的轨道。
    // 白色圆点即使形成同底色的孔，也不会割断外轮廓；相邻控件不属于该轮廓。
    let surface = pixel(cx, cy - 12);
    let top = (cy - 12..=cy).find(|&y| pixel(cx, y) != surface)?;
    let mut pending = vec![(cx, top)];
    let mut seen = std::collections::BTreeSet::new();
    let (mut left, mut right, mut upper, mut bottom) = (cx, cx + 1, top, top + 1);
    while let Some((x, y)) = pending.pop() {
        if !(cx - 48..cx + 48).contains(&x)
            || !(cy - 24..cy + 24).contains(&y)
            || pixel(x, y) == surface
            || !seen.insert((x, y))
        {
            continue;
        }
        left = left.min(x);
        right = right.max(x + 1);
        upper = upper.min(y);
        bottom = bottom.max(y + 1);
        pending.extend([(x - 1, y), (x + 1, y), (x, y - 1), (x, y + 1)]);
    }
    let y = (upper + bottom) / 2;
    assert_eq!(
        (right - left, bottom - upper),
        (36, 20),
        "开关轨道尺寸：x={left}..{right}, y={upper}..{bottom}"
    );
    let inner = &frame[y * WIDTH as usize + left + 1..y * WIDTH as usize + right - 1];
    let track = *inner
        .iter()
        .max_by_key(|color| inner.iter().filter(|other| other == color).count())?;
    inner
        .iter()
        .position(|color| {
            color
                .iter()
                .zip(track)
                .map(|(a, b)| u32::from(a.abs_diff(b)))
                .sum::<u32>()
                > 8
        })
        .map(|column| column + 1)
}

fn sample_knob(rig: &Rig, frames: usize) -> Vec<usize> {
    (0..frames)
        .filter_map(|_| {
            rig.advance(16);
            knob_left(&rig.draw())
        })
        .collect()
}

#[test]
fn toggle_knob_slides_once_and_reverses_from_current_position() {
    const OFF: usize = 1;
    const ON: usize = 21;
    let rig = Rig::new();
    let (window, rows) = settings_window(&rig, false, true);
    // 首次显示直接处于终态
    assert_eq!(knob_left(&rig.draw()), Some(OFF));
    window.global::<Theme>().set_reduce_motion(false);
    rig.settle();

    // 宿主回写同一值：圆点只朝目标走一次
    rig.click(&window, TOGGLE);
    assert!(rows.row_data(0).unwrap().enabled);
    let path = sample_knob(&rig, 14);
    assert!(path.is_sorted(), "圆点回跳：{path:?}");
    assert!(
        path.iter().any(|&x| x > OFF && x < ON),
        "没有过渡：{path:?}"
    );
    assert_eq!(path.last(), Some(&ON));

    // 快速连点从当前位置反向
    rig.click(&window, TOGGLE);
    let first = sample_knob(&rig, 4);
    let turned_at = *first.last().unwrap();
    assert!(turned_at > OFF && turned_at < ON, "{first:?}");
    rig.click(&window, TOGGLE);
    let back = sample_knob(&rig, 14);
    assert!(back.is_sorted(), "反向后应单调回到开：{back:?}");
    assert!(
        back[0] >= turned_at.saturating_sub(3),
        "反向时跳位：{back:?}"
    );
    assert_eq!(back.last(), Some(&ON));

    // 减少动画时一帧到位
    window.global::<Theme>().set_reduce_motion(true);
    rig.settle();
    rig.click(&window, TOGGLE);
    assert_eq!(knob_left(&rig.draw()), Some(OFF));
    window.hide().unwrap();
}

#[test]
fn rejected_toggle_ends_at_the_data_value() {
    let rig = Rig::new();
    let (window, rows) = settings_window(&rig, false, false);
    window.global::<Theme>().set_reduce_motion(false);
    rig.settle();
    rig.click(&window, TOGGLE);
    rig.settle();
    assert!(!rows.row_data(0).unwrap().enabled);
    assert_eq!(knob_left(&rig.draw()), Some(1));
    window.hide().unwrap();
}

#[test]
fn tab_focus_setting_updates_main_window_and_panel() {
    let _rig = Rig::new();
    let main = MainWindow::new().unwrap();
    let panel = PanelWindow::new().unwrap();
    let settings = Settings::default();
    assert!(!settings.developer.tab_focus);

    main.set_tab_focus_enabled(settings.developer.tab_focus);
    panel.set_tab_focus_enabled(settings.developer.tab_focus);
    assert!(!main.get_tab_focus_enabled());
    assert!(!panel.get_tab_focus_enabled());

    let mut enabled = settings;
    enabled.developer.tab_focus = true;
    main.set_tab_focus_enabled(enabled.developer.tab_focus);
    panel.set_tab_focus_enabled(enabled.developer.tab_focus);
    assert!(main.get_tab_focus_enabled());
    assert!(panel.get_tab_focus_enabled());
}

#[test]
fn floating_select_flips_scrolls_and_never_moves_the_next_row() {
    let rig = Rig::new();
    let win = SelectProbe::new().unwrap();
    win.set_rows(ModelRc::from(Rc::new(VecModel::from(
        (0..32)
            .map(|i| format!("item {i}").into())
            .collect::<Vec<_>>(),
    ))));
    win.global::<Theme>().set_reduce_motion(true);
    win.show().unwrap();
    win.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    rig.settle();
    let below = win.get_below_y();
    // 软件渲染后的折线中点列：收起时笔尖向下，展开时向上，不能仅验证逻辑位。
    let arrow_tip = |frame: &[[u8; 3]]| {
        let bg = frame[364 * WIDTH as usize + 179];
        let contrast = |y: usize| {
            (187..189)
                .map(|x| {
                    frame[y * WIDTH as usize + x]
                        .iter()
                        .zip(bg)
                        .map(|(&v, b)| i32::from(v.abs_diff(b)))
                        .sum::<i32>()
                })
                .sum::<i32>()
        };
        (360..364).map(contrast).sum::<i32>() - (364..368).map(contrast).sum::<i32>()
    };
    assert!(arrow_tip(&rig.settle()) < 0);
    let anchor = (100.0, 364.0);
    rig.click(&win, anchor);
    rig.settle();
    let data = win.global::<SelectPopupData>();
    let row = win.global::<Theme>().get_row_height_list();
    assert!(win.get_mounted() && data.get_upwards());
    assert!(arrow_tip(&rig.draw()) > 0);
    assert_eq!(win.get_below_y(), below);
    assert_eq!(data.get_panel_width(), 160.0);
    assert!(data.get_panel_y() >= 0.0 && data.get_panel_height() < 32.0 * row);
    let end = data.get_panel_y() + data.get_panel_height();
    assert_eq!(end, data.get_field_y());
    // 初始选择位于第 20 项，展开后应已滚入视口，而非总从第一个选项开始。
    rig.click(&win, (100.0, end - row / 2.0));
    rig.settle();
    assert_eq!(data.get_choice_index(), 19);
    assert!(!win.get_mounted() && win.get_field_focused());

    // 在展开期间，异步布局变化移动触发字段，面板仍贴字段。
    rig.click(&win, anchor);
    rig.settle();
    win.set_anchor_y(382.0);
    rig.settle();
    assert!(win.get_mounted() && data.get_upwards());
    assert_eq!(data.get_panel_y() + data.get_panel_height(), 382.0);
    assert_eq!(win.get_below_y(), below + 32.0);
    win.set_anchor_y(350.0);
    rig.settle();
    rig.key(&win, Key::Escape);
    rig.settle();
    assert!(!win.get_mounted() && win.get_field_focused());

    // 键盘打开后改用鼠标滚动，即使由窗口外层收起，也不留下键盘焦点框。
    let focus = win.global::<FocusPolicy>();
    focus.set_tab_enabled(true);
    focus.set_by_pointer(false);
    rig.key(&win, Key::Space);
    rig.settle();
    assert!(win.get_mounted() && focus.get_ring());
    win.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(600.0, 100.0),
        delta_x: 0.0,
        delta_y: -100.0,
    });
    rig.settle();
    assert!(!win.get_mounted() && win.get_field_focused() && !focus.get_ring());

    rig.click(&win, anchor);
    rig.settle();
    let top = data.get_panel_y();
    win.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(100.0, top + row),
        delta_x: 0.0,
        delta_y: 2000.0,
    });
    rig.settle();
    rig.click(&win, (100.0, top + row / 2.0));
    rig.settle();
    assert_eq!(win.get_index(), 0, "裁剪父框外仍能滚动并选中第一项");

    rig.click(&win, anchor);
    rig.settle();
    rig.click(&win, (600.0, 100.0));
    rig.settle();
    assert_eq!(win.get_outside_clicks(), 0, "首次外部点击不得落到下面");
    assert!(!win.get_mounted());
    rig.click(&win, (600.0, 100.0));
    assert_eq!(win.get_outside_clicks(), 1);

    rig.click(&win, anchor);
    rig.settle();
    win.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    rig.settle();
    assert!(!win.get_mounted(), "失焦后不应截住窗口输入");
    win.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    rig.click(&win, anchor);
    rig.settle();
    win.set_page(1);
    rig.settle();
    assert!(!win.get_mounted());
    win.global::<Theme>().set_reduce_motion(false);
    rig.click(&win, anchor);
    rig.settle();
    rig.click(&win, anchor); // 开始关闭
    rig.advance(60);
    assert!(win.get_mounted() && !data.get_requested());
    rig.click(&win, anchor); // 同一字段在收回中反向展开
    rig.settle();
    assert!(win.get_mounted() && data.get_requested());
    win.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(600.0, 100.0),
        delta_x: 0.0,
        delta_y: -100.0,
    });
    rig.settle();
    assert!(!win.get_mounted(), "外部滚轮只收起");
    rig.click(&win, anchor);
    rig.settle();
    rig.screen.set_size(PhysicalSize::new(WIDTH, HEIGHT - 16));
    rig.settle();
    assert!(!win.get_mounted(), "原尺寸的浮层不能留在新窗口里");
    assert_eq!(win.get_below_y(), below);
}

#[test]
fn floating_select_tracks_its_live_field_and_current_options() {
    use app::bridge::main_window::{select_field_lease, select_option_key};

    let rig = Rig::new();
    let win = SelectProbe::new().unwrap();
    let popup = win.global::<SelectPopupData>();
    popup.on_option_key(|rows| select_option_key(&rows));
    let weak = win.as_weak();
    popup.on_retain_field(move |id| {
        let weak = weak.clone();
        select_field_lease(id, move || {
            if weak.upgrade().is_some() {
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(window) = weak.upgrade() {
                        let popup = window.global::<SelectPopupData>();
                        if popup.get_ticket() == id {
                            popup.invoke_dismiss();
                        }
                    }
                });
            }
        })
    });
    let make_rows = || {
        VecModel::from(
            (0..32)
                .map(|i| format!("row {i}").into())
                .collect::<Vec<_>>(),
        )
    };
    win.set_rows(ModelRc::new(make_rows()));
    win.show().unwrap();
    win.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    rig.settle();
    let anchor = (100., 364.);
    rig.click(&win, anchor);
    rig.settle();
    let same = Rc::new(make_rows());
    win.set_rows(ModelRc::from(same.clone()));
    rig.settle();
    assert!(popup.get_requested(), "同内容的后台刷新不关列表");
    same.set_row_data(7, "changed".into());
    rig.settle();
    assert!(!win.get_mounted(), "原模型的选项就地变更也应失效");

    rig.click(&win, anchor);
    rig.settle();
    let old = win.get_index();
    win.set_row_id("another".into());
    popup.invoke_choose(3);
    rig.settle();
    assert!(!win.get_mounted());
    assert_eq!(win.get_index(), old, "延迟选项不可写入复用同一位置的新行");

    rig.click(&win, anchor);
    rig.settle();
    popup.invoke_choose(7);
    popup.invoke_retract();
    same.set_row_data(7, "replaced before dispatch".into());
    rig.settle();
    assert_eq!(win.get_index(), old, "收回时的新选项不能接收旧列表的点击");

    rig.click(&win, anchor);
    rig.settle();
    rig.key(&win, Key::Escape);
    rig.advance(30);
    same.set_row_data(3, "new option".into());
    rig.draw();
    rig.click(&win, anchor);
    rig.settle();
    assert!(popup.get_requested());
    assert_eq!(popup.get_rows().row_data(3).unwrap(), "new option");
    rig.key(&win, Key::Escape);
    rig.advance(30);
    win.set_rows(ModelRc::default());
    rig.draw();
    rig.click(&win, anchor);
    rig.settle();
    assert!(!win.get_mounted(), "收回时清空，点击字段也不能复活旧列表");

    win.set_rows(ModelRc::new(make_rows()));
    rig.click(&win, anchor);
    rig.settle();
    let ticket_a = popup.get_ticket();
    win.set_open_second(true);
    rig.settle();
    assert!(popup.get_requested() && popup.get_ticket() != ticket_a);
    assert_eq!(popup.get_index(), 1);
    rig.key(&win, Key::DownArrow);
    rig.settle();
    assert_eq!(win.get_second_index(), 2);
    let pos = (
        360.,
        popup.get_panel_y() + 0.5 * win.global::<Theme>().get_row_height_list(),
    );
    rig.click(&win, pos);
    rig.settle();
    assert_eq!(win.get_second_index(), 0, "新弹层不应保留 A 的滚动偏移");
    assert!(win.get_second_focused());
    win.set_open_second(true);
    rig.settle();
    win.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(false));
    rig.settle();
    assert!(!win.get_mounted());
    win.window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    win.set_open_second(true);
    rig.settle();
    win.set_suspended(true);
    rig.settle();
    assert!(!win.get_mounted(), "模态出现时立即交还输入");
    win.set_suspended(false);
    win.set_show_third(true);
    rig.settle();
    rig.click(&win, (600., 100.));
    rig.settle();
    assert!(popup.get_requested());
    win.set_show_third(false);
    rig.settle();
    assert!(!win.get_mounted(), "销毁宿主字段时不应遗留阻挡窗口的浮层");
}
