//! 账户分段“订阅额度插件”小节与共用 PluginList 的离屏测试（ui.md §4.6、D222）。
//! 使用模拟时钟推进，不进行真实等待；测试数据全部为虚构。

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel,
    platform::{
        Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]
    import { Theme, ThemeMode } from "../ui/theme.slint";
    import {
        PluginsData, PluginRow, PluginGroup, PluginOrigin, PluginRootRow, PluginList, PluginsSection
    } from "../ui/views/settings/plugins.slint";
    import {
        AccountsData, AccountsSection, AccountsLoadState, AccountsStep, AccountPluginChoice, AccountRow
    } from "../ui/views/settings/accounts.slint";

    export {
        Theme, ThemeMode, PluginsData, PluginRow, PluginGroup, PluginOrigin, PluginRootRow,
        AccountsData, AccountsLoadState, AccountsStep, AccountPluginChoice, AccountRow
    }

    // 两份 PluginList 位于固定位置，直接验证行模型绑定、展开、开关、特别提示与拖动。
    export component ListsProbe inherits Window {
        in property <bool> quota_tags: false;
        in property <length> frame_width: 900px;
        in property <length> frame_height: 900px;
        out property <length> plugin_list_height: i-plugin-list.height;
        out property <length> quota_list_height: i-quota-list.height;

        width: root.frame_width;
        height: root.frame_height;
        background: Theme.bg;

        i-plugin-list := PluginList {
            x: 0px;
            y: 0px;
            width: root.frame_width;
            height: self.preferred-height;
            rows: PluginsData.rows;
            visible_top: 0px;
            visible_bottom: root.frame_height;
            list_id: 0;
        }

        i-quota-list := PluginList {
            x: 0px;
            y: 300px;
            width: root.frame_width;
            height: self.preferred-height;
            rows: PluginsData.quota_rows;
            show_tags: root.quota_tags;
            visible_top: 0px;
            visible_bottom: root.frame_height;
            list_id: 1;
        }
    }

    export component PluginsProbe inherits Window {
        out property <length> section_height: i-section.height;

        width: 900px;
        height: 900px;
        background: Theme.bg;

        i-section := PluginsSection {
            x: 0px;
            y: 0px;
            width: root.width;
            height: self.preferred-height;
            visible_top: 0px;
            visible_bottom: root.height;
        }
    }

    export component AccountsProbe inherits Window {
        out property <length> section_height: i-section.height;

        width: 900px;
        height: 900px;
        background: Theme.bg;

        i-section := AccountsSection {
            x: 0px;
            y: 0px;
            width: root.width;
            height: self.preferred-height;
            visible_top: 0px;
            visible_bottom: root.height;
        }
    }
}

struct RigPlatform;

thread_local! {
    static TIME: Cell<u64> = const { Cell::new(100) };
    static ADAPTER: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

impl Platform for RigPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        ADAPTER.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&adapter)));
        Ok(adapter)
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(TIME.with(|cell| cell.get()))
    }
}

fn adapter() -> Rc<MinimalSoftwareWindow> {
    ADAPTER.with(|cell| cell.borrow().clone().expect("离屏窗口尚未创建"))
}

struct Frame {
    width: usize,
    pixels: Vec<PremultipliedRgbaColor>,
}

fn draw(sw: &Rc<MinimalSoftwareWindow>) -> Frame {
    let size = sw.size();
    let width = size.width as usize;
    let height = size.height as usize;
    let mut pixels = vec![PremultipliedRgbaColor::default(); width * height];
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        sw.request_redraw();
        sw.draw_if_needed(|renderer| {
            renderer.render(&mut pixels, width);
        });
    }
    Frame { width, pixels }
}

fn advance_time(ms: u64) {
    let end = TIME.with(|cell| cell.get()) + ms;
    loop {
        let now = TIME.with(|cell| cell.get());
        if now >= end {
            break;
        }
        TIME.with(|cell| cell.set((now + 8).min(end)));
        slint::platform::update_timers_and_animations();
    }
    slint::platform::update_timers_and_animations();
}

fn rgb(c: slint::Color) -> [u8; 3] {
    [c.red(), c.green(), c.blue()]
}

