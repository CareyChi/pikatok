//! 概览视图（dev-ui.md U05、U18）：经主窗口装配走一遍各状态与跳转。
//!
//! 设置环境变量 `PIKATOK_SCREENSHOT_DIR` 时把离屏渲染的画面写到该目录。数据全部为虚构。

mod font_support;
#[path = "font_support/glyphs.rs"]
mod glyph_capability;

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
fn write_accounts(
    db: &Path,
    signal_tx: &Sender<ChangeSignal>,
    requests: impl FnOnce(&Sender<WriteRequest>),
) {
    let pricer = pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone()));
    let writer = store::spawn_writer(store::open(db).unwrap(), pricer, TimeZone::UTC).unwrap();
    let signals = writer.signals.clone();
    requests(&writer.sender);
    writer.join().unwrap();
    for signal in signals.try_iter() {
        signal_tx.send(signal).unwrap();
    }
}

fn save_account(writer: &Sender<WriteRequest>, id: i64, label: &str, sort: i32, enabled: bool) {
    writer
        .send(WriteRequest::AccountSave(Account {
            id,
            plugin_id: "example-relay".into(),
            auto: false,
            label: label.into(),
            inputs: BTreeMap::new(),
            secret_refs: BTreeMap::new(),
            refresh_secs: None,
            enabled,
            sort,
        }))
        .unwrap();
}

/// 一个虚构额度窗口：标签、时长、已用百分比与距现在的重置秒数。
fn quota_window(label: &str, minutes: u32, percent: u32, reset_in: i64) -> QuotaWindow {
    QuotaWindow {
        group: None,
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
        import { Theme, ThemeMode } from "../ui/theme.slint";
        import { OverviewData, OverviewView } from "../ui/views/overview.slint";
        import { NumMetricsProbe } from "../ui/widgets/num_text.slint";
        import { LedgerData, LedgerDetail, LedgerDimension, LedgerFormulaLine } from "../ui/views/ledger.slint";
        import { SessionData } from "../ui/views/session.slint";
        import { QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView } from "../ui/widgets/quota_block.slint";
        export { Theme, ThemeMode, OverviewData, LedgerData, LedgerDetail, LedgerDimension, LedgerFormulaLine, SessionData, QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView }
        export component OverviewCollapseProbe inherits Window {
            // 真实主窗口会先测量字体，单独装配概览页时也要使用同一套度量。
            NumMetricsProbe { }
            in-out property <int> chart-metric: 0;
            callback metric-selected(int);
            out property <length> collapsed: view.chart-collapsed;
            out property <float> back-top-opacity: view.back-top-opacity;
            out property <length> chart-height: view.chart-container-height;
            out property <length> drawer-x: view.drawer-x;
            out property <length> drawer-y: view.drawer-y;
            out property <length> drawer-width: view.drawer-width;
            out property <length> drawer-height: view.drawer-height;
            out property <bool> drawer-visible: view.drawer-visible;
            out property <length> drawer-scroll-offset: view.drawer-scroll-offset;
            out property <length> quota-divider-x: view.quota-divider-x;
            out property <length> quota-content-x: view.quota-content-x;
            out property <length> quota-refresh-x: view.quota-refresh-x;
            out property <length> quota-content-y: view.quota-content-y;
            out property <length> quota-content-width: view.quota-content-width;
            out property <length> quota-content-height: view.quota-content-height;
            out property <length> quota-title-line-height: title-measure.preferred-height;
            out property <length> quota-title-slot-height: slot-measure.preferred-height;

            title-measure := Text {
                visible: false;
                text: @tr("订阅额度");
                font-size: Theme.font_size_lg;
                font-family: Theme.font_ui;
            }

            slot-measure := Text {
                visible: false;
                text: @tr("订阅额度");
                font-size: Theme.font_size_sm;
                font-family: Theme.font_ui;
            }

            view := OverviewView {
                width: 100%;
                height: 100%;
                chart-metric: root.chart-metric;
                metric-selected(idx) => {
                    root.metric-selected(idx);
                }
            }
        }
    }
}

// 单独编译额度块，验证倒计时放不下时整体省略（ui.md §4.4）。
mod quota_countdown_probe {
    slint::slint! {
        #[edition = "1.19"]
        import { Theme } from "../ui/theme.slint";
        import { AccountDragState } from "../ui/widgets/account_drag.slint";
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
            callback reordered(int, int);
            in property <bool> quota-page: true;
            changed quota-page => { AccountDragState.keep-scope(root.quota-page ? 1 : 0); }
            width: 700px;
            height: 120px;
            background: Theme.bg;
            // 块贴左上角：未设 x 时 Window 内的块水平居中，字母标不在悬停测试的坐标 (12, 14) 上
            if root.quota-page : QuotaBlock {
                x: 0px;
                rows: root.rows;
                reorder(source,target) => { root.reordered(source,target); }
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
    let assert_top_edge = |y: f32| {
        let (_, rgb) = render_rgb(adapter, size, true);
        let line = probe
            .global::<overview_collapse_probe::Theme>()
            .get_hairline();
        let expected = [line.red(), line.green(), line.blue()];
        for x in [4, size.width / 2, size.width - 5] {
            assert_eq!(pixel_at(&rgb, size.width, x, y as u32 - 1), expected);
        }
    };
    assert_eq!(upper_h, 176.0);
    assert_eq!(rest_overlay_y, 201.0);
    assert_top_edge(rest_overlay_y);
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
    assert_top_edge(session.get_overlay_y());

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
            countdown: "2h".into(),
            fills: slint::ModelRc::new(slint::VecModel::from(vec![1.0f32, 1.0, 0.4, 0.0])),
            tier: overview_collapse_probe::QuotaBlockTier::Mid,
            tone: overview_collapse_probe::QuotaBlockTone::Charge,
            tick: 0.5,
        };
        let rows: Vec<_> = (0..count)
            .map(|i| overview_collapse_probe::QuotaRowView {
                account_id: i as i32 + 1,
                group_offset: 0,
                group_count: 1,
                badge_plugin: Default::default(),
                badge: "EX".into(),
                plugin_id: "".into(),
                color_index: (i % 6) as i32,
                account_name: format!("示例账户 {i}").into(),
                summary: Default::default(),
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
    // 普通表格未延伸时，打开较靠后的会话会在阅读器侧栏产生滚动偏移。
    // 即使该偏移非零，收回全过程及动画结束后也不应闪现回顶按钮。
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: 10_000.0,
    });
    settle();
    set_clock(4000);
    settle();
    assert_eq!(probe.get_collapsed(), 0.0);
    assert_eq!(ledger.get_list_offset(), 0.0);
    session.set_selected_index(25);
    session.set_opened(true);
    settle();
    set_clock(4500);
    settle();
    assert!(ledger.get_list_offset() > 0.0, "侧栏必须实际产生滚动偏移");
    session.set_opened(false);
    settle();
    for t in (4510..=5000).step_by(10) {
        set_clock(t);
        settle();
        assert_eq!(probe.get_back_top_opacity(), 0.0, "收回时闪现回顶按钮：{t}");
    }
    assert_eq!(probe.get_collapsed(), 0.0);
    assert_eq!(ledger.get_list_offset(), 0.0);
    set_clock(5100);
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: -300.0,
    });
    settle();
    set_clock(5300);
    settle();
    let reader_collapsed = probe.get_collapsed();
    assert!(reader_collapsed > 0.0);
    assert!(ledger.get_list_offset() > 0.0);
    set_clock(5500);
    settle();
    assert_eq!(probe.get_back_top_opacity(), 1.0);

    // 打开会话阅读器，期间把列表缩短到完全放得下：只夹取表内偏移，不收回延伸。
    session.set_opened(true);
    settle();
    set_clock(6000);
    settle();
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        5
    ])));
    settle();
    session.set_opened(false);
    settle();
    set_clock(6250);
    settle();
    assert!(probe.get_back_top_opacity() > 0.0);
    set_clock(6700);
    settle();
    assert_eq!(probe.get_collapsed(), reader_collapsed);
    assert_eq!(ledger.get_list_offset(), 0.0);
    assert_eq!(probe.get_back_top_opacity(), 1.0);

    // 再次打开：滚到底部、打开后不缩短列表，关闭后仍在底部附近不被误夹取
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        40
    ])));
    settle();
    set_clock(6800);
    probe.window().dispatch_event(WindowEvent::PointerScrolled {
        position: LogicalPosition::new(400.0, 360.0),
        delta_x: 0.0,
        delta_y: -10_000.0,
    });
    settle();
    set_clock(7100);
    settle();
    let bottom_collapsed = probe.get_collapsed();
    let bottom_offset = ledger.get_list_offset();
    assert!(bottom_offset > 0.0);
    session.set_opened(true);
    settle();
    set_clock(7800);
    settle();
    session.set_opened(false);
    settle();
    set_clock(8500);
    settle();
    assert_eq!(probe.get_collapsed(), bottom_collapsed);
    assert_eq!(ledger.get_list_offset(), bottom_offset);

    // 打开期间列表只缩短一部分：关闭后夹到新上限，再滚一格不跳动
    session.set_opened(true);
    settle();
    set_clock(9200);
    settle();
    ledger.set_requests(slint::ModelRc::new(slint::VecModel::from(vec![
        Default::default();
        15
    ])));
    settle();
    session.set_opened(false);
    settle();
    set_clock(9900);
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
    set_clock(10100);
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
    font_support::install();
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen {
        window: Rc::clone(&adapter),
        events: Arc::clone(&events),
    }))
    .unwrap();
    let has_simplified = glyph_capability::has_simplified_glyphs();
    overview_follows_range_and_data_and_embeds_ledger(Rc::clone(&adapter), &events, has_simplified);
    overview_quota_countdown_is_omitted_when_the_duration_does_not_fit(&adapter);
}

