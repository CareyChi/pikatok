//! 概览视图（dev-ui.md U05、U18）：经主窗口装配走一遍各状态与跳转。
//!
//! 设置环境变量 `PIKATOK_SCREENSHOT_DIR` 时把离屏渲染的画面写到该目录。数据全部为虚构。

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use app::bridge::Bridge;
use app::bridge::main_window::range_chart::{apply_chart_metric, sync_chart};
use app::bridge::main_window::ui::{
    AccountsData, AccountsStep, ClientBarData, LedgerData, LedgerStatusFilter, MainView,
    MainWindow, OverviewData, QuotaBlockTier, QuotaBlockTone, Theme, ThemeMode,
};
use app::bridge::main_window::views::{MainViews, Page, SharedSettings, ViewEnv};
use app::bridge::main_window::{RangeRulerState, range_model::RangeSelection, range_series_reader};
use app::settings::Settings;
use app::usage::{UsageConfig, spawn_usage};
use crossbeam_channel::{Sender, unbounded};
use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, date},
    tz::TimeZone,
};
use model::{
    Account, Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer,
    PricingStatus, QuotaErrorKind, QuotaReport, QuotaWindow, ServiceTier, TokenCounts, Unit,
    UsageRecord, WriteRequest,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, LogicalSize, Model, PhysicalSize,
    platform::{
        EventLoopProxy, Key, Platform, PlatformError, PointerEventButton, WindowAdapter,
        WindowEvent,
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

thread_local! {
    static TEST_CLOCK: Cell<Option<(Duration, Option<Instant>)>> = const { Cell::new(None) };
}

fn platform_time() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    match TEST_CLOCK.with(Cell::get) {
        Some((base, tick)) => base + tick.map_or(Duration::ZERO, |t| t.elapsed()),
        None => START.get_or_init(Instant::now).elapsed(),
    }
}

impl Platform for Offscreen {
    fn duration_since_start(&self) -> Duration {
        platform_time()
    }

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

fn click(window: &MainWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    window
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    window
        .window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    window
        .window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    window.window().dispatch_event(WindowEvent::PointerExited);
}

/// 用独立写线程写入账户数据；返回时全部请求已落库。
fn write_accounts(db: &Path, requests: impl FnOnce(&Sender<WriteRequest>)) {
    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));
    let writer = store::spawn_writer(store::open(db).unwrap(), pricer, TimeZone::UTC).unwrap();
    requests(&writer.sender);
    writer.join().unwrap();
}

fn save_account(writer: &Sender<WriteRequest>, label: &str, sort: i32) {
    writer
        .send(WriteRequest::AccountSave(Account {
            id: 0,
            plugin_id: "example-relay".into(),
            auto: false,
            label: label.into(),
            inputs: BTreeMap::new(),
            secret_refs: BTreeMap::new(),
            refresh_secs: None,
            enabled: true,
            sort,
        }))
        .unwrap();
}

/// 一个虚构额度窗口：标签、时长、已用百分比与距现在的重置秒数。
fn quota_window(label: &str, minutes: u32, percent: u32, reset_in: i64) -> QuotaWindow {
    QuotaWindow {
        id: label.into(),
        label: Some(label.into()),
        used_ppm: percent * 10_000,
        used: None,
        limit: None,
        unit: Unit::Percent,
        window_minutes: Some(minutes),
        resets_at: Some(
            Timestamp::now()
                .checked_add(SignedDuration::from_secs(reset_in))
                .unwrap(),
        ),
    }
}

fn report(writer: &Sender<WriteRequest>, account_id: i64, windows: Vec<QuotaWindow>) {
    writer
        .send(WriteRequest::QuotaResult {
            account_id,
            result: Ok(QuotaReport {
                plan: Some("Example Pro".into()),
                windows,
                balances: Vec::new(),
                fetched_at: Timestamp::now(),
            }),
        })
        .unwrap();
}

struct Screen {
    adapter: Rc<MinimalSoftwareWindow>,
    directory: Option<PathBuf>,
}

impl Screen {
    /// 按浅色与深色各渲染一次；布局的绑定环只在渲染时暴露，因此不写文件时也渲染。
    fn shoot(&self, window: &MainWindow, name: &str, width: u32, height: u32, scale: f32) {
        if self.directory.is_some()
            && matches!(
                name,
                "normal-986x616"
                    | "quota-many-986x616"
                    | "empty-range"
                    | "clients-overflow"
                    | "bar-hover"
            )
        {
            for (extra, dpi) in [(1.5, 150), (1.75, 175)] {
                self.paint(window, &format!("{name}-{dpi}"), width, height, extra);
            }
        }
        self.paint(window, name, width, height, scale);
    }

