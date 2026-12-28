//! 定价页“使用其他模型的价格”与“估算与指定”分组离屏测试（ui.md §4.5；U141-C）。
//! 只用虚构数据、英文 ASCII 词条、离屏软件渲染，不依赖本机字体。

use std::{cell::Cell, collections::BTreeMap, rc::Rc, sync::Mutex, time::Duration};

use slint::{
    ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel, SharedPixelBuffer,
    SharedString, VecModel,
    platform::{
        Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]
    import {
        PricingData,
        PricingFollowOption,
        PricingLoadState,
        PricingMappedItem,
        PricingModelDetail,
        PricingModelItem,
        PricingModelSource,
        PricingUnpricedItem,
        PricingView,
    } from "../ui/views/pricing.slint";
    import { Theme, ThemeMode } from "../ui/theme.slint";
    import { FocusPolicy } from "../ui/widgets/focus_policy.slint";
    import { SelectPopupData, SelectPopupHost } from "../ui/widgets/select.slint";
    import { NumMetricsProbe } from "../ui/widgets/num_text.slint";
    export {
        FocusPolicy,
        SelectPopupData,
        PricingData,
        PricingFollowOption,
        PricingLoadState,
        PricingMappedItem,
        PricingModelDetail,
        PricingModelItem,
        PricingModelSource,
        PricingUnpricedItem,
        Theme,
        ThemeMode,
    }
    export component FollowProbe inherits Window {
        width: 1085px;
        height: 732px;
        background: Theme.bg;
        forward-focus: keys;
        private property <int> seq: FocusPolicy.release_seq;
        changed seq => { keys.focus(); }

        NumMetricsProbe { }
        SelectPopupHost { width: root.width; height: root.height; }
        keys := FocusScope {
            width: 100%;
            height: 100%;
            capture-key-pressed(e) => {
                return FocusPolicy.blocks_key(e.text) ? accept : reject;
            }
            key-pressed(e) => {
                if e.text == Key.Escape {
                    return PricingData.handle_escape() ? accept : reject;
                }
                return reject;
            }
            PricingView { width: 100%; height: 100%; }
        }
    }
}

const WIN_W: u32 = 1085;
const WIN_H: u32 = 732;
const INK_THRESHOLD: u8 = 90;
const BLANK: &str = " ";

static TEST_LOCK: Mutex<()> = Mutex::new(());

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

struct ResetI18n;

