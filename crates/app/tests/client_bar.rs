//! 客户端按钮行与按软件筛选（ui.md §4.1、§4.2）。数据全部为虚构。

mod font_support;

use std::{
    cell::RefCell,
    collections::VecDeque,
    fs,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::ui::{
    ClientBarData, LedgerData, MainView, MainWindow, OverviewData, PluginsData, Theme, ThemeMode,
};
use app::bridge::main_window::views::{MainViews, SharedSettings, ViewEnv};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
    ServiceTier, TokenCounts, UsageRecord,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, ModelRc, Rgb8Pixel,
    VecModel,
    platform::{
        EventLoopProxy, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

type Events = Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>;

struct Proxy(Events);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), EventLoopError> {
        self.0.lock().unwrap().push_back(event);
        Ok(())
    }
}

struct Offscreen;

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        // 每个界面窗口一个离屏适配器：各窗口各有自己的宿主窗口。
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        ADAPTER.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&adapter)));
        Ok(adapter)
    }

    fn duration_since_start(&self) -> Duration {
        if let Some(now) = FROZEN_CLOCK.get() {
            return now;
        }
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed() + Duration::from_millis(CLOCK_OFFSET.get())
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(Arc::clone(offscreen_events()))))
    }
}

thread_local! {
    static FROZEN_CLOCK: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    static CLOCK_OFFSET: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// 本线程最近创建的离屏窗口。
    static ADAPTER: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
}

/// 本线程最近创建的离屏窗口。
fn offscreen_adapter() -> Rc<MinimalSoftwareWindow> {
    ADAPTER.with(|cell| cell.borrow().clone().expect("离屏窗口尚未创建"))
}

/// 离屏事件队列：整个进程共用一份。
fn offscreen_events() -> &'static Events {
    static EVENTS: OnceLock<Events> = OnceLock::new();
    EVENTS.get_or_init(Arc::default)
}

/// 离屏平台整个进程只能安装一次，且只能在创建界面窗口的线程里安装。
fn install_platform() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        font_support::install();
        slint::platform::set_platform(Box::new(Offscreen)).expect("安装离屏软件渲染平台");
    });
}

/// 渲染一帧：布局在渲染时生效，指针命中测试才能找到按钮。
fn render(adapter: &MinimalSoftwareWindow, width: usize, height: usize) {
    let _ = render_pixels(adapter, width, height);
}

fn render_pixels(adapter: &MinimalSoftwareWindow, width: usize, height: usize) -> Vec<Rgb8Pixel> {
    let mut buffer = vec![Rgb8Pixel::default(); width * height];
    slint::platform::update_timers_and_animations();
    adapter.request_redraw();
    adapter.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width);
    });
    buffer
}

fn pump(events: &Events) {
    let pending: Vec<_> = events.lock().unwrap().drain(..).collect();
    for event in pending {
        event();
    }
    slint::platform::update_timers_and_animations();
}

fn pump_until(events: &Events, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        pump(events);
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "等待界面更新超时");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 一条虚构请求：插件、日期与计价结果（`None` 为未计价）。
struct Sample {
    plugin: &'static str,
    day: jiff::civil::Date,
    cost: Option<(Currency, i64)>,
}

fn write(db: &Path, samples: &[Sample]) {
    let mut connection = store::open(db).unwrap();
    store::rebuild_rollup(&mut connection, None, &TimeZone::UTC).unwrap();
    for (index, sample) in samples.iter().enumerate() {
        let ts: Timestamp = format!("{}T12:00:00Z", sample.day).parse().unwrap();
        let file = FileState {
            plugin_id: sample.plugin.into(),
            stream_id: "main".into(),
            path: db.with_file_name(format!("{}.jsonl", sample.plugin)),
            file_key: sample.plugin.into(),
            size: 1,
            mtime: ts,
            offset: 1,
            cursor: None,
            context: Default::default(),
            bad_records: 0,
            last_error: None,
            inapplicable: false,
            read_at: ts,
        };
        let mut dedup = [0; 32];
        dedup[..8].copy_from_slice(&(index as u64).to_be_bytes());
        let record = UsageRecord {
            plugin_id: sample.plugin.into(),
            stream_id: "main".into(),
            dedup,
            dedup_parts: Vec::new(),
            ts,
            model: "example-model".into(),
            provider: None,
            service_tier: ServiceTier::Standard,
            session: None,
            session_title: None,
            effort: None,
            cwd: None,
            subagent: false,
            granularity: Granularity::Request,
            tokens: TokenCounts {
                input: 1_000,
                cache_read: 0,
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: 100,
                reasoning: 0,
            },
            reported_cost: None,
            duration_ms: None,
            first_token_ms: None,
        };
        let priced = Priced {
            status: if sample.cost.is_some() {
                PricingStatus::Priced
            } else {
                PricingStatus::UnpricedModel
            },
            price_model: None,
            price_from: None,
            tier: sample.cost.map(|_| 0),
            cost: sample.cost.map(|(currency, nano)| Money { nano, currency }),
        };
        let pricer: Pricer = Arc::new(move |_| priced.clone());
        store::write_usage(
            &mut connection,
            &[(record, DuplicatePolicy::Ignore)],
            store::UsageFile::State(&file),
            &pricer,
            &TimeZone::UTC,
        )
        .unwrap();
    }
}