fn overview_follows_range_and_data_and_embeds_ledger(
    adapter: Rc<MinimalSoftwareWindow>,
    events: &Events,
    has_simplified: bool,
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
    verify_overview_metric_motion(&adapter);
    for (language, sample) in [("zh", "订阅额度"), ("zh-marker", "国"), ("en", "H")] {
        if language.starts_with("zh") && !has_simplified {
            continue;
        }
        app::i18n::apply(Some(BTreeMap::from([("订阅额度".into(), sample.into())])));
        verify_overview_refresh_button(&adapter, language);
    }
    app::i18n::apply(None);
    verify_quota_hover_tip_fade(&adapter);
    verify_account_group_drag(&adapter);
    verify_drag_release_frames(&adapter);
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
    let mut initial = Settings::default();
    initial.developer.tab_focus = true;
    let settings = SharedSettings::new(initial, bridge.settings_saver());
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

    // 先处理单独保存产生的事件；没有首份快照也必须立即出现。
    write_accounts(&db_path, &signals_tx, |writer| {
        save_account(writer, 0, "示例按月账户", 0, true);
    });
    pump_until(events, || data.get_quota_rows().row_count() == 1);
    assert!(data.get_has_accounts());
    let pending = data.get_quota_rows().row_data(0).unwrap();
    assert_eq!(pending.account_name, "示例按月账户");
    assert_eq!(pending.summary, "—");
    assert!(!pending.five_hour.present && !pending.weekly.present);
    screen.shoot(&window, "quota-no-window", 986, 616, 1.0);

    // 首次报告的 QuotaChanged 独立更新该行，不依赖账户保存或切页。
    write_accounts(&db_path, &signals_tx, |writer| {
        report(writer, 1, vec![quota_window("30d", 43_200, 10, 86_400)]);
    });
    pump_until(events, || {
        data.get_quota_rows()
            .row_data(0)
            .is_some_and(|row| row.five_hour.label == "30天")
    });
    let monthly = data.get_quota_rows().row_data(0).unwrap();
    assert!(monthly.summary.is_empty());
    assert!(!monthly.weekly.present);
    assert_eq!(monthly.five_hour.percent, "90%");

    // 账户改名、停用、再启用时沿用相同的写线程通知。
    write_accounts(&db_path, &signals_tx, |writer| {
        save_account(writer, 1, "示例已改名月账户", 0, true);
    });
    pump_until(events, || {
        data.get_quota_rows()
            .row_data(0)
            .is_some_and(|row| row.hover_text.starts_with("示例已改名月账户"))
    });
    write_accounts(&db_path, &signals_tx, |writer| {
        save_account(writer, 1, "示例已改名月账户", 0, false);
    });
    pump_until(events, || data.get_quota_rows().row_count() == 0);
    write_accounts(&db_path, &signals_tx, |writer| {
        save_account(writer, 1, "示例已改名月账户", 0, true);
    });
    pump_until(events, || {
        data.get_quota_rows().row_data(0).is_some_and(|row| {
            row.account_name == "示例已改名月账户" && row.five_hour.label == "30天"
        })
    });

    // 正常账户与出错且过期的账户。
    write_accounts(&db_path, &signals_tx, |writer| {
        save_account(writer, 0, "示例订阅", 1, true);
        report(
            writer,
            2,
            vec![
                quota_window("5h", 300, 38, 2 * 3_600 + 30 * 60),
                quota_window("7d", 10_080, 80, 3 * 86_400),
            ],
        );
        save_account(writer, 0, "示例出错账户", 2, true);
        report(writer, 3, vec![quota_window("5h", 300, 10, -3_600)]);
        writer
            .send(WriteRequest::QuotaResult {
                account_id: 3,
                result: Err((QuotaErrorKind::Network, "api.example.com timed out".into())),
            })
            .unwrap();
    });
    pump_until(events, || data.get_quota_rows().row_count() == 3);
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
    assert_eq!(five_hour.countdown, "2h 30min");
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
    // 回满时间已过的窗口电量格用 outline-dim，且不写倒计时。
    assert_eq!(failed.five_hour.tone, QuotaBlockTone::Dim);
    assert_eq!(failed.five_hour.countdown, "");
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
    // 指针沿右 1/3 额度块的字母标列下移，悬停详情浮层淡入并排版。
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
        std::thread::sleep(Duration::from_millis(30));
        pump(events);
        screen.render(size) != idle
    });
    assert!(hovered);
    window.window().dispatch_event(WindowEvent::PointerExited);

    // 键盘：标题栏三个按钮、客户端按钮、七个时间范围与峰谷计价开关，其后是五个读数。
    assert!(window.get_tab_focus_enabled());
    window.invoke_focus_shortcuts();
    pump(events);
    let client_bar = window.global::<ClientBarData>();
    let header_stops = 3 + client_bar.get_items().row_count() + 7;
    for _ in 0..header_stops {
        press(&window, Key::Tab);
    }
    press(&window, Key::Tab);
    let peak_pricing = window.get_peak_pricing();
    press(&window, Key::Return);
    assert_ne!(
        window.get_peak_pricing(),
        peak_pricing,
        "应聚焦峰谷计价开关"
    );
    press(&window, Key::Space);
    assert_eq!(window.get_peak_pricing(), peak_pricing, "恢复原计价设置");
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
    assert_eq!(data.get_quota_rows().row_count(), 3);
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
    write_accounts(&db_path, &signals_tx, |writer| {
        for id in 4..10 {
            save_account(
                writer,
                0,
                "示例超长账户名称用于验证滚动与截断显示",
                id,
                true,
            );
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
    pump_until(events, || {
        data.get_quota_rows().row_count() == 9 && data.get_requests() == "8"
    });
    screen.shoot(&window, "quota-many-986x616", 986, 616, 1.0);
    screen.shoot(&window, "quota-many-960x600", 960, 600, 1.0);

    write_accounts(&db_path, &signals_tx, |writer| {
        writer.send(WriteRequest::AccountDelete { id: 1 }).unwrap();
    });
    pump_until(events, || data.get_quota_rows().row_count() == 8);
    assert!(!data.get_quota_rows().iter().any(|row| row.account_id == 1));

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

/// 倒计时能放下时显示整串，否则整体省略（ui.md §4.4）。
fn overview_quota_countdown_is_omitted_when_the_duration_does_not_fit(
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
    let window_view = |present: bool, countdown: &str| quota_countdown_probe::QuotaWindowView {
        present,
        label: "5小时".into(),
        percent: "62%".into(),
        countdown: countdown.into(),
        fills: slint::ModelRc::new(slint::VecModel::from(vec![1.0f32, 1.0, 0.5, 0.0])),
        tier: quota_countdown_probe::QuotaBlockTier::Mid,
        tone: quota_countdown_probe::QuotaBlockTone::Charge,
        tick: 0.5,
    };
    let row = |countdown: &str| quota_countdown_probe::QuotaRowView {
        account_id: 1,
        group_offset: 0,
        group_count: 1,
        badge_plugin: Default::default(),
        badge: "EX".into(),
        plugin_id: "".into(),
        color_index: 0,
        account_name: "示例订阅".into(),
        summary: Default::default(),
        hover_text: "示例订阅 · Example Pro".into(),
        error: "".into(),
        five_hour: window_view(true, countdown),
        weekly: window_view(false, ""),
    };
    let rows = |countdown: &str| slint::ModelRc::new(slint::VecModel::from(vec![row(countdown)]));

    // 窄块：时长放不下，倒计时整体不显示，与没有倒计时时画面相同
    probe.set_block_width(240.0);
    probe.set_rows(rows("12d 3h 45min"));
    let narrow = render();
    probe.set_rows(rows(""));
    let narrow_without = render();
    assert_eq!(narrow, narrow_without, "放不下时倒计时应整体省略");

    // 宽块：倒计时仍显示（上一条不是因整块没画出来而通过）
    probe.set_block_width(600.0);
    probe.set_rows(rows("12d 3h 45min"));
    let wide = render();
    probe.set_rows(rows(""));
    let wide_without = render();
    assert_ne!(wide, wide_without, "放得下时倒计时应显示");

    // 无窗口行在同一块内独立绘制账户名及多币种余额；出错时应保留余额并变灰。
    let summary_frame = |name: &str, summary: &str, error: &str| {
        let row = quota_countdown_probe::QuotaRowView {
            account_name: name.into(),
            summary: summary.into(),
            error: error.into(),
            ..Default::default()
        };
        probe.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![row])));
        render()
    };
    let currencies = "$2.50 · EUR 1.00";
    let funded = summary_frame("Example A", currencies, "");
    assert_ne!(funded, summary_frame("", currencies, ""));
    assert_ne!(funded, summary_frame("Example A", "$2.50", ""));
    let stale = summary_frame("Example A", currencies, "Network error");
    assert_ne!(funded, stale);
    assert_ne!(stale, summary_frame("Example A", "", "Network error"));

    // In the same narrow block, no account name (however long) may take ink away from a fitting amount.
    probe.set_block_width(208.0);
    let amount_only = summary_frame("", currencies, "");
    let blank = summary_frame("", "", "");
    let long_name = summary_frame("Example account ABCDEFGHIJKLMNOPQRSTUVWXYZ", currencies, "");
    let mut amount_pixels = 0;
    for y in 0..size.height {
        for x in 40..208 {
            let ink = pixel_at(&amount_only, size.width, x, y);
            if ink != pixel_at(&blank, size.width, x, y) {
                amount_pixels += 1;
                assert_eq!(pixel_at(&long_name, size.width, x, y), ink);
            }
        }
    }
    assert!(amount_pixels > 20, "窄块中必须实际绘制余额文字");
}