impl Drop for ResetI18n {
    fn drop(&mut self) {
        app::i18n::apply(None);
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

#[derive(Clone, Copy, Debug)]
struct InkBox {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl InkBox {
    fn center(&self) -> (f32, f32) {
        (
            (self.x0 + self.x1) as f32 / 2.0,
            (self.y0 + self.y1) as f32 / 2.0,
        )
    }
}

fn install_platform() {
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
    TIME_MS.with(|t| t.set(100));
}

fn advance(ms: u64) {
    let end = TIME_MS.with(Cell::get) + ms;
    while TIME_MS.with(Cell::get) < end {
        let next = (TIME_MS.with(Cell::get) + 8).min(end);
        TIME_MS.with(|t| t.set(next));
        slint::platform::update_timers_and_animations();
    }
    slint::platform::update_timers_and_animations();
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

fn move_to(probe: &FollowProbe, x: f32, y: f32) {
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    slint::platform::update_timers_and_animations();
}

fn click_at(probe: &FollowProbe, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    probe
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    probe.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    probe.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
    slint::platform::update_timers_and_animations();
}

fn press_key(probe: &FollowProbe, key: Key) {
    let text: SharedString = key.into();
    probe
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    probe
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
    slint::platform::update_timers_and_animations();
}

fn px_diff(a: Rgb8Pixel, b: Rgb8Pixel) -> u8 {
    a.r.abs_diff(b.r)
        .max(a.g.abs_diff(b.g))
        .max(a.b.abs_diff(b.b))
}

fn color_dist(a: Rgb8Pixel, b: Rgb8Pixel) -> u32 {
    u32::from(a.r.abs_diff(b.r)) + u32::from(a.g.abs_diff(b.g)) + u32::from(a.b.abs_diff(b.b))
}

fn rgb_of(c: slint::Color) -> Rgb8Pixel {
    Rgb8Pixel {
        r: c.red(),
        g: c.green(),
        b: c.blue(),
    }
}

fn diff_box_in_range(
    a: &Frame,
    b: &Frame,
    x_min: usize,
    y_min: usize,
    x_max: usize,
    y_max: usize,
    threshold: u8,
) -> Option<InkBox> {
    assert_eq!(a.size, b.size, "两帧尺寸应相同");
    let x_hi = x_max.min(a.size.width as usize);
    let y_hi = y_max.min(a.size.height as usize);
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0, 0);
    for y in y_min..y_hi {
        for x in x_min..x_hi {
            if px_diff(a.at(x, y), b.at(x, y)) >= threshold {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x <= max_x && min_y <= max_y).then_some(InkBox {
        x0: min_x,
        y0: min_y,
        x1: max_x,
        y1: max_y,
    })
}

/// 所有按钮词条保持短 ASCII，使按钮宽度固定在 64px min-width，
/// 替换为单空格对比时不会引起相邻按钮位移。
fn apply_ascii_labels(overrides: &[(&str, &str)]) {
    let mut map = BTreeMap::from([
        ("价格表".to_owned(), "LIST".to_owned()),
        ("未定价".to_owned(), "UNP".to_owned()),
        ("估算与指定".to_owned(), "MAPPED".to_owned()),
        ("估算 · 使用 {}".to_owned(), "EST {}".to_owned()),
        ("指定 · 使用 {}".to_owned(), "FOL {}".to_owned()),
        ("目标不存在".to_owned(), "MISSING".to_owned()),
        ("使用其他模型的价格".to_owned(), "Use".to_owned()),
        ("为 {} 选择价格来源".to_owned(), "FOR {}".to_owned()),
        ("正在使用 {} 的价格".to_owned(), "FOLLOW {}".to_owned()),
        ("估算：使用 {} 的价格".to_owned(), "ESTIMATE {}".to_owned()),
        ("更改".to_owned(), "Chg".to_owned()),
        ("取消指定".to_owned(), "Rm".to_owned()),
        ("指定".to_owned(), "FOL".to_owned()),
        ("估算".to_owned(), "EST".to_owned()),
        ("确定".to_owned(), "OK".to_owned()),
        ("取消".to_owned(), "No".to_owned()),
        ("保存中".to_owned(), "Wait".to_owned()),
        ("没有匹配的模型".to_owned(), "EMPTY".to_owned()),
        ("添加价格".to_owned(), "Add".to_owned()),
        ("编辑价格".to_owned(), "EDIT".to_owned()),
        ("编辑".to_owned(), "Ed".to_owned()),
        ("新建".to_owned(), "New".to_owned()),
        ("恢复内置".to_owned(), "Rst".to_owned()),
        ("删除".to_owned(), "Del".to_owned()),
        ("搜索模型".to_owned(), "Search".to_owned()),
        ("立即获取".to_owned(), "Fetch".to_owned()),
        ("展开日志".to_owned(), "Log".to_owned()),
        ("模型".to_owned(), "MODEL".to_owned()),
        ("请求数".to_owned(), "REQS".to_owned()),
        ("未计价请求数".to_owned(), "REQS".to_owned()),
        ("所用模型".to_owned(), "TARGET".to_owned()),
        ("服务商".to_owned(), "PROV".to_owned()),
        ("计档量口径".to_owned(), "BASIS".to_owned()),
        ("币种".to_owned(), "CURR".to_owned()),
        ("核对日期".to_owned(), "DATE".to_owned()),
        ("匹配规则".to_owned(), "RULE".to_owned()),
        ("来源".to_owned(), "SRC".to_owned()),
    ]);
    for &(k, v) in overrides {
        map.insert(k.to_owned(), v.to_owned());
    }
    app::i18n::apply(Some(map));
}

fn diff_label(
    key: &str,
    shown: &str,
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
) -> Option<InkBox> {
    apply_ascii_labels(&[(key, BLANK)]);
    let base = draw();
    apply_ascii_labels(&[(key, shown)]);
    let with_text = draw();
    apply_ascii_labels(&[]);
    diff_box_in_range(&base, &with_text, x0, y0, x1, y1, INK_THRESHOLD)
}

fn new_probe() -> FollowProbe {
    install_platform();
    let probe = FollowProbe::new().expect("创建 FollowProbe 失败");
    probe
        .global::<SelectPopupData>()
        .on_option_key(|rows| app::bridge::main_window::select_option_key(&rows));
    let theme = probe.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    let data = probe.global::<PricingData>();
    data.set_load_state(PricingLoadState::Ready);
    WINDOW.with(|adapter| adapter.set_size(PhysicalSize::new(WIN_W, WIN_H)));
    probe.show().expect("显示窗口失败");
    probe
        .window()
        .dispatch_event(WindowEvent::WindowActiveChanged(true));
    draw();
    probe
}

fn base_detail() -> PricingModelDetail {
    PricingModelDetail {
        provenance: "official".into(),
        name: "example-pro".into(),
        provider: "example".into(),
        source: PricingModelSource::Builtin,
        currency: "USD".into(),
        basis_label: "prompt".into(),
        matches_text: "example-pro".into(),
        source_url: "https://example.com/pricing".into(),
        checked: "2026-12-01".into(),
        can_restore_builtin: false,
        can_delete_custom: false,
        groups: ModelRc::default(),
    }
}

fn find_first_hover_y(probe: &FollowProbe, hover_surface: Rgb8Pixel, start_y: usize) -> usize {
    for y in (start_y..260).step_by(2) {
        move_to(probe, 130.0, y as f32);
        let frame = draw();
        if color_dist(frame.at(245, y), hover_surface) <= 6 {
            return y;
        }
    }
    panic!("未找到左栏模型行悬停区域");
}

#[test]
fn mapped_group_hidden_when_empty_and_shown_when_nonempty() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let theme = probe.global::<Theme>();
    let hover_surface = rgb_of(theme.get_hover_surface());
    let low_text = rgb_of(theme.get_low_text());
    let text_dim = rgb_of(theme.get_text_dim());
    let data = probe.global::<PricingData>();

    let mapped_clicks = Rc::new(Cell::new(0usize));
    let last_mapped = Rc::new(Cell::new(-1i32));
    {
        let clicks = Rc::clone(&mapped_clicks);
        let last = Rc::clone(&last_mapped);
        data.on_select_mapped(move |idx| {
            clicks.set(clicks.get() + 1);
            last.set(idx);
        });
    }

    let make_models = |follow_target: &str, follow_missing: bool| {
        ModelRc::new(VecModel::from(vec![
            PricingModelItem {
                id: "priced-a".into(),
                name: "priced-a".into(),
                provider: "example".into(),
                provenance: "official".into(),
                follow_target: follow_target.into(),
                follow_missing,
                ..Default::default()
            },
            PricingModelItem {
                id: "priced-b".into(),
                name: "priced-b".into(),
                provider: "example".into(),
                provenance: "official".into(),
                ..Default::default()
            },
        ]))
    };

    data.set_unpriced_models(ModelRc::default());
    data.set_mapped_models(ModelRc::default());
    data.set_models(make_models("", false));
    let empty_first_y = find_first_hover_y(&probe, hover_surface, 60);

    // 填入一条估算条目：左栏顶部新增分组头 + 行 + 分隔线，原有行被下推
    data.set_mapped_models(ModelRc::new(VecModel::from(vec![PricingMappedItem {
        model: "alias-est".into(),
        requests_text: "12".into(),
        target: "priced-a".into(),
        following: false,
        missing: false,
        selected: false,
    }])));
    move_to(&probe, 600.0, 200.0);
    let mapped_row_y = find_first_hover_y(&probe, hover_surface, 60);
    let priced_after_mapped_y = find_first_hover_y(&probe, hover_surface, mapped_row_y + 42);
    assert!(
        priced_after_mapped_y >= empty_first_y + 42,
        "估算与指定分组出现时，已定价列表首行应至少下移一行高度: empty={empty_first_y}, with_mapped={priced_after_mapped_y}"
    );

    click_at(&probe, 130.0, (mapped_row_y + 20) as f32);
    assert_eq!(mapped_clicks.get(), 1);
    assert_eq!(last_mapped.get(), 0);

    // 目标不存在时第二行应显示警示色文字（比普通 text_dim 更接近 low_text）
    data.set_mapped_models(ModelRc::new(VecModel::from(vec![PricingMappedItem {
        model: "alias-fol".into(),
        requests_text: "4".into(),
        target: "gone-model".into(),
        following: true,
        missing: false,
        selected: false,
    }])));
    move_to(&probe, 600.0, 200.0);
    let normal_frame = draw();
    data.set_mapped_models(ModelRc::new(VecModel::from(vec![PricingMappedItem {
        model: "alias-fol".into(),
        requests_text: "4".into(),
        target: "gone-model".into(),
        following: true,
        missing: true,
        selected: false,
    }])));
    let missing_frame = draw();
    let has_warning_ink = (mapped_row_y..mapped_row_y + 42).any(|y| {
        (0..220).any(|x| {
            let p = missing_frame.at(x, y);
            px_diff(p, normal_frame.at(x, y)) >= 20
                && color_dist(p, low_text) < color_dist(p, text_dim)
        })
    });
    assert!(has_warning_ink, "目标不存在时第二行应使用警示色");

    // 清空后分组整组不占高度，已定价首行回到原位置
    data.set_mapped_models(ModelRc::default());
    move_to(&probe, 600.0, 200.0);
    let restored_y = find_first_hover_y(&probe, hover_surface, 60);
    assert_eq!(
        restored_y, empty_first_y,
        "mapped_models 为空时分组不应占用高度"
    );

    // 已定价条目自身被指定跟随时仍在原位置，且第二行文案变化
    let before_follow = draw();
    data.set_models(make_models("priced-b", false));
    let after_follow = draw();
    let priced_still_y = find_first_hover_y(&probe, hover_surface, 60);
    assert_eq!(
        priced_still_y, empty_first_y,
        "已定价条目指定跟随后应保留在原位置"
    );
    assert!(
        diff_box_in_range(
            &before_follow,
            &after_follow,
            0,
            empty_first_y,
            240,
            empty_first_y + 42,
            INK_THRESHOLD
        )
        .is_some(),
        "已定价条目指定跟随后第二行文字应更新"
    );
}

#[test]
fn entry_and_remove_across_selection_kinds() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let data = probe.global::<PricingData>();
    let starts = Rc::new(Cell::new(0usize));
    let removes = Rc::new(Cell::new(0usize));
    {
        let starts = Rc::clone(&starts);
        data.on_follow_start(move || starts.set(starts.get() + 1));
    }
    {
        let removes = Rc::clone(&removes);
        data.on_follow_remove(move || removes.set(removes.get() + 1));
    }

    type SelectionCase = (&'static str, fn(&PricingData<'_>));
    let cases: [SelectionCase; 3] = [
        ("unpriced", |d| {
            d.set_has_selected_unpriced(true);
            d.set_has_selected_mapped(false);
            d.set_has_selected_model(false);
            d.set_selected_unpriced_model("unp-model".into());
            d.set_selected_unpriced_requests("9".into());
        }),
        ("mapped", |d| {
            d.set_has_selected_unpriced(false);
            d.set_has_selected_mapped(true);
            d.set_has_selected_model(false);
            d.set_selected_mapped(PricingMappedItem {
                model: "est-model".into(),
                requests_text: "7".into(),
                target: "priced-a".into(),
                following: false,
                missing: false,
                selected: true,
            });
        }),
        ("priced", |d| {
            d.set_has_selected_unpriced(false);
            d.set_has_selected_mapped(false);
            d.set_has_selected_model(true);
            d.set_detail(base_detail());
        }),
    ];

    for (kind, select_fn) in cases {
        data.set_editing(false);
        data.set_follow_open(false);
        data.set_selected_follow_target("".into());
        data.set_selected_follow_missing(false);
        select_fn(&data);

        let entry = diff_label("使用其他模型的价格", "Use", 260, 0, WIN_W as usize, 52)
            .unwrap_or_else(|| panic!("{kind} 未指定时顶栏应显示“使用其他模型的价格”按钮"));
        assert!(
            diff_label("取消指定", "Rm", 260, 52, WIN_W as usize, 120).is_none(),
            "{kind} 未指定时不应显示“取消指定”"
        );
        if kind == "mapped" {
            assert!(
                diff_label(
                    "估算：使用 {} 的价格",
                    "EST {}",
                    260,
                    52,
                    WIN_W as usize,
                    120
                )
                .is_some(),
                "估算模型应显示“估算：使用 <目标> 的价格”"
            );
        }

        let before_start = starts.get();
        let (ex, ey) = entry.center();
        click_at(&probe, ex, ey);
        assert_eq!(
            starts.get(),
            before_start + 1,
            "{kind} 点击入口应触发 follow_start"
        );

        // 指定目标后：顶栏不再显示“使用其他模型的价格”，改显示状态条 + 更改 + 取消指定
        data.set_selected_follow_target("target-pro".into());
        assert!(
            diff_label("使用其他模型的价格", "Use", 260, 0, WIN_W as usize, 52).is_none(),
            "{kind} 已指定时顶栏不应再显示“使用其他模型的价格”"
        );
        assert!(
            diff_label("正在使用 {} 的价格", "FOL {}", 260, 52, WIN_W as usize, 120).is_some(),
            "{kind} 已指定时应显示“正在使用 <目标> 的价格”"
        );
        let chg = diff_label("更改", "Chg", 260, 52, WIN_W as usize, 120)
            .unwrap_or_else(|| panic!("{kind} 已指定时应显示“更改”按钮"));
        let rm = diff_label("取消指定", "Rm", 260, 52, WIN_W as usize, 120)
            .unwrap_or_else(|| panic!("{kind} 已指定时应显示“取消指定”按钮"));

        let before_chg = starts.get();
        let (cx, cy) = chg.center();
        click_at(&probe, cx, cy);
        assert_eq!(
            starts.get(),
            before_chg + 1,
            "{kind} 点击“更改”应触发 follow_start"
        );

        let before_rm = removes.get();
        let (rx, ry) = rm.center();
        click_at(&probe, rx, ry);
        assert_eq!(
            removes.get(),
            before_rm + 1,
            "{kind} 点击“取消指定”应触发 follow_remove"
        );
    }

    // 编辑表单打开时不显示该入口
    data.set_editing(true);
    assert!(
        diff_label(
            "使用其他模型的价格",
            "Use",
            260,
            0,
            WIN_W as usize,
            WIN_H as usize
        )
        .is_none(),
        "编辑表单打开时不应显示“使用其他模型的价格”"
    );
    assert!(
        diff_label("取消指定", "Rm", 260, 0, WIN_W as usize, WIN_H as usize).is_none(),
        "编辑表单打开时不应显示“取消指定”"
    );
}

#[test]
fn follow_picker_callbacks_and_escape() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let data = probe.global::<PricingData>();
    data.set_has_selected_model(true);
    data.set_detail(base_detail());

    let selects = Rc::new(Cell::new(0usize));
    let last_select = Rc::new(Cell::new(-1i32));
    let moves = Rc::new(Cell::new(0usize));
    let last_move = Rc::new(Cell::new(0i32));
    let confirms = Rc::new(Cell::new(0usize));
    let cancels = Rc::new(Cell::new(0usize));
    let edit_cancels = Rc::new(Cell::new(0usize));

    {
        let selects = Rc::clone(&selects);
        let last_select = Rc::clone(&last_select);
        data.on_follow_select(move |idx| {
            selects.set(selects.get() + 1);
            last_select.set(idx);
        });
    }
    {
        let moves = Rc::clone(&moves);
        let last_move = Rc::clone(&last_move);
        data.on_follow_move(move |delta| {
            moves.set(moves.get() + 1);
            last_move.set(delta);
        });
    }
    {
        let confirms = Rc::clone(&confirms);
        data.on_follow_confirm(move || confirms.set(confirms.get() + 1));
    }
    {
        let cancels = Rc::clone(&cancels);
        data.on_follow_cancel(move || cancels.set(cancels.get() + 1));
    }
    {
        let edit_cancels = Rc::clone(&edit_cancels);
        data.on_cancel_edit(move || edit_cancels.set(edit_cancels.get() + 1));
    }

    let make_opts = |opt1_id: &str| {
        ModelRc::new(VecModel::from(vec![
            PricingFollowOption {
                id: "opt-0".into(),
                provider: "example".into(),
                price_text: "$1 / $2".into(),
                selected: true,
            },
            PricingFollowOption {
                id: opt1_id.into(),
                provider: "example".into(),
                price_text: "$3 / $6".into(),
                selected: false,
            },
        ]))
    };

    let closed_frame = draw();
    data.set_follow_options(make_opts("opt-1"));
    data.set_follow_can_save(false);
    data.set_follow_saving(false);
    data.set_follow_open(true);
    let open_frame = draw();

    // 选择器只在右栏展开，不遮住左栏
    assert!(
        diff_box_in_range(&closed_frame, &open_frame, 0, 0, 260, WIN_H as usize, 4).is_none(),
        "选择器不应遮住左栏"
    );

    // 未选中（follow_can_save = false）时“确定”不可用，Enter 不提交
    let ok_box = diff_label("确定", "OK", 260, 100, WIN_W as usize, WIN_H as usize)
        .expect("选择器中应显示“确定”按钮");
    let cancel_box = diff_label("取消", "No", 260, 100, WIN_W as usize, WIN_H as usize)
        .expect("选择器中应显示“取消”按钮");

    let (ok_x, ok_y) = ok_box.center();
    click_at(&probe, ok_x, ok_y);
    press_key(&probe, Key::Return);
    assert_eq!(
        confirms.get(),
        0,
        "follow_can_save=false 时不应触发确定回调"
    );

    // 点击第二项触发 follow_select(1)
    data.set_follow_options(make_opts(BLANK));
    let opt_blank = draw();
    data.set_follow_options(make_opts("opt-1"));
    let opt_shown = draw();
    let opt1_box = diff_box_in_range(
        &opt_blank,
        &opt_shown,
        260,
        100,
        WIN_W as usize,
        WIN_H as usize,
        INK_THRESHOLD,
    )
    .expect("应检测到第二个选项文字");
    let (ox, oy) = opt1_box.center();
    click_at(&probe, ox, oy);
    assert_eq!(selects.get(), 1);
    assert_eq!(last_select.get(), 1);

    // 启用后点击“确定”和 Enter 均可提交；上下键移动选中
    data.set_follow_can_save(true);
    draw();
    click_at(&probe, ok_x, ok_y);
    assert_eq!(confirms.get(), 1);

    press_key(&probe, Key::DownArrow);
    assert_eq!(moves.get(), 1);
    assert_eq!(last_move.get(), 1);
    press_key(&probe, Key::UpArrow);
    assert_eq!(moves.get(), 2);
    assert_eq!(last_move.get(), -1);

    press_key(&probe, Key::Return);
    assert_eq!(confirms.get(), 2);

    // 点击“取消”和 Esc 触发 follow_cancel
    let (cx, cy) = cancel_box.center();
    click_at(&probe, cx, cy);
    assert_eq!(cancels.get(), 1);

    press_key(&probe, Key::Escape);
    assert_eq!(cancels.get(), 2);

    // handle_escape：选择器打开时先关闭选择器，不影响编辑表单草稿
    data.set_editing(true);
    assert!(data.invoke_handle_escape());
    assert_eq!(cancels.get(), 3);
    assert_eq!(edit_cancels.get(), 0);

    data.set_follow_open(false);
    advance(200);
    assert!(data.invoke_handle_escape());
    assert_eq!(edit_cancels.get(), 1);

    data.set_editing(false);
    assert!(!data.invoke_handle_escape());
}

#[test]
fn follow_picker_saving_blocks_repeat_submit() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let data = probe.global::<PricingData>();
    data.set_has_selected_model(true);
    data.set_detail(base_detail());

