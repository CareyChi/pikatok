//! 主窗口视图装配：页面切换与范围尺选择能到达视图层。

mod common;

use jiff::Timestamp;
use slint::{ComponentHandle, LogicalPosition, Model};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::ui::{
    ClientBarData, LedgerData, MainView, MainWindow, OverviewData, Theme,
};
use app::bridge::main_window::views::{MainViews, Page, SharedSettings, ViewEnv};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::unbounded;
use slint::platform::{
    Platform, PlatformError, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
};

struct Offscreen(Rc<MinimalSoftwareWindow>, crossbeam_channel::Sender<Event>);

impl Platform for Offscreen {
    fn new_event_loop_proxy(&self) -> Option<Box<dyn slint::platform::EventLoopProxy>> {
        Some(Box::new(Proxy(self.1.clone())))
    }

    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn attached_views_follow_window_pages_and_ruler_selection() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-main-views-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    seed(&db_path);

    // 离屏平台：只创建软件渲染窗口，不依赖显示环境。
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let (ev_tx, events) = unbounded();
    slint::platform::set_platform(Box::new(Offscreen(adapter.clone(), ev_tx))).unwrap();
    let window = MainWindow::new().unwrap();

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
    let mut ruler = RangeRulerState::new(RangeSelection::Last7Days, &settings.get().money);
    let clock = Rc::new(Cell::new(at(10, 12, 34, 59)));
    let reads = Rc::new(Cell::new(0_u32));
    let views = MainViews::attach_with_clock(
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
        {
            let clock = clock.clone();
            let reads = reads.clone();
            move || {
                reads.set(reads.get() + 1);
                clock.get()
            }
        },
    );

    assert_eq!(views.page(), None);
    window
        .window()
        .set_size(slint::LogicalSize::new(1085., 732.));
    window.show().unwrap();
    window.global::<Theme>().set_reduce_motion(true);
    views.window_shown();
    assert_eq!(views.page(), Some(Page::Overview));

    window.invoke_switch_view(MainView::Pricing);
    assert_eq!(views.page(), Some(Page::Pricing));

    // 设置打开时直接切视图，设置随之关闭
    window.set_settings_open(true);
    window.invoke_settings_toggled(true);
    assert_eq!(views.page(), Some(Page::Settings));
    window.invoke_switch_view(MainView::Overview);
    assert!(!window.get_settings_open());
    assert_eq!(views.page(), Some(Page::Overview));

    ruler.select(RangeSelection::Today);
    assert_eq!(views.range(), RangeSelection::Today);

    ruler.select(RangeSelection::Last24Hours);
    refresh_boundaries(
        &views,
        &window,
        &adapter,
        &db_path,
        &events,
        &signals_tx,
        &clock,
        &reads,
    );

    views.window_hidden();
    assert_eq!(views.page(), None);

    // 设置线程与用量线程持有的通道须先关闭
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

type Event = Box<dyn FnOnce() + Send>;

struct Proxy(crossbeam_channel::Sender<Event>);

impl slint::platform::EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, event: Event) -> Result<(), slint::EventLoopError> {
        self.0
            .send(event)
            .map_err(|_| slint::EventLoopError::EventLoopTerminated)
    }
}

fn at(day: i8, hour: i8, minute: i8, second: i8) -> Timestamp {
    jiff::civil::date(2026, 12, day)
        .at(hour, minute, second, 0)
        .to_zoned(jiff::tz::TimeZone::system())
        .unwrap()
        .timestamp()
}