struct FrozenClockGuard {
    base: Duration,
}

impl FrozenClockGuard {
    fn new() -> Self {
        let base = platform_time();
        TEST_CLOCK.with(|c| c.set(Some((base, None))));
        Self { base }
    }

    fn set_ms(&self, ms: u64) {
        TEST_CLOCK.with(|c| c.set(Some((self.base + Duration::from_millis(ms), None))));
    }
}

impl Drop for FrozenClockGuard {
    fn drop(&mut self) {
        let current = platform_time();
        TEST_CLOCK.with(|c| c.set(Some((current, Some(Instant::now())))));
    }
}

fn render_rgb(
    adapter: &Rc<MinimalSoftwareWindow>,
    size: PhysicalSize,
    force: bool,
) -> (bool, Vec<u8>) {
    slint::platform::update_timers_and_animations();
    if force {
        adapter.request_redraw();
    }
    let mut buf = vec![PremultipliedRgbaColor::default(); (size.width * size.height) as usize];
    let redrew = adapter.draw_if_needed(|renderer| {
        renderer.render(&mut buf, size.width as usize);
    });
    let rgb = buf.iter().flat_map(|p| [p.red, p.green, p.blue]).collect();
    (redrew, rgb)
}

fn pixel_at(rgb: &[u8], width: u32, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * width + x) * 3) as usize;
    [rgb[i], rgb[i + 1], rgb[i + 2]]
}

/// 状态变化后 Slint 可能再刷几帧挂起内容（与动画无关）：从 from_ms 起以 10ms 步长推进，
/// 最多 10 步，连续 3 次不重绘即返回；检查的是没有持续重绘，之后才做静止断言。
/// 返回后时钟不超过 from_ms + 100，调用方之后的时刻须晚于 from_ms + 100。
fn settle_after_change(
    adapter: &Rc<MinimalSoftwareWindow>,
    size: PhysicalSize,
    clock: &FrozenClockGuard,
    from_ms: u64,
) {
    let mut quiet = 0_u32;
    for step in 1..=10_u64 {
        clock.set_ms(from_ms + step * 10);
        if render_rgb(adapter, size, false).0 {
            quiet = 0;
        } else {
            quiet += 1;
            if quiet == 3 {
                return;
            }
        }
    }
    panic!("状态变化后 100ms 内未停止重绘（起点 {from_ms}ms）");
}