fn dist(a: [u8; 3], b: [u8; 3]) -> i32 {
    (a[0] as i32 - b[0] as i32).abs()
        + (a[1] as i32 - b[1] as i32).abs()
        + (a[2] as i32 - b[2] as i32).abs()
}

fn pixel(frame: &Frame, x: usize, y: usize) -> [u8; 3] {
    let p = frame.pixels[y * frame.width + x];
    [p.red, p.green, p.blue]
}

fn click(sw: &Rc<MinimalSoftwareWindow>, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    sw.dispatch_event(WindowEvent::PointerMoved { position });
    sw.dispatch_event(WindowEvent::PointerPressed { position, button });
    sw.dispatch_event(WindowEvent::PointerReleased { position, button });
    sw.dispatch_event(WindowEvent::PointerExited);
    draw(sw);
}

fn drag(sw: &Rc<MinimalSoftwareWindow>, from: (f32, f32), to: (f32, f32)) {
    let start = LogicalPosition::new(from.0, from.1);
    let end = LogicalPosition::new(to.0, to.1);
    let button = PointerEventButton::Left;
    sw.dispatch_event(WindowEvent::PointerMoved { position: start });
    sw.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    draw(sw);
    sw.dispatch_event(WindowEvent::PointerMoved { position: end });
    draw(sw);
    sw.dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button,
    });
    draw(sw);
    sw.dispatch_event(WindowEvent::PointerExited);
    advance_time(400);
    draw(sw);
}

fn use_english() {
    let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
        .unwrap()
        .language
        .unwrap();
    app::i18n::apply(Some(english.messages));
}

fn sample_row(
    id: &str,
    name: &str,
    usage: bool,
    quota: bool,
    enabled: bool,
    group: PluginGroup,
) -> PluginRow {
    PluginRow {
        id: id.into(),
        name: name.into(),
        badge: "EX".into(),
        color_index: 0,
        version: "1.0.0".into(),
        origin: PluginOrigin::Builtin,
        usage,
        quota,
        enabled,
        pending: false,
        group,
        group_head: false,
        notice: "".into(),
        language: false,
        has_usage: false,
    }
}

fn rows<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::from(Rc::new(VecModel::from(rows)))
}