fn client_bar_lists_plugins_and_filters_overview_and_ledger() {
    let dir = std::env::temp_dir().join(format!("pikatok-client-bar-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());

    // 注册表中两个可见软件夹着一个被用户关闭的合成软件。
    for id in ["example-alpha", "example-apricot", "example-beta"] {
        let plugin = dir.join("builtin").join(id);
        fs::create_dir_all(&plugin).unwrap();
        fs::write(
            plugin.join("plugin.toml"),
            format!(
                "[plugin]\napi_version=1\nid='{id}'\nname='{id}'\nversion='1.0.0'\nkind='agent'\n"
            ),
        )
        .unwrap();
        store::open(&db_path).unwrap().execute(
            "INSERT INTO plugins(id, enabled,extra_roots) VALUES (?1, ?2,'[]') ON CONFLICT(id) DO UPDATE SET enabled = excluded.enabled", (id, id != "example-apricot"),
        ).unwrap();
    }
    app::resources::init(
        &dir.join("builtin"),
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../pricing/data/prices.json"),
    )
    .unwrap();

    let events = offscreen_events();
    install_platform();

    let window = MainWindow::new().unwrap();
    window.global::<Theme>().set_mode(ThemeMode::Light);
    let writer = store::spawn_writer(
        store::open(&db_path).unwrap(),
        pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        TimeZone::UTC,
    )
    .unwrap();
    let bridge = Bridge::new((), dir.join("settings.toml"), None, writer.signals.clone()).unwrap();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("usage-plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.sender.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    // 固定的自定义范围，结果不随运行日期变化
    let selection = RangeSelection::Custom {
        start: date(2026, 12, 1).at(0, 0, 0, 0),
        end: Some(date(2026, 12, 8).at(0, 0, 0, 0)),
    };
    let mut ruler = RangeRulerState::new(selection, &settings.get().money);
    let views = MainViews::attach(
        &window,
        &bridge,
        ViewEnv {
            data_dir: dir.clone(),
            db_path: db_path.clone(),
            writer: writer.sender.clone(),
            usage: usage.control.clone(),
        },
        Rc::clone(&settings),
        &mut ruler,
    );

    let today = date(2026, 12, 7);
    write(
        &db_path,
        &[
            Sample {
                plugin: "example-alpha",
                day: today,
                cost: Some((Currency::Usd, 10_000_000_000)),
            },
            Sample {
                plugin: "example-beta",
                day: today,
                cost: None,
            },
        ],
    );
    window.window().set_size(LogicalSize::new(1160., 720.));
    window.show().unwrap();
    views.window_shown();

    let client_bar = window.global::<ClientBarData>();
    let overview = window.global::<OverviewData>();
    let ledger = window.global::<LedgerData>();

    // 启动时选中“全部”；首项为“全部”，其后按名称排序
    pump_until(events, || client_bar.get_items().row_count() == 3);
    assert_eq!(views.plugin(), None);
    assert_eq!(client_bar.get_selected_plugin_id(), "");
    let rows: Vec<_> = (0..3)
        .map(|index| {
            let item = client_bar.get_items().row_data(index).unwrap();
            (
                item.plugin_id.to_string(),
                item.name.to_string(),
                item.cost.to_string(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("".to_owned(), "全部".to_owned(), "$10".to_owned()),
            (
                "example-alpha".to_owned(),
                "example-alpha".to_owned(),
                "$10".to_owned()
            ),
            // 全部请求未计价：金额未知，不显示 0
            (
                "example-beta".to_owned(),
                "example-beta".to_owned(),
                "—".to_owned()
            ),
        ]
    );

    // 概览统计全部软件
    pump_until(events, || {
        overview.get_loaded() && overview.get_requests() == "2"
    });
    assert_eq!(overview.get_cost(), "$10.00");
    main_window_drag_border_crosses_titlebar(&window);

    // 选中客户端按钮后概览只统计它
    client_bar.invoke_plugin_selected("example-alpha".into());
    pump_until(events, || views.plugin().is_some());
    assert_eq!(client_bar.get_selected_plugin_id(), "example-alpha");
    pump_until(events, || overview.get_requests() == "1");
    assert_eq!(overview.get_cost(), "$10.00");

    // 概览下方的汇总与明细表同样只统计所选软件
    pump_until(events, || {
        !ledger.get_loading() && ledger.get_requests().row_count() == 1
    });

    // 在定价视图选中软件：切到概览并应用筛选
    window.invoke_switch_view(MainView::Pricing);
    client_bar.invoke_plugin_selected("example-beta".into());
    pump_until(events, || {
        window.get_active_view() == MainView::Overview
            && views.plugin().as_deref() == Some("example-beta")
    });
    assert_eq!(client_bar.get_selected_plugin_id(), "example-beta");
    // 读数在上一次加载完成前保持旧值，因此等到金额真的变成未知
    pump_until(events, || {
        overview.get_requests() == "1" && overview.get_cost() == "—"
    });
    // 全部未计价：金额未知
    assert_eq!(overview.get_cost(), "—");

    // 回到“全部”
    client_bar.invoke_plugin_selected("".into());
    pump_until(events, || views.plugin().is_none());
    pump_until(events, || overview.get_requests() == "2");

    // 拖动交换两个软件按钮：按钮顺序变化，并写进设置（ui.md §4.1、§4.6）
    client_bar.invoke_order_swapped("example-alpha".into(), "example-beta".into());
    let ids: Vec<_> = (0..client_bar.get_items().row_count())
        .map(|index| {
            client_bar
                .get_items()
                .row_data(index)
                .unwrap()
                .plugin_id
                .to_string()
        })
        .collect();
    assert_eq!(ids, ["", "example-beta", "example-alpha"]);
    assert_eq!(
        settings.get().plugins.order,
        ["example-apricot", "example-beta", "example-alpha"]
    );

    // “全部”不参与交换，找不到的标识也不交换：按钮顺序与设置都不变
    for (first, second) in [("", "example-beta"), ("example-alpha", "not-a-plugin")] {
        client_bar.invoke_order_swapped(first.into(), second.into());
        let ids: Vec<_> = (0..client_bar.get_items().row_count())
            .map(|index| {
                client_bar
                    .get_items()
                    .row_data(index)
                    .unwrap()
                    .plugin_id
                    .to_string()
            })
            .collect();
        assert_eq!(ids, ["", "example-beta", "example-alpha"]);
        assert_eq!(
            settings.get().plugins.order,
            ["example-apricot", "example-beta", "example-alpha"]
        );
    }

    let plugins = window.global::<PluginsData>();
    let open_settings = || {
        window.set_settings_open(true);
        window.invoke_settings_toggled(true);
        pump_until(events, || {
            !plugins.get_loading() && plugins.get_rows().row_count() == 3
        });
    };
    let visible = || {
        client_bar
            .get_items()
            .iter()
            .skip(1)
            .map(|i| i.plugin_id.to_string())
            .collect::<Vec<_>>()
    };
    let listing = || {
        plugins
            .get_rows()
            .iter()
            .map(|r| r.id.to_string())
            .collect::<Vec<_>>()
    };
    let (a, hidden, b) = ("example-alpha", "example-apricot", "example-beta");
    // 同一注册表，以空、部分、完整顺序分别从两个真实入口执行相同插入。
    for (seed, expected) in [
        (vec![], vec![b, a, hidden]),
        (vec![hidden], vec![hidden, b, a]),
        (vec![a, hidden, b], vec![b, a, hidden]),
    ] {
        let reset = || {
            settings
                .update(|s| s.plugins.order = seed.iter().map(|id| (*id).to_owned()).collect())
                .unwrap();
        };
        reset();
        pump_until(events, || visible() == [a, b]);
        client_bar.invoke_order_swapped(b.into(), a.into());
        assert_eq!(settings.get().plugins.order, expected, "概览不能丢掉隐藏项");
        reset();
        open_settings();
        plugins.invoke_reorder_requested(b.into(), a.into());
        assert_eq!(
            settings.get().plugins.order,
            expected,
            "设置和概览写出相同的顺序"
        );
        assert_eq!(listing(), expected);
        // 重新启用后，持久化以及重新从注册表加载的完整行序也一致。
        plugins.invoke_enable_toggled(hidden.into(), true);
        pump_until(events, || visible() == expected);
        pump_until(events, || {
            Settings::load(&dir.join("settings.toml"))
                .is_ok_and(|(s, _)| s.plugins.order == expected)
        });
        plugins.invoke_enable_toggled(hidden.into(), false);
        pump_until(events, || visible() == [b, a]);
        window.invoke_switch_view(MainView::Overview);
    }

    client_bar.invoke_plugin_selected(b.into());
    pump_until(events, || views.plugin().as_deref() == Some(b));
    open_settings();
    plugins.invoke_expand_toggled(a.into());
    assert_eq!(plugins.get_expanded_id(), a);
    // 读右栏顶端标题的像素位置，避开异步刷新中的插件内容与动画中的开关。
    let view_patch = || {
        let pixels = render_pixels(&offscreen_adapter(), 1160, 720);
        (90..165)
            .flat_map(|y| pixels[y * 1160 + 148..y * 1160 + 280].iter().copied())
            .collect::<Vec<_>>()
    };
    let initial = view_patch();
    // 走设置目录的定位回调，而不是滚轮惯性滚动；以静止的非零滚动偏移为基准。
    let target = LogicalPosition::new(52., 305.);
    press(&window, target);
    release(&window, target);
    CLOCK_OFFSET.set(CLOCK_OFFSET.get() + 400);
    pump(events);
    let scrolled = view_patch();
    assert!(scrolled != initial, "设置滚动夹具必须确实离开页首");
    // 真正停用当前项，经插件保存、写线程信号、后台注册表读取触发自动筛选回退。
    plugins.invoke_enable_toggled(b.into(), false);
    pump_until(events, || visible() == [a] && views.plugin().is_none());
    assert!(window.get_settings_open(), "自动失效不是主动点击客户端");
    assert_eq!(plugins.get_expanded_id(), a);
    assert!(
        scrolled == view_patch(),
        "原页面的同一区域应仍在原来的滚动位置"
    );
    assert_eq!(
        client_bar.get_motion_items().row_count(),
        0,
        "隐藏的按钮行不应残留轨迹"
    );
    window.invoke_switch_view(MainView::Overview);
    pump_until(events, || overview.get_requests() == "2");
    let state = |id: &str, enabled| {
        writer
            .sender
            .send(model::WriteRequest::PluginState {
                id: id.into(),
                patch: model::PluginPatch {
                    enabled: Some(enabled),
                    approved_digest: None,
                    approved_access: None,
                    extra_roots: None,
                    usage_digest: None,
                    dedup_digest: None,
                },
            })
            .unwrap();
    };
    // 概览可见时，同样的真实写入要产生模型驱动的淡入/淡出和相邻让位。
    let tick = |ms| {
        FROZEN_CLOCK.set(Some(
            FROZEN_CLOCK.get().unwrap() + Duration::from_millis(ms),
        ));
        pump(events);
    };
    let unfreeze = || {
        let virtual_end = FROZEN_CLOCK.replace(None).unwrap();
        let ahead = virtual_end
            .saturating_sub(Offscreen.duration_since_start())
            .as_millis() as u64;
        CLOCK_OFFSET.set(CLOCK_OFFSET.get() + ahead + 1);
    };
    let button_image = || {
        let frame = render_pixels(&offscreen_adapter(), 1160, 720);
        let left = client_bar.get_all_button_width().round() as usize;
        let right = left + 2 * client_bar.get_button_width().round() as usize;
        (42..109)
            .flat_map(|y| frame[y * 1160 + left..y * 1160 + right].iter().copied())
            .collect::<Vec<_>>()
    };
    // 切回概览后冻结时钟并推进至全部动画（页面过渡 240ms、选中切换 470ms、轨迹 200ms）结束，避免快机在动画中途截到基准图。
    FROZEN_CLOCK.set(Some(Offscreen.duration_since_start()));
    render(&offscreen_adapter(), 1160, 720);
    tick(8);
    render(&offscreen_adapter(), 1160, 720);
    tick(480);
    render(&offscreen_adapter(), 1160, 720);
    tick(8);
    assert_eq!(client_bar.get_motion_items().row_count(), 0);
    let single_rows = client_bar.get_items().iter().collect::<Vec<_>>();
    assert_eq!(client_bar.get_selected_plugin_id(), "");
    let single = button_image();
    unfreeze();
    state(b, true);
    pump_until(events, || visible() == [b, a]);
    let incoming = client_bar
        .get_motion_items()
        .iter()
        .find(|t| t.item.plugin_id == b)
        .unwrap();
    assert_eq!(
        (
            incoming.from,
            incoming.to,
            incoming.start_alpha,
            incoming.end_alpha
        ),
        (0., 0., 0., 1.)
    );
    pump_until(events, || {
        render(&offscreen_adapter(), 1160, 720);
        client_bar.get_motion_items().row_count() == 0
    });
    FROZEN_CLOCK.set(Some(Offscreen.duration_since_start()));
    let before = button_image();
    state(b, false);
    pump_until(events, || visible() == [a]);
    let tracks = client_bar.get_motion_items();
    let path = |id: &str| {
        tracks
            .iter()
            .find(|t| t.item.plugin_id.as_str() == id)
            .unwrap()
    };
    let removed = path(b);
    let shifted = path(a);
    assert_eq!(
        (
            removed.from,
            removed.to,
            removed.start_alpha,
            removed.end_alpha
        ),
        (0., 0., 1., 0.)
    );
    assert_eq!(
        (
            shifted.from,
            shifted.to,
            shifted.start_alpha,
            shifted.end_alpha
        ),
        (1., 0., 1., 1.)
    );
    let _first = button_image();
    tick(8);
    let _ = button_image();
    tick(60);
    let middle = button_image();
    let fraction = client_bar.get_sampled_fraction();
    assert!(
        fraction > 0. && fraction < 1.,
        "中途必须同时保留退出项和让位项：{fraction}"
    );
    tick(240);
    let _ = button_image();
    tick(8);
    assert_eq!(client_bar.get_motion_items().row_count(), 0);
    // 同样推进至全部可能残留的动画结束再截最终帧，确保与基准图逐像素可比。
    render(&offscreen_adapter(), 1160, 720);
    tick(480);
    assert_eq!(
        client_bar.get_items().iter().collect::<Vec<_>>(),
        single_rows
    );
    assert_eq!(client_bar.get_selected_plugin_id(), "");
    let after = button_image();
    assert!(
        after == single,
        "最终颜色和槽位应与只启用第一个客户端时逐像素相同；首个差异（区域内序号、原色、终色）：{:?}",
        single
            .iter()
            .zip(&after)
            .enumerate()
            .find(|(_, (a, b))| a != b)
    );
    unfreeze();
    assert!(
        before != middle && middle != after && before != after,
        "真实停用必须有中间帧，最后落在原来第一格"
    );

    // 定价页收到安装探测或其他窗口的停用信号，也不能触发主动导航。
    client_bar.invoke_plugin_selected(a.into());
    pump_until(events, || views.plugin().as_deref() == Some(a));
    window.invoke_switch_view(MainView::Pricing);
    state(a, false);
    pump_until(events, || visible().is_empty() && views.plugin().is_none());
    assert_eq!(window.get_active_view(), MainView::Pricing);
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    writer.join().unwrap();
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

/// 隔离拖拽等交互的窄固定区夹具（114 px）；主窗口各语言的真实固定宽度由 ui_positions 检验。
/// 夹具最多 4 个按钮（“全部”加 3 个软件），行宽 114 + 79*3 = 351 正好等于窗口宽度；
/// 按钮更多时窗口要按 114 + 79*(n-1) 加宽。
mod harness {
    slint::slint! {
        #[edition = "1.19"]
        import { Easing } from "../ui/widgets/easing.slint";
        import { SelectionGeometry } from "../ui/widgets/selection_slice.slint";
        import { Theme, ThemeMode } from "../ui/theme.slint";
        import { ClientBar, ClientBarData, ClientItem, ClientTip } from "../ui/client_bar.slint";
        export { ClientBarData, ClientItem, Easing, SelectionGeometry, Theme, ThemeMode }

        export component ClientBarHarness inherits Window {
            in property <length> sim-window-width: root.width;
            in property <length> sim-window-height: 732px;
            // 生产主窗也可将浮层放到按钮行之外；像素探针只测按钮行、不受浮层遮挡。
            in property <bool> measure_row_only: false;
            in property <length> bar-width: root.width;
            init => { ClientBarData.all_button_width = 114px; }
            width: 351px;
            height: 72px;
            background: Theme.surface;

            // 生产 FilterHeader 同样显式约束按钮行宽度，不让长列表撑宽测试夹具。
            bar := ClientBar {
                x: 0px;
                y: 0px;
                width: root.bar-width;
                external-drag-overlay: root.measure_row_only;
                window-width: root.sim-window-width;
                window-height: root.sim-window-height;
            }
            out property <length> viewport-width: bar.width;
            out property <bool> can-scroll-left: bar.can-scroll-left;
            out property <bool> can-scroll-right: bar.can-scroll-right;
        }

        export component ClientTipHarness inherits Window {
            in property <length> sim-window-width: root.width;
            in property <length> sim-window-height: 732px;
            init => { ClientBarData.all_button_width = 114px; }
            width: 351px;
            height: 120px;
            background: Theme.surface;

            bar := ClientBar {
                x: 0px;
                y: 0px;
                width: root.width;
                window-width: root.sim-window-width;
                window-height: root.sim-window-height;
            }
            tip := ClientTip {
                text: bar.tip-text;
                x: clamp(bar.tip-center - self.width / 2, Theme.zero, max(Theme.zero, root.width - self.width));
                y: bar.tip-y;
                opacity: bar.tip-opacity;
                visible: bar.tip-visible;
            }

            out property <string> tip-text: bar.tip-text;
            out property <length> tip-center: bar.tip-center;
            out property <length> tip-y: bar.tip-y;
            out property <float> tip-opacity: bar.tip-opacity;
            out property <bool> tip-visible: bar.tip-visible;
        }
    }
}

/// 按钮行里第 index 个按钮的中心：行内左边距 0、按钮间距 0；首项“全部”宽 114，
/// 其余按钮宽 79，第 i（i≥1）项占 [114 + 79*(i-1), 114 + 79*i)。
fn button_center(index: f32) -> LogicalPosition {
    let x = if index <= 0.0 {
        57.0
    } else {
        114.0 + 79.0 * (index - 1.0) + 39.5
    };
    LogicalPosition::new(x, 36.0)
}

/// 客户端按钮行：首项是“全部”，其后是有用量记录的软件（ui.md §4.1）。
fn client_items(ids: &[&str]) -> Vec<harness::ClientItem> {
    let mut items = vec![harness::ClientItem {
        plugin_id: "".into(),
        name: "全部".into(),
        badge: "".into(),
        color_idx: 0,
        cost: "$10".into(),
    }];
    for (index, id) in ids.iter().enumerate() {
        items.push(harness::ClientItem {
            plugin_id: (*id).into(),
            name: (*id).into(),
            badge: "EX".into(),
            color_idx: i32::try_from(index).unwrap_or(0) + 1,
            cost: "$10".into(),
        });
    }
    items
}

/// 设置按钮行内容并重新渲染：布局随模型变化，指针命中测试才准。
fn set_items(client_bar: &harness::ClientBarData, model: &Rc<VecModel<harness::ClientItem>>) {
    client_bar.set_items(ModelRc::from(Rc::clone(model)));
    render(&offscreen_adapter(), 351, 72);
}

/// 打开客户端按钮行的离屏窗口。
fn client_bar_window() -> harness::ClientBarHarness {
    install_platform();
    let window = harness::ClientBarHarness::new().unwrap();
    window.show().unwrap();
    window.window().set_size(LogicalSize::new(351.0, 72.0));
    render(&offscreen_adapter(), 351, 72);
    window
}

/// 在窗口坐标处按下指定鼠标按键。
fn press_button(
    window: &impl ComponentHandle,
    position: LogicalPosition,
    button: PointerEventButton,
) {
    window
        .window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
}

/// 在窗口坐标处按下左键。
fn press(window: &impl ComponentHandle, position: LogicalPosition) {
    press_button(window, position, PointerEventButton::Left);
}

/// 在窗口坐标处移动指针。
fn move_pointer(window: &impl ComponentHandle, position: LogicalPosition) {
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position });
}

/// 在窗口坐标处抬起指定鼠标按键。
fn release_button(
    window: &impl ComponentHandle,
    position: LogicalPosition,
    button: PointerEventButton,
) {
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}

/// 在窗口坐标处抬起左键。
fn release(window: &impl ComponentHandle, position: LogicalPosition) {
    release_button(window, position, PointerEventButton::Left);
}

/// 检查真正的点击命中、两个箭头的独立边界、固定列不可排序，以及插件减少后的夹紧。
fn pinned_all_and_directional_arrows() {
    with_frozen_clock(|advance| {
        let win = client_bar_window();
        let data = win.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee", "ff", "gg", "hh",
        ])));
        set_items(&data, &model);
        let selected = Rc::new(RefCell::new(Vec::new()));
        let seen = selected.clone();
        let weak = win.as_weak();
        data.on_plugin_selected(move |id| {
            seen.borrow_mut().push(id.to_string());
            weak.unwrap()
                .global::<harness::ClientBarData>()
                .set_selected_plugin_id(id);
        });
        let swaps = Rc::new(std::cell::Cell::new(0));
        let seen = swaps.clone();
        data.on_order_swapped(move |_, _| seen.set(seen.get() + 1));
        let draw = || {
            render(&offscreen_adapter(), 351, 72);
        };
        let click = |pos| {
            press(&win, pos);
            release(&win, pos);
            advance(200);
            draw();
        };
        let arrows = || (win.get_can_scroll_left(), win.get_can_scroll_right());
        let back = LogicalPosition::new(134., 36.);
        let next = LogicalPosition::new(331., 36.);

        assert_eq!(arrows(), (false, true));
        click(next);
        assert_eq!(arrows(), (true, true));
        assert!(selected.borrow().is_empty(), "翻动不改变筛选");
        click(button_center(1.));
        click(button_center(0.));
        click(button_center(1.));
        assert_eq!(
            selected.borrow().as_slice(),
            ["cc", "", "cc"],
            "固定的全部不能令插件区跳回起点"
        );

        // 横滚后，固定列下方的虚拟插件槽位不是拖放目标。
        press(&win, button_center(1.));
        move_pointer(&win, button_center(0.));
        assert!(data.get_drag_moved());
        assert_eq!(data.get_drop_index(), -1);
        release(&win, button_center(0.));
        assert_eq!(swaps.get(), 0);

        click(back);
        assert_eq!(arrows(), (false, true));
        click(next);
        click(next);
        click(next);
        assert_eq!(arrows(), (true, false));
        click(button_center(3.));
        assert_eq!(selected.borrow().last().unwrap(), "hh");
        click(button_center(0.));
        assert_eq!(arrows(), (true, false));

        // 同一模型放宽到内容完全容纳后归零，再缩窄应回到只有右箭头的起点。
        win.set_bar_width(800.);
        draw();
        assert_eq!(arrows(), (false, false));
        win.set_bar_width(351.);
        draw();
        assert_eq!(arrows(), (false, true));

        // 以真实命中区核对上下边缘：圆面外（含阴影）仍选中下方插件，圆面内只翻页。
        let hits = [23.5, 24.5, 47.5, 48.5].map(|y| {
            let before = selected.borrow().len();
            click(LogicalPosition::new(next.x, y));
            let hit = selected.borrow().len() == before;
            if win.get_can_scroll_left() {
                click(back);
            }
            hit
        });
        assert_eq!(hits, [false, true, true, false], "圆面在 72 px 行中居中");

        // 横向中心线上，左圆面为 [122, 146)，右圆面为 [319, 343)；外环不拦截点击。
        for (left, edges) in [
            (false, [318.5, 319.5, 342.5, 343.5]),
            (true, [121.5, 122.5, 145.5, 146.5]),
        ] {
            let hits = edges.map(|x| {
                if left != win.get_can_scroll_left() {
                    click(if left { next } else { back });
                }
                let before = selected.borrow().len();
                click(LogicalPosition::new(x, 36.));
                selected.borrow().len() == before
            });
            assert_eq!(hits, [false, true, true, false]);
        }

        // 单个插件和完全空的列表不应展示箭头或保留越界偏移。
        let short = Rc::new(VecModel::from(client_items(&["only"])));
        set_items(&data, &short);
        assert_eq!(arrows(), (false, false));
        click(button_center(1.));
        assert_eq!(selected.borrow().last().unwrap(), "only");
        set_items(&data, &Rc::new(VecModel::from(Vec::new())));
        assert_eq!(arrows(), (false, false));
    });
}

