//! 概览视图（dev-ui.md U05）：经主窗口装配走一遍各状态与跳转。
//!
//! 设置环境变量 `PIKATOK_SCREENSHOT_DIR` 时把离屏渲染的画面写到该目录。数据全部为虚构。

mod common;

use std::{
    collections::{BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::RangeRulerState;
use app::bridge::main_window::ui::{
    MainView, MainWindow, OverviewData, OverviewDimension, Theme, ThemeMode,
};
use app::bridge::main_window::views::{MainViews, SharedSettings, ViewEnv};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::unbounded;
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
    ServiceTier, TokenCounts, UsageRecord,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalSize, Model, PhysicalSize,
    platform::{
        EventLoopProxy, Key, Platform, PlatformError, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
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

fn press(window: &MainWindow, key: Key) {
    let text: slint::SharedString = key.into();
    window
        .window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window
        .window()
        .dispatch_event(WindowEvent::KeyReleased { text });
}

struct Screen {
    adapter: Rc<MinimalSoftwareWindow>,
    directory: Option<PathBuf>,
}

impl Screen {
    /// 按浅色与深色各渲染一张。
    fn shoot(&self, window: &MainWindow, name: &str, width: u32, height: u32, scale: f32) {
        let Some(directory) = &self.directory else {
            return;
        };
        window
            .window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        let size = PhysicalSize::new(
            (width as f32 * scale) as u32,
            (height as f32 * scale) as u32,
        );
        self.adapter.set_size(size);
        for (mode, suffix) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
            window.global::<Theme>().set_mode(mode);
            // 布局随尺寸变化后再画一次。
            self.render(size);
            let rgb = self.render(size);
            fs::write(
                directory.join(format!("overview-{name}-{suffix}.png")),
                png(size.width, size.height, &rgb),
            )
            .unwrap();
        }
    }

    fn render(&self, size: PhysicalSize) -> Vec<u8> {
        slint::platform::update_timers_and_animations();
        let mut buffer =
            vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        self.adapter.request_redraw();
        self.adapter.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, size.width as usize);
        });
        buffer
            .iter()
            .flat_map(|pixel| [pixel.red, pixel.green, pixel.blue])
            .collect()
    }
}

/// 不压缩的最小 PNG。
fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(u32::MAX, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
            crc
        })
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let body = [kind.as_slice(), data].concat();
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    let raw: Vec<u8> = rgb
        .chunks(width as usize * 3)
        .flat_map(|row| std::iter::once(0).chain(row.iter().copied()))
        .collect();
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.chunks(0xFFFF).count();
    for (index, block) in raw.chunks(0xFFFF).enumerate() {
        zlib.push(u8::from(index + 1 == blocks));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(block);
    }
    let (a, b) = raw.iter().fold((1_u32, 0_u32), |(a, b), &byte| {
        let a = (a + u32::from(byte)) % 65_521;
        (a, (b + a) % 65_521)
    });
    zlib.extend(((b << 16) | a).to_be_bytes());

    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// 一条虚构请求及其计价结果。
struct Sample {
    plugin: &'static str,
    day: jiff::civil::Date,
    model: &'static str,
    project: Option<&'static str>,
    tokens: [u64; 3],
    /// 币种与纳元金额；`None` 表示未计价。
    cost: Option<(Currency, i64)>,
    tier: u8,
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
            model: sample.model.into(),
            provider: None,
            service_tier: ServiceTier::Standard,
            session: None,
            cwd: sample.project.map(Into::into),
            subagent: false,
            granularity: Granularity::Request,
            tokens: TokenCounts {
                input: sample.tokens[0],
                cache_read: sample.tokens[1],
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: sample.tokens[2],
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
            tier: sample.cost.map(|_| sample.tier),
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

fn samples() -> Vec<Sample> {
    const USD: Currency = Currency::Usd;
    const AGENT: &str = "example-agent";
    const OTHER: &str = "example-second-agent";
    const LONG_MODEL: &str =
        "example-large-model-with-an-extremely-long-preview-name-2026-12-07-thinking-experimental";
    const LONG_PROJECT: &str = "/home/example/a-very-long-project-directory-name-that-has-to-be-elided-in-the-project-list";
    let sample = |plugin, day, model, project, tokens, cost, tier| Sample {
        plugin,
        day,
        model,
        project,
        tokens,
        cost,
        tier,
    };
    let today = date(2026, 12, 7);
    let earlier = date(2026, 12, 3);
    let before = date(2026, 11, 27);
    let usd = |cents: i64| Some((USD, cents * 10_000_000));
    vec![
        sample(
            AGENT,
            today,
            LONG_MODEL,
            Some(LONG_PROJECT),
            [120_000, 900_000, 40_000],
            usd(4210),
            1,
        ),
        sample(
            AGENT,
            today,
            "example-opus",
            Some("/home/example/work/api"),
            [80_000, 400_000, 22_000],
            usd(1875),
            0,
        ),
        sample(
            OTHER,
            today,
            "example-cny",
            Some("/home/example/play/api"),
            [60_000, 100_000, 9_000],
            Some((Currency::Cny, 86_200_000_000)),
            0,
        ),
        sample(
            OTHER,
            earlier,
            "example-flash",
            Some("/home/example/site"),
            [40_000, 30_000, 5_000],
            usd(410),
            0,
        ),
        sample(
            AGENT,
            earlier,
            "example-mini",
            None,
            [30_000, 10_000, 4_000],
            usd(188),
            0,
        ),
        sample(
            AGENT,
            earlier,
            "example-nano",
            Some("/home/example/tools"),
            [9_000, 1_000, 900],
            usd(1),
            0,
        ),
        sample(
            OTHER,
            earlier,
            "example-turbo",
            Some("/home/example/docs"),
            [5_000, 0, 700],
            usd(42),
            0,
        ),
        sample(
            OTHER,
            earlier,
            "example-unlisted",
            Some("/home/example/sandbox"),
            [7_000, 0, 800],
            None,
            0,
        ),
        sample(
            AGENT,
            before,
            "example-opus",
            Some("/home/example/work/api"),
            [200_000, 500_000, 50_000],
            usd(5200),
            0,
        ),
        sample(
            AGENT,
            date(2026, 11, 1),
            LONG_MODEL,
            Some(LONG_PROJECT),
            [900_000_000_000, 8_000_000_000_000, 70_000_000_000],
            usd(9_876_543_210),
            1,
        ),
        sample(
            AGENT,
            date(2026, 10, 20),
            "example-unlisted",
            None,
            [1_000, 0, 100],
            None,
            0,
        ),
    ]
}

#[test]
fn overview_follows_range_and_data_and_links_to_the_ledger() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-overview-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());
    // 插件目录位置放一个文件，使首次读取失败。
    let blocked_plugins = dir.join("plugins");
    fs::write(&blocked_plugins, "").unwrap();