/// 三次贝塞尔缓动 cubic-bezier(x1, 0, x2, 1) 在进度 t 处的纵坐标（二分法解 x(s) = t）。
fn bezier_expected(t: f64, x1: f64, x2: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let x = |s: f64| {
        let k = 1.0 - s;
        3.0 * k * k * s * x1 + 3.0 * k * s * s * x2 + s * s * s
    };
    let (mut lo, mut hi) = (0.0_f64, 1.0_f64);
    for _ in 0..100 {
        let mid = (lo + hi) / 2.0;
        if x(mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    let s = (lo + hi) / 2.0;
    3.0 * (1.0 - s) * s * s + s * s * s
}

/// Slint 内置 ease-in-out：cubic-bezier(0.42, 0, 0.58, 1)，读数选中底的滑行。
fn curve_io_expected(t: f64) -> f64 {
    bezier_expected(t, 0.42, 0.58)
}

/// Slint 内置 ease-out：cubic-bezier(0, 0, 0.58, 1)，黄条的收短与长出。
fn curve_out_expected(t: f64) -> f64 {
    bezier_expected(t, 0.0, 0.58)
}

/// 验证读数行选中底与左侧黄条的切换动画（98c1b7a 观感，冻结时钟，不依赖字体宽度）。
fn verify_overview_metric_motion(adapter: &Rc<MinimalSoftwareWindow>) {
    // 窗口宽 948 时，读数区左宽恰好为 (948 - 32 - 16) * 2 / 3 = 600px，
    // 5 格边界为精确整数：0, 140, 280, 420, 510, 600。
    let size = PhysicalSize::new(948, 616);
    adapter.set_size(size);
    let probe = overview_collapse_probe::OverviewCollapseProbe::new().unwrap();
    probe
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    probe
        .global::<overview_collapse_probe::Theme>()
        .set_mode(overview_collapse_probe::ThemeMode::Light);
    probe
        .global::<overview_collapse_probe::Theme>()
        .set_reduce_motion(false);
    let overview = probe.global::<overview_collapse_probe::OverviewData>();
    overview.set_loaded(true);
    let selected = Rc::new(Cell::new(0_i32));
    probe.on_metric_selected({
        let weak = probe.as_weak();
        let selected = Rc::clone(&selected);
        move |idx| {
            selected.set(idx);
            weak.unwrap().set_chart_metric(idx);
        }
    });
    probe.show().unwrap();

    let clock = FrozenClockGuard::new();
    clock.set_ms(0);
    let _ = render_rgb(adapter, size, true);
    let _ = render_rgb(adapter, size, true);

    // ui.md §2.1 / D239：浅色读数选中底为 Theme.select_soft（#FFF5D6）
    const BG_SEL: [u8; 3] = [0xFF, 0xF5, 0xD6];
    const HAIRLINE: [u8; 3] = [0xE6, 0xE3, 0xDC];
    const YELLOW: [u8; 3] = [0xFF, 0xC9, 0x1F];
    const READOUT_X0: u32 = 16;
    const READOUT_Y0: u32 = 12;
    const READOUT_H: u32 = 72;
    const PROBE_Y: u32 = READOUT_Y0 + READOUT_H - 4;
    let cell_x = [0_u32, 140, 280, 420, 510];
    let cell_w = [140_u32, 140, 140, 90, 90];
    let dividers = [139_u32, 279, 419, 509];

    let measure_bg = |rgb: &[u8]| -> (u32, u32) {
        let mut first = None;
        let mut last = None;
        for x in 0..600_u32 {
            if pixel_at(rgb, size.width, READOUT_X0 + x, PROBE_Y) == BG_SEL {
                if first.is_none() {
                    first = Some(x);
                }
                last = Some(x);
            }
        }
        let mut f = first.expect("应找到选中底像素");
        let mut l = last.unwrap();
        // 左缘紧邻该格 2px 黄条时还原底的真实左边界
        if cell_x.iter().any(|&cx| f == cx + 2)
            && pixel_at(rgb, size.width, READOUT_X0 + f - 1, PROBE_Y) == YELLOW
            && pixel_at(rgb, size.width, READOUT_X0 + f - 2, PROBE_Y) == YELLOW
        {
            f -= 2;
        }
        // 右缘被 1px 分隔线覆盖时还原底的真实右边界
        if dividers.contains(&(l + 1))
            && pixel_at(rgb, size.width, READOUT_X0 + l + 1, PROBE_Y) == HAIRLINE
            && (l + 2 >= 600 || pixel_at(rgb, size.width, READOUT_X0 + l + 2, PROBE_Y) != BG_SEL)
        {
            l += 1;
        }
        (f, l - f + 1)
    };
    let measure_bar = |rgb: &[u8], cell: usize| -> u32 {
        let x = READOUT_X0 + cell_x[cell];
        let mut count = 0_u32;
        let mut seen = false;
        let mut ended = false;
        for dy in 0..READOUT_H {
            let y = READOUT_Y0 + READOUT_H - 1 - dy;
            if pixel_at(rgb, size.width, x, y) == YELLOW {
                assert!(!ended, "黄条应从底边连续向上延伸，cell={cell}, y={y}");
                seen = true;
                count += 1;
            } else if seen {
                ended = true;
            }
        }
        count
    };

    // 静止初始：第 0 格选中，底 0..140，黄条满高 72px。
    let (_, init_rgb) = render_rgb(adapter, size, true);
    assert_eq!(measure_bg(&init_rgb), (0, 140));
    assert_eq!(measure_bar(&init_rgb, 0), 72);
    assert_eq!(measure_bar(&init_rgb, 3), 0);

    // 切换 0 -> 3（x: 0->420，宽: 140->90），在 0/45/90/120/140/240ms 及 310/380ms 采样断言。
    probe.set_chart_metric(3);
    for t in [0_u64, 45, 90, 120, 140, 240, 310, 380] {
        clock.set_ms(t);
        let (_, rgb) = render_rgb(adapter, size, true);
        let (bx, bw) = measure_bg(&rgb);
        let old_h = measure_bar(&rgb, 0);
        let new_h = measure_bar(&rgb, 3);
        let eased = curve_io_expected(t as f64 / 240.0);
        let exp_x = (0.0 + 420.0 * eased).round() as i32;
        let exp_w = (140.0 + (90.0 - 140.0) * eased).round() as i32;
        let exp_old_h = if t >= 90 {
            0
        } else {
            (72.0 * (1.0 - curve_out_expected(t as f64 / 90.0))).round() as i32
        };
        let exp_new_h = if t <= 240 {
            0
        } else {
            (72.0 * curve_out_expected(((t - 240) as f64) / 140.0)).round() as i32
        };
        println!(
            "metric-motion t={t}ms: bg=({bx},{bw}) exp=({exp_x},{exp_w}) old_h={old_h} (exp {exp_old_h}) new_h={new_h} (exp {exp_new_h})"
        );
        assert!(
            (bx as i32 - exp_x).abs() <= 1,
            "t={t}ms 选中底 x 应为 {exp_x}±1，实际 {bx}"
        );
        assert!(
            (bw as i32 - exp_w).abs() <= 1,
            "t={t}ms 选中底宽应为 {exp_w}±1，实际 {bw}"
        );
        assert!(
            (old_h as i32 - exp_old_h).abs() <= 1,
            "t={t}ms 旧黄条高应为 {exp_old_h}±1，实际 {old_h}"
        );
        assert!(
            (new_h as i32 - exp_new_h).abs() <= 1,
            "t={t}ms 新黄条高应为 {exp_new_h}±1，实际 {new_h}"
        );
    }

    // 结束后不再请求重绘。
    clock.set_ms(430);
    let (redrew, _) = render_rgb(adapter, size, false);
    assert!(!redrew, "读数行切换动画结束后不应再请求重绘");

    // 途中改选（滑行阶段）：3 -> 0，45ms 时改选 1，底与旧黄条无跳变，新黄条到终点才长出。
    clock.set_ms(500);
    let _ = render_rgb(adapter, size, true);
    probe.set_chart_metric(0);
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(545);
    let (_, before_rgb) = render_rgb(adapter, size, true);
    let (before_x, before_w) = measure_bg(&before_rgb);
    let before_old_h = measure_bar(&before_rgb, 3);
    assert!(before_old_h > 0 && before_old_h < 72);
    probe.set_chart_metric(1);
    let (_, after_rgb) = render_rgb(adapter, size, true);
    assert_eq!(
        measure_bg(&after_rgb),
        (before_x, before_w),
        "途中改选选中底不应跳变"
    );
    assert_eq!(
        measure_bar(&after_rgb, 3),
        before_old_h,
        "途中改选旧黄条不应跳变"
    );
    assert_eq!(measure_bar(&after_rgb, 1), 0);
    clock.set_ms(590);
    let (_, at_90) = render_rgb(adapter, size, true);
    assert_eq!(measure_bar(&at_90, 3), 0, "旧黄条应在原 90ms 处收完");
    assert_eq!(measure_bar(&at_90, 1), 0);
    clock.set_ms(785);
    let (_, at_arrive) = render_rgb(adapter, size, true);
    assert_eq!(measure_bg(&at_arrive), (cell_x[1], cell_w[1]));
    assert_eq!(measure_bar(&at_arrive, 1), 0);
    clock.set_ms(925);
    let (_, at_end) = render_rgb(adapter, size, true);
    assert_eq!(measure_bar(&at_end, 1), 72);

    // 途中改选（新黄条长出阶段）：1 -> 0，滑完后 70ms 改选 2，cell 0 黄条从当前高度收短。
    clock.set_ms(1000);
    let _ = render_rgb(adapter, size, true);
    probe.set_chart_metric(0);
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(1310);
    let (_, grow_rgb) = render_rgb(adapter, size, true);
    let grow_h = measure_bar(&grow_rgb, 0);
    assert!(
        grow_h > 0 && grow_h < 72,
        "长出途中黄条应介于 0..72，实际 {grow_h}"
    );
    probe.set_chart_metric(2);
    let (_, pivot_rgb) = render_rgb(adapter, size, true);
    assert_eq!(
        measure_bar(&pivot_rgb, 0),
        grow_h,
        "长出阶段改选旧黄条不应跳变"
    );
    clock.set_ms(1400);
    let (_, shrunk_rgb) = render_rgb(adapter, size, true);
    assert_eq!(measure_bar(&shrunk_rgb, 0), 0);
    clock.set_ms(1690);
    let (_, end2_rgb) = render_rgb(adapter, size, true);
    assert_eq!(measure_bg(&end2_rgb), (cell_x[2], cell_w[2]));
    assert_eq!(measure_bar(&end2_rgb, 2), 72);

    // 点已选项不重播、不请求重绘。
    clock.set_ms(1750);
    let (redrew_settle, _) = render_rgb(adapter, size, false);
    assert!(!redrew_settle);
    let pos = LogicalPosition::new(
        (READOUT_X0 + cell_x[2] + 40) as f32,
        (READOUT_Y0 + 36) as f32,
    );
    let button = PointerEventButton::Left;
    probe
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: pos });
    probe.window().dispatch_event(WindowEvent::PointerPressed {
        position: pos,
        button,
    });
    probe.window().dispatch_event(WindowEvent::PointerReleased {
        position: pos,
        button,
    });
    probe.window().dispatch_event(WindowEvent::PointerExited);
    assert_eq!(selected.get(), 2);
    clock.set_ms(1760);
    let (redrew_same, _) = render_rgb(adapter, size, false);
    assert!(!redrew_same, "点击已选项不应启动动画或请求重绘");
    let (_, same_rgb) = render_rgb(adapter, size, true);
    assert_eq!(same_rgb, end2_rgb);

    // 减少动画时直接到位，不请求重绘。
    probe
        .global::<overview_collapse_probe::Theme>()
        .set_reduce_motion(true);
    let _ = render_rgb(adapter, size, true);
    probe.set_chart_metric(4);
    let (_, rm_rgb) = render_rgb(adapter, size, true);
    assert_eq!(measure_bg(&rm_rgb), (cell_x[4], cell_w[4]));
    assert_eq!(measure_bar(&rm_rgb, 4), 72);
    assert_eq!(measure_bar(&rm_rgb, 2), 0);
    settle_after_change(adapter, size, &clock, 1760);
    clock.set_ms(1900);
    let (rm_redrew, _) = render_rgb(adapter, size, false);
    assert!(!rm_redrew, "减少动画切换后静止不应再请求重绘");

    probe.hide().unwrap();
}