// 每条一美元、一输入 token；午间和午夜各有一条恰好进入新区间的记录。
// 其余四十条一直在范围内，让滚动位置、展开分组和请求详情有可保留的对象。
fn seed(db_path: &Path) {
    use model::{
        Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
        ServiceTier, TokenCounts, UsageRecord,
    };
    let plugin = "example-range";
    let ts = at(10, 10, 0, 0);
    let file = FileState {
        plugin_id: plugin.into(),
        stream_id: "main".into(),
        path: db_path.with_extension("jsonl"),
        file_key: "range".into(),
        size: 42,
        mtime: ts,
        offset: 42,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: ts,
    };
    let records: Vec<_> = (0_u8..42)
        .map(|i| {
            let ts = match i {
                40 => at(10, 12, 35, 0),
                41 => at(11, 0, 0, 0),
                _ => ts,
            };
            (
                UsageRecord {
                    plugin_id: plugin.into(),
                    stream_id: "main".into(),
                    dedup: [i; 32],
                    dedup_parts: vec![],
                    ts,
                    model: if i < 40 { "common" } else { "boundary" }.into(),
                    provider: None,
                    effort: None,
                    session: None,
                    session_title: None,
                    service_tier: ServiceTier::Standard,
                    cwd: None,
                    subagent: false,
                    granularity: Granularity::Request,
                    tokens: TokenCounts {
                        input: 1,
                        cache_read: 0,
                        cache_write_5m: 0,
                        cache_write_1h: 0,
                        output: 0,
                        reasoning: 0,
                    },
                    reported_cost: None,
                    duration_ms: None,
                    first_token_ms: None,
                },
                DuplicatePolicy::Ignore,
            )
        })
        .collect();
    let pricer: Pricer = std::sync::Arc::new(|_| Priced {
        status: PricingStatus::Priced,
        price_model: None,
        price_from: None,
        tier: Some(0),
        cost: Some(Money {
            nano: 1_000_000_000,
            currency: Currency::Usd,
        }),
    });
    let mut conn = store::open(db_path).unwrap();
    let tz = jiff::tz::TimeZone::system();
    store::rebuild_rollup(&mut conn, None, &tz).unwrap();
    assert_eq!(
        store::write_usage(
            &mut conn,
            &records,
            store::UsageFile::State(&file),
            &pricer,
            &tz
        )
        .unwrap()
        .inserted,
        42
    );
}

#[track_caller]
fn until(
    events: &crossbeam_channel::Receiver<Event>,
    reason: &str,
    mut ready: impl FnMut() -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        for event in events.try_iter() {
            event();
        }
        slint::platform::update_timers_and_animations();
        if ready() {
            return;
        }
        assert!(Instant::now() < deadline, "等待{reason}超时");
        std::thread::sleep(Duration::from_millis(4));
    }
}

#[derive(Debug, Clone, Copy)]
enum Entry {
    Visible,
    Restored,
    Settings,
    Pricing,
    FileReset,
    PluginChanged,
}

fn frame(adapter: &MinimalSoftwareWindow, pixels: &mut [PremultipliedRgbaColor]) {
    slint::platform::update_timers_and_animations();
    adapter.request_redraw();
    assert!(adapter.draw_if_needed(|renderer| {
        renderer.render(pixels, adapter.size().width as usize);
    }));
}