    let confirms = Rc::new(Cell::new(0usize));
    let cancels = Rc::new(Cell::new(0usize));
    let selects = Rc::new(Cell::new(0usize));
    let moves = Rc::new(Cell::new(0usize));
    {
        let confirms = Rc::clone(&confirms);
        data.on_follow_confirm(move || confirms.set(confirms.get() + 1));
    }
    {
        let cancels = Rc::clone(&cancels);
        data.on_follow_cancel(move || cancels.set(cancels.get() + 1));
    }
    {
        let selects = Rc::clone(&selects);
        data.on_follow_select(move |_| selects.set(selects.get() + 1));
    }
    {
        let moves = Rc::clone(&moves);
        data.on_follow_move(move |_| moves.set(moves.get() + 1));
    }

    let make_opt = |id: &str| {
        ModelRc::new(VecModel::from(vec![PricingFollowOption {
            id: id.into(),
            provider: "example".into(),
            price_text: "$1 / $2".into(),
            selected: true,
        }]))
    };

    data.set_follow_options(make_opt("opt-0"));
    data.set_follow_can_save(true);
    data.set_follow_saving(false);
    data.set_follow_open(true);
    draw();

    let ok_box = diff_label("确定", "OK", 260, 100, WIN_W as usize, WIN_H as usize)
        .expect("应找到“确定”按钮");
    let cancel_box = diff_label("取消", "No", 260, 100, WIN_W as usize, WIN_H as usize)
        .expect("应找到“取消”按钮");
    data.set_follow_options(make_opt(BLANK));
    let opt_blank = draw();
    data.set_follow_options(make_opt("opt-0"));
    let opt_shown = draw();
    let opt_box = diff_box_in_range(
        &opt_blank,
        &opt_shown,
        260,
        100,
        WIN_W as usize,
        WIN_H as usize,
        INK_THRESHOLD,
    )
    .expect("应找到选项行");

