//! 客户端按钮行与按软件筛选（ui.md §4.1、§4.2）。数据全部为虚构。

mod common;

use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    path::Path,
    rc::Rc,
    sync::{Arc, Mutex},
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
    ComponentHandle, EventLoopError, Model,
    platform::{
        EventLoopProxy, Platform, PlatformError, WindowAdapter,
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

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    events: Events,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(Arc::clone(&self.events))))
    }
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

#[test]
fn client_bar_lists_plugins_and_filters_overview_and_ledger() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-client-bar-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());

    let events: Events = Arc::default();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&adapter),
        events: Arc::clone(&events),
    }))
    .unwrap();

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
    pump_until(&events, || client_bar.get_items().row_count() == 3);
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
            ("".to_owned(), "全部".to_owned(), "$10.00".to_owned()),
            (
                "example-alpha".to_owned(),
                "example-alpha".to_owned(),
                "$10.00".to_owned()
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
    pump_until(&events, || {
        overview.get_loaded() && overview.get_requests() == "2"
    });
    assert_eq!(overview.get_cost(), "$10.00");

    // 选中客户端按钮后概览只统计它
    client_bar.invoke_plugin_selected("example-alpha".into());
    pump_until(&events, || views.plugin().is_some());
    assert_eq!(client_bar.get_selected_plugin_id(), "example-alpha");
    pump_until(&events, || overview.get_requests() == "1");
    assert_eq!(overview.get_cost(), "$10.00");

    // 概览下方的汇总与明细表同样只统计所选软件
    pump_until(&events, || {
        !ledger.get_loading() && ledger.get_requests().row_count() == 1
    });

    // 在定价视图选中软件：切到概览并应用筛选
    window.invoke_switch_view(MainView::Pricing);
    client_bar.invoke_plugin_selected("example-beta".into());
    pump_until(&events, || {
        window.get_active_view() == MainView::Overview
            && views.plugin().as_deref() == Some("example-beta")
    });
    assert_eq!(client_bar.get_selected_plugin_id(), "example-beta");
    // 读数在上一次加载完成前保持旧值，因此等到金额真的变成未知
    pump_until(&events, || {
        overview.get_requests() == "1" && overview.get_cost() == "—"
    });
    // 全部未计价：金额未知
    assert_eq!(overview.get_cost(), "—");

    // 回到“全部”
    client_bar.invoke_plugin_selected("".into());
    pump_until(&events, || views.plugin().is_none());
    pump_until(&events, || overview.get_requests() == "2");

    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