/// 在相同插件图案上读取圆面顶边，验证双向续接；退场的圆面仍可见但不再拦住选择。
fn directional_arrow_fades_and_releases_input() {
    with_frozen_clock(|advance| {
        let win = client_bar_window();
        let data = win.global::<harness::ClientBarData>();
        let theme = win.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        assert!((theme.get_client_arrow_opacity() - 0.90).abs() < f32::EPSILON);
        let model = Rc::new(VecModel::from(client_items(&["aa", "bb", "cc", "dd"])));
        set_items(&data, &model);
        let sample = || render_pixels(&offscreen_adapter(), 351, 72)[24 * 351 + 134].r;
        let scroll = |delta_y| {
            win.window().dispatch_event(WindowEvent::PointerScrolled {
                position: button_center(0.),
                delta_x: 0.,
                delta_y,
            });
        };
        let advance_until = |cond: &dyn Fn() -> bool| {
            for _ in 0..200 {
                if cond() {
                    return;
                }
                advance(1);
                let _ = sample();
            }
            panic!("等待滚动跨越阈值超时");
        };
        advance(500);
        let hidden = sample();
        // 使用 2 px 滚动：跨越 -1 phx 阈值时箭头开始进入，反向滚动也能在进入动画结束前触发退场。
        scroll(-2.);
        assert_eq!(sample(), hidden, "开始滚动时没有突然显形");
        advance_until(&|| win.get_can_scroll_left());
        assert_eq!(sample(), hidden, "开始进入时没有突然显形");
        advance(30);
        let entering = sample();
        assert!(entering < hidden, "进入动画进行中");
        scroll(2.);
        assert_eq!(sample(), entering, "中途反向前不跳变");
        advance_until(&|| !win.get_can_scroll_left());
        let turn_out = sample();
        assert!(turn_out <= entering, "进入尚未结束便转入退场");
        advance(60);
        let leaving = sample();
        assert!(turn_out < leaving && leaving < hidden, "退场保持中间帧");
        scroll(-2.);
        assert_eq!(sample(), leaving, "退场反向也不能跳变");
        advance(200);
        advance(200);
        let shown = sample();
        assert!(shown < turn_out, "进入也有中间帧");

        let selected = Rc::new(RefCell::new(String::new()));
        let seen = selected.clone();
        data.on_plugin_selected(move |id| *seen.borrow_mut() = id.to_string());
        scroll(2.);
        assert_eq!(sample(), shown);
        advance_until(&|| !win.get_can_scroll_left());
        assert_eq!(sample(), shown, "退场首帧保持完整不透明度");
        let pos = LogicalPosition::new(134., 36.);
        press(&win, pos);
        release(&win, pos);
        assert_eq!(&*selected.borrow(), "aa", "退场首帧即由下层插件接收");
        move_pointer(&win, button_center(0.));
        let _ = sample();
        advance(500);
        assert_eq!(sample(), hidden, "完全退场后露出原背景");
    });
}

// 与宿主一样先删尾槽、再替换第一格内容；“全部”没有重新选中事件也不能丢强调条。
fn shrinking_plugin_model_keeps_all_selected() {
    with_frozen_clock(|advance| {
        let win = client_bar_window();
        let data = win.global::<harness::ClientBarData>();
        let theme = win.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let model = Rc::new(VecModel::from(client_items(&["beta", "alpha"])));
        set_items(&data, &model);
        let alpha = model.row_data(2).unwrap();
        let indicator = || {
            let frame = render_pixels(&offscreen_adapter(), 351, 72);
            color_span_in_row(&frame, 351, 71, to_rgb(theme.get_charge()))
        };
        assert_eq!(indicator(), Some((0, 113)));
        model.remove(2);
        model.set_row_data(1, alpha);
        let _ = indicator();
        advance(500);
        assert_eq!(indicator(), Some((0, 113)));
    });
}

/// 偏移非零时，从固定列跨到可见的首个插件（以及返回）共用连续的屏幕坐标。
fn scrolled_selection_crosses_the_pinned_seam() {
    with_frozen_clock(|advance| {
        let win = client_bar_window();
        let data = win.global::<harness::ClientBarData>();
        let theme = win.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let charge = to_rgb(theme.get_charge());
        let model = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee", "ff", "gg", "hh",
        ])));
        set_items(&data, &model);
        win.window().dispatch_event(WindowEvent::PointerScrolled {
            position: button_center(0.),
            delta_x: 0.,
            delta_y: -1000.,
        });
        advance(120);
        render(&offscreen_adapter(), 351, 72);
        assert!(win.get_can_scroll_left() && !win.get_can_scroll_right());
        for target in ["ff", ""] {
            data.set_selected_plugin_id(target.into());
            render(&offscreen_adapter(), 351, 72);
            advance(165);
            let frame = render_pixels(&offscreen_adapter(), 351, 72);
            let (left, right) =
                color_span_in_row(&frame, 351, 71, charge).expect("过渡中不可丢失强调条");
            assert!(
                left.abs_diff(57) <= 1 && right.abs_diff(153) <= 1,
                "{target}: {left}..={right}"
            );
            assert!(
                frame[71 * 351 + left..=71 * 351 + right]
                    .iter()
                    .all(|p| *p == charge),
                "固定区边界处不可断开"
            );
            advance(335);
            render(&offscreen_adapter(), 351, 72);
        }
    });
}

fn small_pointer_movement_is_still_a_click() {
    let window = client_bar_window();
    let client_bar = window.global::<harness::ClientBarData>();
    let model = Rc::new(VecModel::from(client_items(&[
        "example-alpha",
        "example-beta",
    ])));
    set_items(&client_bar, &model);

    let selected = Rc::new(RefCell::new(Vec::<String>::new()));
    let swapped = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    {
        let selected = Rc::clone(&selected);
        client_bar.on_plugin_selected(move |id| selected.borrow_mut().push(id.to_string()));
    }
    {
        let swapped = Rc::clone(&swapped);
        client_bar.on_order_swapped(move |first, second| {
            swapped
                .borrow_mut()
                .push((first.to_string(), second.to_string()));
        });
    }

    // 位移未超过阈值：松手按点击处理
    press(&window, button_center(1.0));
    assert_eq!(client_bar.get_drag_index(), 1, "按下的是第一个软件按钮");
    move_pointer(
        &window,
        LogicalPosition::new(button_center(1.0).x + 3.0, button_center(1.0).y),
    );
    assert!(!client_bar.get_drag_moved(), "3 px 位移不算拖拽");
    release(
        &window,
        LogicalPosition::new(button_center(1.0).x + 3.0, button_center(1.0).y),
    );
    assert_eq!(selected.borrow().len(), 1, "小位移仍触发一次选中");
    assert_eq!(selected.borrow()[0], "example-alpha");
    assert!(swapped.borrow().is_empty(), "小位移不交换位置");

    // 位移超过阈值：不再按点击处理
    press(&window, button_center(1.0));
    move_pointer(
        &window,
        LogicalPosition::new(button_center(1.0).x + 10.0, button_center(1.0).y),
    );
    assert!(client_bar.get_drag_moved(), "10 px 位移算拖拽");
    release(
        &window,
        LogicalPosition::new(button_center(1.0).x + 10.0, button_center(1.0).y),
    );
    assert_eq!(selected.borrow().len(), 1, "拖拽不再触发选中");
    assert!(swapped.borrow().is_empty(), "落在同一个按钮上不交换");

    // 落点按按钮行坐标计算：指针停在目标按钮中心右侧 30 px（仍在 79 宽的按钮内）时，
    // 落点与拖到该按钮中心相同，交换的是同一对按钮
    press(&window, button_center(1.0));
    move_pointer(
        &window,
        LogicalPosition::new(button_center(2.0).x + 30.0, button_center(2.0).y),
    );
    assert!(client_bar.get_drag_moved());
    assert_eq!(
        client_bar.get_drop_index(),
        2,
        "按钮中心右侧 30 px 仍落在第二个软件按钮上"
    );
    release(
        &window,
        LogicalPosition::new(button_center(2.0).x + 30.0, button_center(2.0).y),
    );
    assert_eq!(swapped.borrow().len(), 1, "与拖到按钮中心时交换同一对按钮");
    assert_eq!(swapped.borrow()[0].0, "example-alpha");
    assert_eq!(swapped.borrow()[0].1, "example-beta");
}

fn drag_is_cancelled_when_the_row_shrinks_before_release() {
    let window = client_bar_window();
    let client_bar = window.global::<harness::ClientBarData>();
    let model = Rc::new(VecModel::from(client_items(&[
        "example-alpha",
        "example-beta",
    ])));
    set_items(&client_bar, &model);

    let swapped = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    {
        let swapped = Rc::clone(&swapped);
        client_bar.on_order_swapped(move |first, second| {
            swapped
                .borrow_mut()
                .push((first.to_string(), second.to_string()));
        });
    }

    // 按下第一个软件按钮，拖到第二个上
    press(&window, button_center(1.0));
    assert_eq!(client_bar.get_drag_index(), 1);
    move_pointer(&window, button_center(2.0));
    assert!(client_bar.get_drag_moved());
    assert_eq!(client_bar.get_drop_index(), 2, "落点是第二个软件按钮");

    // 拖动期间一次扫描让按钮行变少（client_bar.rs 的 sync_rows：同一个模型里删掉一行）
    model.remove(2);
    render(&offscreen_adapter(), 351, 72);
    assert_eq!(client_bar.get_drag_index(), 1, "拖动仍在进行");

    // 松手时落点下标已越界：取消这次拖拽，不触发换位回调
    release(&window, button_center(2.0));
    assert_eq!(client_bar.get_drag_index(), -1, "松手后拖拽结束");
    assert_eq!(client_bar.get_drop_index(), -1);
    assert!(swapped.borrow().is_empty(), "越界时不触发换位回调");
    let replacement = client_items(&["example-replaced", "example-beta"]);
    model.set_vec(client_items(&["example-alpha", "example-beta"]));
    render(&offscreen_adapter(), 351, 72);
    press(&window, button_center(1.0));
    move_pointer(&window, button_center(2.0));
    model.set_row_data(1, replacement[1].clone());
    render(&offscreen_adapter(), 351, 72);
    release(&window, button_center(2.0));
    assert!(swapped.borrow().is_empty(), "未换位的新 ID 不可代替被拖项");
}

/// 左右边界、已滚动/未滚动、边缘计时器触发前后的真实控件释放。
fn drop_outside_visible_viewport_never_writes_order() {
    let advance = |ms| {
        CLOCK_OFFSET.set(CLOCK_OFFSET.get() + ms);
        slint::platform::update_timers_and_animations();
    };
    for scrolled in [false, true] {
        for right in [false, true] {
            for tick in [false, true] {
                let win = client_bar_window();
                let model = Rc::new(VecModel::from(client_items(&[
                    "aa", "bb", "cc", "dd", "ee", "ff", "gg", "hh",
                ])));
                let data = win.global::<harness::ClientBarData>();
                set_items(&data, &model);
                let writes = Rc::new(std::cell::Cell::new(0));
                let seen = writes.clone();
                data.on_order_swapped(move |_, _| seen.set(seen.get() + 1));
                assert_eq!(win.get_viewport_width(), 351.);
                win.window().dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(129., 36.),
                    delta_x: 0.,
                    delta_y: 1000.,
                });
                advance(120);
                render(&offscreen_adapter(), 351, 72);
                if scrolled {
                    win.window().dispatch_event(WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(129., 36.),
                        delta_x: 0.,
                        delta_y: -180.,
                    });
                    advance(120);
                    render(&offscreen_adapter(), 351, 72);
                }
                let at = |x| LogicalPosition::new(x, 36.);
                press(&win, at(174.));
                assert_eq!(
                    data.get_drag_index(),
                    if scrolled { 4 } else { 1 },
                    "视口偏移未生效：scrolled={scrolled}, right={right}, tick={tick}, content-x={}",
                    data.get_drag_x()
                );
                move_pointer(&win, at(if right { 346. } else { 4. }));
                if tick {
                    advance(48);
                }
                let outside = at(if right { 379. } else { -12. });
                move_pointer(&win, outside);
                assert!(!data.get_drag_inside(), "x 出界不是有效落点");
                let last_x = data.get_drag_x();
                advance(64);
                assert_eq!(last_x, data.get_drag_x(), "视口外不能继续自动滚动");
                assert_eq!(data.get_drop_index(), -1);
                release(&win, outside);
                assert_eq!(data.get_drag_index(), -1);
                assert_eq!(writes.get(), 0, "拖出可视行松手不可写排序");
            }
        }
    }
}