/// 验证“订阅额度”标题右侧刷新图标按钮：回调、刷新中禁用、旋转像素变化、转完一圈停止、减少动画与标题行截图。
fn verify_overview_refresh_button(adapter: &Rc<MinimalSoftwareWindow>, language: &str) {
    eprintln!("额度标题样本：{language}");
    let size = PhysicalSize::new(948, 616);
    adapter.set_size(size);
    let probe = overview_collapse_probe::OverviewCollapseProbe::new().unwrap();
    probe
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    probe
        .global::<overview_collapse_probe::Theme>()
        .set_mode(overview_collapse_probe::ThemeMode::Light);
    probe
        .global::<overview_collapse_probe::Theme>()
        .set_reduce_motion(false);
    let overview = probe.global::<overview_collapse_probe::OverviewData>();
    overview.set_loaded(true);
    overview.set_quota_loaded(false);
    overview.set_quota_refreshing(false);
    let refresh_calls = Rc::new(Cell::new(0_usize));
    overview.on_refresh_quota({
        let refresh_calls = Rc::clone(&refresh_calls);
        move || {
            refresh_calls.set(refresh_calls.get() + 1);
        }
    });
    probe.show().unwrap();

    let clock = FrozenClockGuard::new();
    clock.set_ms(0);
    let _ = render_rgb(adapter, size, true);
    let (_, base_rgb) = render_rgb(adapter, size, true);

    // 在刷新按钮实际排版框内按描边取色，避免将相邻标题的抗锯齿当成图标。
    const OUTLINE_MID: [u8; 3] = [0x4F, 0x4B, 0x44];
    const CHARGE: [u8; 3] = [0xFF, 0xC9, 0x1F];
    let dist = |a: [u8; 3], b: [u8; 3]| -> i32 {
        (a[0] as i32 - b[0] as i32).abs()
            + (a[1] as i32 - b[1] as i32).abs()
            + (a[2] as i32 - b[2] as i32).abs()
    };
    let mut min_x = u32::MAX;
    let mut max_x = 0_u32;
    let mut min_y = u32::MAX;
    let mut max_y = 0_u32;
    let refresh_x = probe.get_quota_refresh_x().ceil() as u32;
    for y in 0..44_u32 {
        for x in refresh_x..refresh_x + 28 {
            if dist(pixel_at(&base_rgb, size.width, x, y), OUTLINE_MID) <= 24 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    assert!(min_x < max_x && min_y < max_y, "应渲染出刷新图标像素");
    let btn_cx = (min_x + max_x) / 2;
    let btn_cy = (min_y + max_y) / 2;
    let crop = |rgb: &[u8]| -> Vec<u8> {
        // 裁取图标内部 20×20 区域，覆盖 18×18 旋转图标并避开 28×28 按钮外缘焦点环
        let x0 = btn_cx.saturating_sub(10);
        let y0 = btn_cy.saturating_sub(10);
        let mut out = Vec::with_capacity(20 * 20 * 3);
        for y in y0..(y0 + 20) {
            for x in x0..(x0 + 20) {
                out.extend(pixel_at(rgb, size.width, x, y));
            }
        }
        out
    };

    let slot_h = probe.get_quota_title_slot_height();
    let title_h = probe.get_quota_title_line_height();
    assert!(
        title_h > slot_h,
        "标题字号应放大至 PresetChip 同级 (lg > sm): title_h={title_h}, slot_h={slot_h}"
    );

    fn visible_rows(height: u32, mut has_ink: impl FnMut(u32) -> bool) -> Option<(u32, u32)> {
        let mut rows = (0..height).filter(|&y| has_ink(y));
        let top = rows.next()?;
        Some((top, rows.next_back().unwrap_or(top)))
    }

    // 标题行 1.0、1.25、1.5 与 2.0 缩放渲染；仅在设置截图目录环境变量时把标题行写成 PNG，不写仓库内文件。
    let shot_dir = std::env::var_os("PIKATOK_OVERVIEW_SHOTS")
        .or_else(|| std::env::var_os("PIKATOK_SCREENSHOT_DIR"))
        .map(PathBuf::from);
    for (scale, label) in [
        (1.0_f32, "1.0"),
        (1.25_f32, "1.25"),
        (1.5_f32, "1.5"),
        (2.0_f32, "2.0"),
    ] {
        let ps = PhysicalSize::new(
            (size.width as f32 * scale) as u32,
            (size.height as f32 * scale) as u32,
        );
        probe
            .window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        adapter.set_size(ps);
        let _ = render_rgb(adapter, ps, true);
        let (_, full) = render_rgb(adapter, ps, true);
        // Locate the static icon and adjacent text by ink, not the 28 px button hit box.
        let s = |x: u32| (x as f32 * scale).round() as u32;
        let mut icon_x = u32::MAX;
        let refresh_x = probe.get_quota_refresh_x();
        for x in (refresh_x * scale).ceil() as u32..((refresh_x + 28.0) * scale).ceil() as u32 {
            if (0..s(44)).any(|y| dist(pixel_at(&full, ps.width, x, y), OUTLINE_MID) <= 24) {
                icon_x = x;
                break;
            }
        }
        assert_ne!(icon_x, u32::MAX);
        let title_limit = icon_x.saturating_sub(s(3));
        let at = |x, y| pixel_at(&full, ps.width, x, y);
        // 从标题与图标之间的空隙取同一行底色；保留抗锯齿笔画，而非只找接近纯前景色的实心像素。
        let text_bounds = visible_rows(s(44), |y| {
            let bg = at(title_limit - 1, y);
            (s(632)..title_limit).any(|x| {
                at(x, y)
                    .into_iter()
                    .zip(bg)
                    .any(|(channel, background)| channel.abs_diff(background) >= 45)
            })
        })
        .expect("应检测到额度标题墨迹");
        let icon_bounds = visible_rows(s(44), |y| {
            (icon_x.saturating_sub(s(2))..icon_x + s(20)).any(|x| dist(at(x, y), OUTLINE_MID) <= 48)
        })
        .expect("未找到刷新图标墨迹");
        let center = |(top, bottom): (u32, u32)| (top + bottom + 1) as f32 / (2.0 * scale);
        let text_y = center(text_bounds);
        let icon_y = center(icon_bounds);
        let left_gap = probe.get_quota_content_x() - probe.get_quota_divider_x() - 1.0;
        let ink_top = text_bounds.0 as f32 / scale;
        eprintln!(
            "quota-title {label}: top={ink_top:.3} left={left_gap:.3} center title={text_y:.3} icon={icon_y:.3}"
        );
        if language == "zh" {
            assert!(
                (ink_top - left_gap).abs() <= 1.0,
                "首行汉字墨迹上边距与左边距不等: {ink_top} vs {left_gap}"
            );
        }
        assert!(
            (text_y - icon_y).abs() <= 1.0,
            "基准字与刷新图标中心差超过 1 逻辑 px: {text_y} vs {icon_y}"
        );
        if let Some(dir) = &shot_dir {
            let cx = (628.0 * scale) as u32;
            let cw = (304.0 * scale) as u32;
            let ch = (44.0 * scale) as u32;
            let mut cropped = Vec::with_capacity((cw * ch * 3) as usize);
            for y in 0..ch {
                for x in cx..(cx + cw) {
                    cropped.extend(pixel_at(&full, ps.width, x, y));
                }
            }
            fs::create_dir_all(dir).unwrap();
            fs::write(
                dir.join(if language == "zh" {
                    format!("quota-title-{label}.png")
                } else {
                    format!("quota-title-{language}-{label}.png")
                }),
                png(cw, ch, &cropped),
            )
            .unwrap();
        }
    }
    probe
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    adapter.set_size(size);
    let _ = render_rgb(adapter, size, true);

    // 截图切换过缩放与尺寸后，尺寸变化引起的重绘可能持续到 100ms 之后：推进到 200ms 再做静止检查。
    clock.set_ms(200);
    let _ = render_rgb(adapter, size, true);
    settle_after_change(adapter, size, &clock, 200);
    clock.set_ms(400);
    let (idle_redrew, _) = render_rgb(adapter, size, false);
    assert!(!idle_redrew, "不刷新时刷新图标不应持续重绘");

    // 点击触发一次回调。
    let click_at = |x: f32, y: f32| {
        let pos = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        probe
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: pos });
        probe.window().dispatch_event(WindowEvent::PointerPressed {
            position: pos,
            button,
        });
        probe.window().dispatch_event(WindowEvent::PointerReleased {
            position: pos,
            button,
        });
        probe.window().dispatch_event(WindowEvent::PointerExited);
    };
    click_at(btn_cx as f32, btn_cy as f32);
    assert_eq!(refresh_calls.get(), 1);
    clock.set_ms(600);
    let (_, idle_rgb) = render_rgb(adapter, size, true);
    let idle_icon = crop(&idle_rgb);

    // 键盘 Tab 经过 5 个读数后聚焦刷新按钮；回车与空格各触发一次回调。
    let press_key = |key: Key| {
        let text: slint::SharedString = key.into();
        probe
            .window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        probe
            .window()
            .dispatch_event(WindowEvent::KeyReleased { text });
    };
    for _ in 0..6 {
        press_key(Key::Tab);
    }
    let _ = render_rgb(adapter, size, true);
    press_key(Key::Return);
    assert_eq!(refresh_calls.get(), 2, "回车应触发一次刷新回调");
    press_key(Key::Space);
    assert_eq!(refresh_calls.get(), 3, "空格应触发一次刷新回调");

    // 刷新中：点击与键盘均无效，且两个时刻像素不同。
    overview.set_quota_refreshing(true);
    let (_, spin_0_rgb) = render_rgb(adapter, size, true);
    let spin_0 = crop(&spin_0_rgb);
    click_at(btn_cx as f32, btn_cy as f32);
    press_key(Key::Return);
    press_key(Key::Space);
    assert_eq!(refresh_calls.get(), 3, "刷新期间点击与按键不应再次触发回调");
    clock.set_ms(800); // 200ms -> 90°
    let (_, spin_200_rgb) = render_rgb(adapter, size, true);
    let spin_200 = crop(&spin_200_rgb);
    clock.set_ms(1000); // 400ms -> 180°
    let (_, spin_400_rgb) = render_rgb(adapter, size, true);
    let spin_400 = crop(&spin_400_rgb);
    assert_ne!(spin_0, spin_200, "旋转 200ms 后像素应与初始不同");
    assert_ne!(spin_200, spin_400, "旋转 400ms 后像素应与 200ms 不同");
    assert_ne!(spin_0, spin_400, "旋转 400ms 后像素应与初始不同");

    // 极短刷新（50ms 后转假）：仍须转完当前这一圈（800ms）再停回初始像素。
    overview.set_quota_refreshing(false);
    clock.set_ms(1400); // 800ms (1 圈完成)
    let (_, stop_rgb) = render_rgb(adapter, size, true);
    assert_eq!(crop(&stop_rgb), idle_icon, "转完一圈后应停在初始角度");
    settle_after_change(adapter, size, &clock, 1400);
    clock.set_ms(1550);
    let (after_stop_redrew, _) = render_rgb(adapter, size, false);
    assert!(!after_stop_redrew, "停回初始角度后不应继续重绘");

    // 单独验证极短刷新：t=1600 启动，t=1650 转假，t=2000 仍在旋转，t=2400 停回初始角度。
    clock.set_ms(1600);
    overview.set_quota_refreshing(true);
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(1650);
    overview.set_quota_refreshing(false);
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(2000);
    let (_, short_mid_rgb) = render_rgb(adapter, size, true);
    assert_ne!(
        crop(&short_mid_rgb),
        idle_icon,
        "极短刷新也应继续转完一整圈"
    );
    clock.set_ms(2400);
    let (_, short_end_rgb) = render_rgb(adapter, size, true);
    assert_eq!(
        crop(&short_end_rgb),
        idle_icon,
        "极短刷新转满 800ms 后应停回初始角度"
    );
    settle_after_change(adapter, size, &clock, 2400);
    clock.set_ms(2550);
    let (short_after_redrew, _) = render_rgb(adapter, size, false);
    assert!(!short_after_redrew, "极短刷新停转后不应再重绘");

    // 减少动画时刷新：不旋转、用 Theme.charge 色、不请求重绘。
    clock.set_ms(2600);
    probe
        .global::<overview_collapse_probe::Theme>()
        .set_reduce_motion(true);
    overview.set_quota_refreshing(true);
    let (_, rm_rgb) = render_rgb(adapter, size, true);
    let rm_icon = crop(&rm_rgb);
    let has_charge = rm_icon
        .chunks(3)
        .any(|p| dist([p[0], p[1], p[2]], CHARGE) <= 24);
    assert!(has_charge, "减少动画刷新期间图标应使用 Theme.charge 色");
    settle_after_change(adapter, size, &clock, 2600);
    clock.set_ms(2750);
    let (rm_redrew, _) = render_rgb(adapter, size, false);
    assert!(!rm_redrew, "减少动画刷新期间不应持续重绘");
    let (_, rm_later_rgb) = render_rgb(adapter, size, true);
    assert_eq!(crop(&rm_later_rgb), rm_icon, "减少动画刷新期间不应旋转");
    overview.set_quota_refreshing(false);

    // 额度整体随读数标题对齐；刷新按钮与首个账户之间的间距不变。
    overview.set_quota_loaded(true);
    overview.set_has_accounts(true);
    overview.set_quota_rows(slint::ModelRc::new(slint::VecModel::from(vec![
        overview_collapse_probe::QuotaRowView {
            account_id: 1,
            group_offset: 0,
            group_count: 1,
            badge_plugin: Default::default(),
            badge: "EX".into(),
            plugin_id: "".into(),
            color_index: 0,
            account_name: "示例账户".into(),
            summary: Default::default(),
            hover_text: "示例账户".into(),
            error: "".into(),
            five_hour: overview_collapse_probe::QuotaWindowView {
                present: true,
                label: "5小时".into(),
                percent: "100%".into(),
                countdown: "2h".into(),
                fills: slint::ModelRc::new(slint::VecModel::from(vec![1.0_f32, 1.0, 1.0, 1.0])),
                tier: overview_collapse_probe::QuotaBlockTier::Ok,
                tone: overview_collapse_probe::QuotaBlockTone::Charge,
                tick: 0.5,
            },
            weekly: overview_collapse_probe::QuotaWindowView::default(),
        },
    ])));
    let _ = render_rgb(adapter, size, true);
    let (_, row_rgb) = render_rgb(adapter, size, true);
    let ok = probe
        .global::<overview_collapse_probe::Theme>()
        .get_quota_ok();
    let ok_color = [ok.red(), ok.green(), ok.blue()];
    let mut bar_top = None;
    for y in 30..100_u32 {
        if (660..920_u32).any(|x| dist(pixel_at(&row_rgb, size.width, x, y), ok_color) <= 12) {
            bar_top = Some(y);
            break;
        }
    }
    let bar_top = bar_top.expect("应渲染出首个账户行的额度条");
    let expected_bar_top = probe.get_quota_content_y() + 28.0 + 4.0 + 20.0;
    assert!(
        (bar_top as f32 - expected_bar_top).abs() <= 1.0,
        "首个账户行额度条顶部应位于固定标题行下方: expected={expected_bar_top:.2}, actual={bar_top}"
    );

    let assert_padding = || {
        let x = probe.get_quota_content_x();
        let y = probe.get_quota_content_y();
        let width = probe.get_quota_content_width();
        let height = probe.get_quota_content_height();
        assert!((x - probe.get_quota_divider_x() - 1.0 - 12.0).abs() <= 0.01);
        assert!((size.width as f32 - x - width - 16.0).abs() <= 0.01);
        assert!(
            (0.0..12.0).contains(&y),
            "标题行需为上方字形留白补偿行内高度"
        );
        assert!((200.0 - y - height - 16.0).abs() <= 0.01);
        (x, y, width, height)
    };
    let normal_geometry = assert_padding();
    let row = overview.get_quota_rows().row_data(0).unwrap();
    overview.set_quota_rows(slint::ModelRc::new(slint::VecModel::from(
        (0..20)
            .map(|index| overview_collapse_probe::QuotaRowView {
                account_id: index,
                ..row.clone()
            })
            .collect::<Vec<_>>(),
    )));
    let _ = render_rgb(adapter, size, true);
    let _ = render_rgb(adapter, size, true);
    assert_eq!(
        assert_padding(),
        normal_geometry,
        "出现滚动条不得挤压额度内容"
    );

    probe.hide().unwrap();
}