    // 进入保存中：显示“保存中”，按钮与列表点击及键盘提交全部禁用
    data.set_follow_saving(true);
    assert!(
        diff_label("保存中", "Wait", 260, 100, WIN_W as usize, WIN_H as usize).is_some(),
        "保存中应显示“保存中”"
    );

    let (ok_x, ok_y) = ok_box.center();
    let (cx, cy) = cancel_box.center();
    let (ox, oy) = opt_box.center();
    click_at(&probe, ok_x, ok_y);
    click_at(&probe, cx, cy);
    click_at(&probe, ox, oy);
    press_key(&probe, Key::Return);
    press_key(&probe, Key::DownArrow);
    press_key(&probe, Key::UpArrow);

    assert_eq!(confirms.get(), 0, "保存中不应重复触发确定回调");
    assert_eq!(cancels.get(), 0, "保存中不应触发取消按钮回调");
    assert_eq!(selects.get(), 0, "保存中不应触发选择回调");
    assert_eq!(moves.get(), 0, "保存中不应触发键盘移动回调");
}

#[test]
fn follow_picker_empty_and_error_states() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let data = probe.global::<PricingData>();
    data.set_has_selected_model(true);
    data.set_detail(base_detail());
    data.set_follow_options(ModelRc::default());
    data.set_follow_can_save(false);
    data.set_follow_saving(false);
    data.set_follow_error("".into());
    data.set_follow_open(true);
    draw();

    assert!(
        diff_label(
            "没有匹配的模型",
            "EMPTY",
            260,
            100,
            WIN_W as usize,
            WIN_H as usize
        )
        .is_some(),
        "搜索无结果时应显示“没有匹配的模型”"
    );

    // 失败时在选择器内显示错误并保留已有选择
    data.set_follow_options(ModelRc::new(VecModel::from(vec![PricingFollowOption {
        id: "kept-target".into(),
        provider: "example".into(),
        price_text: "$2 / $8".into(),
        selected: true,
    }])));
    let no_err = draw();
    data.set_follow_error("SAVE-FAILED".into());
    let with_err = draw();
    assert!(
        diff_box_in_range(
            &no_err,
            &with_err,
            260,
            110,
            WIN_W as usize,
            180,
            INK_THRESHOLD
        )
        .is_some(),
        "失败时应在选择器内显示错误文字"
    );
    assert!(
        diff_label(
            "没有匹配的模型",
            "EMPTY",
            260,
            100,
            WIN_W as usize,
            WIN_H as usize
        )
        .is_none(),
        "有选项时不应显示空结果提示"
    );
}

