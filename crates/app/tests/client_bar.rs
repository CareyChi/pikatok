//! 客户端按钮行与按软件筛选（ui.md §4.1、§4.2）。数据全部为虚构。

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
        (42..109)
            .flat_map(|y| frame[y * 1160 + 109..y * 1160 + 249].iter().copied())
            .collect::<Vec<_>>()
    };
    // 切回概览后冻结时钟并推进至全部动画（页面过渡 160ms、选中滑动 240ms、轨迹 200ms）结束，避免快机在动画中途截到基准图。
    FROZEN_CLOCK.set(Some(Offscreen.duration_since_start()));
    render(&offscreen_adapter(), 1160, 720);
    tick(8);
    render(&offscreen_adapter(), 1160, 720);
    tick(250);
    render(&offscreen_adapter(), 1160, 720);
    tick(8);
    assert_eq!(client_bar.get_motion_items().row_count(), 0);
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
    tick(250);
    let after = button_image();
    assert!(
        after == single,
        "最终颜色和槽位应与只启用第一个客户端时逐像素相同"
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

/// 客户端按钮行的离屏夹具：窗口里只放按钮行，按钮位置固定（ui.md §4.1）。
/// 夹具最多 4 个按钮（“全部”加 3 个软件），行宽 108 + 72*3 = 324 正好等于窗口宽度；
/// 按钮更多时窗口要按 108 + 72*(n-1) 加宽。
mod harness {
    slint::slint! {
        #[edition = "1.19"]
        import { SelectionGeometry } from "../ui/widgets/selection_slice.slint";
        import { Theme, ThemeMode } from "../ui/theme.slint";
        import { ClientBar, ClientBarData, ClientItem, ClientTip } from "../ui/client_bar.slint";
        export { ClientBarData, ClientItem, SelectionGeometry, Theme, ThemeMode }

        export component ClientBarHarness inherits Window {
            width: 324px;
            height: 72px;
            background: Theme.surface;

            // 生产 FilterHeader 同样显式约束按钮行宽度，不让长列表撑宽测试夹具。
            bar := ClientBar { x: 0px; y: 0px; width: root.width; }
            out property <length> viewport-width: bar.width;
        }

        export component ClientTipHarness inherits Window {
            width: 324px;
            height: 120px;
            background: Theme.surface;

            bar := ClientBar { x: 0px; y: 0px; width: root.width; }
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

/// 按钮行里第 index 个按钮的中心：行内左边距 0、按钮间距 0；首项“全部”宽 108，
/// 其余按钮宽 72，第 i（i≥1）项占 [108 + 72*(i-1), 108 + 72*i)。
fn button_center(index: f32) -> LogicalPosition {
    let x = if index <= 0.0 {
        54.0
    } else {
        108.0 + 72.0 * (index - 1.0) + 36.0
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
    render(&offscreen_adapter(), 324, 72);
}

/// 打开客户端按钮行的离屏窗口。
fn client_bar_window() -> harness::ClientBarHarness {
    install_platform();
    let window = harness::ClientBarHarness::new().unwrap();
    window.show().unwrap();
    window.window().set_size(LogicalSize::new(324.0, 72.0));
    render(&offscreen_adapter(), 324, 72);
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

    // 落点按按钮行坐标计算：指针停在目标按钮中心右侧 30 px（仍在 72 宽的按钮内）时，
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
    render(&offscreen_adapter(), 324, 72);
    assert_eq!(client_bar.get_drag_index(), 1, "拖动仍在进行");

    // 松手时落点下标已越界：取消这次拖拽，不触发换位回调
    release(&window, button_center(2.0));
    assert_eq!(client_bar.get_drag_index(), -1, "松手后拖拽结束");
    assert_eq!(client_bar.get_drop_index(), -1);
    assert!(swapped.borrow().is_empty(), "越界时不触发换位回调");
    let replacement = client_items(&["example-replaced", "example-beta"]);
    model.set_vec(client_items(&["example-alpha", "example-beta"]));
    render(&offscreen_adapter(), 324, 72);
    press(&window, button_center(1.0));
    move_pointer(&window, button_center(2.0));
    model.set_row_data(1, replacement[1].clone());
    render(&offscreen_adapter(), 324, 72);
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
                assert_eq!(win.get_viewport_width(), 324.);
                win.window().dispatch_event(WindowEvent::PointerScrolled {
                    position: LogicalPosition::new(150., 36.),
                    delta_x: 0.,
                    delta_y: 1000.,
                });
                render(&offscreen_adapter(), 324, 72);
                if scrolled {
                    win.window().dispatch_event(WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(150., 36.),
                        delta_x: 0.,
                        delta_y: -180.,
                    });
                    render(&offscreen_adapter(), 324, 72);
                }
                let at = |x| LogicalPosition::new(x, 36.);
                press(&win, at(146.));
                assert_eq!(
                    data.get_drag_index(),
                    if scrolled { 4 } else { 1 },
                    "视口偏移未生效：scrolled={scrolled}, right={right}, tick={tick}, content-x={}",
                    data.get_drag_x()
                );
                move_pointer(&win, at(if right { 319. } else { 4. }));
                if tick {
                    advance(48);
                }
                let outside = at(if right { 350. } else { -12. });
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

fn selection_transition_keeps_bar_and_fill_aligned_and_dips_height() {
    with_frozen_clock(|advance| {
        let window = client_bar_window();
        let theme = window.global::<harness::Theme>();
        theme.set_mode(harness::ThemeMode::Light);
        let charge = to_rgb(theme.get_charge());
        let fill = to_rgb(theme.get_charge_off());
        let client_bar = window.global::<harness::ClientBarData>();
        let model = Rc::new(VecModel::from(client_items(&[
            "example-alpha",
            "example-beta",
        ])));
        set_items(&client_bar, &model);
        client_bar.set_selected_plugin_id("".into());
        render(&offscreen_adapter(), 324, 72);

        client_bar.set_selected_plugin_id("example-beta".into());
        let _ = render_pixels(&offscreen_adapter(), 324, 72);

        let mut heights = Vec::new();
        for time in [60u64, 60, 60, 60] {
            advance(time);
            let frame = render_pixels(&offscreen_adapter(), 324, 72);
            let bar_span =
                color_span_in_row(&frame, 324, 71, charge).expect("底部应始终绘制强调条");
            let fill_span = color_span_in_row(&frame, 324, 68, fill);
            if let Some(fill_span) = fill_span {
                assert!(
                    (fill_span.0 as isize - bar_span.0 as isize).abs() <= 1
                        && (fill_span.1 as isize - bar_span.1 as isize).abs() <= 1,
                    "强调条与选中底的 x 与宽度应一致：bar={bar_span:?}, fill={fill_span:?}"
                );
            }
            let probe_left = bar_span.0.saturating_add(1).min(323);
            let probe_right = bar_span.1.saturating_sub(1);
            let height = (0..70)
                .filter(|&y| {
                    frame[y * 324 + probe_left] == fill || frame[y * 324 + probe_right] == fill
                })
                .count();
            heights.push(height);
        }

        // u = 0.25 -> 0.5 -> 0.75 -> 1.0：高度先降到 0，再升回满高
        assert!(
            heights[0] > 0 && heights[1] == 0 && heights[2] > 0 && heights[3] > heights[2],
            "选中底高度应先降到 0 再升回满高：{heights:?}"
        );
        assert!(
            heights[0] < 70 && heights[3] >= 68,
            "60 ms 时应收拢中，240 ms 时应恢复满高：{heights:?}"
        );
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
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(client_bar.get_drag_index(), 1);
        assert!(!client_bar.get_drag_moved());

        advance(179);
        render(&offscreen_adapter(), 324, 72);
        assert!(!client_bar.get_drag_moved(), "179 ms 时尚未浮起");

        advance(1);
        render(&offscreen_adapter(), 324, 72);
        assert!(client_bar.get_drag_moved(), "180 ms 时应已浮起");

        advance(120);
        let frame = render_pixels(&offscreen_adapter(), 324, 72);
        let border = color_span_in_row(&frame, 324, 36, charge)
            .expect("浮起完成后应显示不透明的 Theme.charge 边框");
        let border_width = border.1 - border.0 + 1;
        assert!(
            (border_width as isize - 82).abs() <= 2,
            "浮起层宽度应放大到约 72*1.14=82 px，实际 {border_width}"
        );

        release(&window, button_center(1.0));
        render(&offscreen_adapter(), 324, 72);
        assert!(selected.borrow().is_empty(), "浮起后未移动松手不应触发点击");
        assert!(swapped.borrow().is_empty(), "浮起后未移动松手不应改变顺序");
        assert_eq!(client_bar.get_drag_index(), -1);
        assert!(!client_bar.get_drag_moved());
        assert_eq!(client_bar.get_return_index(), 1, "松手后应回落到原位");

        advance(200);
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(client_bar.get_return_index(), -1, "回落结束后应移除浮起层");
        assert!(selected.borrow().is_empty());
        assert!(swapped.borrow().is_empty());

        // “全部”按钮不能浮起，长按松手仍是点击。
        press(&window, button_center(0.0));
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(client_bar.get_drag_index(), -1);
        advance(250);
        render(&offscreen_adapter(), 324, 72);
        assert!(!client_bar.get_drag_moved(), "全部按钮不能浮起");
        release(&window, button_center(0.0));
        render(&offscreen_adapter(), 324, 72);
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
        render(&offscreen_adapter(), 324, 72);
        advance(100);
        render(&offscreen_adapter(), 324, 72);
        assert!(!client_bar.get_drag_moved(), "未满 180 ms 不应浮起");
        release(&window, button_center(1.0));
        render(&offscreen_adapter(), 324, 72);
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
        let rest_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let rest_icon = color_x_bounds_in_rect(&rest_frame, 324, 108..180, 0..72, icon_color)
            .expect("静止时应能找到第一个软件按钮的图标");
        let rest_center = (rest_icon.0 + rest_icon.1) as f32 / 2.0;

        // 偏离按钮中心 20 px 按下，浮起过程中中心仍保持在原位。
        let grab_pos = LogicalPosition::new(124.0, 36.0);
        press(&window, grab_pos);
        render(&offscreen_adapter(), 324, 72);
        advance(180);
        render(&offscreen_adapter(), 324, 72);
        assert!(client_bar.get_drag_moved());

        advance(120);
        let lifted_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let lifted_border = color_span_in_row(&lifted_frame, 324, 36, charge)
            .expect("浮起后应绘制 Theme.charge 边框");
        let lifted_icon = color_x_bounds_in_rect(&lifted_frame, 324, 90..200, 0..72, icon_color)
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
        move_pointer(&window, LogicalPosition::new(160.0, 36.0));
        let moved_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let moved_border = color_span_in_row(&moved_frame, 324, 36, charge)
            .expect("拖动中应绘制 Theme.charge 边框");
        let moved_icon = color_x_bounds_in_rect(&moved_frame, 324, 126..236, 0..72, icon_color)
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
        release(&window, LogicalPosition::new(160.0, 36.0));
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
        let rest_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let rest_beta = icon_center_x(&rest_frame, 324, 180..252, beta_color)
            .expect("静止时应找到 example-beta 图标");
        let shifted_expected = rest_beta - 72.0;

        // 1a. 调用 cancel-drag（Esc 路径）：相邻按钮应平滑滑回原位
        press(&window, button_center(1.0));
        move_pointer(&window, button_center(2.0));
        advance(200);
        let shifted_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let shifted_beta = icon_center_x(&shifted_frame, 324, 108..252, beta_color)
            .expect("拖动中应找到让位后的 example-beta");
        assert!(
            (shifted_beta - shifted_expected).abs() <= 1.5,
            "让位完成后应在槽位 1：expected={shifted_expected}, actual={shifted_beta}"
        );
        client_bar.invoke_cancel_drag();
        let _ = render_pixels(&offscreen_adapter(), 324, 72);
        advance(80);
        let mid_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let mid_beta = icon_center_x(&mid_frame, 324, 108..252, beta_color)
            .expect("回滑中途应找到 example-beta");
        assert!(
            mid_beta > shifted_expected + 8.0 && mid_beta < rest_beta - 4.0,
            "cancel-drag 后 80 ms 时相邻按钮应处于回滑途中：shifted={shifted_expected}, mid={mid_beta}, rest={rest_beta}"
        );
        advance(120);
        let end_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let end_beta =
            icon_center_x(&end_frame, 324, 180..252, beta_color).expect("回滑结束后应回到原槽位");
        assert!(
            (end_beta - rest_beta).abs() <= 1.5,
            "cancel-drag 后 200 ms 应回到原位：rest={rest_beta}, end={end_beta}"
        );
        release(&window, button_center(2.0));

        // 1b. 拖出可视行松手：相邻按钮应平滑滑回原位
        press(&window, button_center(1.0));
        move_pointer(&window, button_center(2.0));
        advance(200);
        render(&offscreen_adapter(), 324, 72);
        move_pointer(&window, LogicalPosition::new(350.0, 36.0));
        release(&window, LogicalPosition::new(350.0, 36.0));
        let _ = render_pixels(&offscreen_adapter(), 324, 72);
        // 40 ms 时回落的浮起层仍在右侧，尚未越过滑回中的 example-beta（60-80 ms 会从其上方掠过）。
        advance(40);
        let mid_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let mid_beta = icon_center_x(&mid_frame, 324, 108..252, beta_color)
            .expect("拖出松手回滑中途应找到 example-beta");
        assert!(
            mid_beta > shifted_expected + 8.0 && mid_beta < rest_beta - 4.0,
            "拖出可视行松手后 40 ms 时相邻按钮应在回滑途中：shifted={shifted_expected}, mid={mid_beta}, rest={rest_beta}"
        );
        advance(160);
        let end_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let end_beta = icon_center_x(&end_frame, 324, 180..252, beta_color)
            .expect("拖出松手回滑结束后应回到原位");
        assert!(
            (end_beta - rest_beta).abs() <= 1.5,
            "拖出松手 200 ms 后应回到原位：rest={rest_beta}, end={end_beta}"
        );

        // 1c. 按钮行变少导致松手取消：已让位的相邻按钮应平滑滑回原位
        press(&window, button_center(1.0));
        move_pointer(&window, button_center(3.0));
        advance(200);
        render(&offscreen_adapter(), 324, 72);
        model.remove(3);
        render(&offscreen_adapter(), 324, 72);
        release(&window, button_center(3.0));
        let _ = render_pixels(&offscreen_adapter(), 324, 72);
        // 40 ms 时回落的浮起层仍在右侧，尚未越过滑回中的 example-beta（60-80 ms 会从其上方掠过）。
        advance(40);
        let mid_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let mid_beta = icon_center_x(&mid_frame, 324, 108..252, beta_color)
            .expect("行缩短取消回滑中途应找到 example-beta");
        assert!(
            mid_beta > shifted_expected + 8.0 && mid_beta < rest_beta - 4.0,
            "行变少取消后 40 ms 时相邻按钮应在回滑途中：shifted={shifted_expected}, mid={mid_beta}, rest={rest_beta}"
        );
        advance(160);
        let end_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let end_beta = icon_center_x(&end_frame, 324, 180..252, beta_color)
            .expect("行缩短取消回滑结束后应回到原位");
        assert!(
            (end_beta - rest_beta).abs() <= 1.5,
            "行变少取消 200 ms 后应回到原位：rest={rest_beta}, end={end_beta}"
        );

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
        render(&offscreen_adapter(), 324, 72);
        release(&window, button_center(2.0));
        let swapped_now = render_pixels(&offscreen_adapter(), 324, 72);
        let beta_now = icon_center_x(&swapped_now, 324, 108..252, beta_color)
            .expect("正常换位后应立即在槽位 1 找到 example-beta");
        assert!(
            (beta_now - shifted_expected).abs() <= 1.5,
            "正常换位后应瞬时留在槽位 1：expected={shifted_expected}, actual={beta_now}"
        );
        advance(80);
        let swapped_mid = render_pixels(&offscreen_adapter(), 324, 72);
        let beta_mid = icon_center_x(&swapped_mid, 324, 108..252, beta_color)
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
    render(&offscreen_adapter(), 324, 72);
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
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(client_bar.get_drag_index(), 2);
        model.remove(2);
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(
            client_bar.get_drag_index(),
            -1,
            "行尾按钮消失应立即取消拖动"
        );
        assert!(!client_bar.get_drag_moved());
        advance(250);
        render(&offscreen_adapter(), 324, 72);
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
                position: LogicalPosition::new(150.0, 36.0),
                delta_x: 0.0,
                delta_y: -1000.0,
            });
        render(&offscreen_adapter(), 324, 72);
        // 5 个软件宽 108 + 72*5 + 16 = 484，视口宽 324，滚到底后 content-x = -160，
        // 末项 ee 在视口 [236, 308)，中心在 272。
        press(&window, LogicalPosition::new(272.0, 36.0));
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(client_bar.get_drag_index(), 5, "应按住末项 ee");
        move_pointer(&window, LogicalPosition::new(4.0, 36.0));
        render(&offscreen_adapter(), 324, 72);
        assert!(client_bar.get_drag_moved());
        many.remove(5);
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(
            client_bar.get_drag_index(),
            -1,
            "行尾按钮消失应立即取消拖动"
        );
        assert!(!client_bar.get_drag_moved());
        let drag_x_after_cancel = client_bar.get_drag_x();
        advance(64);
        render(&offscreen_adapter(), 324, 72);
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
            render(&offscreen_adapter(), 324, 72);
            assert_eq!(
                client_bar.get_drag_index(),
                -1,
                "非左键按下不得设置 drag_index：{button:?}"
            );
            assert!(!client_bar.get_drag_moved());
            advance(250);
            render(&offscreen_adapter(), 324, 72);
            assert!(
                !client_bar.get_drag_moved(),
                "非左键长按不得浮起：{button:?}"
            );
            move_pointer(&window, button_center(2.0));
            render(&offscreen_adapter(), 324, 72);
            assert!(
                !client_bar.get_drag_moved(),
                "非左键拖动不得浮起：{button:?}"
            );
            assert_eq!(client_bar.get_drag_index(), -1);
            release_button(&window, button_center(2.0), button);
            render(&offscreen_adapter(), 324, 72);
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
        // 落点须留在槽位 1 内（槽位 1/2 中点为 180），松手才会取消回落到槽位 1 而非触发换位。
        press(&window, button_center(1.0));
        move_pointer(&window, LogicalPosition::new(176.0, 36.0));
        render(&offscreen_adapter(), 324, 72);
        release(&window, LogicalPosition::new(176.0, 36.0));
        let _ = render_pixels(&offscreen_adapter(), 324, 72);
        assert_eq!(client_bar.get_return_index(), 1);
        advance(40);
        let returning_frame = render_pixels(&offscreen_adapter(), 324, 72);
        let before_other = icon_center_x(&returning_frame, 324, 100..260, alpha_color)
            .expect("回落动画 40 ms 时浮起层图标应可见");
        assert!(
            before_other > 152.0,
            "回落 40 ms 时浮起层图标应仍在原槽位右侧：{before_other}"
        );
        press(&window, button_center(2.0));
        let pressed_other = render_pixels(&offscreen_adapter(), 324, 72);
        assert_eq!(
            client_bar.get_return_index(),
            1,
            "按下其他按钮不应清空回落状态"
        );
        let after_other = icon_center_x(&pressed_other, 324, 100..260, alpha_color)
            .expect("按下其他按钮后浮起层图标应仍可见");
        assert!(
            after_other > 152.0,
            "按下其他按钮后浮起层不得瞬间跳回槽位：{after_other}"
        );
        advance(160);
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(client_bar.get_return_index(), -1, "回落动画应照常播完");
        release(&window, button_center(2.0));
        assert_eq!(*selected.borrow(), ["example-beta"]);

        // 5b. 回落期间按下回落中的按钮并继续拖动：从当前位置接续，不跳回原槽位
        press(&window, button_center(1.0));
        move_pointer(&window, LogicalPosition::new(178.0, 36.0));
        render(&offscreen_adapter(), 324, 72);
        release(&window, LogicalPosition::new(178.0, 36.0));
        let _ = render_pixels(&offscreen_adapter(), 324, 72);
        advance(40);
        let before_resume = render_pixels(&offscreen_adapter(), 324, 72);
        let before_center = icon_center_x(&before_resume, 324, 100..260, alpha_color)
            .expect("回落 40 ms 时应找到浮起中的 example-alpha 图标");
        assert!(
            before_center > 152.0,
            "回落 40 ms 时图标应仍在原槽位右侧：{before_center}"
        );
        press(&window, button_center(1.0));
        render(&offscreen_adapter(), 324, 72);
        assert_eq!(
            client_bar.get_return_index(),
            1,
            "按下回落中的按钮本身也应保留当前回落位置"
        );
        move_pointer(&window, LogicalPosition::new(154.0, 36.0));
        let resumed = render_pixels(&offscreen_adapter(), 324, 72);
        let resumed_center = icon_center_x(&resumed, 324, 100..260, alpha_color)
            .expect("接续拖动后应找到 example-alpha 图标");
        assert!(
            (resumed_center - before_center).abs() <= 4.0,
            "从回落中接续拖动不应跳变：before={before_center}, resumed={resumed_center}"
        );
        release(&window, LogicalPosition::new(154.0, 36.0));
    });
}

/// 打开带悬停标签的客户端按钮行离屏窗口（高度包含按钮行下方的标签区域）。
fn client_tip_window() -> harness::ClientTipHarness {
    install_platform();
    let window = harness::ClientTipHarness::new().unwrap();
    window.show().unwrap();
    window.window().set_size(LogicalSize::new(324.0, 120.0));
    render(&offscreen_adapter(), 324, 120);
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
        render(&offscreen_adapter(), 324, 120);

        // 1. 悬停淡入完成后，拖动中标签中心与浮起图层中心逐帧一致、文字不变且位于边框下缘之下。
        move_pointer(&window, button_center(1.0));
        render(&offscreen_adapter(), 324, 120);
        advance(120);
        render(&offscreen_adapter(), 324, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_opacity(), 1.0);
        assert_eq!(window.get_tip_text(), "example-alpha");
        assert!((window.get_tip_center() - button_center(1.0).x).abs() <= 0.5);

        press(&window, button_center(1.0));
        move_pointer(&window, LogicalPosition::new(170.0, 36.0));
        render(&offscreen_adapter(), 324, 120);
        assert!(client_bar.get_drag_moved());
        advance(120);
        for x in [170.0_f32, 216.0, 250.0] {
            move_pointer(&window, LogicalPosition::new(x, 36.0));
            let frame = render_pixels(&offscreen_adapter(), 324, 120);
            let border =
                color_span_in_row(&frame, 324, 36, charge).expect("拖动中应绘制 Theme.charge 边框");
            let overlay_center = (border.0 + border.1) as f32 / 2.0;
            let overlay_bottom = (72..90)
                .rev()
                .find(|&y| color_span_in_row(&frame, 324, y, charge).is_some())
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
        render(&offscreen_adapter(), 324, 120);
        advance(60);
        let returning_frame = render_pixels(&offscreen_adapter(), 324, 120);
        let returning_icon = icon_center_x(&returning_frame, 324, 100..290, alpha_color)
            .expect("回落 60 ms 时应能找到浮起图层图标");
        assert_eq!(window.get_tip_text(), "example-alpha");
        assert!(
            (window.get_tip_center() - returning_icon).abs() <= 1.5,
            "回落期间标签中心应跟随浮起图层：tip={}, icon={returning_icon}",
            window.get_tip_center()
        );
        advance(140);
        render(&offscreen_adapter(), 324, 120);
        release(&window, LogicalPosition::new(250.0, 36.0));

        // 2. 相邻按钮移动时立即换名、不透明度不降到 0、中间帧位置介于两按钮中心之间。
        move_pointer(&window, button_center(1.0));
        render(&offscreen_adapter(), 324, 120);
        advance(120);
        render(&offscreen_adapter(), 324, 120);
        assert_eq!(window.get_tip_opacity(), 1.0);
        assert_eq!(window.get_tip_text(), "example-alpha");

        move_pointer(&window, button_center(2.0));
        render(&offscreen_adapter(), 324, 120);
        assert_eq!(window.get_tip_text(), "example-beta");
        assert!(window.get_tip_opacity() > 0.0, "相邻按钮切换时不得消失");
        advance(60);
        render(&offscreen_adapter(), 324, 120);
        assert_eq!(window.get_tip_text(), "example-beta");
        assert!(window.get_tip_opacity() > 0.0, "滑动途中不透明度不得降到 0");
        assert!(
            window.get_tip_center() > button_center(1.0).x
                && window.get_tip_center() < button_center(2.0).x,
            "滑动 60 ms 时中心应介于两按钮之间：{}",
            window.get_tip_center()
        );
        advance(60);
        render(&offscreen_adapter(), 324, 120);
        assert!((window.get_tip_center() - button_center(2.0).x).abs() <= 0.5);
        assert_eq!(window.get_tip_opacity(), 1.0);

        // 3. 离开后 60 ms 仍可见并保留原文字与位置，120 ms 后不可见。
        move_pointer(&window, LogicalPosition::new(10.0, 100.0));
        render(&offscreen_adapter(), 324, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_text(), "example-beta");
        advance(60);
        render(&offscreen_adapter(), 324, 120);
        assert!(window.get_tip_visible(), "离开 60 ms 时标签应仍可见");
        assert!(
            window.get_tip_opacity() > 0.0 && window.get_tip_opacity() < 1.0,
            "离开 60 ms 时应处于淡出途中：{}",
            window.get_tip_opacity()
        );
        assert_eq!(window.get_tip_text(), "example-beta");
        assert!((window.get_tip_center() - button_center(2.0).x).abs() <= 0.5);
        advance(60);
        render(&offscreen_adapter(), 324, 120);
        assert_eq!(window.get_tip_opacity(), 0.0);
        assert!(!window.get_tip_visible(), "离开 120 ms 后标签应不可见");

        // 从隐藏状态出现时直接在目标位置淡入，不从旧位置滑来。
        move_pointer(&window, button_center(1.0));
        render(&offscreen_adapter(), 324, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_text(), "example-alpha");
        assert!(
            (window.get_tip_center() - button_center(1.0).x).abs() <= 0.5,
            "从隐藏状态出现时应直接落在目标位置：{}",
            window.get_tip_center()
        );
        advance(120);
        render(&offscreen_adapter(), 324, 120);

        // 4. 列表刷新移除当前悬停按钮后标签消失。
        move_pointer(&window, button_center(3.0));
        render(&offscreen_adapter(), 324, 120);
        advance(120);
        render(&offscreen_adapter(), 324, 120);
        assert!(window.get_tip_visible());
        assert_eq!(window.get_tip_text(), "example-gamma");
        model.remove(3);
        render(&offscreen_adapter(), 324, 120);
        advance(120);
        render(&offscreen_adapter(), 324, 120);
        assert_eq!(window.get_tip_opacity(), 0.0);
        assert!(!window.get_tip_visible(), "移除悬停按钮后标签应消失");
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
    selection_transition_keeps_bar_and_fill_aligned_and_dips_height();
    long_press_lifts_without_moving_and_release_does_not_click();
    quick_click_does_not_lift();
    lifted_overlay_border_and_content_stay_centered_together();
    small_pointer_movement_is_still_a_click();
    drag_is_cancelled_when_the_row_shrinks_before_release();
    drop_outside_visible_viewport_never_writes_order();
    cancel_drag_slides_shifted_button_back_and_swap_snaps();
    cancelled_press_never_clicks_or_reorders_until_next_press();
    removing_tail_button_during_press_cancels_drag_and_stops_timers();
    non_left_mouse_button_press_does_not_start_drag();
    press_during_return_animation_preserves_and_resumes_overlay();
    client_tip_follows_drag_transitions_and_clears_on_remove();
}