    fn paint(&self, window: &MainWindow, name: &str, width: u32, height: u32, scale: f32) {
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
            if let Some(directory) = &self.directory {
                fs::write(
                    directory.join(format!("overview-{name}-{suffix}.png")),
                    png(size.width, size.height, &rgb),
                )
                .unwrap();
            }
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
            session_title: None,
            effort: None,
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

// 单独编译 OverviewView，验证表格覆盖式延伸与上半区几何不变（ui.md §4.2）。
mod overview_collapse_probe {
    slint::slint! {
        #[edition = "1.19"]
        import { OverviewData, OverviewView } from "../ui/views/overview.slint";
        import { LedgerData, LedgerDetail, LedgerDimension, LedgerFormulaLine } from "../ui/views/ledger.slint";
        import { SessionData } from "../ui/views/session.slint";
        import { QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView } from "../ui/widgets/quota_block.slint";
        export { OverviewData, LedgerData, LedgerDetail, LedgerDimension, LedgerFormulaLine, SessionData, QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView }
        export component OverviewCollapseProbe inherits Window {
            out property <length> collapsed: view.chart-collapsed;
            out property <length> chart-height: view.chart-container-height;
            out property <length> drawer-x: view.drawer-x;
            out property <length> drawer-y: view.drawer-y;
            out property <length> drawer-width: view.drawer-width;
            out property <length> drawer-height: view.drawer-height;
            out property <bool> drawer-visible: view.drawer-visible;
            out property <length> drawer-scroll-offset: view.drawer-scroll-offset;
            out property <length> quota-divider-x: view.quota-divider-x;

            view := OverviewView {
                width: 100%;
                height: 100%;
            }
        }
    }
}

// 单独编译额度块，验证倒计时放不下时整体省略（ui.md §4.4）。
mod quota_countdown_probe {
    slint::slint! {
        #[edition = "1.19"]
        import {
            QuotaBlock,
            QuotaBlockTier,
            QuotaBlockTone,
            QuotaRowView,
            QuotaWindowView,
        } from "../ui/widgets/quota_block.slint";
        export { QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView }
        export component QuotaCountdownProbe inherits Window {
            in property <[QuotaRowView]> rows: [];
            // 额度块宽度：窄块放不下倒计时，宽块放得下
            in property <length> block-width: 240px;
            width: 700px;
            height: 120px;
            block := QuotaBlock {
                rows: root.rows;
                has-accounts: true;
                width: root.block-width;
                height: 100%;
            }
        }
    }
}

fn verify_overview_chart_collapse(adapter: &Rc<MinimalSoftwareWindow>) {
    let size = PhysicalSize::new(986, 616);
    adapter.set_size(size);
    let probe = overview_collapse_probe::OverviewCollapseProbe::new().unwrap();
    probe.show().unwrap();
    let overview = probe.global::<overview_collapse_probe::OverviewData>();
    overview.set_loaded(true);
    let ledger = probe.global::<overview_collapse_probe::LedgerData>();
    let session = probe.global::<overview_collapse_probe::SessionData>();
    let settle = || {
        let mut buf = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        for _ in 0..2 {
            slint::platform::update_timers_and_animations();
            adapter.request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(&mut buf, size.width as usize);
            });
        }
    };
    let wait_ms = |ms: u64| {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            settle();
            std::thread::sleep(Duration::from_millis(10));
        }
        settle();
    };
    let wheel = |delta_y: f32| {
        probe.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(400.0, 360.0),
            delta_x: 0.0,
            delta_y,
        });
        settle();
        // 等待平滑滚动动画（120 ms）结束
        wait_ms(180);
        (probe.get_collapsed(), probe.get_chart_height())
    };

    // 内容放得下时不延伸，上半区与柱状图保持原位置与尺寸
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        3
    ])));
    settle();
    wait_ms(10);
    let upper_y = session.get_section_y();
    let upper_h = session.get_section_height();
    let rest_overlay_y = session.get_overlay_y();
    assert_eq!(upper_h, 176.0);
    assert_eq!(rest_overlay_y, 201.0);
    assert_eq!(
        (probe.get_collapsed(), probe.get_chart_height()),
        (0.0, 104.0)
    );
    assert_eq!(wheel(-60.0), (0.0, 104.0));
    assert_eq!(session.get_section_y(), upper_y);
    assert_eq!(session.get_section_height(), upper_h);
    assert_eq!(session.get_overlay_y(), rest_overlay_y);

    // 表格内容超出高度：向后翻时整表覆盖式延伸至概览区顶部（201px），上半区几何不变
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        40
    ])));
    settle();
    assert_eq!(wheel(-60.0), (60.0, 104.0));
    assert_eq!(session.get_section_y(), upper_y);
    assert_eq!(session.get_section_height(), upper_h);
    assert_eq!(session.get_overlay_y(), rest_overlay_y - 60.0);

    assert_eq!(wheel(-200.0), (rest_overlay_y, 104.0));
    assert_eq!(session.get_section_y(), upper_y);
    assert_eq!(session.get_section_height(), upper_h);
    assert_eq!(session.get_overlay_y(), 0.0);

    assert_eq!(wheel(200.0), (60.0, 104.0));
    assert_eq!(session.get_section_y(), upper_y);
    assert_eq!(session.get_section_height(), upper_h);
    assert_eq!(session.get_overlay_y(), rest_overlay_y - 60.0);

    assert_eq!(wheel(80.0), (0.0, 104.0));
    assert_eq!(session.get_section_y(), upper_y);
    assert_eq!(session.get_section_height(), upper_h);
    assert_eq!(session.get_overlay_y(), rest_overlay_y);
    probe.hide().unwrap();
}

/// 验证概览页上半区（读数、图表、额度块空白处）滚轮与表格滚动一致、向回可还原，
/// 且抽屉打开时在抽屉上滚动不影响表格（ui.md §4.2、§4.3）。
fn verify_overview_upper_wheel(adapter: &Rc<MinimalSoftwareWindow>) {
    let size = PhysicalSize::new(986, 616);
    adapter.set_size(size);
    let probe = overview_collapse_probe::OverviewCollapseProbe::new().unwrap();
    probe.show().unwrap();
    let overview = probe.global::<overview_collapse_probe::OverviewData>();
    overview.set_loaded(true);
    overview.set_quota_loaded(true);
    overview.set_has_accounts(true);
    let ledger = probe.global::<overview_collapse_probe::LedgerData>();
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        40
    ])));
    let settle = || {
        let mut buf = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        for _ in 0..2 {
            slint::platform::update_timers_and_animations();
            adapter.request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(&mut buf, size.width as usize);
            });
        }
    };
    let wait_ms = |ms: u64| {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            settle();
            std::thread::sleep(Duration::from_millis(10));
        }
        settle();
    };
    let wheel_at = |x: f32, y: f32, delta_y: f32| {
        let position = LogicalPosition::new(x, y);
        probe
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        probe.window().dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y,
        });
        settle();
        wait_ms(180);
        (probe.get_collapsed(), ledger.get_list_offset())
    };

    settle();
    wait_ms(10);
    let divider_x = probe.get_quota_divider_x();

    // 以表格上滚动 -60 的结果作为基准
    let expected = wheel_at(400.0, 360.0, -60.0);
    assert!(expected.0 > 0.0, "基准滚轮应触发延伸：{expected:?}");
    assert_eq!(wheel_at(400.0, 360.0, 80.0), (0.0, 0.0));

    // 分别在读数、图表、额度块空白处滚动，结果与表格一致且向回可还原
    for (name, x, y) in [
        ("读数", 200.0, 48.0),
        ("图表", 300.0, 140.0),
        ("额度块空白处", divider_x + 120.0, 120.0),
    ] {
        let got = wheel_at(x, y, -60.0);
        assert_eq!(got, expected, "{name} 滚轮效果应与表格一致");
        let restored = wheel_at(x, y, 80.0);
        assert_eq!(restored, (0.0, 0.0), "{name} 向回滚动应还原");
    }

    // 抽屉打开时，在抽屉上滚动不影响表格
    ledger.set_drawer_open(true);
    settle();
    wait_ms(350);
    assert!(probe.get_drawer_visible());
    let before = (probe.get_collapsed(), ledger.get_list_offset());
    let after = wheel_at(divider_x + 120.0, 300.0, -120.0);
    assert_eq!(after, before, "抽屉打开时在抽屉上滚动不应影响表格");

    probe.hide().unwrap();
}