    let events: Events = Arc::default();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&adapter),
        events: Arc::clone(&events),
    }))
    .unwrap();
    let screen = Screen {
        adapter,
        directory: std::env::var_os("PIKATOK_SCREENSHOT_DIR").map(PathBuf::from),
    };
    if let Some(directory) = &screen.directory {
        fs::create_dir_all(directory).unwrap();
    }

    let window = MainWindow::new().unwrap();
    window.window().set_size(LogicalSize::new(960.0, 640.0));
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
    let mut ruler = RangeRulerState::new(date(2026, 12, 7), &settings.get().money);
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
    let data = window.global::<OverviewData>();

    window.show().unwrap();
    screen.shoot(&window, "loading", 960, 640, 1.0);
    views.window_shown();
    pump_until(&events, || data.get_failed());
    assert!(!data.get_loaded());
    screen.shoot(&window, "error", 960, 640, 1.0);

    // 数据变更信号触发重读。
    fs::remove_file(&blocked_plugins).unwrap();
    write(&db_path, &samples());
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-agent".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(&events, || data.get_loaded());
    assert!(!data.get_failed());
    assert_eq!(data.get_requests(), "8");
    assert!(data.get_cost().ends_with('≈'));
    assert_eq!(data.get_unpriced_count(), "1");
    assert_eq!(data.get_model_shares().row_count(), 6);
    assert_eq!(data.get_client_shares().row_count(), 2);
    assert!(!data.get_cost_delta().is_empty());
    screen.shoot(&window, "normal", 960, 640, 1.0);
    screen.shoot(&window, "normal-150", 960, 640, 1.5);
    screen.shoot(&window, "normal-min", 760, 520, 1.0);
    data.set_dimension(OverviewDimension::Client);
    screen.shoot(&window, "client", 960, 640, 1.0);
    data.set_dimension(OverviewDimension::Model);

    // 键盘：第一个可聚焦项是未计价的“查看”。
    press(&window, Key::Tab);
    screen.shoot(&window, "focus", 960, 640, 1.0);
    press(&window, Key::Return);
    pump_until(&events, || window.get_active_view() == MainView::Ledger);

    window.invoke_switch_view(MainView::Overview);
    data.invoke_high_tier_activated();
    pump_until(&events, || window.get_active_view() == MainView::Ledger);
    window.invoke_switch_view(MainView::Overview);
    data.invoke_share_activated(OverviewDimension::Client, 0);
    pump_until(&events, || window.get_active_view() == MainView::Ledger);
    window.invoke_switch_view(MainView::Overview);
    pump(&events);

    // 范围尺：90 天窗口中索引 89 为今天。
    ruler.select_indices(53, 53);
    pump_until(&events, || data.get_requests() == "1");
    assert_eq!(data.get_unpriced_count(), "");
    screen.shoot(&window, "large", 960, 640, 1.0);
    screen.shoot(&window, "large-min", 760, 520, 1.0);

    // 全部未计价的范围：金额未知。
    ruler.select_indices(41, 41);
    pump_until(&events, || data.get_unpriced_count() == "1");
    assert_eq!(data.get_cost(), "—");
    screen.shoot(&window, "unpriced", 960, 640, 1.0);

    ruler.select_indices(0, 0);
    pump_until(&events, || !data.get_has_requests());
    assert_eq!(data.get_cost(), "—");
    screen.shoot(&window, "empty", 960, 640, 1.0);

    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