#[test]
fn settings_quota_plugins_ui() {
    slint::platform::set_platform(Box::new(RigPlatform)).unwrap();

    // —— 列表交互 ——
    let lists = ListsProbe::new().unwrap();
    let lists_adapter = adapter();
    lists_adapter.set_size(LogicalSize::new(900.0, 900.0));
    lists.show().unwrap();
    let theme = lists.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    use_english();

    let plugin_rows = vec![
        sample_row(
            "plugin-a",
            "Plugin A",
            true,
            false,
            true,
            PluginGroup::Found,
        ),
        sample_row(
            "plugin-b",
            "Plugin B",
            true,
            false,
            true,
            PluginGroup::Found,
        ),
        sample_row(
            "plugin-c",
            "Plugin C",
            true,
            false,
            false,
            PluginGroup::Found,
        ),
    ];
    let mut quota_a = sample_row("quota-a", "Quota A", false, true, true, PluginGroup::Found);
    quota_a.notice = "Quota notice".into();
    let mut quota_b = sample_row("quota-b", "Quota B", false, true, false, PluginGroup::Found);
    quota_b.origin = PluginOrigin::User;
    quota_b.pending = true;
    quota_b.has_usage = true;
    let quota_c = sample_row("quota-c", "Quota C", false, true, true, PluginGroup::Found);
    let quota_rows = vec![quota_a.clone(), quota_b.clone(), quota_c.clone()];

    let data = lists.global::<PluginsData>();
    data.set_rows(rows(plugin_rows.clone()));
    data.set_quota_rows(rows(quota_rows.clone()));

    let expand_calls = Rc::new(RefCell::new(Vec::<String>::new()));
    let seen = Rc::clone(&expand_calls);
    data.on_expand_toggled(move |id| seen.borrow_mut().push(id.to_string()));
    let enable_calls = Rc::new(RefCell::new(Vec::<(String, bool)>::new()));
    let seen = Rc::clone(&enable_calls);
    data.on_enable_toggled(move |id, checked| {
        seen.borrow_mut().push((id.to_string(), checked));
    });
    let reorder_calls = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    let seen = Rc::clone(&reorder_calls);
    data.on_reorder_requested(move |from, to| {
        seen.borrow_mut().push((from.to_string(), to.to_string()));
    });

    draw(&lists_adapter);
    assert!((lists.get_plugin_list_height() - 129.0).abs() <= 1.0);
    assert!((lists.get_quota_list_height() - 129.0).abs() <= 1.0);

    // 额度行不显示能力标签：关闭 show_tags 后能力列保持空白，打开后出现文字。
    let surface = rgb(theme.get_surface());
    let capability_column = 640..700;
    let blank = draw(&lists_adapter);
    // 可用行的操作列应当真正留空，不是禁用后仍绘制一个开关。
    for y in 310..332 {
        for x in 800..884 {
            assert!(dist(pixel(&blank, x, y), surface) <= 2);
        }
    }
    for y in (302..340).step_by(4) {
        for x in capability_column.clone().step_by(4) {
            assert!(
                dist(pixel(&blank, x, y), surface) <= 2,
                "关闭能力标签后 ({x},{y}) 应保持背景：{:?}",
                pixel(&blank, x, y)
            );
        }
    }
    lists.set_quota_tags(true);
    let tagged = draw(&lists_adapter);
    let mut tagged_ink = 0;
    for y in 302..340 {
        for x in capability_column.clone() {
            if dist(pixel(&tagged, x, y), surface) > 12 {
                tagged_ink += 1;
            }
        }
    }
    assert!(tagged_ink > 0, "打开能力标签后能力列应出现文字");
    lists.set_quota_tags(false);
    let untagged = draw(&lists_adapter);
    for y in (302..340).step_by(4) {
        for x in capability_column.clone().step_by(4) {
            assert!(dist(pixel(&untagged, x, y), surface) <= 2);
        }
    }

    // 两份列表各自显示对应行，点击行首分别触发对应 id 的展开。
    click(&lists_adapter, 100.0, 21.0);
    assert_eq!(expand_calls.borrow().as_slice(), ["plugin-a"]);
    expand_calls.borrow_mut().clear();
    click(&lists_adapter, 100.0, 321.0);
    assert_eq!(expand_calls.borrow().as_slice(), ["quota-a"]);
    expand_calls.borrow_mut().clear();

    // 已可用额度行的末列为空，待授权行只打开授权；采集行仍可切换。
    click(&lists_adapter, 870.0, 321.0);
    assert!(enable_calls.borrow().is_empty());
    assert!(expand_calls.borrow().is_empty());
    click(&lists_adapter, 870.0, 364.0);
    assert_eq!(
        enable_calls.borrow().as_slice(),
        [("quota-b".to_string(), true)]
    );
    assert!(expand_calls.borrow().is_empty());
    enable_calls.borrow_mut().clear();
    click(&lists_adapter, 870.0, 21.0);
    assert_eq!(
        enable_calls.borrow().as_slice(),
        [("plugin-a".to_string(), false)]
    );
    enable_calls.borrow_mut().clear();

    // 较长译文让按钮向左伸出原来的 96px 操作列。
    app::i18n::apply(Some(
        [("授权".into(), "Authorize this plugin".into())].into(),
    ));
    draw(&lists_adapter);
    click(&lists_adapter, 760.0, 364.0);
    assert_eq!(
        enable_calls.borrow().as_slice(),
        [("quota-b".to_string(), true)]
    );
    enable_calls.borrow_mut().clear();
    use_english();
    draw(&lists_adapter);

    // 展开额度行并显示详情（根目录/访问声明），列表高度增加且另一列表不受影响。
    click(&lists_adapter, 100.0, 321.0);
    assert_eq!(expand_calls.borrow().as_slice(), ["quota-a"]);
    expand_calls.borrow_mut().clear();
    data.set_expanded_id("quota-a".into());
    data.set_roots(rows(vec![PluginRootRow {
        root_id: "logs".into(),
        path: "C:\\Users\\example\\logs".into(),
        manual: false,
        missing: false,
        index: 0,
    }]));
    let expanded = draw(&lists_adapter);
    let expanded_h = lists.get_quota_list_height();
    assert!(
        expanded_h > 129.0 + 40.0,
        "展开详情后额度列表应增高：{expanded_h}"
    );
    assert!((lists.get_plugin_list_height() - 129.0).abs() <= 1.0);
    let mut detail_ink = 0;
    for y in 346..((300.0 + expanded_h) as usize - 8) {
        for x in (16..880).step_by(2) {
            if dist(pixel(&expanded, x, y), surface) > 12 {
                detail_ink += 1;
            }
        }
    }
    assert!(detail_ink > 0, "展开的额度行应绘制详情内容");
    data.set_expanded_id("".into());
    data.set_roots(ModelRc::default());
    draw(&lists_adapter);
    assert!((lists.get_quota_list_height() - 129.0).abs() <= 1.0);

    // 特别提示悬停框坐标位于额度行所在位置。
    let tag_pos = LogicalPosition::new(323.0, 321.0);
    lists_adapter.dispatch_event(WindowEvent::PointerMoved { position: tag_pos });
    draw(&lists_adapter);
    assert_eq!(data.get_notice_tip().as_str(), "Quota notice");
    assert!(data.get_notice_tip_y() > 300.0 && data.get_notice_tip_y() < 350.0);
    let away = LogicalPosition::new(500.0, 250.0);
    lists_adapter.dispatch_event(WindowEvent::PointerMoved { position: away });
    lists_adapter.dispatch_event(WindowEvent::PointerExited);
    draw(&lists_adapter);
    assert!(data.get_notice_tip().is_empty());

    // 小节内拖动：额度列表内触发正确 id，且只产生额度插件之间的重排。
    drag(&lists_adapter, (100.0, 321.0), (100.0, 407.0));
    assert_eq!(
        reorder_calls.borrow().as_slice(),
        [("quota-a".to_string(), "quota-c".to_string())]
    );
    assert!(data.get_dragging_id().is_empty());
    reorder_calls.borrow_mut().clear();

    // “插件”分段原有拖动仍正常。
    drag(&lists_adapter, (100.0, 21.0), (100.0, 107.0));
    assert_eq!(
        reorder_calls.borrow().as_slice(),
        [("plugin-a".to_string(), "plugin-c".to_string())]
    );
    reorder_calls.borrow_mut().clear();

    // 从额度列表拖到插件列表上方：按本列表边界处理，不产生跨列表 id。
    drag(&lists_adapter, (100.0, 364.0), (100.0, 60.0));
    assert_eq!(
        reorder_calls.borrow().as_slice(),
        [("quota-b".to_string(), "quota-a".to_string())]
    );
    for (from, to) in reorder_calls.borrow().iter() {
        assert!(from.starts_with("quota-") && to.starts_with("quota-"));
    }
    reorder_calls.borrow_mut().clear();

    // 空列表。
    data.set_rows(ModelRc::default());
    data.set_quota_rows(ModelRc::default());
    data.set_expanded_id("".into());
    draw(&lists_adapter);
    assert!(lists.get_plugin_list_height() <= 1.0);
    assert!(lists.get_quota_list_height() <= 1.0);

    // 状态覆盖：全部停用、部分启用、待授权、长名称、长提示、展开长详情。
    let mut long_quota = sample_row(
        "quota-long",
        "A very very very very very very very very very very very long quota plugin display name for layout",
        false,
        true,
        false,
        PluginGroup::Found,
    );
    long_quota.pending = true;
    long_quota.notice =
        "A long quota plugin notice used to verify wrapping and layout without squeezing right columns."
            .into();
    let disabled_plugins = vec![
        sample_row(
            "long-plugin-a",
            "Long Plugin A",
            true,
            false,
            false,
            PluginGroup::Found,
        ),
        sample_row(
            "long-plugin-b",
            "Long Plugin B",
            true,
            false,
            false,
            PluginGroup::Found,
        ),
    ];
    data.set_rows(rows(disabled_plugins));
    data.set_quota_rows(rows(vec![long_quota]));
    data.set_expanded_id("quota-long".into());
    data.set_roots(rows(vec![PluginRootRow {
        root_id: "logs".into(),
        path: "C:\\Users\\example\\.sample-quota\\a-very-long-directory-name-without-break-points-0123456789abcdefghijklmnopqrstuvwxyz\\logs".into(),
        manual: false,
        missing: false,
        index: 0,
    }]));
    draw(&lists_adapter);
    assert!(lists.get_quota_list_height() > 129.0 + 40.0);
    assert!((lists.get_plugin_list_height() - 86.0).abs() <= 1.0);

    // 中英文与深浅主题下布局稳定。
    app::i18n::apply(None);
    let zh = draw(&lists_adapter);
    assert!(!zh.pixels.is_empty());
    use_english();
    draw(&lists_adapter);
    assert!(lists.get_quota_list_height() > 129.0 + 40.0);
    theme.set_mode(ThemeMode::Dark);
    let dark = draw(&lists_adapter);
    theme.set_mode(ThemeMode::Light);
    let light = draw(&lists_adapter);
    assert_ne!(pixel(&light, 450, 250), pixel(&dark, 450, 250));

    // 窗口最小宽度与 100%/150%/200% 缩放。
    lists.set_frame_width(1085.0);
    lists.set_frame_height(732.0);
    lists_adapter.set_size(LogicalSize::new(1085.0, 732.0));
    let wide = draw(&lists_adapter);
    assert_eq!(wide.width, 1085);
    assert!(!wide.pixels.is_empty());
    for scale in [1.0f32, 1.5, 2.0] {
        lists_adapter.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        lists_adapter.set_size(LogicalSize::new(1085.0, 732.0));
        let scaled = draw(&lists_adapter);
        assert!(
            scaled.width > 0 && !scaled.pixels.is_empty(),
            "scale={scale}"
        );
    }
    lists_adapter.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    lists.set_frame_width(900.0);
    lists.set_frame_height(900.0);
    lists_adapter.set_size(LogicalSize::new(900.0, 900.0));
    draw(&lists_adapter);

    // —— 分段集成：小标题显隐、失败提示、添加账户插件选择列表即时更新 ——
    let plugins_window = PluginsProbe::new().unwrap();
    let plugins_adapter = adapter();
    plugins_adapter.set_size(LogicalSize::new(900.0, 900.0));
    plugins_window.show().unwrap();
    plugins_window.global::<Theme>().set_reduce_motion(true);
    let pdata = plugins_window.global::<PluginsData>();
    pdata.set_rows(rows(plugin_rows.clone()));
    pdata.set_quota_rows(rows(quota_rows.clone()));
    draw(&plugins_adapter);
    let plugins_base = plugins_window.get_section_height();

    let accounts_window = AccountsProbe::new().unwrap();
    let accounts_adapter = adapter();
    accounts_adapter.set_size(LogicalSize::new(900.0, 900.0));
    accounts_window.show().unwrap();
    accounts_window.global::<Theme>().set_reduce_motion(true);
    let accounts = accounts_window.global::<AccountsData>();
    accounts.set_load_state(AccountsLoadState::Ready);
    accounts.set_step(AccountsStep::Closed);
    let adata = accounts_window.global::<PluginsData>();
    adata.set_quota_rows(ModelRc::default());
    draw(&accounts_adapter);
    let accounts_empty = accounts_window.get_section_height();
    assert!(
        accounts_empty > 0.0 && accounts_empty < 130.0,
        "quota_rows 为空时不渲染小标题与列表：{accounts_empty}"
    );

    adata.set_quota_rows(rows(quota_rows.clone()));
    draw(&accounts_adapter);
    let accounts_with_quota = accounts_window.get_section_height();
    assert!(
        accounts_with_quota - accounts_empty > 160.0,
        "额度小标题与三行列表应占足够高度：empty={accounts_empty}, with={accounts_with_quota}"
    );
    adata.set_quota_rows(ModelRc::default());
    draw(&accounts_adapter);
    assert!((accounts_window.get_section_height() - accounts_empty).abs() <= 1.0);

    // 保存失败（含授权保存失败）在“订阅额度插件”小标题下同属性显示；“插件”分段保留原位。
    adata.set_quota_rows(rows(quota_rows.clone()));
    draw(&accounts_adapter);
    let accounts_with_quota = accounts_window.get_section_height();
    adata.set_save_failed(true);
    pdata.set_save_failed(true);
    draw(&accounts_adapter);
    draw(&plugins_adapter);
    assert!(
        accounts_window.get_section_height() > accounts_with_quota + 25.0,
        "账户分段应显示保存失败提示"
    );
    assert!(
        plugins_window.get_section_height() > plugins_base + 25.0,
        "插件分段应保留保存失败提示"
    );
    adata.set_save_failed(false);
    pdata.set_save_failed(false);
    draw(&accounts_adapter);
    assert!((accounts_window.get_section_height() - accounts_with_quota).abs() <= 1.0);

    // 读取失败、打开失败与加载状态只留在“插件”分段。
    adata.set_read_failed(true);
    adata.set_open_failed(true);
    adata.set_loading(true);
    pdata.set_read_failed(true);
    pdata.set_open_failed(true);
    pdata.set_loading(true);
    draw(&accounts_adapter);
    draw(&plugins_adapter);
    assert!(
        (accounts_window.get_section_height() - accounts_with_quota).abs() <= 1.0,
        "加载与打开失败不应出现在账户分段"
    );
    assert!(
        plugins_window.get_section_height() > plugins_base + 25.0,
        "加载与打开失败应留在插件分段"
    );
    adata.set_read_failed(false);
    adata.set_open_failed(false);
    adata.set_loading(false);
    pdata.set_read_failed(false);
    pdata.set_open_failed(false);
    pdata.set_loading(false);

    // 账户添加流程：无可用插件提示与插件列表随模型更新立即变化。
    adata.set_quota_rows(ModelRc::default());
    accounts.set_step(AccountsStep::Choose);
    accounts.set_plugins(ModelRc::default());
    draw(&accounts_adapter);
    let choose_empty = accounts_window.get_section_height();
    assert!(choose_empty > accounts_empty);
    accounts.set_plugins(ModelRc::from(Rc::new(VecModel::from(vec![
        AccountPluginChoice {
            badge: "QU".into(),
            plugin_id: "quota-a".into(),
            color_index: 0,
            name: "Quota A".into(),
        },
    ]))));
    draw(&accounts_adapter);
    let choose_one = accounts_window.get_section_height();
    assert!(
        choose_one > choose_empty + 5.0,
        "授权后添加账户的插件选择列表应立即包含该插件：empty={choose_empty}, one={choose_one}"
    );
    accounts.set_plugins(ModelRc::from(Rc::new(VecModel::from(vec![
        AccountPluginChoice {
            badge: "QU".into(),
            plugin_id: "quota-a".into(),
            color_index: 0,
            name: "Quota A".into(),
        },
        AccountPluginChoice {
            badge: "QB".into(),
            plugin_id: "quota-b".into(),
            color_index: 0,
            name: "Quota B".into(),
        },
    ]))));
    draw(&accounts_adapter);
    assert!(
        accounts_window.get_section_height() > choose_one + 20.0,
        "插件选择列表应继续随模型增长"
    );
    accounts.set_step(AccountsStep::Closed);
    draw(&accounts_adapter);

    // —— 账户列表悬停交叉渐变与遗留自动账户 can_delete ——
    check_account_hover_and_legacy_delete(&accounts_window, &accounts_adapter);

    app::i18n::apply(None);
    lists.hide().unwrap();
    plugins_window.hide().unwrap();
    accounts_window.hide().unwrap();
}