/// 验证订阅额度块滚动到头后，同一轮连续滚动（间隔 ≤ 200 ms）不带动表格；
/// 停顿超过 200 ms、新一轮开始已到头、或内容放得下时才滚动表格（U103）。
fn verify_quota_scroll_lock(adapter: &Rc<MinimalSoftwareWindow>) {
    let size = PhysicalSize::new(986, 616);
    adapter.set_size(size);
    let probe = overview_collapse_probe::OverviewCollapseProbe::new().unwrap();
    probe.show().unwrap();
    let overview = probe.global::<overview_collapse_probe::OverviewData>();
    overview.set_loaded(true);
    overview.set_quota_loaded(true);
    overview.set_has_accounts(true);
    let ledger = probe.global::<overview_collapse_probe::LedgerData>();
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        40
    ])));

    let make_rows = |count: usize| {
        let win = |present: bool, label: &str| overview_collapse_probe::QuotaWindowView {
            present,
            label: label.into(),
            percent: "60%".into(),
            countdown: "2h 后刷新".into(),
            countdown_short: "2h".into(),
            fills: slint::ModelRc::new(slint::VecModel::from(vec![1.0f32, 1.0, 0.4, 0.0])),
            tier: overview_collapse_probe::QuotaBlockTier::Mid,
            tone: overview_collapse_probe::QuotaBlockTone::Charge,
            tick: 0.5,
        };
        let rows: Vec<_> = (0..count)
            .map(|i| overview_collapse_probe::QuotaRowView {
                badge: "EX".into(),
                plugin_id: "".into(),
                color_index: (i % 6) as i32,
                hover_text: format!("示例账户 {i}").into(),
                error: "".into(),
                five_hour: win(true, "5小时"),
                weekly: win(true, "周"),
            })
            .collect();
        slint::ModelRc::new(slint::VecModel::from(rows))
    };

    struct ResumeClock;
    impl Drop for ResumeClock {
        fn drop(&mut self) {
            let current = platform_time();
            TEST_CLOCK.with(|c| c.set(Some((current, Some(Instant::now())))));
        }
    }

    let settle = || {
        let mut buf = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        for _ in 0..2 {
            slint::platform::update_timers_and_animations();
            adapter.request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(&mut buf, size.width as usize);
            });
        }
    };
    let base = platform_time();
    let _resume = ResumeClock;
    let clock_ms = Cell::new(0_u64);
    let set_clock = |ms: u64| {
        clock_ms.set(ms);
        TEST_CLOCK.with(|c| c.set(Some((base + Duration::from_millis(ms), None))));
    };
    let advance = |ms: u64| {
        set_clock(clock_ms.get() + ms);
        settle();
    };

    set_clock(0);
    overview.set_quota_rows(make_rows(10));
    settle();
    // 越过数据刷新后的 1 ms 抑制定时器
    advance(10);

    let quota_pos = LogicalPosition::new(probe.get_quota_divider_x() + 120.0, 88.0);
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: quota_pos,
    });
    let scroll_quota = |delta_y: f32| {
        probe.window().dispatch_event(WindowEvent::PointerScrolled {
            position: quota_pos,
            delta_x: 0.0,
            delta_y,
        });
        settle();
    };

    // 1. 连续滚到底并继续滚动，表格位置保持不变；每次滚动都重置 200 ms 计时
    for _ in 0..6 {
        scroll_quota(-120.0);
        advance(50);
    }
    assert_eq!(
        (probe.get_collapsed(), ledger.get_list_offset()),
        (0.0, 0.0)
    );
    // 连续在到头状态每隔 100 ms 再滚，累计超过 200 ms 仍被同一轮占用拦截
    advance(100);
    scroll_quota(-120.0);
    advance(100);
    scroll_quota(-120.0);
    advance(180);
    assert_eq!(
        (probe.get_collapsed(), ledger.get_list_offset()),
        (0.0, 0.0),
        "同一轮连续滚动到头后继续滚动不应带动表格"
    );

    // 2. 停顿超过 200 ms 后再滚一次，表格开始滚动（距上一下滚轮共 201 ms）
    advance(21);
    scroll_quota(-60.0);
    advance(180);
    let after_pause = (probe.get_collapsed(), ledger.get_list_offset());
    assert!(
        after_pause.0 > 0.0,
        "停顿 201 ms 后再滚应带动表格：{after_pause:?}"
    );

    // 3. 新一轮开始时额度块已到底：直接滚动表格，后续同轮事件继续滚动表格
    advance(201);
    scroll_quota(-60.0);
    advance(50);
    let mid_round = probe.get_collapsed();
    assert!(mid_round > after_pause.0, "新一轮已到底时首下应直接滚表格");
    scroll_quota(-60.0);
    advance(180);
    assert!(
        probe.get_collapsed() > mid_round,
        "新一轮已到底时后续同轮滚动应继续滚表格"
    );

    // 4. 额度放得下时直接滚动表格
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: 1000.0,
    });
    // 等待平滑滚动动画（Theme.motion_scroll = 120 ms）结束
    advance(180);
    assert_eq!(
        (probe.get_collapsed(), ledger.get_list_offset()),
        (0.0, 0.0)
    );
    overview.set_quota_rows(make_rows(2));
    settle();
    advance(10);
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: quota_pos,
    });
    scroll_quota(-60.0);
    advance(180);
    assert!(
        probe.get_collapsed() > 0.0,
        "额度内容放得下时滚轮应直接带动表格"
    );

    probe.hide().unwrap();
}