/// 纵向 40% 有效范围边界（含标题栏）、离范围回位、返回继续拖动、窗口高度变化与 Esc 后不恢复。
fn drag_valid_range_40_percent_and_resume() {
    with_frozen_clock(|advance| {
        let win = client_bar_window();
        let theme = win.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let alpha_color = to_rgb(theme.get_cat_2());
        let data = win.global::<harness::ClientBarData>();
        // 按钮宽 114 / 79
        assert_eq!(data.get_all_button_width(), 114.0);
        assert_eq!(data.get_button_width(), 79.0);
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
            "example-gamma",
        ])));
        set_items(&data, &model);
        data.set_selected_plugin_id("".into());
        win.set_sim_window_height(732.0);
        render(&offscreen_adapter(), 351, 72);

        let selected = Rc::new(RefCell::new(Vec::<String>::new()));
        let swapped = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        {
            let selected = Rc::clone(&selected);
            data.on_plugin_selected(move |id| selected.borrow_mut().push(id.to_string()));
        }
        {
            let swapped = Rc::clone(&swapped);
            data.on_order_swapped(move |first, second| {
                swapped
                    .borrow_mut()
                    .push((first.to_string(), second.to_string()));
            });
        }

        // 1a. y = 292（≤ 732 * 0.4 = 292.8）仍在有效范围内，松手保存顺序
        press(&win, button_center(1.0));
        move_pointer(&win, LogicalPosition::new(button_center(2.0).x, 292.0));
        assert!(data.get_drag_inside(), "y=292 应在 40% 有效范围内");
        assert_eq!(data.get_drop_index(), 2);
        release(&win, LogicalPosition::new(button_center(2.0).x, 292.0));
        assert_eq!(
            *swapped.borrow(),
            [("example-alpha".to_owned(), "example-beta".to_owned())]
        );
        swapped.borrow_mut().clear();
        selected.borrow_mut().clear();

        // 1b. y = 293（> 732 * 0.4 = 292.8）离开范围，松手不排序也不触发点击
        press(&win, button_center(1.0));
        move_pointer(&win, LogicalPosition::new(button_center(2.0).x, 293.0));
        assert!(!data.get_drag_inside(), "y=293 应超出 40% 有效范围");
        assert_eq!(data.get_drop_index(), -1);
        release(&win, LogicalPosition::new(button_center(2.0).x, 293.0));
        assert!(swapped.borrow().is_empty(), "范围外松手不得保存顺序");
        assert!(selected.borrow().is_empty(), "范围外松手不得触发点击");

        // 1c. y = 0 在范围内，y = -1 在范围外
        press(&win, button_center(1.0));
        move_pointer(&win, LogicalPosition::new(button_center(2.0).x, 0.0));
        assert!(data.get_drag_inside(), "y=0 应在有效范围内");
        move_pointer(&win, LogicalPosition::new(button_center(2.0).x, -1.0));
        assert!(!data.get_drag_inside(), "y=-1 应在有效范围外");
        release(&win, LogicalPosition::new(button_center(2.0).x, -1.0));
        assert!(swapped.borrow().is_empty());
        assert!(selected.borrow().is_empty());

        // 2. 离开范围平滑归位，未松手再返回范围内从当前位置平滑接回并成功保存
        advance(250);
        press(&win, button_center(1.0));
        move_pointer(&win, button_center(2.0));
        advance(200);
        let dragged_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let dragged_x = icon_center_x(&dragged_frame, 351, 114..279, alpha_color)
            .expect("拖动到位时应找到 example-alpha");
        assert!((dragged_x - button_center(2.0).x).abs() <= 2.0);

        move_pointer(&win, LogicalPosition::new(button_center(2.0).x, 350.0));
        assert!(!data.get_drag_inside());
        assert_eq!(data.get_drop_index(), -1);
        advance(40);
        let away_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let away_x = icon_center_x(&away_frame, 351, 114..279, alpha_color)
            .expect("离开范围回滑中途应找到 example-alpha");
        assert!(
            away_x > button_center(1.0).x + 6.0 && away_x < button_center(2.0).x - 6.0,
            "离开范围 40 ms 时应处于回原位途中：away_x={away_x}"
        );

        // 未松手回到范围内：接续当下位置不跳变，并能最终完成排序
        move_pointer(&win, button_center(2.0));
        assert!(data.get_drag_inside());
        assert_eq!(data.get_drop_index(), 2);
        let resume_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let resume_x = icon_center_x(&resume_frame, 351, 114..279, alpha_color)
            .expect("返回范围当帧应找到 example-alpha");
        assert!(
            (resume_x - away_x).abs() <= 4.0,
            "返回范围瞬间不得跳变：away={away_x}, resume={resume_x}"
        );
        advance(200);
        let settled_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let settled_x = icon_center_x(&settled_frame, 351, 114..279, alpha_color)
            .expect("接回动画结束后应回到指针下方");
        assert!((settled_x - button_center(2.0).x).abs() <= 2.0);
        release(&win, button_center(2.0));
        assert_eq!(
            *swapped.borrow(),
            [("example-alpha".to_owned(), "example-beta".to_owned())]
        );
        swapped.borrow_mut().clear();

        // 3. 拖动中窗口高度缩小导致当前指针落到 40% 之外，按新高度判定
        advance(250);
        press(&win, button_center(1.0));
        move_pointer(&win, LogicalPosition::new(button_center(2.0).x, 250.0));
        assert!(data.get_drag_inside());
        win.set_sim_window_height(500.0);
        render(&offscreen_adapter(), 351, 72);
        assert!(
            !data.get_drag_inside(),
            "窗口高度变为 500 后 y=250（> 200）应判定为离开范围"
        );
        assert_eq!(data.get_drop_index(), -1);
        release(&win, LogicalPosition::new(button_center(2.0).x, 250.0));
        assert!(swapped.borrow().is_empty());
        win.set_sim_window_height(732.0);

        // 4. Esc 取消后回到范围内不恢复，松手也不触发点击或排序
        advance(250);
        press(&win, button_center(1.0));
        move_pointer(&win, button_center(2.0));
        assert!(data.get_drag_moved());
        data.invoke_cancel_drag();
        move_pointer(&win, LogicalPosition::new(button_center(2.0).x, 350.0));
        move_pointer(&win, button_center(2.0));
        assert_eq!(data.get_drag_index(), -1, "Esc 取消后回到范围不得恢复拖动");
        assert!(!data.get_drag_moved());
        assert_eq!(data.get_drop_index(), -1);
        release(&win, button_center(2.0));
        assert!(swapped.borrow().is_empty());
        assert!(selected.borrow().is_empty());

        // 5. 纵向离开 40% 范围时边缘自动滚动立即停止
        let many = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee", "ff", "gg", "hh",
        ])));
        set_items(&data, &many);
        press(&win, button_center(1.0));
        move_pointer(&win, LogicalPosition::new(346.0, 36.0));
        assert!(data.get_drag_inside());
        advance(48);
        let scrolled_x = data.get_drag_x();
        move_pointer(&win, LogicalPosition::new(346.0, 350.0));
        assert!(!data.get_drag_inside());
        let stopped_x = data.get_drag_x();
        advance(64);
        assert_eq!(
            data.get_drag_x(),
            stopped_x,
            "纵向离开 40% 范围后自动滚动必须停止：scrolled={scrolled_x}, stopped={stopped_x}"
        );
        release(&win, LogicalPosition::new(346.0, 350.0));
        assert!(swapped.borrow().is_empty());
    });
}

fn to_rgb(color: slint::Color) -> Rgb8Pixel {
    Rgb8Pixel {
        r: color.red(),
        g: color.green(),
        b: color.blue(),
    }
}

fn with_frozen_clock(f: impl FnOnce(&dyn Fn(u64))) {
    let start = Offscreen.duration_since_start();
    FROZEN_CLOCK.set(Some(start));
    let advance = |ms: u64| {
        FROZEN_CLOCK.set(Some(
            FROZEN_CLOCK.get().unwrap() + Duration::from_millis(ms),
        ));
        slint::platform::update_timers_and_animations();
    };
    f(&advance);
    let virtual_end = FROZEN_CLOCK.replace(None).unwrap();
    let ahead = virtual_end
        .saturating_sub(Offscreen.duration_since_start())
        .as_millis() as u64;
    CLOCK_OFFSET.set(CLOCK_OFFSET.get() + ahead + 1);
}

fn color_span_in_row(
    frame: &[Rgb8Pixel],
    width: usize,
    y: usize,
    target: Rgb8Pixel,
) -> Option<(usize, usize)> {
    let row = &frame[y * width..(y + 1) * width];
    let left = row.iter().position(|&px| px == target)?;
    let right = row.iter().rposition(|&px| px == target)?;
    Some((left, right))
}

fn color_x_bounds_in_rect(
    frame: &[Rgb8Pixel],
    width: usize,
    x_range: std::ops::Range<usize>,
    y_range: std::ops::Range<usize>,
    target: Rgb8Pixel,
) -> Option<(usize, usize)> {
    let mut left = None;
    let mut right = None;
    for y in y_range {
        for x in x_range.clone() {
            if frame[y * width + x] == target {
                left = Some(left.map_or(x, |current: usize| current.min(x)));
                right = Some(right.map_or(x, |current: usize| current.max(x)));
            }
        }
    }
    Some((left?, right?))
}

fn bar_and_fill_state(
    frame: &[Rgb8Pixel],
    charge: Rgb8Pixel,
    fill: Rgb8Pixel,
) -> ((usize, usize), Option<(usize, usize)>, usize) {
    let bar_span = color_span_in_row(frame, 351, 71, charge).expect("底部应始终绘制强调条");
    let fill_span = color_span_in_row(frame, 351, 68, fill);
    let probe_left = bar_span.0.saturating_add(1).min(350);
    let probe_right = bar_span.1.saturating_sub(1);
    let height = (0..70)
        .filter(|&y| frame[y * 351 + probe_left] == fill || frame[y * 351 + probe_right] == fill)
        .count();
    (bar_span, fill_span, height)
}

fn direct_selection_frame(selected_id: &str) -> (Vec<Rgb8Pixel>, (usize, usize), usize) {
    let window = client_bar_window();
    let theme = window.global::<harness::Theme>();
    theme.set_mode(harness::ThemeMode::Light);
    let charge = to_rgb(theme.get_charge());
    let fill = to_rgb(theme.get_select_soft());
    let client_bar = window.global::<harness::ClientBarData>();
    client_bar.set_selected_plugin_id(selected_id.into());
    let model = Rc::new(VecModel::from(client_items(&[
        "example-alpha",
        "example-beta",
    ])));
    set_items(&client_bar, &model);
    let frame = render_pixels(&offscreen_adapter(), 351, 72);
    let (bar_span, _, height) = bar_and_fill_state(&frame, charge, fill);
    (frame, bar_span, height)
}