fn sample_account_row(id: i32, name: &str, auto: bool, can_delete: bool) -> AccountRow {
    AccountRow {
        id,
        auto,
        can_delete,
        group_toggles: ModelRc::default(),
        badge: "AC".into(),
        plugin_id: "example-auto".into(),
        color_index: 0,
        name: name.into(),
        plugin: "Example".into(),
        enabled: true,
        unencrypted: false,
        usable: !can_delete,
        interval: 0,
        can_move_up: false,
        can_move_down: false,
    }
}

fn check_account_hover_and_legacy_delete(window: &AccountsProbe, sw: &Rc<MinimalSoftwareWindow>) {
    let theme = window.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    let surface = rgb(theme.get_surface());
    let row_hover = rgb(theme.get_row_hover());

    let accounts = window.global::<AccountsData>();
    accounts.set_load_state(AccountsLoadState::Ready);
    accounts.set_step(AccountsStep::Closed);
    accounts.set_confirm_id(0);
    accounts.set_rows(rows(vec![
        sample_account_row(1, "Legacy Auto", true, true),
        sample_account_row(2, "Active Auto", true, false),
    ]));

    let delete_calls = Rc::new(RefCell::new(Vec::<i32>::new()));
    let seen = Rc::clone(&delete_calls);
    accounts.on_delete_requested(move |id| seen.borrow_mut().push(id));
    let confirm_calls = Rc::new(Cell::new(0u32));
    let seen = Rc::clone(&confirm_calls);
    accounts.on_delete_confirmed(move || seen.set(seen.get() + 1));

    let base = draw(sw);
    let section_h = window.get_section_height();
    // 账户列表位于 section 底部，两行高各 42px
    let row0_y = (section_h - 63.0).round();
    let row1_y = (section_h - 21.0).round();
    let sx = 240usize;
    assert!(dist(pixel(&base, sx, row0_y as usize), surface) <= 2);
    assert!(dist(pixel(&base, sx, row1_y as usize), surface) <= 2);

    // 悬停第 1 行并等到 40 ms 渐变到位
    sw.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(sx as f32, row0_y),
    });
    draw(sw);
    advance_time(240);
    let settled0 = draw(sw);
    assert!(dist(pixel(&settled0, sx, row0_y as usize), row_hover) <= 2);
    assert!(dist(pixel(&settled0, sx, row1_y as usize), surface) <= 2);

    // 移到第 2 行：20 ms 处两行均为中间值
    sw.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(sx as f32, row1_y),
    });
    draw(sw);
    advance_time(20);
    let mid = draw(sw);
    let p0_mid = pixel(&mid, sx, row0_y as usize);
    let p1_mid = pixel(&mid, sx, row1_y as usize);
    assert!(
        dist(p0_mid, surface) > 2 && dist(p0_mid, row_hover) > 2,
        "20ms 处第 1 行应为中间值：{p0_mid:?}"
    );
    assert!(
        dist(p1_mid, surface) > 2 && dist(p1_mid, row_hover) > 2,
        "20ms 处第 2 行应为中间值：{p1_mid:?}"
    );

    // 再过 420 ms（共 440 ms）：第 1 行渐隐到位，第 2 行保持悬停
    advance_time(420);
    let settled1 = draw(sw);
    assert!(dist(pixel(&settled1, sx, row0_y as usize), surface) <= 2);
    assert!(dist(pixel(&settled1, sx, row1_y as usize), row_hover) <= 2);

    // 移到第 2 行右侧开关上（can_delete 为假时开关靠最右）：行悬停程度不下降
    sw.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(882.0, row1_y),
    });
    draw(sw);
    advance_time(240);
    let on_switch = draw(sw);
    assert!(
        dist(pixel(&on_switch, sx, row1_y as usize), row_hover) <= 2,
        "指针移到账户行内开关上时该行应保持悬停"
    );
    sw.dispatch_event(WindowEvent::PointerExited);
    advance_time(220);
    draw(sw);

    // can_delete 为真时最右侧显示“删除”按钮，点击触发 delete_requested 与确认流程
    click(sw, 868.0, row0_y);
    assert_eq!(delete_calls.borrow().as_slice(), [1]);
    delete_calls.borrow_mut().clear();
    accounts.set_confirm_id(1);
    draw(sw);
    assert!(
        window.get_section_height() > section_h + 10.0,
        "遗留自动账户确认删除时应展开确认行"
    );
    accounts.set_confirm_id(0);
    draw(sw);
    assert!((window.get_section_height() - section_h).abs() <= 1.0);

    // can_delete 为假时不显示“删除”按钮，也不展开确认行
    click(sw, 868.0, row1_y);
    assert!(delete_calls.borrow().is_empty());
    accounts.set_confirm_id(2);
    draw(sw);
    assert!(
        (window.get_section_height() - section_h).abs() <= 1.0,
        "can_delete 为假的自动账户不应展开确认行"
    );
    accounts.set_confirm_id(0);
    theme.set_reduce_motion(true);
    draw(sw);
}