/// 验证请求详情抽屉的滑入/滑出动画、对齐几何与会话阅读器互斥（ui.md §4.3）。
fn verify_overview_request_drawer(adapter: &Rc<MinimalSoftwareWindow>) {
    let size = PhysicalSize::new(986, 616);
    adapter.set_size(size);
    let probe = overview_collapse_probe::OverviewCollapseProbe::new().unwrap();
    probe.show().unwrap();
    let overview = probe.global::<overview_collapse_probe::OverviewData>();
    overview.set_loaded(true);
    let ledger = probe.global::<overview_collapse_probe::LedgerData>();
    let session = probe.global::<overview_collapse_probe::SessionData>();

    struct ResumeClock;
    impl Drop for ResumeClock {
        fn drop(&mut self) {
            let current = platform_time();
            TEST_CLOCK.with(|c| c.set(Some((current, Some(Instant::now())))));
        }
    }

    let settle = || {
        let mut buf = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        for _ in 0..2 {
            slint::platform::update_timers_and_animations();
            adapter.request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(&mut buf, size.width as usize);
            });
        }
    };
    let base = platform_time();
    let _resume = ResumeClock;
    let set_clock = |ms: u64| {
        TEST_CLOCK.with(|c| c.set(Some((base + Duration::from_millis(ms), None))));
    };

    set_clock(0);
    settle();
    let divider_x = probe.get_quota_divider_x();
    assert!(!probe.get_drawer_visible());
    assert!((probe.get_drawer_x() - 986.0).abs() < 0.01);

    // 打开 120 ms 时左缘位于终点与窗口右缘之间；300 ms 时到位且对齐分隔线与概览区顶部
    ledger.set_drawer_open(true);
    settle();
    set_clock(120);
    settle();
    assert!(probe.get_drawer_visible());
    let mid_x = probe.get_drawer_x();
    assert!(
        mid_x > divider_x && mid_x < 986.0,
        "打开 120 ms 时抽屉左缘应在终点 ({divider_x}) 与窗口右缘 (986) 之间，实际：{mid_x}"
    );
    set_clock(300);
    settle();
    assert!((probe.get_drawer_x() - divider_x).abs() < 0.01);
    assert_eq!(probe.get_drawer_y(), 0.0);
    assert_eq!(probe.get_drawer_height(), 616.0);
    assert!((probe.get_drawer_width() - (986.0 - divider_x)).abs() < 0.01);
    assert!(probe.get_drawer_visible());

    // 关闭时滑出：120 ms 仍在途中且可见，300 ms 完全滑出后不可见
    set_clock(400);
    settle();
    ledger.set_drawer_open(false);
    settle();
    assert!(probe.get_drawer_visible());
    set_clock(520);
    settle();
    let close_mid_x = probe.get_drawer_x();
    assert!(close_mid_x > divider_x && close_mid_x < 986.0);
    assert!(probe.get_drawer_visible());
    set_clock(700);
    settle();
    assert!((probe.get_drawer_x() - 986.0).abs() < 0.01);
    assert!(!probe.get_drawer_visible());

    // 明细表覆盖式延伸后，抽屉位置与尺寸不变
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        40
    ])));
    settle();
    set_clock(800);
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: -200.0,
    });
    settle();
    set_clock(1000);
    settle();
    assert!(probe.get_collapsed() > 0.0);
    ledger.set_drawer_open(true);
    settle();
    set_clock(1300);
    settle();
    assert!((probe.get_drawer_x() - divider_x).abs() < 0.01);
    assert_eq!(probe.get_drawer_y(), 0.0);
    assert_eq!(probe.get_drawer_height(), 616.0);

    // 会话阅读器打开时不显示抽屉
    session.set_opened(true);
    settle();
    assert!(!probe.get_drawer_visible());
    session.set_opened(false);
    ledger.set_drawer_open(false);
    ledger.set_selected_request_id(-1);
    settle();
    set_clock(1800);
    settle();

    // 常驻抽屉滚动位置：换行与收起再打开归零，同请求刷新与滑出动画期间不变
    let make_detail = |model: &str| overview_collapse_probe::LedgerDetail {
        is_priced: true,
        model_text: model.into(),
        plugin_name: "Example".into(),
        date_text: "12-07 12:00".into(),
        has_reported_cost: true,
        reported_cost_text: "$0.10".into(),
        total_text: "$0.10".into(),
        tier_line: "tier".into(),
        ..Default::default()
    };
    let make_lines = |count: usize, tag: &str| {
        let rows: Vec<_> = (0..count)
            .map(|i| overview_collapse_probe::LedgerFormulaLine {
                label: format!("{tag}-{i}").into(),
                tokens_text: "1,000".into(),
                unit_price_text: "$1.00/M".into(),
                amount_text: "$0.001000".into(),
            })
            .collect();
        slint::ModelRc::new(slint::VecModel::from(rows))
    };
    let scroll_drawer = |delta_y: f32| {
        let position = LogicalPosition::new(divider_x + 120.0, 300.0);
        probe
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        probe.window().dispatch_event(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y,
        });
        settle();
    };

    ledger.set_detail(make_detail("model-a"));
    ledger.set_formula_lines(make_lines(60, "a"));
    ledger.set_selected_request_id(1);
    ledger.set_drawer_open(true);
    settle();
    set_clock(2100);
    settle();
    assert!(probe.get_drawer_visible());
    assert!((probe.get_drawer_x() - divider_x).abs() < 0.01);
    assert_eq!(probe.get_drawer_scroll_offset(), 0.0);
    scroll_drawer(-200.0);
    let scrolled_a = probe.get_drawer_scroll_offset();
    assert!(scrolled_a > 0.0, "抽屉内容应可向下滚动：{scrolled_a}");

    // 同一请求的数据刷新：滚动位置不重置
    ledger.set_detail(make_detail("model-a-refreshed"));
    ledger.set_formula_lines(make_lines(60, "a2"));
    settle();
    assert_eq!(probe.get_drawer_scroll_offset(), scrolled_a);

    // 抽屉已打开时直接换到另一条请求：滚动位置回到 0
    ledger.set_detail(make_detail("model-b"));
    ledger.set_formula_lines(make_lines(60, "b"));
    ledger.set_selected_request_id(2);
    settle();
    assert_eq!(probe.get_drawer_scroll_offset(), 0.0);

    // 收起滑出动画期间内容与滚动位置不变
    scroll_drawer(-160.0);
    let scrolled_b = probe.get_drawer_scroll_offset();
    assert!(scrolled_b > 0.0);
    set_clock(2200);
    settle();
    ledger.set_drawer_open(false);
    ledger.set_selected_request_id(-1);
    settle();
    set_clock(2320);
    settle();
    assert!(probe.get_drawer_visible());
    assert_eq!(probe.get_drawer_scroll_offset(), scrolled_b);
    assert_eq!(ledger.get_detail().model_text.as_str(), "model-b");
    set_clock(2500);
    settle();
    assert!(!probe.get_drawer_visible());

    // 收起后再打开（同一条请求 id=2）：滚动位置回到 0
    ledger.set_selected_request_id(2);
    ledger.set_drawer_open(true);
    settle();
    set_clock(2800);
    settle();
    assert_eq!(probe.get_drawer_scroll_offset(), 0.0);

    // 收起后再打开另一条请求（id=3）：滚动位置回到 0
    scroll_drawer(-120.0);
    assert!(probe.get_drawer_scroll_offset() > 0.0);
    ledger.set_drawer_open(false);
    ledger.set_selected_request_id(-1);
    settle();
    set_clock(3100);
    settle();
    ledger.set_detail(make_detail("model-c"));
    ledger.set_selected_request_id(3);
    ledger.set_drawer_open(true);
    settle();
    set_clock(3400);
    settle();
    assert_eq!(probe.get_drawer_scroll_offset(), 0.0);

    ledger.set_drawer_open(false);
    ledger.set_selected_request_id(-1);
    settle();
    set_clock(3700);
    settle();

    // 场景 C：会话阅读器打开期间列表变短，关闭阅读器后位置在范围内
    ledger.set_dimension(overview_collapse_probe::LedgerDimension::Session);
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        40
    ])));
    settle();
    set_clock(3800);
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: -300.0,
    });
    settle();
    set_clock(4000);
    settle();
    assert!(probe.get_collapsed() > 0.0);
    assert!(ledger.get_list_offset() > 0.0);

    // 打开会话阅读器，期间把列表缩短到完全放得下，再关闭
    session.set_opened(true);
    settle();
    set_clock(4700);
    settle();
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        5
    ])));
    settle();
    session.set_opened(false);
    settle();
    set_clock(5400);
    settle();
    assert_eq!(probe.get_collapsed(), 0.0);
    assert_eq!(ledger.get_list_offset(), 0.0);

    // 再次打开：滚到底部、打开后不缩短列表，关闭后仍在底部附近不被误夹取
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        40
    ])));
    settle();
    set_clock(5500);
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: -10_000.0,
    });
    settle();
    set_clock(5800);
    settle();
    let bottom_collapsed = probe.get_collapsed();
    let bottom_offset = ledger.get_list_offset();
    assert!(bottom_offset > 0.0);
    session.set_opened(true);
    settle();
    set_clock(6500);
    settle();
    session.set_opened(false);
    settle();
    set_clock(7200);
    settle();
    assert_eq!(probe.get_collapsed(), bottom_collapsed);
    assert_eq!(ledger.get_list_offset(), bottom_offset);

    // 打开期间列表只缩短一部分：关闭后夹到新上限，再滚一格不跳动
    session.set_opened(true);
    settle();
    set_clock(7900);
    settle();
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        15
    ])));
    settle();
    session.set_opened(false);
    settle();
    set_clock(8600);
    settle();
    let clamped_total = probe.get_collapsed() + ledger.get_list_offset();
    assert!(
        clamped_total < bottom_collapsed + bottom_offset,
        "关闭后应夹到新上限：{clamped_total}"
    );
    assert!(clamped_total > 0.0);
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: -60.0,
    });
    settle();
    set_clock(8800);
    settle();
    assert_eq!(
        probe.get_collapsed() + ledger.get_list_offset(),
        clamped_total
    );

    probe.hide().unwrap();
}