#[allow(clippy::too_many_arguments)]
fn refresh_boundaries(
    views: &MainViews,
    window: &MainWindow,
    adapter: &MinimalSoftwareWindow,
    db_path: &Path,
    events: &crossbeam_channel::Receiver<Event>,
    signals: &crossbeam_channel::Sender<store::ChangeSignal>,
    clock: &Cell<Timestamp>,
    reads: &Cell<u32>,
) {
    let chart = Rc::new(RefCell::new(Vec::new()));
    let history = chart.clone();
    let reader = app::bridge::main_window::range_series_reader_at(db_path).unwrap();
    views.on_chart_refresh(move |snap| {
        let series = reader(snap, None).unwrap();
        let app::bridge::main_window::RangePoints::Hourly(points, _) = series.points else {
            panic!("需要小时序列")
        };
        history
            .borrow_mut()
            .push((snap, points.iter().map(|p| p.totals.requests).sum::<u64>()));
    });
    let ledger = window.global::<LedgerData>();
    let overview = window.global::<OverviewData>();
    let bar = window.global::<ClientBarData>();
    let populated = |n: u64| {
        let sum: u64 = ledger
            .get_requests()
            .iter()
            .filter(|x| x.row_kind == 0)
            .map(|x| x.input_text.parse::<u64>().unwrap_or_default())
            .sum();
        !ledger.get_loading()
            && !ledger.get_loading_more()
            && sum == n
            && overview.get_requests().as_str() == n.to_string()
            && bar
                .get_items()
                .row_data(0)
                .is_some_and(|x| x.cost.as_str() == format!("${n}"))
            && chart
                .borrow()
                .last()
                .is_some_and(|(snap, total)| snap.at == clock.get() && *total == n)
    };
    let size = adapter.size();
    let mut pixels =
        vec![PremultipliedRgbaColor::default(); size.width as usize * size.height as usize];
    let mut drift = Vec::new();
    for entry in [
        Entry::Visible,
        Entry::Restored,
        Entry::FileReset,
        Entry::PluginChanged,
        Entry::Settings,
        Entry::Pricing,
    ] {
        for (before, after, n) in [
            (at(10, 12, 34, 59), at(10, 12, 35, 0), 40),
            (at(10, 23, 59, 59), at(11, 0, 0, 0), 41),
        ] {
            clock.set(before);
            views.window_shown();
            until(events, "旧区间四处数据", || populated(n));
            let group = ledger
                .get_requests()
                .iter()
                .find(|r| r.row_kind == 0 && r.name_text == "common")
                .unwrap();
            if !group.expanded {
                ledger.invoke_group_toggled(group.group_key.clone());
            }
            until(events, "已展开的基准分组", || {
                !ledger.get_loading_more()
                    && ledger
                        .get_requests()
                        .iter()
                        .any(|r| r.row_kind == 1 && r.group_key == group.group_key)
            });
            // 不用给 LedgerData 塞伪造位置：先走真实列表的离屏滚轮，再用渲染后的布局读回。
            if ledger.get_drawer_open() {
                ledger.invoke_request_selected(ledger.get_selected_request_id());
            }
            assert!(!ledger.get_drawer_open());
            frame(adapter, &mut pixels);
            if ledger.get_list_offset() < 60.0 {
                window
                    .window()
                    .dispatch_event(WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(400.0, 520.0),
                        delta_x: 0.0,
                        delta_y: -320.0,
                    });
            }
            until(events, "真实滚轮已滚动列表", || {
                frame(adapter, &mut pixels);
                ledger.get_list_offset() >= 60.0
            });
            let offset = ledger.get_list_offset();
            let collapsed = ledger.get_list_collapsed();
            let row = ledger
                .get_requests()
                .iter()
                .find(|r| r.row_kind == 1 && r.group_key == group.group_key)
                .unwrap();
            if ledger.get_selected_request_id() != row.row_id || !ledger.get_drawer_open() {
                ledger.invoke_request_selected(row.row_id);
            }
            assert!(ledger.get_drawer_open());
            frame(adapter, &mut pixels);
            let reset = ledger.get_view_reset_seq();
            let scroll = ledger.get_scroll_top_seq();
            match entry {
                Entry::Restored => views.window_minimized(),
                Entry::Settings => {
                    window.set_settings_open(true);
                    window.invoke_settings_toggled(true);
                    assert_eq!(views.page(), Some(Page::Settings));
                }
                Entry::Pricing => {
                    window.invoke_switch_view(MainView::Pricing);
                    assert_eq!(views.page(), Some(Page::Pricing));
                }
                _ => {}
            }
            frame(adapter, &mut pixels);
            let previous_reads = reads.get();
            let previous_charts = chart.borrow().len();
            clock.set(after);
            match entry {
                Entry::Visible => views.window_shown(),
                Entry::Restored => {
                    views.window_restored();
                    views.window_restored(); // 重复尺寸通知不能再发起一次刷新。
                }
                Entry::Settings | Entry::Pricing => window.invoke_switch_view(MainView::Overview),
                Entry::FileReset => signals
                    .send(store::ChangeSignal::FileReset {
                        plugin_id: "example-range".into(),
                        stream_id: "main".into(),
                    })
                    .unwrap(),
                Entry::PluginChanged => signals
                    .send(store::ChangeSignal::PluginChanged {
                        id: "example-range".into(),
                    })
                    .unwrap(),
            }
            until(
                events,
                &format!("{entry:?} {after} 新区间四处数据"),
                || populated(n + 1),
            );
            assert_eq!(reads.get() - previous_reads, 1, "{entry:?} 每次取时一次");
            assert_eq!(
                chart.borrow().len() - previous_charts,
                1,
                "{entry:?} 柱图不能重复加载"
            );
            assert_eq!(ledger.get_view_reset_seq(), reset, "{entry:?}");
            assert_eq!(ledger.get_scroll_top_seq(), scroll, "{entry:?}");
            frame(adapter, &mut pixels);
            frame(adapter, &mut pixels);
            let actual = (ledger.get_list_offset(), ledger.get_list_collapsed());
            if (actual.0 - offset).abs() > 1.0 || (actual.1 - collapsed).abs() > 1.0 {
                drift.push((entry, after, (offset, collapsed), actual));
            }
            assert!(
                ledger
                    .get_requests()
                    .iter()
                    .any(|r| r.group_key == group.group_key && r.expanded),
                "{entry:?}"
            );
            assert!(ledger.get_drawer_open(), "{entry:?}");
            assert_eq!(ledger.get_selected_request_id(), row.row_id, "{entry:?}");
        }
    }
    let outside = jiff::civil::date(2026, 11, 1);
    let outside_signals = [
        (
            "example-outside-usage",
            store::ChangeSignal::Usage {
                plugin_id: "example-outside-usage".into(),
                days: [outside].into(),
            },
        ),
        (
            "example-outside-purge",
            store::ChangeSignal::Purged {
                days: [outside].into(),
            },
        ),
    ];
    let original_snapshot = views.range_snapshot();
    let previous_charts = chart.borrow().len();
    // 当前时间已经过下一分钟，但不相关日期的事件只更新客户端成员，不改变范围。
    clock.set(at(11, 0, 1, 0));
    for (id, signal) in outside_signals {
        assert!(!bar.get_items().iter().any(|item| item.plugin_id == id));
        register_test_plugin(db_path, id);
        signals.send(signal).unwrap();
        until(events, id, || {
            bar.get_items().iter().any(|item| item.plugin_id == id)
        });
        assert_eq!(views.range_snapshot(), original_snapshot);
        assert_eq!(chart.borrow().len(), previous_charts);
        assert_eq!(overview.get_requests(), "42");
        assert_eq!(bar.get_items().row_data(0).unwrap().cost, "$42");
    }
    // 隐藏期间的写入不推进共享时刻，重新显示后加载最新数据。
    views.window_hidden();
    let hidden_snapshot = views.range_snapshot();
    let hidden_reads = reads.get();
    let hidden_charts = chart.borrow().len();
    let id = "example-hidden";
    register_test_plugin(db_path, id);
    clock.set(at(11, 0, 2, 0));
    signals
        .send(store::ChangeSignal::PluginChanged { id: id.into() })
        .unwrap();
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        for event in events.try_iter() {
            event();
        }
        slint::platform::update_timers_and_animations();
        std::thread::sleep(Duration::from_millis(4));
    }
    assert_eq!(views.range_snapshot(), hidden_snapshot);
    assert_eq!(reads.get(), hidden_reads);
    assert!(!bar.get_items().iter().any(|item| item.plugin_id == id));
    views.window_shown();
    until(events, "重新显示后客户端按钮更新", || {
        bar.get_items().iter().any(|item| item.plugin_id == id)
    });
    assert_eq!(reads.get() - hidden_reads, 1);
    assert_eq!(chart.borrow().len() - hidden_charts, 1);
    assert_eq!(views.range_snapshot().at, clock.get());
    assert!(
        drift.is_empty(),
        "真实离屏表格刷新前后滚动差异（滚动偏移、缩起量）: {drift:?}"
    );
}

// 注册一个虚构用户插件，用真实批准摘要触发客户端按钮成员更新。
fn register_test_plugin(db_path: &Path, id: &str) {
    let plugin_dir = db_path.parent().unwrap().join("plugins");
    let dir = plugin_dir.join(id);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("plugin.toml"),
        format!("[plugin]\napi_version=1\nid='{id}'\nname='{id}'\nversion='1.0.0'\nkind='agent'\n"),
    )
    .unwrap();
    let (registry, _) = app::usage::load_plugin_registry(db_path, &[], &plugin_dir).unwrap();
    let candidate = registry.iter().find(|plugin| plugin.id == id).unwrap();
    let digest = &candidate.digests.as_ref().expect("虚构插件清单有效").access;
    store::open(db_path).unwrap().execute(
        "INSERT INTO plugins (id, enabled, approved_digest, extra_roots) VALUES (?1, 1, ?2, '[]')",
        (id, digest),
    ).unwrap();
}