/// 独立二分法求解 cubic-bezier(x1, 0, x2, 1) 在 t 处的曲线值（t 截到 [0, 1]）。
fn cubic_bezier_bisect(t: f64, x1: f64, x2: f64) -> f64 {
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }
    let bez_x = |s: f64| {
        let k = 1.0 - s;
        3.0 * k * k * s * x1 + 3.0 * k * s * s * x2 + s * s * s
    };
    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    for _ in 0..64 {
        let mid = 0.5 * (lo + hi);
        if bez_x(mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let s = 0.5 * (lo + hi);
    let k = 1.0 - s;
    3.0 * k * s * s + s * s * s
}

fn expected_curve_io(t: f64) -> f64 {
    cubic_bezier_bisect(t, 0.42, 0.58)
}

fn expected_curve_out(t: f64) -> f64 {
    cubic_bezier_bisect(t, 0.0, 0.58)
}

fn expected_curve_in(t: f64) -> f64 {
    cubic_bezier_bisect(t, 0.42, 1.0)
}

fn easing_curves_match_bisection() {
    let window = client_bar_window();
    let easing = window.global::<harness::Easing>();
    // 端点精确返回 0 与 1，越界输入截到 [0, 1]。
    for (label, value, expected) in [
        ("curve_io(0)", easing.invoke_curve_io(0.0), 0.0),
        ("curve_io(1)", easing.invoke_curve_io(1.0), 1.0),
        ("curve_io(-0.5)", easing.invoke_curve_io(-0.5), 0.0),
        ("curve_io(1.5)", easing.invoke_curve_io(1.5), 1.0),
        ("curve_out(0)", easing.invoke_curve_out(0.0), 0.0),
        ("curve_out(1)", easing.invoke_curve_out(1.0), 1.0),
        ("curve_out(-0.5)", easing.invoke_curve_out(-0.5), 0.0),
        ("curve_out(1.5)", easing.invoke_curve_out(1.5), 1.0),
        ("curve_in(0)", easing.invoke_curve_in(0.0), 0.0),
        ("curve_in(1)", easing.invoke_curve_in(1.0), 1.0),
        ("curve_in(-0.5)", easing.invoke_curve_in(-0.5), 0.0),
        ("curve_in(1.5)", easing.invoke_curve_in(1.5), 1.0),
    ] {
        assert_eq!(value, expected, "{label} 应精确返回 {expected}");
    }
    // 0, 0.1, ..., 1.0 与独立二分法误差不超过 0.001。
    for i in 0..=10 {
        let t = (i as f64) / 10.0;
        let tf = t as f32;
        for (name, actual, expected) in [
            ("curve_io", easing.invoke_curve_io(tf), expected_curve_io(t)),
            (
                "curve_out",
                easing.invoke_curve_out(tf),
                expected_curve_out(t),
            ),
            ("curve_in", easing.invoke_curve_in(tf), expected_curve_in(t)),
        ] {
            assert!(
                actual.is_finite() && (0.0..=1.0).contains(&actual),
                "{name}({t:.1}) 越界或非有限：{actual}"
            );
            assert!(
                (f64::from(actual) - expected).abs() <= 0.001,
                "{name}({t:.1}) 与二分法误差过大：actual={actual}, expected={expected}"
            );
        }
    }
    // curve_in 在 t 接近 1 处导数趋近 0，不产生 NaN 或越界。
    for t in [0.99_f64, 0.999, 0.9999, 0.999999] {
        let actual = easing.invoke_curve_in(t as f32);
        let expected = expected_curve_in(t);
        assert!(
            actual.is_finite() && (0.0..=1.0).contains(&actual),
            "curve_in({t}) 越界或非有限：{actual}"
        );
        assert!(
            (f64::from(actual) - expected).abs() <= 0.001,
            "curve_in({t}) 与二分法误差过大：actual={actual}, expected={expected}"
        );
    }
}

fn selection_transition_keeps_bar_and_fill_aligned_and_dips_height() {
    let (direct_all_frame, direct_all_bar, _) = direct_selection_frame("");
    let (direct_alpha_frame, direct_alpha_bar, _) = direct_selection_frame("example-alpha");
    let (direct_beta_frame, direct_beta_bar, direct_beta_height) =
        direct_selection_frame("example-beta");
    assert!(direct_beta_height >= 68, "直接选中时选中底应为满高");

    // 全部(x=0,w=114) -> beta(x=193,w=79) 在给定时刻的期望底边范围与填充高度（不含底边 2px 强调条）。
    let expected_bar_span = |elapsed_ms: f64| -> (isize, isize) {
        let eased = expected_curve_io((elapsed_ms / 330.0).clamp(0.0, 1.0));
        let x = 193.0 * eased;
        let w = 114.0 + (79.0 - 114.0) * eased;
        (x.round() as isize, (x + w).round() as isize - 1)
    };
    let expected_fill_height = |elapsed_ms: f64| -> isize {
        let fill = if elapsed_ms < 330.0 {
            if elapsed_ms >= 90.0 {
                0.0
            } else {
                1.0 - expected_curve_in(elapsed_ms / 90.0)
            }
        } else {
            expected_curve_out(((elapsed_ms - 330.0) / 140.0).clamp(0.0, 1.0))
        };
        let raw = (72.0 * fill).round() as isize;
        (raw - 2).max(0)
    };

    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let charge = to_rgb(theme.get_charge());
        let fill = to_rgb(theme.get_select_soft());
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);
        client_bar.set_selected_plugin_id("".into());
        let initial_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let (initial_bar, _, initial_height) = bar_and_fill_state(&initial_frame, charge, fill);
        assert_eq!(initial_bar, direct_all_bar);
        assert!(initial_height >= 68);

        client_bar.set_selected_plugin_id("example-beta".into());
        let start_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let (bar_0, _, h_0) = bar_and_fill_state(&start_frame, charge, fill);
        assert_eq!(bar_0, initial_bar, "点击当帧底边尚未跳变");
        assert!(h_0 >= 68, "点击当帧选中底仍为满高");

        // 45 ms：底边已开始滑动，选中底与底边横向范围一致且符合标准曲线。
        advance(45);
        let frame_45 = render_pixels(&offscreen_adapter(), 351, 72);
        let (bar_45, fill_45, h_45) = bar_and_fill_state(&frame_45, charge, fill);
        let fill_45 = fill_45.expect("45 ms 时选中底仍应可见");
        assert!(
            bar_45.0 > initial_bar.0 && bar_45.0 < direct_beta_bar.0,
            "45 ms 时底边应已移动且未到位：initial={initial_bar:?}, bar_45={bar_45:?}, target={direct_beta_bar:?}"
        );
        let exp_bar_45 = expected_bar_span(45.0);
        let exp_h_45 = expected_fill_height(45.0);
        assert!(
            (bar_45.0 as isize - exp_bar_45.0).abs() <= 1
                && (bar_45.1 as isize - exp_bar_45.1).abs() <= 1,
            "45 ms 时底边位置应符合 curve_io：actual={bar_45:?}, expected={exp_bar_45:?}"
        );
        assert!(
            (fill_45.0 as isize - bar_45.0 as isize).abs() <= 1
                && (fill_45.1 as isize - bar_45.1 as isize).abs() <= 1,
            "45 ms 时选中底与底边的横向范围应一致：bar={bar_45:?}, fill={fill_45:?}"
        );
        assert!(
            h_45 > 0 && h_45 < h_0,
            "45 ms 时选中底高度应介于两端之间：h_45={h_45}, h_0={h_0}"
        );
        assert!(
            (h_45 as isize - exp_h_45).abs() <= 1,
            "45 ms 时选中底高度应符合 curve_in：actual={h_45}, expected={exp_h_45}"
        );

        // 90 ms：收缩阶段结束，底边继续滑动，选中底已收到底边。
        advance(45);
        let frame_90 = render_pixels(&offscreen_adapter(), 351, 72);
        let (bar_90, _, h_90) = bar_and_fill_state(&frame_90, charge, fill);
        let exp_bar_90 = expected_bar_span(90.0);
        assert!(
            bar_90.0 > bar_45.0 && bar_90.0 < direct_beta_bar.0,
            "90 ms 时底边应继续向右滑动：bar_45={bar_45:?}, bar_90={bar_90:?}, target={direct_beta_bar:?}"
        );
        assert!(
            (bar_90.0 as isize - exp_bar_90.0).abs() <= 1
                && (bar_90.1 as isize - exp_bar_90.1).abs() <= 1,
            "90 ms 时底边位置应符合 curve_io：actual={bar_90:?}, expected={exp_bar_90:?}"
        );
        assert_eq!(h_90, 0, "90 ms 时选中底应已收缩到底");

        // 165 ms：底边按 curve_io 滑动到中点，选中底保持收到底边。
        advance(75);
        let frame_165 = render_pixels(&offscreen_adapter(), 351, 72);
        let (bar_165, _, h_165) = bar_and_fill_state(&frame_165, charge, fill);
        let exp_bar_165 = expected_bar_span(165.0);
        assert!(
            (bar_165.0 as isize - exp_bar_165.0).abs() <= 1
                && (bar_165.1 as isize - exp_bar_165.1).abs() <= 1,
            "165 ms 时底边位置应符合 curve_io：actual={bar_165:?}, expected={exp_bar_165:?}"
        );
        assert_eq!(h_165, 0, "165 ms 时选中底应保持收到底");

        // 330 ms：底边到位，选中底尚未展开。
        advance(165);
        let frame_330 = render_pixels(&offscreen_adapter(), 351, 72);
        let (bar_330, _, h_330) = bar_and_fill_state(&frame_330, charge, fill);
        assert_eq!(
            bar_330, direct_beta_bar,
            "330 ms 时底边应已到位：actual={bar_330:?}, target={direct_beta_bar:?}"
        );
        assert_eq!(h_330, 0, "330 ms 时选中底尚未展开");

        // 400 ms：底边保持到位，选中底按 curve_out 处于展开途中。
        advance(70);
        let frame_400 = render_pixels(&offscreen_adapter(), 351, 72);
        let (bar_400, _, h_400) = bar_and_fill_state(&frame_400, charge, fill);
        let exp_h_400 = expected_fill_height(400.0);
        assert_eq!(bar_400, direct_beta_bar);
        assert!(
            h_400 > 0 && h_400 < direct_beta_height,
            "400 ms 时选中底应处于展开途中：h_400={h_400}, full={direct_beta_height}"
        );
        assert!(
            (h_400 as isize - exp_h_400).abs() <= 1,
            "400 ms 时选中底高度应符合 curve_out：actual={h_400}, expected={exp_h_400}"
        );

        // 470 ms：与直接选中的静止画面逐像素相同，且不再请求重绘。
        advance(70);
        let frame_470 = render_pixels(&offscreen_adapter(), 351, 72);
        assert!(
            frame_470 == direct_beta_frame,
            "470 ms 后应与直接选中的静止画面逐像素相同"
        );
        advance(50);
        let mut scratch = vec![Rgb8Pixel::default(); 351 * 72];
        let redrew = offscreen_adapter().draw_if_needed(|renderer| {
            renderer.render(&mut scratch, 351);
        });
        assert!(!redrew, "选中动画结束后不应再请求重绘");

        // 途中改选（收缩阶段）：从当前位置与当前高度连续接续，重新收缩到底后再展开。
        client_bar.set_selected_plugin_id("".into());
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        advance(45);
        let before_switch_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let (before_bar, _, before_h) = bar_and_fill_state(&before_switch_frame, charge, fill);
        assert!(
            before_h > 0 && before_h < h_0,
            "改选前应处于收缩途中：before_h={before_h}, h_0={h_0}"
        );
        assert!(
            before_bar.0 < direct_beta_bar.0,
            "改选前底边应已离开目标：before_bar={before_bar:?}, beta={direct_beta_bar:?}"
        );

        client_bar.set_selected_plugin_id("example-alpha".into());
        let after_switch_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let (after_bar, _, after_h) = bar_and_fill_state(&after_switch_frame, charge, fill);
        assert!(
            (after_bar.0 as isize - before_bar.0 as isize).abs() <= 1
                && (after_bar.1 as isize - before_bar.1 as isize).abs() <= 1,
            "途中改选底边横向位置应连续：before={before_bar:?}, after={after_bar:?}"
        );
        assert!(
            (after_h as isize - before_h as isize).abs() <= 1,
            "途中改选选中底高度应连续：before={before_h}, after={after_h}"
        );
        advance(45);
        let mid_retarget = render_pixels(&offscreen_adapter(), 351, 72);
        let (_, _, mid_retarget_h) = bar_and_fill_state(&mid_retarget, charge, fill);
        assert!(
            mid_retarget_h > 0 && mid_retarget_h < after_h,
            "改选后 45 ms 应继续收缩：after={after_h}, mid={mid_retarget_h}"
        );
        advance(45);
        let flat_retarget = render_pixels(&offscreen_adapter(), 351, 72);
        let (_, _, flat_retarget_h) = bar_and_fill_state(&flat_retarget, charge, fill);
        assert_eq!(flat_retarget_h, 0, "改选后 90 ms 应收缩到底");
        advance(240);
        let arrived_retarget = render_pixels(&offscreen_adapter(), 351, 72);
        let (arrived_bar, _, arrived_h) = bar_and_fill_state(&arrived_retarget, charge, fill);
        assert_eq!(arrived_bar, direct_alpha_bar, "改选后 330 ms 底边应到位");
        assert_eq!(arrived_h, 0, "改选后 330 ms 选中底尚未展开");
        advance(140);
        let done_retarget = render_pixels(&offscreen_adapter(), 351, 72);
        assert!(
            done_retarget == direct_alpha_frame,
            "改选后 470 ms 应与直接选中 example-alpha 的静止画面逐像素相同"
        );

        // 途中改选（滑动阶段，选中底已收到底）：位置连续，保持底部直到新位置到位再展开。
        client_bar.set_selected_plugin_id("example-beta".into());
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        advance(165);
        let mid_slide_before = render_pixels(&offscreen_adapter(), 351, 72);
        let (slide_before_bar, _, slide_before_h) =
            bar_and_fill_state(&mid_slide_before, charge, fill);
        assert_eq!(slide_before_h, 0);
        assert!(
            slide_before_bar.0 > direct_alpha_bar.0 && slide_before_bar.0 < direct_beta_bar.0,
            "165 ms 时应处于滑动途中：{slide_before_bar:?}"
        );
        client_bar.set_selected_plugin_id("".into());
        let mid_slide_after = render_pixels(&offscreen_adapter(), 351, 72);
        let (slide_after_bar, _, slide_after_h) =
            bar_and_fill_state(&mid_slide_after, charge, fill);
        assert!(
            (slide_after_bar.0 as isize - slide_before_bar.0 as isize).abs() <= 1
                && (slide_after_bar.1 as isize - slide_before_bar.1 as isize).abs() <= 1,
            "滑动途中改选底边横向位置应连续：before={slide_before_bar:?}, after={slide_after_bar:?}"
        );
        assert_eq!(slide_after_h, 0);
        advance(330);
        let back_arrived = render_pixels(&offscreen_adapter(), 351, 72);
        let (back_bar, _, back_h) = bar_and_fill_state(&back_arrived, charge, fill);
        assert_eq!(back_bar, direct_all_bar);
        assert_eq!(back_h, 0);
        advance(140);
        let back_done = render_pixels(&offscreen_adapter(), 351, 72);
        assert!(
            back_done == direct_all_frame,
            "滑动途中改选回到全部后 470 ms 应与直接选中逐像素相同"
        );

        // 途中再次点击同一目标项不重播。
        let weak = window.as_weak();
        client_bar.on_plugin_selected(move |id| {
            weak.unwrap()
                .global::<harness::ClientBarData>()
                .set_selected_plugin_id(id);
        });
        client_bar.set_selected_plugin_id("example-beta".into());
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        advance(165);
        press(&window, button_center(2.0));
        release(&window, button_center(2.0));
        render(&offscreen_adapter(), 351, 72);
        advance(165);
        let same_target_330 = render_pixels(&offscreen_adapter(), 351, 72);
        let (same_bar, _, same_h) = bar_and_fill_state(&same_target_330, charge, fill);
        assert_eq!(same_bar, direct_beta_bar, "点同一项不应重播滑动");
        assert_eq!(same_h, 0);
        advance(140);
        let same_done = render_pixels(&offscreen_adapter(), 351, 72);
        assert!(same_done == direct_beta_frame);

        // 减少动画时直接到位（先将指针移开按钮 2，避免取消选中后出现悬停底色影响逐像素比较）。
        theme.set_reduce_motion(true);
        move_pointer(&window, LogicalPosition::new(0.0, 0.0));
        render(&offscreen_adapter(), 351, 72);
        client_bar.set_selected_plugin_id("".into());
        let reduced_frame = render_pixels(&offscreen_adapter(), 351, 72);
        assert!(
            reduced_frame == direct_all_frame,
            "减少动画时切换应直接到位"
        );
    });
}

/// A row-only harness would miss clipping by the real overview header or titlebar.
fn main_window_drag_border_crosses_titlebar(window: &MainWindow) {
    with_frozen_clock(|advance| {
        let bar = window.global::<ClientBarData>();
        let theme = window.global::<Theme>();
        let (width, height) = (1160, 720);
        let adapter = offscreen_adapter();
        let frame = || render_pixels(&adapter, width, height);
        frame();
        advance(500);
        let rest = frame();
        let plugin_x = bar.get_all_button_width();
        let plugin_w = bar.get_button_width();
        let pos = LogicalPosition::new(plugin_x + plugin_w / 2., 76.);
        press(window, pos);
        frame();
        assert_eq!(bar.get_drag_index(), 1);
        advance(180);
        frame();
        advance(150);
        let lifted = frame();
        assert!(bar.get_lift_active() && bar.get_lift_scale() > 1.1);
        let seam = bar.get_lift_y().round() as usize;

        let bottom = seam + theme.get_client_bar_height().round() as usize;
        let charge = to_rgb(theme.get_charge());
        // The long horizontal top and bottom strokes must both be painted OUTSIDE the row.
        // Avoid the rounded edges, other titlebar controls and the overlay tooltip.
        let changed_stroke = |y: usize| {
            (plugin_x.round() as usize..(plugin_x + plugin_w).round() as usize)
                .filter(|x| {
                    let i = y * width + x;
                    let p = lifted[i];
                    p != rest[i]
                        && p.r.abs_diff(charge.r) <= 18
                        && p.g.abs_diff(charge.g) <= 18
                        && p.b.abs_diff(charge.b) <= 18
                })
                .count()
        };
        if let Some(directory) = std::env::var_os("PIKATOK_SHOT_DIR") {
            let directory = Path::new(&directory);
            fs::create_dir_all(directory).unwrap();
            for (name, pixels) in [("rest", &rest), ("lifted", &lifted)] {
                let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
                for p in pixels.iter() {
                    ppm.extend_from_slice(&[p.r, p.g, p.b]);
                }
                fs::write(directory.join(format!("client-lift-{name}.ppm")), ppm).unwrap();
            }
        }
        assert!(
            seam.abs_diff(theme.get_titlebar_height().round() as usize) <= 1,
            "lift_y={seam}, titlebar={}, x={}, scale={}, alpha={}",
            theme.get_titlebar_height(),
            bar.get_lift_x(),
            bar.get_lift_scale(),
            bar.get_lift_alpha()
        );
        assert!(
            (seam - 7..seam).any(|y| changed_stroke(y) >= 48),
            "missing top stroke above titlebar/body seam {seam}"
        );
        assert!(
            (bottom..bottom + 7).any(|y| changed_stroke(y) >= 48),
            "missing bottom stroke below original row bottom {bottom}"
        );
        release(window, pos);
        frame();
        advance(240);
        frame();
        assert!(!bar.get_lift_active());
    });
}