#[test]
fn follow_picker_shows_source_model_and_excludes_editor() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let data = probe.global::<PricingData>();
    data.set_has_selected_model(true);
    data.set_detail(base_detail());
    data.set_follow_source("src-alpha".into());
    data.set_follow_options(ModelRc::new(VecModel::from(vec![PricingFollowOption {
        id: "opt-0".into(),
        provider: "example".into(),
        price_text: "$1 / $2".into(),
        selected: true,
    }])));
    data.set_follow_can_save(true);
    data.set_follow_saving(false);
    data.set_editing(false);
    data.set_follow_open(true);
    draw();

    // 标题显示源模型提示及模型名称
    assert!(
        diff_label("为 {} 选择价格来源", "FOR {}", 260, 0, WIN_W as usize, 80).is_some(),
        "选择器标题应显示源模型提示"
    );
    data.set_follow_source(BLANK.into());
    let src_blank = draw();
    data.set_follow_source("src-alpha".into());
    let src_shown = draw();
    assert!(
        diff_box_in_range(
            &src_blank,
            &src_shown,
            260,
            0,
            WIN_W as usize,
            80,
            INK_THRESHOLD
        )
        .is_some(),
        "选择器标题应包含源模型名称"
    );
    assert!(
        diff_label("编辑价格", "EDIT", 260, 0, WIN_W as usize, 80).is_none(),
        "选择器打开时不应显示编辑表单"
    );

    // 选择器与编辑表单同时置真时界面互斥：显示编辑表单，不显示选择器
    data.set_editing(true);
    draw();
    assert!(
        diff_label("编辑价格", "EDIT", 260, 0, WIN_W as usize, 80).is_some(),
        "编辑态下应显示编辑表单"
    );
    assert!(
        diff_label("为 {} 选择价格来源", "FOR {}", 260, 0, WIN_W as usize, 80).is_none(),
        "编辑态下不应同时显示选择器标题"
    );
    assert!(
        diff_label("确定", "OK", 260, 100, WIN_W as usize, WIN_H as usize).is_none(),
        "编辑态下不应同时显示选择器按钮"
    );

    data.set_follow_open(false);
    draw();
    assert!(
        diff_label("编辑价格", "EDIT", 260, 0, WIN_W as usize, 80).is_some(),
        "关闭选择器后编辑表单仍应显示"
    );
}