fn verify_account_group_drag(adapter: &Rc<MinimalSoftwareWindow>) {
    // Real QuotaBlock + synthetic window input: dragging its second stripe must move the whole account.
    let size = PhysicalSize::new(700, 120);
    adapter.set_size(size);
    let probe = quota_countdown_probe::QuotaCountdownProbe::new().unwrap();
    probe
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    let row = |account_id, group_offset, group_count| quota_countdown_probe::QuotaRowView {
        account_id,
        group_offset,
        group_count,
        ..Default::default()
    };
    probe.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![
        row(71, 0, 2),
        row(71, 1, 2),
        row(53, 0, 1),
    ])));
    let placed = Rc::new(Cell::new(None));
    let recv = Rc::clone(&placed);
    probe.on_reordered(move |source, target| recv.set(Some((source, target))));
    probe.show().unwrap();
    let clock = FrozenClockGuard::new();
    clock.set_ms(0);
    let _ = render_rgb(adapter, size, true);
    let _ = render_rgb(adapter, size, true);
    let release_drag = |t: u64, end: LogicalPosition| {
        let start = LogicalPosition::new(40.0, 51.0);
        let button = PointerEventButton::Left;
        clock.set_ms(t);
        probe
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: start });
        probe.window().dispatch_event(WindowEvent::PointerPressed {
            position: start,
            button,
        });
        clock.set_ms(t + 200);
        let _ = render_rgb(adapter, size, true);
        probe
            .window()
            .dispatch_event(WindowEvent::PointerMoved { position: end });
        let _ = render_rgb(adapter, size, true);
        probe.window().dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button,
        });
        let _ = render_rgb(adapter, size, true);
    };
    let settle = |t: u64| {
        clock.set_ms(t);
        let _ = render_rgb(adapter, size, true);
    };
    let valid_drop = LogicalPosition::new(40.0, 91.0);
    release_drag(1000, valid_drop);
    settle(1600);
    assert_eq!(
        placed.take(),
        Some((71, 53)),
        "第二条额度行拖动整组，只发一次稳定账户 ID"
    );
    release_drag(2000, LogicalPosition::new(300.0, 91.0));
    settle(2600);
    assert_eq!(placed.take(), None, "落在额度块外不写入顺序");

    // Leave while the valid drop is settling. Destroying the row owns no timer
    // afterwards, so the persistent page must release the shared gesture state.
    release_drag(3000, valid_drop);
    assert_eq!(placed.get(), None);
    probe.set_quota_page(false);
    settle(3250);
    settle(3600);
    assert_eq!(placed.get(), None, "未完成落位不写入已卸载的页");
    probe.set_quota_page(true);
    settle(3700);
    release_drag(4000, valid_drop);
    settle(4600);
    assert_eq!(placed.take(), Some((71, 53)), "返回额度页仍能开始新拖动");
    probe.hide().unwrap();
}