fn long_press_lifts_without_moving_and_release_does_not_click() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let charge = to_rgb(theme.get_charge());
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);

        let selected = Rc::new(RefCell::new(Vec::<String>::new()));
        let swapped = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        {
            let selected = Rc::clone(&selected);
            client_bar.on_plugin_selected(move |id| selected.borrow_mut().push(id.to_string()));
        }
        {
            let swapped = Rc::clone(&swapped);
            client_bar.on_order_swapped(move |first, second| {
                swapped
                    .borrow_mut()
                    .push((first.to_string(), second.to_string()));
            });
        }

        press(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(client_bar.get_drag_index(), 1);
        assert!(!client_bar.get_drag_moved());

        advance(179);
        render(&offscreen_adapter(), 351, 72);
        assert!(!client_bar.get_drag_moved(), "179 ms 时尚未浮起");

        advance(1);
        render(&offscreen_adapter(), 351, 72);
        assert!(client_bar.get_drag_moved(), "180 ms 时应已浮起");

        advance(120);
        let frame = render_pixels(&offscreen_adapter(), 351, 72);
        let border = color_span_in_row(&frame, 351, 36, charge)
            .expect("浮起完成后应显示不透明的 Theme.charge 边框");
        let border_width = border.1 - border.0 + 1;
        assert!(
            (border_width as isize - 90).abs() <= 2,
            "浮起层宽度应放大到约 79*1.14=90 px，实际 {border_width}"
        );

        release(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 72);
        assert!(selected.borrow().is_empty(), "浮起后未移动松手不应触发点击");
        assert!(swapped.borrow().is_empty(), "浮起后未移动松手不应改变顺序");
        assert_eq!(client_bar.get_drag_index(), -1);
        assert!(!client_bar.get_drag_moved());
        assert_eq!(client_bar.get_return_index(), 1, "松手后应回落到原位");

        advance(200);
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(client_bar.get_return_index(), -1, "回落结束后应移除浮起层");
        assert!(selected.borrow().is_empty());
        assert!(swapped.borrow().is_empty());

        // “全部”按钮不能浮起，长按松手仍是点击。
        press(&window, button_center(0.0));
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(client_bar.get_drag_index(), -1);
        advance(250);
        render(&offscreen_adapter(), 351, 72);
        assert!(!client_bar.get_drag_moved(), "全部按钮不能浮起");
        release(&window, button_center(0.0));
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(*selected.borrow(), [""], "全部按钮长按松手仍按点击处理");
    });
}

fn quick_click_does_not_lift() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);

        let selected = Rc::new(RefCell::new(Vec::<String>::new()));
        let swapped = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        {
            let selected = Rc::clone(&selected);
            client_bar.on_plugin_selected(move |id| selected.borrow_mut().push(id.to_string()));
        }
        {
            let swapped = Rc::clone(&swapped);
            client_bar.on_order_swapped(move |first, second| {
                swapped
                    .borrow_mut()
                    .push((first.to_string(), second.to_string()));
            });
        }

        press(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 72);
        advance(100);
        render(&offscreen_adapter(), 351, 72);
        assert!(!client_bar.get_drag_moved(), "未满 180 ms 不应浮起");
        release(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 72);
        assert!(!client_bar.get_drag_moved());
        assert_eq!(client_bar.get_drag_index(), -1);
        assert_eq!(client_bar.get_return_index(), -1);
        assert_eq!(*selected.borrow(), ["example-alpha"]);
        assert!(swapped.borrow().is_empty());
    });
}

fn lifted_overlay_border_and_content_stay_centered_together() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let charge = to_rgb(theme.get_charge());
        // client_items 给第一个软件按钮分配 color_idx = 1，cat_color(1) 对应 Theme.cat_2。
        let icon_color = to_rgb(theme.get_cat_2());
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);
        client_bar.set_selected_plugin_id("".into());
        let rest_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let rest_icon = color_x_bounds_in_rect(&rest_frame, 351, 114..193, 0..72, icon_color)
            .expect("静止时应能找到第一个软件按钮的图标");
        let rest_center = (rest_icon.0 + rest_icon.1) as f32 / 2.0;

        // 偏离按钮中心 20 px 按下，浮起过程中中心仍保持在原位。
        let grab_pos = LogicalPosition::new(133.5, 36.0);
        press(&window, grab_pos);
        render(&offscreen_adapter(), 351, 72);
        advance(180);
        render(&offscreen_adapter(), 351, 72);
        assert!(client_bar.get_drag_moved());

        advance(120);
        let lifted_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let lifted_border = color_span_in_row(&lifted_frame, 351, 36, charge)
            .expect("浮起后应绘制 Theme.charge 边框");
        let lifted_icon = color_x_bounds_in_rect(&lifted_frame, 351, 99..214, 0..72, icon_color)
            .expect("浮起层内应包含软件图标");
        let border_center = (lifted_border.0 + lifted_border.1) as f32 / 2.0;
        let icon_center = (lifted_icon.0 + lifted_icon.1) as f32 / 2.0;
        assert!(
            (border_center - icon_center).abs() <= 1.0,
            "边框中心 {border_center} 与内容中心 {icon_center} 应一致"
        );
        assert!(
            (border_center - rest_center).abs() <= 1.0,
            "浮起前后中心应不变：rest={rest_center}, lifted={border_center}"
        );

        // 拖动 36 px 后立即渲染（不推进时钟），边框与内容应直接同步跟手。
        move_pointer(&window, LogicalPosition::new(169.5, 36.0));
        let moved_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let moved_border = color_span_in_row(&moved_frame, 351, 36, charge)
            .expect("拖动中应绘制 Theme.charge 边框");
        let moved_icon = color_x_bounds_in_rect(&moved_frame, 351, 135..250, 0..72, icon_color)
            .expect("拖动中应能找到浮起层图标");
        let moved_border_center = (moved_border.0 + moved_border.1) as f32 / 2.0;
        let moved_icon_center = (moved_icon.0 + moved_icon.1) as f32 / 2.0;
        assert!(
            (moved_border_center - moved_icon_center).abs() <= 1.0,
            "拖动中边框中心 {moved_border_center} 与内容中心 {moved_icon_center} 应一致"
        );
        assert!(
            (moved_border_center - (rest_center + 36.0)).abs() <= 1.5,
            "拖动 36 px 后中心应立即跟手：expected={}, actual={moved_border_center}",
            rest_center + 36.0
        );
        release(&window, LogicalPosition::new(169.5, 36.0));
    });
}

fn icon_center_x(
    frame: &[Rgb8Pixel],
    width: usize,
    x_range: std::ops::Range<usize>,
    target: Rgb8Pixel,
) -> Option<f32> {
    let bounds = color_x_bounds_in_rect(frame, width, x_range, 0..72, target)?;
    Some((bounds.0 + bounds.1) as f32 / 2.0)
}

/// 取消拖动时已让位的相邻按钮应按 Theme.motion_reorder 滑回原位；正常换位落位保持瞬时无闪动。
fn cancel_drag_slides_shifted_button_back_and_swap_snaps() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        // client_items 给第 2 个软件按钮（example-beta）分配 color_idx = 2，cat_color(2) = Theme.cat_3。
        let beta_color = to_rgb(theme.get_cat_3());
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
            "example-gamma",
        ])));
        set_items(&client_bar, &model);
        client_bar.set_selected_plugin_id("".into());
        let rest_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let rest_beta = icon_center_x(&rest_frame, 351, 193..272, beta_color)
            .expect("静止时应找到 example-beta 图标");
        let shifted_expected = rest_beta - 79.0;

        // 1a. 调用 cancel-drag（Esc 路径）：相邻按钮应平滑滑回原位
        press(&window, button_center(1.0));
        move_pointer(&window, button_center(2.0));
        advance(200);
        let shifted_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let shifted_beta = icon_center_x(&shifted_frame, 351, 114..272, beta_color)
            .expect("拖动中应找到让位后的 example-beta");
        assert!(
            (shifted_beta - shifted_expected).abs() <= 1.5,
            "让位完成后应在槽位 1：expected={shifted_expected}, actual={shifted_beta}"
        );
        client_bar.invoke_cancel_drag();
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        advance(80);
        let mid_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let mid_beta = icon_center_x(&mid_frame, 351, 114..272, beta_color)
            .expect("回滑中途应找到 example-beta");
        assert!(
            mid_beta > shifted_expected + 8.0 && mid_beta < rest_beta - 4.0,
            "cancel-drag 后 80 ms 时相邻按钮应处于回滑途中：shifted={shifted_expected}, mid={mid_beta}, rest={rest_beta}"
        );
        advance(120);
        let end_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let end_beta =
            icon_center_x(&end_frame, 351, 193..272, beta_color).expect("回滑结束后应回到原槽位");
        assert!(
            (end_beta - rest_beta).abs() <= 1.5,
            "cancel-drag 后 200 ms 应回到原位：rest={rest_beta}, end={end_beta}"
        );
        release(&window, button_center(2.0));

        // 1b. 拖出可视行松手：相邻按钮应平滑滑回原位
        press(&window, button_center(1.0));
        move_pointer(&window, button_center(2.0));
        advance(200);
        render(&offscreen_adapter(), 351, 72);
        move_pointer(&window, LogicalPosition::new(379.0, 36.0));
        release(&window, LogicalPosition::new(379.0, 36.0));
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        // 40 ms 时回落的浮起层仍在右侧，尚未越过滑回中的 example-beta（60-80 ms 会从其上方掠过）。
        advance(40);
        let mid_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let mid_beta = icon_center_x(&mid_frame, 351, 114..272, beta_color)
            .expect("拖出松手回滑中途应找到 example-beta");
        assert!(
            mid_beta > shifted_expected + 8.0 && mid_beta < rest_beta - 4.0,
            "拖出可视行松手后 40 ms 时相邻按钮应在回滑途中：shifted={shifted_expected}, mid={mid_beta}, rest={rest_beta}"
        );
        advance(160);
        let end_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let end_beta = icon_center_x(&end_frame, 351, 193..272, beta_color)
            .expect("拖出松手回滑结束后应回到原位");
        assert!(
            (end_beta - rest_beta).abs() <= 1.5,
            "拖出松手 200 ms 后应回到原位：rest={rest_beta}, end={end_beta}"
        );

        // 1c. 按钮行变少导致松手取消：已让位的相邻按钮应平滑滑回原位。
        // 使用正式组件的外置浮层模式，只采集按钮行本身；不让浮层覆盖测量对象。
        window.set_measure_row_only(true);
        press(&window, button_center(1.0));
        move_pointer(&window, button_center(3.0));
        advance(200);
        render(&offscreen_adapter(), 351, 72);
        model.remove(3);
        render(&offscreen_adapter(), 351, 72);
        release(&window, button_center(3.0));
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        // 与原断言相同，取取消后 40 ms。
        advance(40);
        let mid_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let mid_beta = icon_center_x(&mid_frame, 351, 114..272, beta_color)
            .expect("行缩短取消回滑中途应找到 example-beta");
        println!("行缩短回滑：起点 {shifted_expected}，40ms {mid_beta}，静止 {rest_beta}");
        assert!(
            mid_beta > shifted_expected + 8.0 && mid_beta < rest_beta - 4.0,
            "行变少取消后 40 ms 时相邻按钮应在回滑途中：shifted={shifted_expected}, mid={mid_beta}, rest={rest_beta}"
        );
        advance(160);
        let end_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let end_beta = icon_center_x(&end_frame, 351, 193..272, beta_color)
            .expect("行缩短取消回滑结束后应回到原位");
        assert!(
            (end_beta - rest_beta).abs() <= 1.5,
            "行变少取消 200 ms 后应回到原位：rest={rest_beta}, end={end_beta}"
        );

        window.set_measure_row_only(false);

        // 1d. 正常松手换位：相邻按钮瞬时落位，不向旧槽位回跳
        let swap_model = Rc::clone(&model);
        client_bar.on_order_swapped(move |first, second| {
            let mut items: Vec<_> = swap_model.iter().collect();
            let from = items.iter().position(|i| i.plugin_id == first);
            let to = items.iter().position(|i| i.plugin_id == second);
            if let (Some(from), Some(to)) = (from, to) {
                let item = items.remove(from);
                items.insert(to, item);
                swap_model.set_vec(items);
            }
        });
        press(&window, button_center(1.0));
        move_pointer(&window, button_center(2.0));
        advance(200);
        render(&offscreen_adapter(), 351, 72);
        release(&window, button_center(2.0));
        let swapped_now = render_pixels(&offscreen_adapter(), 351, 72);
        let beta_now = icon_center_x(&swapped_now, 351, 114..272, beta_color)
            .expect("正常换位后应立即在槽位 1 找到 example-beta");
        assert!(
            (beta_now - shifted_expected).abs() <= 1.5,
            "正常换位后应瞬时留在槽位 1：expected={shifted_expected}, actual={beta_now}"
        );
        advance(80);
        let swapped_mid = render_pixels(&offscreen_adapter(), 351, 72);
        let beta_mid = icon_center_x(&swapped_mid, 351, 114..272, beta_color)
            .expect("正常换位 80 ms 后仍应在槽位 1 找到 example-beta");
        assert!(
            (beta_mid - shifted_expected).abs() <= 1.5,
            "正常换位 80 ms 后不应漂移：expected={shifted_expected}, actual={beta_mid}"
        );
    });
}

/// 拖动被取消后松手不触发点击、不排序；下一次按下恢复正常。
fn cancelled_press_never_clicks_or_reorders_until_next_press() {
    let window = client_bar_window();
    let client_bar = window.global::<harness::ClientBarData>();
    let model = Rc::new(VecModel::from(client_items(&[
        "example-alpha",
        "example-beta",
    ])));
    set_items(&client_bar, &model);

    let selected = Rc::new(RefCell::new(Vec::<String>::new()));
    let swapped = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
    {
        let selected = Rc::clone(&selected);
        client_bar.on_plugin_selected(move |id| selected.borrow_mut().push(id.to_string()));
    }
    {
        let swapped = Rc::clone(&swapped);
        client_bar.on_order_swapped(move |first, second| {
            swapped
                .borrow_mut()
                .push((first.to_string(), second.to_string()));
        });
    }

    // 2a. 浮起后 cancel-drag（Esc 路径），再松手不应点击或排序
    press(&window, button_center(1.0));
    move_pointer(&window, button_center(2.0));
    assert!(client_bar.get_drag_moved());
    client_bar.invoke_cancel_drag();
    release(&window, button_center(1.0));
    assert!(selected.borrow().is_empty(), "浮起取消后松手不得触发点击");
    assert!(swapped.borrow().is_empty(), "浮起取消后松手不得触发排序");

    // 下一次按下点击恢复正常
    press(&window, button_center(1.0));
    release(&window, button_center(1.0));
    assert_eq!(*selected.borrow(), ["example-alpha"]);

    // 2b. 未浮起时 cancel-drag（Esc 路径），再松手不应点击
    press(&window, button_center(2.0));
    assert_eq!(client_bar.get_drag_index(), 2);
    client_bar.invoke_cancel_drag();
    release(&window, button_center(2.0));
    assert_eq!(
        *selected.borrow(),
        ["example-alpha"],
        "未浮起取消后松手也不得触发点击"
    );

    // 下一次按下恢复正常
    press(&window, button_center(2.0));
    release(&window, button_center(2.0));
    assert_eq!(*selected.borrow(), ["example-alpha", "example-beta"]);

    // 2c. 按住期间列表刷新将当前位置换成另一个软件，松手不应选中新软件
    let replaced = client_items(&["example-replaced", "example-beta"]);
    press(&window, button_center(1.0));
    model.set_row_data(1, replaced[1].clone());
    render(&offscreen_adapter(), 351, 72);
    release(&window, button_center(1.0));
    assert_eq!(
        *selected.borrow(),
        ["example-alpha", "example-beta"],
        "刷新替换按钮后松手不得选中新软件"
    );
    assert!(swapped.borrow().is_empty());

    // 下一次按下恢复正常，可以选中替换后的软件
    press(&window, button_center(1.0));
    release(&window, button_center(1.0));
    assert_eq!(
        *selected.borrow(),
        ["example-alpha", "example-beta", "example-replaced"]
    );
}