fn find_hover_y_in(
    probe: &FollowProbe,
    hover_surface: Rgb8Pixel,
    start_y: usize,
    end_y: usize,
) -> usize {
    for y in (start_y..end_y).step_by(2) {
        move_to(probe, 130.0, y as f32);
        let frame = draw();
        if color_dist(frame.at(245, y), hover_surface) <= 6 {
            return y;
        }
    }
    panic!("未在 {start_y}..{end_y} 找到左栏模型行悬停区域");
}

#[test]
fn follow_saving_blocks_left_column_and_detail_actions() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let theme = probe.global::<Theme>();
    let hover_surface = rgb_of(theme.get_hover_surface());
    let data = probe.global::<PricingData>();

    let unp_clicks = Rc::new(Cell::new(0usize));
    let mapped_clicks = Rc::new(Cell::new(0usize));
    let model_clicks = Rc::new(Cell::new(0usize));
    let searches = Rc::new(Cell::new(0usize));
    let news = Rc::new(Cell::new(0usize));
    let edits = Rc::new(Cell::new(0usize));
    let deletes = Rc::new(Cell::new(0usize));
    let restores = Rc::new(Cell::new(0usize));
    {
        let c = Rc::clone(&unp_clicks);
        data.on_select_unpriced(move |_| c.set(c.get() + 1));
    }
    {
        let c = Rc::clone(&mapped_clicks);
        data.on_select_mapped(move |_| c.set(c.get() + 1));
    }
    {
        let c = Rc::clone(&model_clicks);
        data.on_select_model(move |_| c.set(c.get() + 1));
    }
    {
        let c = Rc::clone(&searches);
        data.on_search_changed(move |_| c.set(c.get() + 1));
    }
    {
        let c = Rc::clone(&news);
        data.on_start_new_model(move || c.set(c.get() + 1));
    }
    {
        let c = Rc::clone(&edits);
        data.on_start_edit_selected(move || c.set(c.get() + 1));
    }
    {
        let c = Rc::clone(&deletes);
        data.on_delete_custom(move || c.set(c.get() + 1));
    }
    {
        let c = Rc::clone(&restores);
        data.on_restore_builtin(move || c.set(c.get() + 1));
    }

    data.set_unpriced_models(ModelRc::new(VecModel::from(vec![PricingUnpricedItem {
        model: "unp-a".into(),
        requests_text: "3".into(),
        selected: false,
    }])));
    data.set_mapped_models(ModelRc::new(VecModel::from(vec![PricingMappedItem {
        model: "map-a".into(),
        requests_text: "2".into(),
        target: "mod-a".into(),
        following: true,
        missing: false,
        selected: false,
    }])));
    data.set_models(ModelRc::new(VecModel::from(vec![PricingModelItem {
        id: "mod-a".into(),
        name: "mod-a".into(),
        provider: "example".into(),
        provenance: "official".into(),
        ..Default::default()
    }])));
    data.set_has_selected_model(true);
    let mut detail = base_detail();
    detail.can_restore_builtin = true;
    detail.can_delete_custom = true;
    data.set_detail(detail);
    data.set_editing(false);
    data.set_follow_open(false);
    data.set_follow_saving(false);

    let unp_y = find_hover_y_in(&probe, hover_surface, 60, 160);
    let map_y = find_hover_y_in(&probe, hover_surface, unp_y + 42, 260);
    let mod_y = find_hover_y_in(&probe, hover_surface, map_y + 42, 340);

    let new_box = diff_label("新建", "New", 0, 0, 260, 52).expect("应找到“新建”按钮");
    let edit_box = diff_label("编辑", "Ed", 260, 0, WIN_W as usize, 52).expect("应找到“编辑”按钮");
    let del_box = diff_label("删除", "Del", 260, 0, WIN_W as usize, 52).expect("应找到“删除”按钮");
    let rst_box =
        diff_label("恢复内置", "Rst", 260, 0, WIN_W as usize, 52).expect("应找到“恢复内置”按钮");
    let search_x = (12 + new_box.x0.saturating_sub(8)) as f32 / 2.0;

    let type_search = || {
        click_at(&probe, search_x, 26.0);
        let ch: SharedString = "a".into();
        probe
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: ch.clone() });
        probe
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: ch });
        slint::platform::update_timers_and_animations();
    };

    // 保存期间所有入口均不可操作
    data.set_follow_saving(true);
    draw();
    click_at(&probe, 130.0, (unp_y + 20) as f32);
    click_at(&probe, 130.0, (map_y + 20) as f32);
    click_at(&probe, 130.0, (mod_y + 20) as f32);
    type_search();
    let (nx, ny) = new_box.center();
    let (ex, ey) = edit_box.center();
    let (dx, dy) = del_box.center();
    let (rx, ry) = rst_box.center();
    click_at(&probe, nx, ny);
    click_at(&probe, ex, ey);
    click_at(&probe, dx, dy);
    click_at(&probe, rx, ry);

    assert_eq!(unp_clicks.get(), 0, "保存中点击未定价行不应触发回调");
    assert_eq!(mapped_clicks.get(), 0, "保存中点击估算与指定行不应触发回调");
    assert_eq!(model_clicks.get(), 0, "保存中点击已定价行不应触发回调");
    assert_eq!(searches.get(), 0, "保存中输入搜索框不应触发回调");
    assert_eq!(news.get(), 0, "保存中点击新建不应触发回调");
    assert_eq!(edits.get(), 0, "保存中点击编辑不应触发回调");
    assert_eq!(deletes.get(), 0, "保存中点击删除不应触发回调");
    assert_eq!(restores.get(), 0, "保存中点击恢复内置不应触发回调");

    // 对照：解除保存中后同一组坐标均可正常触发回调
    data.set_follow_saving(false);
    draw();
    click_at(&probe, 130.0, (unp_y + 20) as f32);
    click_at(&probe, 130.0, (map_y + 20) as f32);
    click_at(&probe, 130.0, (mod_y + 20) as f32);
    type_search();
    click_at(&probe, nx, ny);
    click_at(&probe, ex, ey);
    click_at(&probe, dx, dy);
    click_at(&probe, rx, ry);

    assert_eq!(unp_clicks.get(), 1);
    assert_eq!(mapped_clicks.get(), 1);
    assert_eq!(model_clicks.get(), 1);
    assert_eq!(searches.get(), 1);
    assert_eq!(news.get(), 1);
    assert_eq!(edits.get(), 1);
    assert_eq!(deletes.get(), 1);
    assert_eq!(restores.get(), 1);
}