/// 离屏平台整个进程只能安装一次，且界面窗口只能在安装平台的线程里创建，
/// 因此这几项放在同一个测试里顺序执行。
#[test]
fn overview_behaviour() {
    let events: Events = Arc::default();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&adapter),
        events: Arc::clone(&events),
    }))
    .unwrap();
    overview_follows_range_and_data_and_embeds_ledger(Rc::clone(&adapter), &events);
    overview_quota_countdown_is_omitted_when_the_short_text_does_not_fit(&adapter);
}

fn overview_follows_range_and_data_and_embeds_ledger(
    adapter: Rc<MinimalSoftwareWindow>,
    events: &Events,
) {
    let dir = std::env::temp_dir().join(format!("pikatok-overview-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    drop(store::open(&db_path).unwrap());
    // Isolated synthetic registry: this test is independent of software installed on the host.
    for id in ["example-agent", "example-second-agent"] {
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
            "INSERT INTO plugins(id,enabled,extra_roots) VALUES (?1,1,'[]') ON CONFLICT(id) DO UPDATE SET enabled=1", [id]
        ).unwrap();
    }
    app::resources::init(
        &dir.join("builtin"),
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../pricing/data/prices.json"),
    )
    .unwrap();
    // 插件目录位置放一个文件，使首次额度读取失败。
    let blocked_plugins = dir.join("plugins");
    fs::write(&blocked_plugins, "").unwrap();

    verify_overview_chart_collapse(&adapter);
    verify_overview_upper_wheel(&adapter);
    verify_quota_scroll_lock(&adapter);
    verify_overview_request_drawer(&adapter);
    let screen = Screen {
        adapter,
        directory: std::env::var_os("PIKATOK_OVERVIEW_SHOTS")
            .or_else(|| std::env::var_os("PIKATOK_SCREENSHOT_DIR"))
            .map(PathBuf::from),
    };
    if let Some(directory) = &screen.directory {
        fs::create_dir_all(directory).unwrap();
    }

    let window = MainWindow::new().unwrap();
    window.window().set_size(LogicalSize::new(986.0, 616.0));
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
    // 范围用固定的自定义起止，结果不随运行日期变化
    let days = |first: Date, end: Date| RangeSelection::Custom {
        start: first.at(0, 0, 0, 0),
        end: Some(end.at(0, 0, 0, 0)),
    };
    let week = days(date(2026, 12, 1), date(2026, 12, 8));
    let mut ruler = RangeRulerState::new(week, &settings.get().money);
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
    let ledger = window.global::<LedgerData>();
    // 指标切换回调按主程序的接法写回窗口。
    let chart = Rc::new(RefCell::new(RangeRulerState::new(
        week,
        &settings.get().money,
    )));
    let selected = Rc::new(RefCell::new(Vec::new()));
    window.on_chart_metric_selected({
        let weak = window.as_weak();
        let chart = Rc::clone(&chart);
        let selected = Rc::clone(&selected);
        move |metric| {
            selected.borrow_mut().push(metric);
            apply_chart_metric(&weak.unwrap(), &mut chart.borrow_mut(), metric);
        }
    });

    window.show().unwrap();
    screen.shoot(&window, "loading", 986, 616, 1.0);
    views.window_shown();
    pump_until(events, || data.get_loaded() && data.get_quota_failed());
    assert!(!data.get_quota_loaded());
    screen.shoot(&window, "error", 986, 616, 1.0);

    // 数据变更信号触发重读，同步柱状图日序列。
    fs::remove_file(&blocked_plugins).unwrap();
    write(&db_path, &samples());
    let read_series = range_series_reader(&db_path).unwrap();
    {
        let mut c = chart.borrow_mut();
        c.apply_series(read_series(week, None).unwrap());
        sync_chart(&window, &c);
    }
    signals_tx
        .send(ChangeSignal::Usage {
            plugin_id: "example-agent".into(),
            days: BTreeSet::from([date(2026, 12, 7)]),
        })
        .unwrap();
    pump_until(events, || {
        data.get_requests() == "8" && !ledger.get_loading() && ledger.get_requests().row_count() > 0
    });
    assert!(!data.get_failed());
    // 读数行的折算金额不带 `≈`。
    assert!(data.get_cost().starts_with('$'));
    assert!(!data.get_cost().contains('≈'));
    // 输出 82400 / 总量 1874400；上一范围 50000 / 750000。
    assert_eq!(data.get_output_share(), "4.4%");
    assert_eq!(ledger.get_unpriced_count(), "1");

    // 客户端按钮：没有汇率时按原币种分段显示，每段用按钮的紧凑写法（ui.md §4.1、§4.6）。
    let bar = window.global::<ClientBarData>();
    pump_until(events, || {
        bar.get_items().row_count() > 0
            && bar
                .get_items()
                .row_data(0)
                .is_some_and(|item| item.cost != "—" && !item.cost.is_empty())
    });
    let button_costs: Vec<_> = (0..bar.get_items().row_count())
        .map(|index| {
            let item = bar.get_items().row_data(index).unwrap();
            (item.plugin_id.to_string(), item.cost.to_string())
        })
        .collect();
    assert_eq!(
        button_costs,
        [
            ("".to_owned(), "$67.3 + ¥86.2".to_owned()),
            ("example-agent".to_owned(), "$62.7".to_owned()),
            ("example-second-agent".to_owned(), "$4.5 + ¥86.2".to_owned()),
        ]
    );

    // 订阅额度块：没有账户。
    signals_tx
        .send(ChangeSignal::AccountChanged { id: 0 })
        .unwrap();
    pump_until(events, || data.get_quota_loaded());
    assert!(!data.get_quota_failed());
    assert!(!data.get_has_accounts());
    assert_eq!(data.get_quota_rows().row_count(), 0);
    screen.shoot(&window, "quota-no-account", 986, 616, 1.0);

    // 只有专用窗口的账户不占行。
    write_accounts(&db_path, |writer| {
        save_account(writer, "示例按月账户", 0);
        report(writer, 1, vec![quota_window("30d", 43_200, 10, 86_400)]);
    });
    signals_tx
        .send(ChangeSignal::AccountChanged { id: 1 })
        .unwrap();
    pump_until(events, || data.get_has_accounts());
    assert_eq!(data.get_quota_rows().row_count(), 0);
    screen.shoot(&window, "quota-no-window", 986, 616, 1.0);

    // 正常账户与出错且过期的账户。
    write_accounts(&db_path, |writer| {
        save_account(writer, "示例订阅", 1);
        report(
            writer,
            2,
            vec![
                quota_window("5h", 300, 38, 2 * 3_600 + 30 * 60),
                quota_window("7d", 10_080, 80, 3 * 86_400),
            ],
        );
        save_account(writer, "示例出错账户", 2);
        report(writer, 3, vec![quota_window("5h", 300, 10, -3_600)]);
        writer
            .send(WriteRequest::QuotaResult {
                account_id: 3,
                result: Err((QuotaErrorKind::Network, "api.example.com timed out".into())),
            })
            .unwrap();
    });
    signals_tx
        .send(ChangeSignal::QuotaChanged { account_id: 2 })
        .unwrap();
    pump_until(events, || data.get_quota_rows().row_count() == 2);
    let quota_row = |name: &str| {
        data.get_quota_rows()
            .iter()
            .find(|row| row.hover_text.starts_with(name))
            .unwrap()
    };
    let normal = quota_row("示例订阅");
    assert_eq!(normal.hover_text, "示例订阅 · Example Pro");
    assert_eq!(normal.error, "");
    let five_hour = normal.five_hour;
    assert!(five_hour.present);
    assert_eq!(five_hour.label, "5小时");
    assert_eq!(five_hour.percent, "62%");
    assert_eq!(five_hour.countdown, "2h 30min 后刷新");
    // 放不下时用的紧凑文案由 Rust 一并给出
    assert_eq!(five_hour.countdown_short, "2h 30min");
    // 剩余 62% 高于时间剩余比例，与电量面板同口径为 charge。
    assert_eq!(five_hour.tone, QuotaBlockTone::Charge);
    // 额度条按剩余比例取档：62% 落在 50%–75% 档
    assert_eq!(five_hour.tier, QuotaBlockTier::Mid);
    // 4 个分块自左点亮：前两块满，第三块点 48%。
    let fills: Vec<f32> = five_hour.fills.iter().collect();
    assert_eq!(fills, vec![1.0, 1.0, 0.48, 0.0]);
    // 节奏刻度在 5 小时窗口剩余时间过半处。
    assert!((0.4..0.5).contains(&five_hour.tick));
    let weekly = normal.weekly;
    assert_eq!(weekly.label, "周");
    assert_eq!(weekly.percent, "20%");
    // 剩余 20% 低于时间剩余比例（约 43%），与电量面板同口径为 ahead；
    // 额度条按剩余比例取档，不看这个档位。
    assert_eq!(weekly.tone, QuotaBlockTone::Ahead);
    // 额度条按剩余比例取档：20% 落在 25% 以下
    assert_eq!(weekly.tier, QuotaBlockTier::Low);
    assert!((0.4..0.45).contains(&weekly.tick));
    let failed = quota_row("示例出错账户");
    assert_eq!(failed.error, "网络错误");
    assert_eq!(failed.hover_text, "示例出错账户 · Example Pro · 网络错误");
    // 回满时间已过的窗口用电量格用 text-dim，且不写倒计时。
    assert_eq!(failed.five_hour.tone, QuotaBlockTone::Dim);
    assert_eq!(failed.five_hour.countdown, "");
    assert_eq!(failed.five_hour.countdown_short, "");
    // 档位仍按剩余比例给出（剩余 90%），画不画由界面决定
    assert_eq!(failed.five_hour.tier, QuotaBlockTier::Ok);
    assert!(!failed.weekly.present);

    screen.shoot(&window, "normal-986x616", 986, 616, 1.0);
    screen.shoot(&window, "normal-960x600", 960, 600, 1.0);
    screen.shoot(&window, "normal-150", 986, 616, 1.5);

    if screen.directory.is_some() {
        // 七日图中有金额的日期柱；展示该柱的日期及非空金额，再恢复指针。
        screen.paint(&window, "bar-idle", 986, 616, 1.0);
        window.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(262., 278.),
        });
        let until = Instant::now() + Duration::from_millis(280);
        while Instant::now() < until {
            pump(events);
            std::thread::sleep(Duration::from_millis(5));
        }
        screen.shoot(&window, "bar-hover", 986, 616, 1.0);
        window.window().dispatch_event(WindowEvent::PointerExited);
    }
    // 指针沿右 1/3 额度块的字母标列下移，悬停详情浮层出现并排版。
    let size = PhysicalSize::new(986, 616);
    window
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    screen.adapter.set_size(size);
    window.global::<Theme>().set_mode(ThemeMode::Light);
    let _ = screen.render(size);
    let idle = screen.render(size);
    let hovered = (165..315).step_by(8).any(|y| {
        window.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(669.0, y as f32),
        });
        pump(events);
        screen.render(size) != idle
    });
    assert!(hovered);
    window.window().dispatch_event(WindowEvent::PointerExited);

    // 键盘：先经过标题栏三个按钮（概览、定价、设置）、客户端按钮与七个时间范围按钮，
    // 其后是五个读数，逐个切换柱状图指标。
    let client_bar = window.global::<ClientBarData>();
    let header_stops = 3 + client_bar.get_items().row_count() + 7;
    for _ in 0..header_stops {
        press(&window, Key::Tab);
    }
    for metric in 0..5 {
        press(&window, Key::Tab);
        press(&window, Key::Return);
        assert_eq!(selected.borrow().last(), Some(&metric));
        assert_eq!(window.get_chart_metric(), metric);
    }
    // 指针点击第三个读数（请求数）。
    let readout_width = (986.0 - 2.0 * 16.0 - 16.0) * 2.0 / 3.0;
    click(&window, 16.0 + readout_width * 7.0 / 12.0, 180.0);
    assert_eq!(selected.borrow().last(), Some(&2));
    assert_eq!(window.get_chart_metric(), 2);

    // 概览内展开表格明细并打开抽屉，按 Esc 关闭抽屉而不离开概览（ui.md §4.8）。
    let first_group = ledger.get_requests().row_data(0).unwrap().group_key;
    ledger.invoke_group_toggled(first_group);
    pump_until(events, || {
        !ledger.get_loading_more()
            && ledger
                .get_requests()
                .row_data(1)
                .is_some_and(|row| row.row_kind == 1)
    });
    let detail_id = ledger.get_requests().row_data(1).unwrap().row_id;
    ledger.invoke_request_selected(detail_id);
    assert!(ledger.get_drawer_open());
    assert_eq!(ledger.get_selected_request_id(), detail_id);
    ledger.invoke_request_selected(detail_id);
    assert!(!ledger.get_drawer_open());
    assert_eq!(ledger.get_selected_request_id(), -1);
    ledger.invoke_request_selected(detail_id);
    assert!(ledger.get_drawer_open());
    window.invoke_focus_shortcuts();
    press(&window, Key::Escape);
    assert!(!ledger.get_drawer_open());
    assert_eq!(ledger.get_selected_request_id(), -1);
    assert_eq!(window.get_active_view(), MainView::Overview);

    // 未计价“查看”在概览内生效（不跳离概览）。
    ledger.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
    pump_until(events, || {
        !ledger.get_loading() && ledger.get_status_filter() == LedgerStatusFilter::Unpriced
    });
    assert_eq!(window.get_active_view(), MainView::Overview);
    ledger.invoke_status_filter_changed(LedgerStatusFilter::All);
    pump_until(events, || !ledger.get_loading());

    // 单日范围。
    let single_day = days(date(2026, 11, 1), date(2026, 11, 2));
    ruler.select(single_day);
    {
        let mut c = chart.borrow_mut();
        c.select(single_day);
        c.apply_series(read_series(single_day, None).unwrap());
        sync_chart(&window, &c);
    }
    pump_until(events, || data.get_requests() == "1");
    assert_eq!(ledger.get_unpriced_count(), "");

    // 全部未计价的范围：金额未知。
    let unpriced_day = days(date(2026, 10, 20), date(2026, 10, 21));
    ruler.select(unpriced_day);
    pump_until(events, || {
        data.get_cost() == "—" && data.get_requests() == "1"
    });

    // 空范围：读数均为 —，订阅额度块不受影响。
    let empty_day = days(date(2026, 12, 8), date(2026, 12, 9));
    ruler.select(empty_day);
    pump_until(events, || data.get_requests() == "—");
    assert_eq!(data.get_cost(), "—");
    assert_eq!(data.get_output_share(), "—");
    assert_eq!(data.get_quota_rows().row_count(), 2);
    if screen.directory.is_some() {
        let mut c = chart.borrow_mut();
        c.select(empty_day);
        c.apply_series(read_series(empty_day, None).unwrap());
        sync_chart(&window, &c);
        drop(c);
        pump_until(events, || {
            !ledger.get_loading() && ledger.get_requests().row_count() == 0
        });
        let until = Instant::now() + Duration::from_millis(360);
        while Instant::now() < until {
            pump(events);
            std::thread::sleep(Duration::from_millis(5));
        }
        screen.shoot(&window, "empty-range", 986, 616, 1.0);
    }

    // 恢复近 7 天，订阅行数超过可用高度时在块内滚动，且滚动条不压住文字。
    ruler.select(week);
    {
        let mut c = chart.borrow_mut();
        c.select(week);
        c.set_chart_metric(app::bridge::main_window::range_chart::ChartMetric::Cost);
        c.apply_series(read_series(week, None).unwrap());
        sync_chart(&window, &c);
    }
    write_accounts(&db_path, |writer| {
        for id in 4..10 {
            save_account(writer, "示例超长账户名称用于验证滚动与截断显示", id);
            report(
                writer,
                i64::from(id),
                vec![
                    quota_window("5h", 300, 45, 2 * 3_600 + 30 * 60),
                    quota_window("7d", 10_080, 30, 5 * 86_400 + 2 * 3_600 + 30 * 60),
                ],
            );
        }
    });
    signals_tx
        .send(ChangeSignal::AccountChanged { id: 4 })
        .unwrap();
    pump_until(events, || {
        data.get_quota_rows().row_count() == 8 && data.get_requests() == "8"
    });
    screen.shoot(&window, "quota-many-986x616", 986, 616, 1.0);
    screen.shoot(&window, "quota-many-960x600", 960, 600, 1.0);

    if screen.directory.is_some() {
        let bar = window.global::<ClientBarData>();
        let old = bar.get_items();
        let original = old.row_data(0).unwrap();
        let mut items = vec![original];
        for n in 1..=19 {
            items.push(app::bridge::main_window::ui::ClientItem {
                plugin_id: format!("example-{n}").into(),
                name: format!("示例 {n}").into(),
                ..Default::default()
            });
        }
        bar.set_items(slint::ModelRc::new(slint::VecModel::from(items)));
        screen.shoot(&window, "clients-overflow", 986, 616, 1.0);
        bar.set_items(old);
    }

    // “添加账户”直接打开添加账户表单，同电量面板。
    let accounts = window.global::<AccountsData>();
    data.invoke_add_account_activated();
    pump_until(events, || accounts.get_step() == AccountsStep::Choose);
    assert!(window.get_settings_open());
    assert_eq!(views.page(), Some(Page::Settings));

    drop(read_series);
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