/// 按住行尾按钮时若后台刷新将该按钮移除，应立即取消拖动并停止长按与边缘滚动计时器。
fn removing_tail_button_during_press_cancels_drag_and_stops_timers() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);

        // 3a. 未浮起时移除行尾按钮：拖动取消且长按计时器不再触发浮起
        press(&window, button_center(2.0));
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(client_bar.get_drag_index(), 2);
        model.remove(2);
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(
            client_bar.get_drag_index(),
            -1,
            "行尾按钮消失应立即取消拖动"
        );
        assert!(!client_bar.get_drag_moved());
        advance(250);
        render(&offscreen_adapter(), 351, 72);
        assert!(!client_bar.get_drag_moved(), "长按计时器应已停止");
        release(&window, button_center(2.0));

        // 3b. 浮起并停留在边缘滚动区时移除行尾按钮：拖动取消且边缘滚动计时器停止
        let many = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee",
        ])));
        set_items(&client_bar, &many);
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: LogicalPosition::new(129.0, 36.0),
                delta_x: 0.0,
                delta_y: -1000.0,
            });
        advance(120);
        render(&offscreen_adapter(), 351, 72);
        // 5 个软件宽 114 + 79*5 = 509，视口宽 351，滚到底后 content-x = -158，
        // 末项 ee 在视口 [272, 351)，中心在 311.5。
        press(&window, LogicalPosition::new(311.5, 36.0));
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(client_bar.get_drag_index(), 5, "应按住末项 ee");
        move_pointer(&window, LogicalPosition::new(118.0, 36.0));
        render(&offscreen_adapter(), 351, 72);
        assert!(client_bar.get_drag_moved());
        many.remove(5);
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(
            client_bar.get_drag_index(),
            -1,
            "行尾按钮消失应立即取消拖动"
        );
        assert!(!client_bar.get_drag_moved());
        let drag_x_after_cancel = client_bar.get_drag_x();
        advance(64);
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(
            client_bar.get_drag_x(),
            drag_x_after_cancel,
            "边缘滚动计时器应已停止"
        );
        release(&window, LogicalPosition::new(4.0, 36.0));
    });
}

/// 只有左键按下才进入长按与拖动；右键与中键不得浮起或留下状态。
fn non_left_mouse_button_press_does_not_start_drag() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);

        let selected = Rc::new(RefCell::new(Vec::<String>::new()));
        let swapped = Rc::new(RefCell::new(Vec::<(String, String)>::new()));
        {
            let selected = Rc::clone(&selected);
            client_bar.on_plugin_selected(move |id| selected.borrow_mut().push(id.to_string()));
        }
        {
            let swapped = Rc::clone(&swapped);
            client_bar.on_order_swapped(move |first, second| {
                swapped
                    .borrow_mut()
                    .push((first.to_string(), second.to_string()));
            });
        }

        for button in [PointerEventButton::Right, PointerEventButton::Middle] {
            press_button(&window, button_center(1.0), button);
            render(&offscreen_adapter(), 351, 72);
            assert_eq!(
                client_bar.get_drag_index(),
                -1,
                "非左键按下不得设置 drag_index：{button:?}"
            );
            assert!(!client_bar.get_drag_moved());
            advance(250);
            render(&offscreen_adapter(), 351, 72);
            assert!(
                !client_bar.get_drag_moved(),
                "非左键长按不得浮起：{button:?}"
            );
            move_pointer(&window, button_center(2.0));
            render(&offscreen_adapter(), 351, 72);
            assert!(
                !client_bar.get_drag_moved(),
                "非左键拖动不得浮起：{button:?}"
            );
            assert_eq!(client_bar.get_drag_index(), -1);
            release_button(&window, button_center(2.0), button);
            render(&offscreen_adapter(), 351, 72);
            assert_eq!(client_bar.get_drag_index(), -1);
            assert_eq!(client_bar.get_return_index(), -1);
            assert!(selected.borrow().is_empty());
            assert!(swapped.borrow().is_empty());
        }
    });
}

/// 回落动画期间再次按下任意按钮时浮起层不消失；按下回落中的按钮时从当前位置接续不跳变。
fn press_during_return_animation_preserves_and_resumes_overlay() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let alpha_color = to_rgb(theme.get_cat_2());
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);

        let selected = Rc::new(RefCell::new(Vec::<String>::new()));
        {
            let selected = Rc::clone(&selected);
            client_bar.on_plugin_selected(move |id| selected.borrow_mut().push(id.to_string()));
        }

        // 5a. 回落期间按下另一个按钮：回落动画照常播完，浮起层不消失
        // 落点须留在槽位 1 内（槽位 1/2 边界为 193），松手才会取消回落到槽位 1 而非触发换位。
        press(&window, button_center(1.0));
        move_pointer(&window, LogicalPosition::new(189.0, 36.0));
        render(&offscreen_adapter(), 351, 72);
        release(&window, LogicalPosition::new(189.0, 36.0));
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        assert_eq!(client_bar.get_return_index(), 1);
        advance(40);
        let returning_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let before_other = icon_center_x(&returning_frame, 351, 109..269, alpha_color)
            .expect("回落动画 40 ms 时浮起层图标应可见");
        assert!(
            before_other > 161.0,
            "回落 40 ms 时浮起层图标应仍在原槽位右侧：{before_other}"
        );
        press(&window, button_center(2.0));
        let pressed_other = render_pixels(&offscreen_adapter(), 351, 72);
        assert_eq!(
            client_bar.get_return_index(),
            1,
            "按下其他按钮不应清空回落状态"
        );
        let after_other = icon_center_x(&pressed_other, 351, 109..269, alpha_color)
            .expect("按下其他按钮后浮起层图标应仍可见");
        assert!(
            after_other > 161.0,
            "按下其他按钮后浮起层不得瞬间跳回槽位：{after_other}"
        );
        advance(160);
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(client_bar.get_return_index(), -1, "回落动画应照常播完");
        release(&window, button_center(2.0));
        assert_eq!(*selected.borrow(), ["example-beta"]);

        // 5b. 回落期间按下回落中的按钮并继续拖动：从当前位置接续，不跳回原槽位
        press(&window, button_center(1.0));
        move_pointer(&window, LogicalPosition::new(189.0, 36.0));
        render(&offscreen_adapter(), 351, 72);
        release(&window, LogicalPosition::new(189.0, 36.0));
        let _ = render_pixels(&offscreen_adapter(), 351, 72);
        advance(40);
        let before_resume = render_pixels(&offscreen_adapter(), 351, 72);
        let before_center = icon_center_x(&before_resume, 351, 109..269, alpha_color)
            .expect("回落 40 ms 时应找到浮起中的 example-alpha 图标");
        assert!(
            before_center > 161.0,
            "回落 40 ms 时图标应仍在原槽位右侧：{before_center}"
        );
        press(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 72);
        assert_eq!(
            client_bar.get_return_index(),
            1,
            "按下回落中的按钮本身也应保留当前回落位置"
        );
        move_pointer(&window, LogicalPosition::new(167.0, 36.0));
        let resumed = render_pixels(&offscreen_adapter(), 351, 72);
        let resumed_center = icon_center_x(&resumed, 351, 109..269, alpha_color)
            .expect("接续拖动后应找到 example-alpha 图标");
        assert!(
            (resumed_center - before_center).abs() <= 4.0,
            "从回落中接续拖动不应跳变：before={before_center}, resumed={resumed_center}"
        );
        release(&window, LogicalPosition::new(167.0, 36.0));
    });
}

/// 打开带悬停标签的客户端按钮行离屏窗口（高度包含按钮行下方的标签区域）。
fn client_tip_window() -> harness::ClientTipHarness {
    install_platform();
    let window = harness::ClientTipHarness::new().unwrap();
    window.show().unwrap();
    window.window().set_size(LogicalSize::new(351.0, 120.0));
    render(&offscreen_adapter(), 351, 120);
    window
}

/// 悬停标签跟随拖动、相邻按钮滑动、淡入淡出及列表刷新移除按钮后消失。
fn client_tip_follows_drag_transitions_and_clears_on_remove() {
    with_frozen_clock(|advance| {
        let window = client_tip_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let charge = to_rgb(theme.get_charge());
        // client_items 给第一个软件按钮分配 color_idx = 1，cat_color(1) 对应 Theme.cat_2。
        let alpha_color = to_rgb(theme.get_cat_2());
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
            "example-gamma",
        ])));
        client_bar.set_items(ModelRc::from(Rc::clone(&model)));
        render(&offscreen_adapter(), 351, 120);

        // 1. 悬停淡入完成后，拖动中标签中心与浮起图层中心逐帧一致、文字不变且位于边框下缘之下。
        move_pointer(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 120);
        advance(120);
        render(&offscreen_adapter(), 351, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_opacity(), 1.0);
        assert_eq!(window.get_tip_text(), "example-alpha");
        assert!((window.get_tip_center() - button_center(1.0).x).abs() <= 0.5);

        press(&window, button_center(1.0));
        move_pointer(&window, LogicalPosition::new(189.0, 36.0));
        render(&offscreen_adapter(), 351, 120);
        assert!(client_bar.get_drag_moved());
        advance(120);
        for x in [189.0_f32, 232.5, 269.0] {
            move_pointer(&window, LogicalPosition::new(x, 36.0));
            let frame = render_pixels(&offscreen_adapter(), 351, 120);
            let border =
                color_span_in_row(&frame, 351, 36, charge).expect("拖动中应绘制 Theme.charge 边框");
            let overlay_center = (border.0 + border.1) as f32 / 2.0;
            let overlay_bottom = (72..92)
                .rev()
                .find(|&y| color_span_in_row(&frame, 351, y, charge).is_some())
                .expect("应能找到浮起图层下缘边框");
            assert_eq!(
                window.get_tip_text(),
                "example-alpha",
                "拖动经过其他按钮时文字不得改变：x={x}"
            );
            assert!(
                (window.get_tip_center() - overlay_center).abs() <= 1.0,
                "拖动中标签中心与浮起图层中心应逐帧一致：x={x}, tip={}, overlay={overlay_center}",
                window.get_tip_center()
            );
            assert!(
                window.get_tip_y() > overlay_bottom as f32,
                "标签应位于放大后边框下缘之下：tip_y={}, overlay_bottom={overlay_bottom}",
                window.get_tip_y()
            );
        }

        // 取消回落期间标签仍跟随浮起图层且保持原文字。
        client_bar.invoke_cancel_drag();
        render(&offscreen_adapter(), 351, 120);
        advance(60);
        let returning_frame = render_pixels(&offscreen_adapter(), 351, 120);
        let returning_icon = icon_center_x(&returning_frame, 351, 114..319, alpha_color)
            .expect("回落 60 ms 时应能找到浮起图层图标");
        assert_eq!(window.get_tip_text(), "example-alpha");
        assert!(
            (window.get_tip_center() - returning_icon).abs() <= 1.5,
            "回落期间标签中心应跟随浮起图层：tip={}, icon={returning_icon}",
            window.get_tip_center()
        );
        advance(140);
        render(&offscreen_adapter(), 351, 120);
        release(&window, LogicalPosition::new(269.0, 36.0));

        // 2. 相邻按钮移动时立即换名、不透明度不降到 0、中间帧位置介于两按钮中心之间。
        move_pointer(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 120);
        advance(120);
        render(&offscreen_adapter(), 351, 120);
        assert_eq!(window.get_tip_opacity(), 1.0);
        assert_eq!(window.get_tip_text(), "example-alpha");

        move_pointer(&window, button_center(2.0));
        render(&offscreen_adapter(), 351, 120);
        assert_eq!(window.get_tip_text(), "example-beta");
        assert!(window.get_tip_opacity() > 0.0, "相邻按钮切换时不得消失");
        advance(60);
        render(&offscreen_adapter(), 351, 120);
        assert_eq!(window.get_tip_text(), "example-beta");
        assert!(window.get_tip_opacity() > 0.0, "滑动途中不透明度不得降到 0");
        assert!(
            window.get_tip_center() > button_center(1.0).x
                && window.get_tip_center() < button_center(2.0).x,
            "滑动 60 ms 时中心应介于两按钮之间：{}",
            window.get_tip_center()
        );
        advance(60);
        render(&offscreen_adapter(), 351, 120);
        assert!((window.get_tip_center() - button_center(2.0).x).abs() <= 0.5);
        assert_eq!(window.get_tip_opacity(), 1.0);

        // 3. 离开后 60 ms 仍可见并保留原文字与位置，120 ms 后不可见。
        move_pointer(&window, LogicalPosition::new(10.0, 100.0));
        render(&offscreen_adapter(), 351, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_text(), "example-beta");
        advance(60);
        render(&offscreen_adapter(), 351, 120);
        assert!(window.get_tip_visible(), "离开 60 ms 时标签应仍可见");
        assert!(
            window.get_tip_opacity() > 0.0 && window.get_tip_opacity() < 1.0,
            "离开 60 ms 时应处于淡出途中：{}",
            window.get_tip_opacity()
        );
        assert_eq!(window.get_tip_text(), "example-beta");
        assert!((window.get_tip_center() - button_center(2.0).x).abs() <= 0.5);
        advance(60);
        render(&offscreen_adapter(), 351, 120);
        assert_eq!(window.get_tip_opacity(), 0.0);
        assert!(!window.get_tip_visible(), "离开 120 ms 后标签应不可见");

        // 从隐藏状态出现时直接在目标位置淡入，不从旧位置滑来。
        move_pointer(&window, button_center(1.0));
        render(&offscreen_adapter(), 351, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_text(), "example-alpha");
        assert!(
            (window.get_tip_center() - button_center(1.0).x).abs() <= 0.5,
            "从隐藏状态出现时应直接落在目标位置：{}",
            window.get_tip_center()
        );
        advance(120);
        render(&offscreen_adapter(), 351, 120);

        // 4. 列表刷新移除当前悬停按钮后标签消失。
        move_pointer(&window, button_center(3.0));
        render(&offscreen_adapter(), 351, 120);
        advance(120);
        render(&offscreen_adapter(), 351, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_text(), "example-gamma");
        model.remove(3);
        render(&offscreen_adapter(), 351, 120);
        advance(120);
        render(&offscreen_adapter(), 351, 120);
        assert_eq!(window.get_tip_opacity(), 0.0);
        assert!(!window.get_tip_visible(), "移除悬停按钮后标签应消失");
    });
}