#[test]
fn follow_picker_scrolls_selected_index_into_view() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);

    let probe = new_probe();
    let data = probe.global::<PricingData>();
    data.set_has_selected_model(true);
    data.set_detail(base_detail());

    let make_many = |selected: usize, blank_idx: Option<usize>| {
        ModelRc::new(VecModel::from(
            (0..30)
                .map(|i| PricingFollowOption {
                    id: if blank_idx == Some(i) {
                        BLANK.into()
                    } else {
                        format!("opt-{i:02}").into()
                    },
                    provider: "example".into(),
                    price_text: "$1 / $2".into(),
                    selected: i == selected,
                })
                .collect::<Vec<_>>(),
        ))
    };

    let row_visible = |data: &PricingData<'_>, selected: usize, target: usize| -> bool {
        data.set_follow_options(make_many(selected, Some(target)));
        let without = draw();
        data.set_follow_options(make_many(selected, None));
        let with = draw();
        diff_box_in_range(
            &without,
            &with,
            260,
            117,
            WIN_W as usize,
            663,
            INK_THRESHOLD,
        )
        .is_some()
    };

    data.set_follow_source("src-alpha".into());
    data.set_follow_query("".into());
    data.set_follow_selected_index(0);
    data.set_follow_options(make_many(0, None));
    data.set_follow_can_save(true);
    data.set_follow_saving(false);
    data.set_follow_open(true);
    draw();

    assert!(row_visible(&data, 0, 0), "打开时首行应可见");
    assert!(
        !row_visible(&data, 0, 25),
        "打开时可视区外的第 25 行不应可见"
    );

    // 向下移出可视区：滚动到第 25 行刚好可见，首行滚出可视区
    data.set_follow_selected_index(25);
    draw();
    assert!(
        row_visible(&data, 25, 25),
        "选中第 25 行后该行应滚动进可视区"
    );
    assert!(!row_visible(&data, 25, 0), "滚动到底部后首行应不在可视区");

    // 向上移出可视区：滚动到第 2 行刚好可见，第 25 行滚出可视区
    data.set_follow_selected_index(2);
    draw();
    assert!(
        row_visible(&data, 2, 2),
        "向上选中第 2 行后该行应滚动进可视区"
    );
    assert!(!row_visible(&data, 2, 25), "向上滚动后第 25 行应不在可视区");

    // 搜索筛选后滚动位置回到选中行或顶部
    data.set_follow_selected_index(25);
    draw();
    assert!(!row_visible(&data, 25, 0));
    data.set_follow_selected_index(0);
    data.set_follow_query("opt".into());
    draw();
    assert!(row_visible(&data, 0, 0), "搜索筛选后应回到顶部并显示首行");
}