/// 倒计时三档：整串、紧凑文案、整体省略（ui.md §4.4）。
fn overview_quota_countdown_is_omitted_when_the_short_text_does_not_fit(
    adapter: &Rc<MinimalSoftwareWindow>,
) {
    let probe = quota_countdown_probe::QuotaCountdownProbe::new().unwrap();
    probe.show().unwrap();
    let size = PhysicalSize::new(700, 120);
    adapter.set_size(size);
    let render = || -> Vec<u8> {
        let mut buffer =
            vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
        for _ in 0..2 {
            slint::platform::update_timers_and_animations();
            adapter.request_redraw();
            adapter.draw_if_needed(|renderer| {
                renderer.render(&mut buffer, size.width as usize);
            });
        }
        buffer
            .iter()
            .flat_map(|pixel| [pixel.red, pixel.green, pixel.blue])
            .collect()
    };
    let window_view =
        |present: bool, countdown: &str, short: &str| quota_countdown_probe::QuotaWindowView {
            present,
            label: "5小时".into(),
            percent: "62%".into(),
            countdown: countdown.into(),
            countdown_short: short.into(),
            fills: slint::ModelRc::new(slint::VecModel::from(vec![1.0f32, 1.0, 0.5, 0.0])),
            tier: quota_countdown_probe::QuotaBlockTier::Mid,
            tone: quota_countdown_probe::QuotaBlockTone::Charge,
            tick: 0.5,
        };
    let row = |countdown: &str, short: &str| quota_countdown_probe::QuotaRowView {
        badge: "EX".into(),
        plugin_id: "".into(),
        color_index: 0,
        hover_text: "示例订阅 · Example Pro".into(),
        error: "".into(),
        five_hour: window_view(true, countdown, short),
        weekly: window_view(false, "", ""),
    };
    let rows = |countdown: &str, short: &str| {
        slint::ModelRc::new(slint::VecModel::from(vec![row(countdown, short)]))
    };

    // 窄块：紧凑文案也放不下，倒计时整体不显示，与没有倒计时时画面相同
    probe.set_block_width(240.0);
    probe.set_rows(rows("12d 3h 45min 后刷新", "12d 3h 45min"));
    let narrow = render();
    probe.set_rows(rows("", ""));
    let narrow_without = render();
    assert_eq!(narrow, narrow_without, "放不下时倒计时应整体省略");

    // 宽块：倒计时仍显示（上一条不是因整块没画出来而通过）
    probe.set_block_width(600.0);
    probe.set_rows(rows("12d 3h 45min 后刷新", "12d 3h 45min"));
    let wide = render();
    probe.set_rows(rows("", ""));
    let wide_without = render();
    assert_ne!(wide, wide_without, "放得下时倒计时应显示");
}