/// 验证插件按钮排平滑滚动：滚轮/横向/箭头统一曲线、中途累加、连点箭头、减少动画、边界夹取、
/// 拖动边缘取消残留动画、初始选中直达与选中半露按钮时强调条对齐。
fn smooth_scroll_animation_and_interactions() {
    with_frozen_clock(|advance| {
        let win = client_bar_window();
        let data = win.global::<harness::ClientBarData>();
        let theme = win.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let cat_cc = to_rgb(theme.get_cat_4());
        let cat_ee = to_rgb(theme.get_cat_6());
        let weak = win.as_weak();
        data.on_plugin_selected(move |id| {
            weak.unwrap()
                .global::<harness::ClientBarData>()
                .set_selected_plugin_id(id);
        });
        let model = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee", "ff", "gg", "hh",
        ])));
        set_items(&data, &model);
        let scroll_at = |position, delta_x, delta_y| {
            win.window().dispatch_event(WindowEvent::PointerScrolled {
                position,
                delta_x,
                delta_y,
            });
        };
        let center_of = |color| {
            let frame = render_pixels(&offscreen_adapter(), 351, 72);
            icon_center_x(&frame, 351, 114..351, color)
        };

        // 1. 逐帧推进滚轮动画；中途视口轻微变窄，合法目标与剩余动画均不受影响。
        assert_eq!(center_of(cat_cc), Some(311.5));
        scroll_at(button_center(1.0), 0.0, -144.0);
        assert_eq!(center_of(cat_cc), Some(311.5), "首帧不跳变");
        let mut previous = 311.5;
        for frame in 1..=7 {
            advance(16);
            let x = center_of(cat_cc).expect("滚动中途 cc 应可见");
            assert!(
                167.5 < x && x < previous,
                "第 {frame} 帧必须继续前进且尚未到位：{previous} → {x}"
            );
            previous = x;
            if frame == 3 {
                win.set_bar_width(350.0);
            }
        }
        advance(8);
        let end_wheel = center_of(cat_cc).expect("120 ms 后 cc 应可见");
        assert!(
            (end_wheel - 167.5).abs() <= 0.5,
            "120 ms 后应准确到达 -144：{end_wheel}"
        );
        win.set_bar_width(351.0);

        // 2. 动画中途再次滚动：当前帧不回跳，新终点为两次位移之和。
        scroll_at(button_center(1.0), 0.0, 144.0);
        advance(120);
        assert!((center_of(cat_cc).unwrap() - 311.5).abs() <= 0.5);
        scroll_at(button_center(1.0), 0.0, -60.0);
        advance(60);
        let mid_first = center_of(cat_cc).expect("首次滚动中途 cc 应可见");
        assert!(mid_first > 251.5 && mid_first < 311.5);
        scroll_at(button_center(1.0), 0.0, -60.0);
        assert_eq!(center_of(cat_cc), Some(mid_first), "再次滚动瞬间不得回跳");
        advance(60);
        let mid_second = center_of(cat_cc).expect("二次滚动中途 cc 应可见");
        assert!(
            mid_second > 191.5 && mid_second < mid_first,
            "二次滚动应继续向左追向新目标：first={mid_first}, second={mid_second}"
        );
        advance(60);
        let end_second = center_of(cat_cc).expect("二次滚动结束 cc 应可见");
        assert!(
            (end_second - 191.5).abs() <= 0.5,
            "终点应为两次之和 -120：{end_second}"
        );

        // 3. 箭头上的滚轮也走同一 120 ms 曲线。
        scroll_at(LogicalPosition::new(331.0, 36.0), 0.0, 60.0);
        advance(60);
        let mid_arrow_wheel = center_of(cat_cc).expect("箭头滚轮中途 cc 应可见");
        assert!(mid_arrow_wheel > 191.5 && mid_arrow_wheel < 251.5);
        advance(60);
        assert!((center_of(cat_cc).unwrap() - 251.5).abs() <= 0.5);

        // 4. 按钮上的横向滚轮走同一 120 ms 曲线（不被 Flickable 内建 180 ms 接管）。
        scroll_at(button_center(1.0), 60.0, 0.0);
        advance(120);
        assert!((center_of(cat_cc).unwrap() - 311.5).abs() <= 0.5);
        scroll_at(button_center(1.0), -60.0, 0.0);
        advance(60);
        let mid_h = center_of(cat_cc).expect("横向滚轮中途 cc 应可见");
        assert!(mid_h > 251.5 && mid_h < 311.5);
        advance(60);
        assert!(
            (center_of(cat_cc).unwrap() - 251.5).abs() <= 0.5,
            "横向滚轮应在 120 ms 后到位"
        );

        // 5. 快速连点箭头累加目标（不丢步），时长 200 ms。
        scroll_at(button_center(0.0), 0.0, 60.0);
        advance(120);
        assert!((center_of(cat_cc).unwrap() - 311.5).abs() <= 0.5);
        let next = LogicalPosition::new(331.0, 36.0);
        press(&win, next);
        release(&win, next);
        press(&win, next);
        release(&win, next);
        advance(100);
        let mid_page = center_of(cat_ee).expect("连点箭头 100 ms 时 ee 应已进入视口");
        assert!(mid_page > 153.5 && mid_page < 311.5);
        advance(100);
        assert!(
            (center_of(cat_ee).unwrap() - 153.5).abs() <= 0.5,
            "连点两次箭头应累加至 -316"
        );

        // 6. 减少动画时滚轮与箭头直接到位。
        theme.set_reduce_motion(true);
        scroll_at(button_center(0.0), 0.0, 196.0);
        assert!(
            (center_of(cat_cc).unwrap() - 191.5).abs() <= 0.5,
            "减少动画下滚轮应直接到位"
        );
        press(&win, next);
        release(&win, next);
        assert!(
            (center_of(cat_ee).unwrap() - 191.5).abs() <= 0.5,
            "减少动画下箭头应直接到位"
        );
        theme.set_reduce_motion(false);

        // 7. 边界夹取与箭头按显示位置显隐（尽头箭头不提前消失）。
        let five = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee",
        ])));
        set_items(&data, &five);
        assert!(
            (center_of(cat_ee).unwrap() - 311.5).abs() <= 0.5,
            "可滚范围收缩后应直接夹取到新上限 -158"
        );
        assert!(!win.get_can_scroll_right());
        scroll_at(button_center(0.0), 0.0, 1000.0);
        advance(120);
        assert_eq!(center_of(cat_cc), Some(311.5));
        assert!(!win.get_can_scroll_left());
        scroll_at(button_center(0.0), 0.0, 100.0);
        advance(120);
        assert_eq!(center_of(cat_cc), Some(311.5));
        assert!(!win.get_can_scroll_left());
        scroll_at(button_center(0.0), 0.0, -1000.0);
        advance(60);
        assert!(
            win.get_can_scroll_right(),
            "尚未到达尽头时右箭头不得提前消失"
        );
        advance(60);
        assert!(!win.get_can_scroll_right());
        assert!((center_of(cat_ee).unwrap() - 311.5).abs() <= 0.5);

        // 列表缩短时仅目标越界：不中途停住，也不瞬间跳到新边界。
        set_items(&data, &model);
        scroll_at(button_center(0.0), 0.0, 1000.0);
        advance(120);
        scroll_at(button_center(1.0), 0.0, -300.0);
        advance(16);
        let before_shrink = center_of(cat_cc).unwrap();
        set_items(&data, &five);
        assert_eq!(center_of(cat_cc), Some(before_shrink));
        advance(60);
        let after_shrink = center_of(cat_cc).unwrap();
        assert!(153.5 < after_shrink && after_shrink < before_shrink);
        advance(60);
        assert!(!win.get_can_scroll_right());
        assert!((center_of(cat_ee).unwrap() - 311.5).abs() <= 0.5);

        // 8. 拖动进入边缘滚动时立即停止残留滚轮动画，被拖按钮不跳位、离边后不继续漂移。
        set_items(&data, &model);
        scroll_at(button_center(0.0), 0.0, 1000.0);
        advance(120);
        assert_eq!(center_of(cat_cc), Some(311.5));
        scroll_at(button_center(1.0), 0.0, -300.0);
        advance(20);
        press(&win, LogicalPosition::new(153.5, 36.0));
        move_pointer(&win, LogicalPosition::new(346.0, 36.0));
        assert!(data.get_drag_moved());
        assert!(win.get_can_scroll_right());
        let x_at_enter = data.get_drag_x();
        advance(16);
        assert!(
            ((data.get_drag_x() - x_at_enter) - 8.0).abs() <= 0.01,
            "边缘滚动首拍应只移动 8 px，不受残留动画影响"
        );
        move_pointer(&win, LogicalPosition::new(230.0, 36.0));
        let x_stopped = data.get_drag_x();
        advance(200);
        move_pointer(&win, LogicalPosition::new(231.0, 36.0));
        assert!(
            ((data.get_drag_x() - x_stopped) - 1.0).abs() <= 0.01,
            "离开边缘后残留滚轮动画不得继续移动视口"
        );
        release(&win, LogicalPosition::new(231.0, 36.0));

        // 8b. 滚轮动画未结束时在按钮排中部起拖，指针不动时浮起按钮横坐标不变。
        advance(200);
        set_items(&data, &model);
        scroll_at(button_center(0.0), 0.0, 1000.0);
        advance(120);
        assert_eq!(center_of(cat_cc), Some(311.5));
        scroll_at(button_center(1.0), 0.0, -300.0);
        advance(20);
        press(&win, LogicalPosition::new(290.0, 36.0));
        move_pointer(&win, LogicalPosition::new(298.0, 36.0));
        assert!(data.get_drag_moved());
        let cc_x = center_of(cat_cc).expect("起拖时 cc 应可见");
        let lifted_x = data.get_lift_x();
        advance(200);
        assert!(
            (data.get_lift_x() - lifted_x).abs() <= 0.01,
            "指针不动时浮起按钮横坐标不得随残留滚动漂移：{lifted_x} → {}",
            data.get_lift_x()
        );
        assert_eq!(center_of(cat_cc), Some(cc_x), "浮起后残留滚动必须已停止");
        release(&win, LogicalPosition::new(298.0, 36.0));
    });

    // 9. 首次显示窗口且初始选中项在视口外时直接到位，不播放滚动。
    with_frozen_clock(|_advance| {
        let win = client_bar_window();
        let data = win.global::<harness::ClientBarData>();
        let theme = win.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let cat_ee = to_rgb(theme.get_cat_6());
        let charge = to_rgb(theme.get_charge());
        data.set_selected_plugin_id("ee".into());
        let five = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee",
        ])));
        set_items(&data, &five);
        let frame = render_pixels(&offscreen_adapter(), 351, 72);
        assert!(
            (icon_center_x(&frame, 351, 114..351, cat_ee).unwrap() - 311.5).abs() <= 0.5,
            "首次显示应直接滚到初始选中项"
        );
        assert_eq!(color_span_in_row(&frame, 351, 71, charge), Some((272, 350)));
        assert!(win.get_can_scroll_left() && !win.get_can_scroll_right());
    });

    // 10. 选中半露按钮后，滚动（200 ms）与强调条（330/470 ms）并行结束并准确对齐。
    with_frozen_clock(|advance| {
        let win = client_bar_window();
        let data = win.global::<harness::ClientBarData>();
        let theme = win.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let cat_cc = to_rgb(theme.get_cat_4());
        let charge = to_rgb(theme.get_charge());
        let weak = win.as_weak();
        data.on_plugin_selected(move |id| {
            weak.unwrap()
                .global::<harness::ClientBarData>()
                .set_selected_plugin_id(id);
        });
        let five = Rc::new(VecModel::from(client_items(&[
            "aa", "bb", "cc", "dd", "ee",
        ])));
        set_items(&data, &five);
        win.window().dispatch_event(WindowEvent::PointerScrolled {
            position: button_center(1.0),
            delta_x: 0.0,
            delta_y: -55.0,
        });
        advance(120);
        render(&offscreen_adapter(), 351, 72);
        // dd 占据 [296, 375)，点击左侧露出的 [296, 319) 避开右箭头 [319, 343)。
        press(&win, LogicalPosition::new(308.0, 36.0));
        release(&win, LogicalPosition::new(308.0, 36.0));
        advance(100);
        let mid_frame = render_pixels(&offscreen_adapter(), 351, 72);
        let mid_cc = icon_center_x(&mid_frame, 351, 114..351, cat_cc).expect("滚动中途 cc 应可见");
        assert!(
            mid_cc > 232.5 && mid_cc < 256.5,
            "100 ms 时滚动应处于 -55 与 -79 之间：{mid_cc}"
        );
        assert!(
            color_span_in_row(&mid_frame, 351, 71, charge).is_some(),
            "并行动画期间强调条不可丢失"
        );
        advance(370);
        let end_frame = render_pixels(&offscreen_adapter(), 351, 72);
        assert!(
            (icon_center_x(&end_frame, 351, 114..351, cat_cc).unwrap() - 232.5).abs() <= 0.5,
            "滚动结束后应停在 -79"
        );
        assert_eq!(
            color_span_in_row(&end_frame, 351, 71, charge),
            Some((272, 350)),
            "滚动与强调条结束后应准确对齐 dd"
        );
    });
}

/// 离屏平台整个进程只能安装一次，且界面窗口只能在安装平台的线程里创建，
/// 因此这几项放在同一个测试里顺序执行。
#[test]
fn client_bar_row_behaviour() {
    client_bar_lists_plugins_and_filters_overview_and_ledger();
    let window = client_bar_window();
    let mask = window.global::<harness::SelectionGeometry>();
    // Local windows clip the same interval independently; the gap has no drawable surface.
    assert_eq!(mask.invoke_visible_width(45.0, 30.0, 50.0), 5.0);
    assert_eq!(mask.invoke_visible_width(-15.0, 30.0, 50.0), 15.0);
    assert_eq!(mask.invoke_visible_width(52.0, 10.0, 50.0), 0.0);
    drop(window);
    easing_curves_match_bisection();
    selection_transition_keeps_bar_and_fill_aligned_and_dips_height();
    long_press_lifts_without_moving_and_release_does_not_click();
    quick_click_does_not_lift();
    lifted_overlay_border_and_content_stay_centered_together();
    pinned_all_and_directional_arrows();
    directional_arrow_fades_and_releases_input();
    smooth_scroll_animation_and_interactions();
    shrinking_plugin_model_keeps_all_selected();
    scrolled_selection_crosses_the_pinned_seam();
    small_pointer_movement_is_still_a_click();
    drag_is_cancelled_when_the_row_shrinks_before_release();
    drop_outside_visible_viewport_never_writes_order();
    drag_valid_range_40_percent_and_resume();
    cancel_drag_slides_shifted_button_back_and_swap_snaps();
    cancelled_press_never_clicks_or_reorders_until_next_press();
    removing_tail_button_during_press_cancels_drag_and_stops_timers();
    non_left_mouse_button_press_does_not_start_drag();
    press_during_return_animation_preserves_and_resumes_overlay();
    client_tip_follows_drag_transitions_and_clears_on_remove();
}