#[test]
fn editor_currency_select_remains_clickable_below_the_form_card() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);
    let probe = new_probe();
    let data = probe.global::<PricingData>();
    data.set_editing(true);
    data.set_currency_options(ModelRc::from(Rc::new(VecModel::from(
        (0..40)
            .map(|i| format!("unit-{i}").into())
            .collect::<Vec<_>>(),
    ))));
    data.set_edit_currency_index(0);
    data.set_edit_currency_text(BLANK.into());
    draw();
    let blank = draw();
    data.set_edit_currency_text("CURRENCY".into());
    let shown = draw();
    let (x, y) = diff_box_in_range(
        &blank,
        &shown,
        200,
        0,
        WIN_W as usize,
        WIN_H as usize,
        INK_THRESHOLD,
    )
    .expect("真实定价表单应有币种字段")
    .center();
    let picked = Rc::new(Cell::new(-1));
    let observe = picked.clone();
    data.on_edit_currency_changed(move |i| observe.set(i));
    click_at(&probe, x, y);
    advance(200);
    let popup = probe.global::<SelectPopupData>();
    assert!(popup.get_requested() && !popup.get_upwards());
    let row = probe.global::<Theme>().get_row_height_list();
    // 场景中下方空间更大。第六行在模型基本字段卡片之外，而非仅测试层级的数值。
    let y = popup.get_panel_y() + 5.5 * row;
    assert!(y < WIN_H as f32 && y < popup.get_panel_y() + popup.get_panel_height());
    click_at(&probe, x, y);
    advance(200);
    assert_eq!(picked.get(), 5);
    assert!(!popup.get_requested() && data.get_editing());
}

#[test]
fn editor_match_select_toggles_input_without_losing_custom_draft() {
    const AUTO: &str = "按品牌、系列、版本和规格自动识别";
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    apply_ascii_labels(&[]);
    let probe = new_probe();
    let data = probe.global::<PricingData>();
    data.set_editing(true);
    data.set_edit_matches("example-rule".into());
    let weak = probe.as_weak();
    data.on_edit_match_custom_changed(move |custom| {
        weak.unwrap()
            .global::<PricingData>()
            .set_edit_match_custom(custom);
    });
    let edits = Rc::new(Cell::new(0));
    let seen = edits.clone();
    data.on_edit_matches_changed(move |_| seen.set(seen.get() + 1));
    let (x, y) = diff_label("默认", "DEFAULT", 200, 0, WIN_W as usize, WIN_H as usize)
        .expect("编辑器初始显示默认匹配模式")
        .center();

    apply_ascii_labels(&[(AUTO, BLANK)]);
    let blank = draw();
    apply_ascii_labels(&[(AUTO, "AUTO MATCH")]);
    let shown = draw();
    let (input_x, input_y) = diff_box_in_range(
        &blank,
        &shown,
        x as usize + 30,
        y as usize - 18,
        WIN_W as usize,
        y as usize + 18,
        12,
    )
    .expect("同一行右侧禁用字段须显示自动识别说明")
    .center();
    let type_x = || {
        click_at(&probe, input_x, input_y);
        let key: SharedString = "x".into();
        probe
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.clone() });
        probe
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text: key });
        draw();
    };
    let choose = |index: i32| {
        click_at(&probe, x, y);
        advance(200);
        let popup = probe.global::<SelectPopupData>();
        assert!(popup.get_requested());
        assert_eq!(popup.get_index(), i32::from(data.get_edit_match_custom()));
        let row = probe.global::<Theme>().get_row_height_list();
        click_at(&probe, x, popup.get_panel_y() + (index as f32 + 0.5) * row);
        advance(200);
        assert!(!popup.get_requested());
        assert_eq!(data.get_edit_match_custom(), index == 1);
    };
    type_x();
    assert_eq!(edits.get(), 0);
    choose(1);
    assert_eq!(data.get_edit_matches(), "example-rule");
    type_x();
    assert_eq!(edits.get(), 1);
    let draft = data.get_edit_matches();
    assert_eq!(draft.len(), "example-rule".len() + 1);
    choose(0);
    type_x();
    assert_eq!(edits.get(), 1);
    choose(1);
    assert_eq!(data.get_edit_matches(), draft);
    type_x();
    assert_eq!(edits.get(), 2);
    assert_eq!(data.get_edit_matches().len(), draft.len() + 1);

    // 字段已经选过，切换消息目录时仍由调用方绑定翻译文本。
    assert!(
        diff_label(
            "自定义",
            "Custom",
            x as usize - 45,
            y as usize - 14,
            x as usize + 75,
            y as usize + 14
        )
        .is_some()
    );
    // 新建并不销毁右边的编辑器。模拟桥接写入新草稿，再从实际字段读回选项。
    let weak = probe.as_weak();
    data.on_start_new_model(move || {
        let window = weak.unwrap();
        let form = window.global::<PricingData>();
        form.set_edit_is_new(true);
        form.set_edit_match_custom(false);
        form.set_edit_matches("".into());
    });
    let (nx, ny) = diff_label("新建", "New", 0, 0, 260, 52).unwrap().center();
    click_at(&probe, nx, ny);
    advance(200);
    assert!(data.get_editing() && data.get_edit_is_new() && !data.get_edit_match_custom());
    assert!(
        diff_label(
            "默认",
            "Default",
            x as usize - 45,
            y as usize - 14,
            x as usize + 75,
            y as usize + 14
        )
        .is_some()
    );
    click_at(&probe, x, y);
    advance(200);
    assert_eq!(probe.global::<SelectPopupData>().get_index(), 0);
}