/// 松手后逐帧验证：回调内换好行顺序时，落地结束那一帧起画面就是新顺序的静止画面。
fn verify_drag_release_frames(adapter: &Rc<MinimalSoftwareWindow>) {
    let size = PhysicalSize::new(700, 120);
    adapter.set_size(size);
    let probe = quota_countdown_probe::QuotaCountdownProbe::new().unwrap();
    probe
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    let row =
        |account_id, group_offset, group_count, badge: &str| quota_countdown_probe::QuotaRowView {
            account_id,
            group_offset,
            group_count,
            badge: badge.into(),
            ..Default::default()
        };
    let rows = Rc::new(slint::VecModel::from(vec![
        row(71, 0, 2, "A"),
        row(71, 1, 2, "B"),
        row(53, 0, 1, "C"),
    ]));
    probe.set_rows(slint::ModelRc::from(rows.clone()));
    let placed = Rc::new(Cell::new(false));
    let (done, model) = (Rc::clone(&placed), Rc::clone(&rows));
    probe.on_reordered(move |_, _| {
        let moved: Vec<_> = [2, 0, 1]
            .into_iter()
            .map(|index| model.row_data(index).unwrap())
            .collect();
        for (index, row) in moved.into_iter().enumerate() {
            model.set_row_data(index, row);
        }
        done.set(true);
    });
    probe.show().unwrap();
    let clock = FrozenClockGuard::new();
    clock.set_ms(0);
    let _ = render_rgb(adapter, size, true);
    let _ = render_rgb(adapter, size, true);

    let start = LogicalPosition::new(40.0, 51.0);
    let end = LogicalPosition::new(40.0, 91.0);
    let button = PointerEventButton::Left;
    clock.set_ms(1000);
    probe
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: start });
    probe.window().dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button,
    });
    clock.set_ms(1200);
    let _ = render_rgb(adapter, size, true);
    probe
        .window()
        .dispatch_event(WindowEvent::PointerMoved { position: end });
    let _ = render_rgb(adapter, size, true);
    probe.window().dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button,
    });

    let mut after = Vec::new();
    for frame in 0..40 {
        clock.set_ms(1200 + frame * 16);
        let (_, rgb) = render_rgb(adapter, size, true);
        if placed.get() {
            after.push(rgb);
        }
    }
    assert!(after.len() > 1, "落地动画应在验证时长内结束");
    let settled = after.last().unwrap();
    for (frame, rgb) in after.iter().enumerate() {
        assert!(rgb == settled, "回调后第 {frame} 帧与新顺序静止画面不同");
    }
    probe.hide().unwrap();
}

