//! 客户端按钮行与按软件筛选（ui.md §4.1、§4.2）。数据全部为虚构。

mod common;

use std::{
    cell::RefCell,
    collections::{BTreeSet, VecDeque},
    fs,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::ui::{
    ClientBarData, LedgerData, MainView, MainWindow, OverviewData, Theme, ThemeMode,
};
use app::bridge::main_window::views::{MainViews, SharedSettings, ViewEnv};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::unbounded;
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
use store::ChangeSignal;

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

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(Arc::clone(offscreen_events()))))
    }
}

thread_local! {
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
    let mut buffer = vec![Rgb8Pixel::default(); width * height];
    slint::platform::update_timers_and_animations();
    adapter.request_redraw();
    adapter.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width);
    });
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
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-client-bar-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());

    let events = offscreen_events();
    install_platform();

    let window = MainWindow::new().unwrap();
    window.global::<Theme>().set_mode(ThemeMode::Light);
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new((), dir.join("settings.toml"), None, signals).unwrap();
    let (writer, writes) = unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: dir.join("usage-plugins"),
        env: plugin::Environment::current().unwrap(),
        sender: writer.clone(),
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
            writer,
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
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-alpha".into(),
            days: BTreeSet::from([today]),
        })
        .unwrap();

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
        ["example-beta", "example-alpha"]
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
            ["example-beta", "example-alpha"]
        );
    }

    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

/// 客户端按钮行的离屏夹具：窗口里只放按钮行，按钮位置固定（ui.md §4.1）。
/// 夹具最多 4 个按钮（“全部”加 3 个软件），行宽 108 + 72*3 = 324 正好等于窗口宽度；
/// 按钮更多时窗口要按 108 + 72*(n-1) 加宽。
mod harness {
    slint::slint! {
        #[edition = "1.19"]
        import { ClientBar, ClientBarData, ClientItem } from "../ui/client_bar.slint";
        export { ClientBarData, ClientItem }

        export component ClientBarHarness inherits Window {
            width: 324px;
            height: 64px;

            ClientBar { }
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
    LogicalPosition::new(x, 32.0)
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
    render(&offscreen_adapter(), 324, 64);
}

/// 打开客户端按钮行的离屏窗口。
fn client_bar_window() -> harness::ClientBarHarness {
    install_platform();
    let window = harness::ClientBarHarness::new().unwrap();
    window.show().unwrap();
    window.window().set_size(LogicalSize::new(324.0, 64.0));
    render(&offscreen_adapter(), 324, 64);
    window
}

/// 在窗口坐标处按下左键。
fn press(window: &impl ComponentHandle, position: LogicalPosition) {
    window.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
}

/// 在窗口坐标处移动指针。
fn move_pointer(window: &impl ComponentHandle, position: LogicalPosition) {
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position });
}

/// 在窗口坐标处抬起左键。
fn release(window: &impl ComponentHandle, position: LogicalPosition) {
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased {
            position,
            button: PointerEventButton::Left,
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
    render(&offscreen_adapter(), 324, 64);
    assert_eq!(client_bar.get_drag_index(), 1, "拖动仍在进行");

    // 松手时落点下标已越界：取消这次拖拽，不触发换位回调
    release(&window, button_center(2.0));
    assert_eq!(client_bar.get_drag_index(), -1, "松手后拖拽结束");
    assert_eq!(client_bar.get_drop_index(), -1);
    assert!(swapped.borrow().is_empty(), "越界时不触发换位回调");
}

/// 离屏平台整个进程只能安装一次，且界面窗口只能在安装平台的线程里创建，
/// 因此这几项放在同一个测试里顺序执行。
#[test]
fn client_bar_row_behaviour() {
    client_bar_lists_plugins_and_filters_overview_and_ledger();
    small_pointer_movement_is_still_a_click();
    drag_is_cancelled_when_the_row_shrinks_before_release();
}