/// 验证额度块账户悬停提示使用 HoverTip 淡入淡出（Theme.motion_tip），且消失期间保留原文字。
fn verify_quota_hover_tip_fade(adapter: &Rc<MinimalSoftwareWindow>) {
    let probe = quota_countdown_probe::QuotaCountdownProbe::new().unwrap();
    let size = PhysicalSize::new(700, 120);
    adapter.set_size(size);
    probe
        .window()
        .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1.0 });
    let window_view = quota_countdown_probe::QuotaWindowView {
        present: true,
        label: "5小时".into(),
        percent: "62%".into(),
        countdown: "2h".into(),
        fills: slint::ModelRc::new(slint::VecModel::from(vec![1.0f32, 1.0, 0.5, 0.0])),
        tier: quota_countdown_probe::QuotaBlockTier::Mid,
        tone: quota_countdown_probe::QuotaBlockTone::Charge,
        tick: 0.5,
    };
    let row = quota_countdown_probe::QuotaRowView {
        account_id: 1,
        group_offset: 0,
        group_count: 1,
        badge_plugin: Default::default(),
        badge: "EX".into(),
        plugin_id: "".into(),
        color_index: 0,
        account_name: "示例账户".into(),
        summary: Default::default(),
        hover_text: "示例账户 · Example Pro".into(),
        error: "".into(),
        five_hour: window_view,
        weekly: quota_countdown_probe::QuotaWindowView::default(),
    };
    probe.set_block_width(400.0);
    probe.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![row])));
    probe.show().unwrap();

    let clock = FrozenClockGuard::new();
    clock.set_ms(0);
    let _ = render_rgb(adapter, size, true);
    let (_, idle_rgb) = render_rgb(adapter, size, true);

    // 悬停到字母标上，推进到淡入一半（60ms / 120ms）与完全显示（180ms）。
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(12.0, 14.0),
    });
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(60);
    let (_, fade_in_rgb) = render_rgb(adapter, size, true);
    clock.set_ms(180);
    let (_, shown_rgb) = render_rgb(adapter, size, true);

    // 在浮层区域找一个完全显示时为白色背景、一个为深色文字的像素。
    let mut bg_pt = None;
    let mut text_pt = None;
    let mut changed = 0_u32;
    let mut right_edge = 0_u32;
    let mut first_changed = None;
    // 提示框顶部贴住块的 y=0，避开左侧字母标（x<40）。
    for y in 0..120_u32 {
        for x in 40..400_u32 {
            let idle = pixel_at(&idle_rgb, size.width, x, y);
            let shown = pixel_at(&shown_rgb, size.width, x, y);
            if idle == shown {
                continue;
            }
            changed += 1;
            right_edge = right_edge.max(x);
            first_changed.get_or_insert((x, y, idle, shown));
            if bg_pt.is_none() && shown == [0xFF, 0xFF, 0xFF] {
                bg_pt = Some((x, y));
            }
            if text_pt.is_none() && shown[0] < 120 && idle[0] > 200 {
                text_pt = Some((x, y));
            }
        }
    }
    assert_eq!(
        right_edge, 399,
        "提示框宽度应为 400（右缘边框在 x=399）：变化像素最右 x={right_edge}"
    );
    let (bx, by) = bg_pt.unwrap_or_else(|| {
        panic!("应找到悬停提示白底像素：区域内变化像素 {changed} 个，首个 {first_changed:?}")
    });
    let (tx, ty) = text_pt.expect("应找到悬停提示文字像素");
    let idle_bg = pixel_at(&idle_rgb, size.width, bx, by)[0];
    let in_bg = pixel_at(&fade_in_rgb, size.width, bx, by)[0];
    let full_bg = pixel_at(&shown_rgb, size.width, bx, by)[0];
    assert!(
        (in_bg > idle_bg && in_bg < full_bg) || (in_bg < idle_bg && in_bg > full_bg),
        "淡入 60ms 应为半透明中间帧：idle={idle_bg}, mid={in_bg}, full={full_bg}"
    );

    // 移开指针，推进到淡出一半（60ms）：仍可见且保留原文字像素。
    probe.window().dispatch_event(WindowEvent::PointerExited);
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(240);
    let (_, fade_out_rgb) = render_rgb(adapter, size, true);
    clock.set_ms(360);
    let (_, after_rgb) = render_rgb(adapter, size, true);
    let out_bg = pixel_at(&fade_out_rgb, size.width, bx, by)[0];
    let idle_tx = pixel_at(&idle_rgb, size.width, tx, ty)[0];
    let out_tx = pixel_at(&fade_out_rgb, size.width, tx, ty)[0];
    let full_tx = pixel_at(&shown_rgb, size.width, tx, ty)[0];
    assert!(
        (out_bg > idle_bg && out_bg < full_bg) || (out_bg < idle_bg && out_bg > full_bg),
        "淡出 60ms 应为半透明中间帧：idle={idle_bg}, mid={out_bg}, full={full_bg}"
    );
    assert!(
        out_tx > full_tx && out_tx < idle_tx,
        "淡出期间应保留原文字并渐隐：full={full_tx}, mid={out_tx}, idle={idle_tx}"
    );
    assert_eq!(after_rgb, idle_rgb, "淡出结束后应恢复为空闲画面");

    // 未查询的右侧占位符不弹提示；同一行的图标仍显示账户身份。
    let unqueried = quota_countdown_probe::QuotaRowView {
        account_id: 1,
        group_count: 1,
        badge: "EX".into(),
        account_name: "Example".into(),
        summary: "—".into(),
        hover_text: "Example account".into(),
        ..Default::default()
    };
    probe.set_rows(slint::ModelRc::new(slint::VecModel::from(vec![unqueried])));
    let _ = render_rgb(adapter, size, true);
    let (_, no_tip) = render_rgb(adapter, size, true);
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(220.0, 14.0),
    });
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(650);
    let (_, on_placeholder) = render_rgb(adapter, size, true);
    assert_eq!(on_placeholder, no_tip, "未查询不应为破折号弹提示");
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(12.0, 14.0),
    });
    let _ = render_rgb(adapter, size, true);
    clock.set_ms(900);
    let (_, on_badge) = render_rgb(adapter, size, true);
    assert!(
        (0..size.height)
            .any(|y| pixel_at(&on_badge, size.width, 399, y)
                != pixel_at(&no_tip, size.width, 399, y)),
        "同一未查询账户的图标仍可弹出全宽身份提示"
    );

    probe.hide().unwrap();
}
