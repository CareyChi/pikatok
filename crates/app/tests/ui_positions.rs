//! 离屏检查真实页面的基准字居中、同行基线，以及颜色、按钮宽度和表格列边缘。

mod font_support;
#[path = "font_support/glyphs.rs"]
mod glyphs;

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use app::bridge::main_window::ui::{
    AccountRow, AccountsData, AccountsLoadState, AccountsStep, ClientBarData, ClientItem,
    LedgerData, LedgerDimension, LedgerFormulaLine, LedgerRequestItem, LedgerStatusFilter,
    MainView, MainWindow, OverviewData, PluginGroup, PluginIcons, PluginOrigin, PluginRow,
    PluginsData, QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView, RangeBar,
    RangePreset, SessionData, SessionModelRow, SessionRow, SessionTurn, Theme, ThemeMode,
};
use slint::{
    Color, ComponentHandle, EventLoopError, Global, LogicalPosition, ModelRc, PhysicalSize,
    Rgb8Pixel, SharedPixelBuffer, VecModel,
    platform::{
        EventLoopProxy, Platform, PlatformError, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

mod tray_menu_ui {
    slint::slint! {
        #[edition = "1.19"]
        import { Theme, ThemeMode } from "../ui/theme.slint";
        import { TrayMenuWindow } from "../ui/tray_menu.slint";
        export { Theme, ThemeMode, TrayMenuWindow }
    }
}

const WIN_W: u32 = 1085;
const WIN_H: u32 = 732;
const SCALES: &[f32] = &[1.0, 1.25, 1.5, 2.0];
const MAX_ERR_LOGICAL: f32 = 0.5;
const INK_THRESHOLD: u8 = 45;

// ---------------------------------------------------------------------------
// 离屏平台（与 client_bar.rs 相同：每窗独立软件适配器，共享事件队列）
// ---------------------------------------------------------------------------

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
        self.0
            .lock()
            .map_err(|_| EventLoopError::EventLoopTerminated)?
            .push_back(event);
        Ok(())
    }
}

struct Offscreen;

thread_local! {
    static ADAPTER: RefCell<Option<Rc<MinimalSoftwareWindow>>> = const { RefCell::new(None) };
    static CLOCK_MS: Cell<u64> = const { Cell::new(100) };
}

fn events() -> &'static Events {
    static EVENTS: OnceLock<Events> = OnceLock::new();
    EVENTS.get_or_init(Arc::default)
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        ADAPTER.with(|cell| *cell.borrow_mut() = Some(Rc::clone(&adapter)));
        Ok(adapter)
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(CLOCK_MS.with(Cell::get))
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(Arc::clone(events()))))
    }
}

fn install_platform() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        font_support::install();
        slint::platform::set_platform(Box::new(Offscreen)).expect("安装离屏软件渲染平台");
    });
}

fn current_adapter() -> Rc<MinimalSoftwareWindow> {
    ADAPTER.with(|cell| cell.borrow().clone().expect("离屏窗口尚未创建"))
}

fn set_window_size(window: &slint::Window, scale: f32, width: u32, height: u32) {
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    current_adapter().set_size(PhysicalSize::new(
        (width as f32 * scale).round() as u32,
        (height as f32 * scale).round() as u32,
    ));
}

fn advance(ms: u64) {
    let end = CLOCK_MS.with(Cell::get) + ms;
    while CLOCK_MS.with(Cell::get) < end {
        CLOCK_MS.with(|c| c.set((c.get() + 16).min(end)));
        let pending: Vec<_> = events().lock().unwrap().drain(..).collect();
        for task in pending {
            task();
        }
        slint::platform::update_timers_and_animations();
    }
}

fn hover_at(window: &slint::Window, x: f32, y: f32) {
    window.dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    advance(200);
}

fn draw() -> Frame {
    slint::platform::update_timers_and_animations();
    let adapter = current_adapter();
    let size = adapter.size();
    let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
    adapter.request_redraw();
    adapter.draw_if_needed(|renderer| {
        renderer.render(pixels.make_mut_slice(), size.width as usize);
    });
    Frame { size, pixels }
}

// ---------------------------------------------------------------------------
// 像素测量工具（基于主题颜色，不写死字体像素或颜色值）
// ---------------------------------------------------------------------------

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
struct Rect {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Rect {
    const fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }
}

#[derive(Clone, Copy, Debug)]
struct Bounds {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Bounds {
    fn left_logical(self, scale: f32) -> f32 {
        self.x0 as f32 / scale
    }

    fn right_logical(self, scale: f32) -> f32 {
        (self.x1 + 1) as f32 / scale
    }

    fn top_logical(self, scale: f32) -> f32 {
        self.y0 as f32 / scale
    }

    fn center_x_logical(self, scale: f32) -> f32 {
        (self.x0 + self.x1 + 1) as f32 / 2.0 / scale
    }

    fn center_y_logical(self, scale: f32) -> f32 {
        (self.y0 + self.y1 + 1) as f32 / 2.0 / scale
    }
}

fn to_rgb(c: Color) -> Rgb8Pixel {
    Rgb8Pixel {
        r: c.red(),
        g: c.green(),
        b: c.blue(),
    }
}

fn px_diff(a: Rgb8Pixel, b: Rgb8Pixel) -> u8 {
    a.r.abs_diff(b.r)
        .max(a.g.abs_diff(b.g))
        .max(a.b.abs_diff(b.b))
}

/// 逻辑矩形换算为物理像素范围（裁剪到画面内）。
fn phys_range(frame: &Frame, scale: f32, r: Rect) -> (usize, usize, usize, usize) {
    let w = frame.size.width as usize;
    let h = frame.size.height as usize;
    let x0 = (r.x0 * scale).floor().max(0.0) as usize;
    let y0 = (r.y0 * scale).floor().max(0.0) as usize;
    let x1 = (r.x1 * scale).ceil().min(w as f32) as usize;
    let y1 = (r.y1 * scale).ceil().min(h as f32) as usize;
    (x0, y0, x1, y1)
}

/// 在逻辑区域内找出与给定底色相差不小于阈值的墨迹包围盒（物理像素，含两端）。
fn ink_bounds(frame: &Frame, scale: f32, r: Rect, bg: Rgb8Pixel, threshold: u8) -> Option<Bounds> {
    let (x0, y0, x1, y1) = phys_range(frame, scale, r);
    let (mut min_x, mut min_y) = (usize::MAX, usize::MAX);
    let (mut max_x, mut max_y) = (0usize, 0usize);
    for y in y0..y1 {
        for x in x0..x1 {
            if px_diff(frame.at(x, y), bg) >= threshold {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x <= max_x && min_y <= max_y).then_some(Bounds {
        x0: min_x,
        y0: min_y,
        x1: max_x,
        y1: max_y,
    })
}

/// 只测两个真实帧之间可见的变化，避免把其他列或背景误当图标。
fn frame_diff_bounds(frame: &Frame, base: &Frame, scale: f32, r: Rect) -> Option<Bounds> {
    assert_eq!(frame.size, base.size);
    let (x0, y0, x1, y1) = phys_range(frame, scale, r);
    let mut bounds = Bounds {
        x0: usize::MAX,
        y0: usize::MAX,
        x1: 0,
        y1: 0,
    };
    for y in y0..y1 {
        for x in x0..x1 {
            if px_diff(frame.at(x, y), base.at(x, y)) >= INK_THRESHOLD {
                bounds.x0 = bounds.x0.min(x);
                bounds.y0 = bounds.y0.min(y);
                bounds.x1 = bounds.x1.max(x);
                bounds.y1 = bounds.y1.max(y);
            }
        }
    }
    (bounds.x0 <= bounds.x1 && bounds.y0 <= bounds.y1).then_some(bounds)
}

/// 在逻辑区域内找出接近目标色的像素包围盒（用于定位选中底、强调条与分隔线）。
fn color_bounds(frame: &Frame, scale: f32, r: Rect, target: Rgb8Pixel, tol: u8) -> Option<Bounds> {
    let (x0, y0, x1, y1) = phys_range(frame, scale, r);
    let (mut min_x, mut min_y) = (usize::MAX, usize::MAX);
    let (mut max_x, mut max_y) = (0usize, 0usize);
    for y in y0..y1 {
        for x in x0..x1 {
            if px_diff(frame.at(x, y), target) <= tol {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x <= max_x && min_y <= max_y).then_some(Bounds {
        x0: min_x,
        y0: min_y,
        x1: max_x,
        y1: max_y,
    })
}

thread_local! { static POSITION_FAULTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) }; }

fn assert_vcenter(element: &str, state: &str, scale: f32, rect: Rect, bounds: Bounds) {
    let delta = bounds.center_y_logical(scale) - (rect.y0 + rect.y1) / 2.;
    assert!(
        delta.abs() <= 1.,
        "{element} [{state}] @{scale} 垂直中心偏差 {delta:+.2}px"
    );
}

fn assert_hcenter(
    element: &str,
    state: &str,
    scale: f32,
    box_rect: Rect,
    bounds: Bounds,
    limit: f32,
) {
    let expected = (box_rect.x0 + box_rect.x1) / 2.0;
    let center = bounds.center_x_logical(scale);
    let err = center - expected;
    let left_pad = bounds.left_logical(scale) - box_rect.x0;
    let right_pad = box_rect.x1 - bounds.right_logical(scale);
    if err.abs() > limit {
        POSITION_FAULTS.with_borrow_mut(|faults| faults.push(format!(
        "{element} [{state}] scale={scale:.2}: 水平中心偏差 {err:+.2}px 超出 ±{limit}px \
         (center={center:.2}, expected={expected:.2}, 左留白={left_pad:.2}px, 右留白={right_pad:.2}px, \
         box={:.2}..{:.2})",
        box_rect.x0,
        box_rect.x1,
        )));
    }
}

fn visible_content(
    frame: &Frame,
    scale: f32,
    element: &str,
    state: &str,
    box_rect: Rect,
    inset: f32,
    bg: Rgb8Pixel,
) -> Bounds {
    let scan = Rect::new(
        box_rect.x0 + inset,
        box_rect.y0 + inset,
        box_rect.x1 - inset,
        box_rect.y1 - inset,
    );
    ink_bounds(frame, scale, scan, bg, INK_THRESHOLD).unwrap_or_else(|| {
        panic!(
            "{element} [{state}] scale={scale:.2}: 区域 ({:.1},{:.1})..({:.1},{:.1}) 未检测到墨迹",
            scan.x0, scan.y0, scan.x1, scan.y1
        )
    })
}

/// 扫描水平方向上被空白分隔开的连续墨迹段（用于按钮组内各按钮位置定位）。
fn ink_runs_x(
    frame: &Frame,
    scale: f32,
    r: Rect,
    bg: Rgb8Pixel,
    min_gap_logical: f32,
) -> Vec<(f32, f32)> {
    let (x0, y0, x1, y1) = phys_range(frame, scale, r);
    let gap_px = (min_gap_logical * scale).round().max(1.0) as usize;
    let mut runs = Vec::new();
    let mut cur: Option<(usize, usize)> = None;
    let mut gap = 0usize;
    for x in x0..x1 {
        let has_ink = (y0..y1).any(|y| px_diff(frame.at(x, y), bg) >= INK_THRESHOLD);
        if has_ink {
            match &mut cur {
                Some((_, end)) => {
                    *end = x;
                    gap = 0;
                }
                None => {
                    cur = Some((x, x));
                    gap = 0;
                }
            }
        } else if let Some((start, end)) = cur {
            gap += 1;
            if gap >= gap_px {
                runs.push((start as f32 / scale, (end + 1) as f32 / scale));
                cur = None;
                gap = 0;
            }
        }
    }
    if let Some((start, end)) = cur {
        runs.push((start as f32 / scale, (end + 1) as f32 / scale));
    }
    runs
}

/// 从 `y0..y1` 扫描指定底色区域内被 1 px 分隔线隔开的垂直子区间（含起止）。
fn find_horizontal_hairlines(
    frame: &Frame,
    scale: f32,
    x0: f32,
    x1: f32,
    y0: f32,
    y1: f32,
    hairline: Rgb8Pixel,
) -> Vec<f32> {
    let (px0, py0, px1, py1) = phys_range(frame, scale, Rect::new(x0, y0, x1, y1));
    let span = (px1 - px0).max(1);
    let mut lines = Vec::new();
    for y in py0..py1 {
        let hits = (px0..px1)
            .filter(|&x| px_diff(frame.at(x, y), hairline) <= 12)
            .count();
        if hits * 4 >= span * 3 {
            let ly = y as f32 / scale;
            if lines
                .last()
                .is_none_or(|prev: &f32| (ly - *prev).abs() > 2.0)
            {
                lines.push(ly);
            }
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// 虚构数据与 ASCII 样本（不含下伸笔画小写字母）
// ---------------------------------------------------------------------------

fn apply_labels(ascii: bool, markers: bool) {
    let mut labels = if ascii {
        BTreeMap::from([
            ("概览".into(), "OV".into()),
            ("定价".into(), "PR".into()),
            ("设置".into(), "ST".into()),
            ("全部".into(), "ALL".into()),
            ("今天".into(), "D1".into()),
            ("24 小时".into(), "24H".into()),
            ("近 7 天".into(), "7D".into()),
            ("近 30 天".into(), "30D".into()),
            ("本月".into(), "MON".into()),
            ("自定义".into(), "CUS".into()),
            ("峰谷计价".into(), "PEAK".into()),
            ("折算金额".into(), "COST".into()),
            ("Token 用量".into(), "TOK".into()),
            ("请求数".into(), "REQ".into()),
            ("缓存命中率".into(), "HIT".into()),
            ("输出占比".into(), "OUT".into()),
            ("订阅额度".into(), "QUOTA".into()),
            ("请求".into(), "REQ".into()),
            ("模型".into(), "MOD".into()),
            ("项目".into(), "PRJ".into()),
            ("会话".into(), "SES".into()),
            ("未计价".into(), "UNP".into()),
            ("日期".into(), "DATE".into()),
            ("思考等级".into(), "EFF".into()),
            ("实际消耗".into(), "COST".into()),
            ("命中率".into(), "HIT".into()),
            ("新增输入".into(), "IN".into()),
            ("缓存输入".into(), "CR".into()),
            ("写入缓存".into(), "CW".into()),
            ("输出".into(), "OUT".into()),
            ("速率".into(), "SPD".into()),
            ("请求详情".into(), "DETAIL".into()),
            ("客户端".into(), "APP".into()),
            ("服务商".into(), "PROV".into()),
            ("服务层级".into(), "TIER".into()),
            ("档位".into(), "LVL".into()),
            ("首字时间".into(), "TTFT".into()),
            ("费用算式".into(), "CALC".into()),
            ("合计".into(), "SUM".into()),
            ("常规".into(), "GEN".into()),
            ("插件".into(), "PLG".into()),
            ("账户".into(), "ACC".into()),
            ("提醒".into(), "ALR".into()),
            ("刷新".into(), "REF".into()),
            ("配置".into(), "CFG".into()),
            ("币种".into(), "CUR".into()),
            ("外观与语言".into(), "APP".into()),
            ("启动".into(), "RUN".into()),
            ("数据".into(), "DAT".into()),
            ("关于".into(), "ABT".into()),
            ("取消".into(), "CAN".into()),
            ("关闭".into(), "CLS".into()),
            ("重试".into(), "TRY".into()),
            ("打开主界面".into(), "OPEN".into()),
            ("退出".into(), "QUIT".into()),
            ("对话".into(), "CHAT".into()),
            ("改动".into(), "DIFF".into()),
            ("展开全部过程".into(), "EXP".into()),
            ("查找".into(), "FIND".into()),
            ("内置".into(), "BI".into()),
            ("已安装".into(), "IN".into()),
            ("有数据".into(), "DATA".into()),
            ("用量".into(), "USE".into()),
            ("额度".into(), "QTA".into()),
        ])
    } else {
        BTreeMap::new()
    };
    if markers {
        let marker = if ascii { "H" } else { "国" };
        for source in [
            "定价",
            "今天",
            "未计价",
            "对话",
            "账户",
            "关闭",
            "打开主界面",
        ] {
            labels.insert(source.into(), marker.into());
        }
    }
    app::i18n::apply(Some(labels));
}

fn seed_main_data(main: &MainWindow, use_ascii: bool) {
    let (all_name, req_name, plugin_name, account_name, five_label, five_cd, wk_label, wk_cd) =
        if use_ascii {
            (
                "ALL", "MODEL-A", "EXA", "ACC1", "H", "2H 10M", "WK", "3D 4H",
            )
        } else {
            (
                "国部",
                "模型一",
                "示例插件",
                "账户一",
                "国",
                "2小时10分",
                "周",
                "3天4小时",
            )
        };
    let clients = ClientBarData::get(main);
    clients.set_items(ModelRc::from(Rc::new(VecModel::from(vec![
        ClientItem {
            plugin_id: "".into(),
            name: all_name.into(),
            badge: "".into(),
            color_idx: 0,
            cost: "$128".into(),
        },
        ClientItem {
            plugin_id: "ex-a".into(),
            name: "EXA".into(),
            badge: "EA".into(),
            color_idx: 0,
            cost: "$84".into(),
        },
        ClientItem {
            plugin_id: "ex-b".into(),
            name: "EXB".into(),
            badge: "EB".into(),
            color_idx: 1,
            cost: "$44".into(),
        },
    ]))));
    clients.set_selected_plugin_id("".into());

    main.set_update_current_version("0.1.0".into());
    main.set_update_has_new_version(false);
    main.set_active_view(MainView::Overview);
    main.set_active_preset(RangePreset::Last7d);
    main.set_settings_open(false);
    main.set_update_card_mode(false);
    main.set_chart_axis_zero("0".into());
    main.set_chart_axis_half("50".into());
    main.set_chart_axis_max("100".into());
    main.set_chart_bars(ModelRc::from(Rc::new(VecModel::from(vec![RangeBar {
        day_label: "01".into(),
        tooltip_date: "2026-12-01".into(),
        value_text: "$12".into(),
        ratio: 0.6,
    }]))));

    let overview = OverviewData::get(main);
    overview.set_loaded(true);
    overview.set_failed(false);
    overview.set_cost("$128".into());
    overview.set_tokens("1.2M".into());
    overview.set_requests("340".into());
    overview.set_hit_rate("82.0%".into());
    overview.set_output_share("4.5%".into());
    overview.set_quota_loaded(true);
    overview.set_has_accounts(true);
    overview.set_quota_rows(ModelRc::from(Rc::new(VecModel::from(vec![QuotaRowView {
        account_id: 1,
        badge_plugin: "".into(),
        group_offset: 0,
        group_count: 1,
        badge: "AC".into(),
        plugin_id: "".into(),
        color_index: 0,
        account_name: account_name.into(),
        summary: Default::default(),
        hover_text: account_name.into(),
        error: "".into(),
        five_hour: QuotaWindowView {
            present: true,
            label: five_label.into(),
            percent: "80%".into(),
            countdown: five_cd.into(),
            fills: ModelRc::from(Rc::new(VecModel::from(vec![1.0, 1.0, 1.0, 0.2]))),
            tier: QuotaBlockTier::Ok,
            tone: QuotaBlockTone::Charge,
            tick: 0.5,
        },
        weekly: QuotaWindowView {
            present: true,
            label: wk_label.into(),
            percent: "60%".into(),
            countdown: wk_cd.into(),
            fills: ModelRc::from(Rc::new(VecModel::from(vec![1.0, 1.0, 0.4, 0.0]))),
            tier: QuotaBlockTier::Mid,
            tone: QuotaBlockTone::Charge,
            tick: 0.5,
        },
    }]))));

    let ledger = LedgerData::get(main);
    ledger.set_has_snapshot(true);
    ledger.set_dimension(LedgerDimension::Model);
    ledger.set_status_filter(LedgerStatusFilter::All);
    ledger.set_requests(ModelRc::from(Rc::new(VecModel::from(vec![
        LedgerRequestItem {
            row_kind: 0,
            group_key: "model:A".into(),
            row_id: 1,
            date_text: "12-03 13:48".into(),
            name_text: req_name.into(),
            effort_text: "xhigh".into(),
            cost_text: "$12.34".into(),
            hit_rate_text: "99.5%".into(),
            input_text: "1,535".into(),
            cache_read_text: "5600".into(),
            cache_write_text: "300".into(),
            output_text: "420".into(),
            speed_text: "120".into(),
            speed_unit: "T/S".into(),
            ..Default::default()
        },
    ]))));
    ledger.set_formula_lines(ModelRc::from(Rc::new(VecModel::from(vec![
        LedgerFormulaLine {
            label: "IN".into(),
            tokens_text: "1200".into(),
            unit_price_text: "3.00".into(),
            amount_text: "0.0036".into(),
        },
    ]))));
    let mut detail = ledger.get_detail();
    detail.date_text = "12-03 13:48".into();
    detail.plugin_name = plugin_name.into();
    detail.plugin_badge = "EA".into();
    detail.session_text = "S01".into();
    // 保留英文工程名；中文样本另含一个上下撑满的字，以测试中英混合工程名。
    detail.project_text = if use_ascii { "P01" } else { "国P01" }.into();
    detail.model_text = "M01".into();
    detail.price_model_text = "M01".into();
    detail.provider_text = "PROV".into();
    detail.service_tier_text = "STD".into();
    detail.tier_text = "T1".into();
    detail.speed_text = "120".into();
    detail.speed_unit = "T/S".into();
    detail.first_token_text = "0.5S".into();
    detail.is_priced = true;
    detail.total_text = "$12.34".into();
    detail.cost_text = "$12.34".into();
    ledger.set_detail(detail);

    let session = SessionData::get(main);
    session.set_opened(false);
    session.set_model_label("M01".into());
    session.set_cost("$12.34".into());
    session.set_tokens("7.5K".into());
    session.set_hit_rate("82.0%".into());
    session.set_plugin_name(plugin_name.into());
    session.set_plugin_badge("EA".into());
    session.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![SessionRow {
        kind: 1,
        turn: 1,
        item: 1,
        text: "HELLO".into(),
        meta: "13:48:00".into(),
        ..Default::default()
    }]))));
    session.set_directory(ModelRc::from(Rc::new(VecModel::from(
        Vec::<SessionTurn>::new(),
    ))));
    session.set_model_rows(ModelRc::from(Rc::new(VecModel::from(vec![
        SessionModelRow {
            label: "M01".into(),
            cost: "$12.34".into(),
        },
    ]))));

    let plugins = PluginsData::get(main);
    plugins.set_loading(false);
    plugins.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![PluginRow {
        id: "ex-a".into(),
        name: plugin_name.into(),
        badge: "EA".into(),
        color_index: 0,
        version: "1.0.0".into(),
        origin: PluginOrigin::Builtin,
        usage: true,
        quota: true,
        enabled: true,
        pending: false,
        group: PluginGroup::Found,
        group_head: true,
        notice: "".into(),
        language: false,
        has_usage: true,
    }]))));

    let accounts = AccountsData::get(main);
    accounts.set_load_state(AccountsLoadState::Ready);
    accounts.set_step(AccountsStep::Closed);
    accounts.set_rows(ModelRc::from(Rc::new(VecModel::from(vec![AccountRow {
        id: 1,
        auto: true,
        can_delete: false,
        group_toggles: ModelRc::default(),
        badge: "AC".into(),
        plugin_id: "ex-a".into(),
        color_index: 0,
        name: account_name.into(),
        plugin: plugin_name.into(),
        enabled: true,
        unencrypted: false,
        usable: true,
        interval: 0,
        can_move_up: false,
        can_move_down: false,
    }]))));
}

// ---------------------------------------------------------------------------
// 各区域检查函数
// ---------------------------------------------------------------------------

fn check_titlebar_and_nav(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let surface = to_rgb(theme.get_surface());
    let charge = to_rgb(theme.get_charge());
    let hover = to_rgb(theme.get_hover_surface());
    let hairline = to_rgb(theme.get_hairline());

    main.set_settings_open(false);
    main.set_active_view(MainView::Overview);
    hover_at(main.window(), 2.0, 2.0);
    let normal = draw();

    // 无障碍按钮给出真实宽度，避免以大面积普通底色的第一个像素冒充最后按钮的右边缘。
    let nav_buttons = actual_buttons(main, Rect::new(0.0, 0.0, 360.0, 40.0));
    let nav_rects = ["概览", "定价", "设置"].map(|name| {
        let mut rect = unique_button(&nav_buttons, name);
        rect.y0 += theme.get_border_width();
        rect.y1 -= theme.get_border_width();
        (name, rect)
    });
    let right_buttons = actual_buttons(main, Rect::new(WIN_W as f32 / 2., 0., WIN_W as f32, 40.));
    let gap = Rect::new(
        nav_rects[2].1.x1,
        1.0,
        unique_button(&right_buttons, "切换深浅色").x0,
        38.0,
    );
    let title_group = ink_bounds(&normal, scale, gap, surface, INK_THRESHOLD)
        .expect("两侧控件之间应绘出标题与版本号");
    assert_hcenter(
        "标题栏名称与版本整体",
        "普通",
        scale,
        gap,
        title_group,
        MAX_ERR_LOGICAL,
    );
    check_titlebar_vcenter(main, &normal, scale);
    // 两条竖线各自只在相邻真按钮之间查找。全宽扫会把相同颜色的窗口左边框当作分隔线。
    for slots in nav_rects.windows(2) {
        let (name, left) = slots[0];
        let right = slots[1].1;
        assert!(
            ((right.x0 - left.x1) - theme.get_border_width()).abs() <= MAX_ERR_LOGICAL,
            "导航按钮 {name} 右侧应正好留出一条分隔线：{left:?}、{right:?}"
        );
        let (x0, y0, x1, y1) = phys_range(&normal, scale, Rect::new(left.x1, 3.0, right.x0, 36.0));
        assert!(
            (x0..x1).any(|x| (y0..y1)
                .filter(|&y| px_diff(normal.at(x, y), hairline) <= 12)
                .count()
                * 4
                >= (y1 - y0) * 3),
            "导航按钮 {name} 右侧未绘制竖线：x={x0}..{x1}, {left:?}、{right:?}"
        );
    }
    // 选中态（概览）
    visible_content(
        &normal,
        scale,
        "标题栏导航-概览",
        "选中",
        nav_rects[0].1,
        1.0,
        charge,
    );
    // 定价按钮在此组使用单个基准字。
    let marker = visible_content(
        &normal,
        scale,
        "标题栏导航-定价",
        "普通",
        nav_rects[1].1,
        1.0,
        surface,
    );
    assert_vcenter("定价", "普通", scale, nav_rects[1].1, marker);
    visible_content(
        &normal,
        scale,
        "标题栏导航-设置",
        "普通",
        nav_rects[2].1,
        1.0,
        surface,
    );

    // 悬停态（定价）
    hover_at(
        main.window(),
        (nav_rects[1].1.x0 + nav_rects[1].1.x1) / 2.0,
        20.0,
    );
    let hovered = draw();
    let marker = visible_content(
        &hovered,
        scale,
        "标题栏导航-定价",
        "悬停",
        nav_rects[1].1,
        1.0,
        hover,
    );
    assert_vcenter("定价", "悬停", scale, nav_rects[1].1, marker);
    hover_at(main.window(), 2.0, 2.0);
}

fn check_client_bar(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let row_bg = to_rgb(if theme.get_dark() {
        theme.get_bg()
    } else {
        theme.get_surface()
    });
    let select_soft = to_rgb(theme.get_select_soft());
    let hover = to_rgb(if theme.get_dark() {
        theme.get_hover_fill()
    } else {
        theme.get_hover_surface()
    });
    let clients = ClientBarData::get(main);

    let bottom = theme.get_titlebar_height() + theme.get_client_bar_height();
    let all_w = clients.get_all_button_width();
    let plugin_w = clients.get_button_width();
    assert_eq!(plugin_w, 79.0);
    let buttons: &[(&str, &str, Rect)] = &[
        ("客户端按钮-全部", "", Rect::new(0.0, 40.0, all_w, bottom)),
        (
            "客户端按钮-EXA",
            "ex-a",
            Rect::new(all_w, 40.0, all_w + plugin_w, bottom),
        ),
        (
            "客户端按钮-EXB",
            "ex-b",
            Rect::new(all_w + plugin_w, 40.0, all_w + 2.0 * plugin_w, bottom),
        ),
    ];

    // 选中“全部”时的普通/选中态
    clients.set_selected_plugin_id("".into());
    hover_at(main.window(), 2.0, 2.0);
    advance(550);
    let f_all = draw();
    for (name, id, rect) in buttons {
        let bg = if id.is_empty() { select_soft } else { row_bg };
        assert_eq!(
            f_all.at(
                ((rect.x0 + 4.) * scale).round() as usize,
                ((rect.y0 + 4.) * scale).round() as usize
            ),
            bg,
            "{name} @{scale} 实际按钮底色"
        );
        let state = if id.is_empty() { "选中" } else { "普通" };
        let bounds = visible_content(&f_all, scale, name, state, *rect, 4.0, bg);
        // “全部”按钮文字水平居中允许偏差 1 px，其余元素仍为 0.5 px（ui.md §4.1）。
        let limit = if id.is_empty() { 1.0 } else { MAX_ERR_LOGICAL };
        assert_hcenter(name, state, scale, *rect, bounds, limit);
    }

    // 悬停 EXA
    hover_at(main.window(), all_w + plugin_w / 2.0, 76.0);
    let f_hover = draw();
    let content_rect = buttons[1].2;
    assert_eq!(
        f_hover.at(
            ((all_w + 4.0) * scale).round() as usize,
            (44.0 * scale).round() as usize
        ),
        hover,
        "实际客户端悬停底色"
    );
    let bounds = visible_content(
        &f_hover,
        scale,
        "客户端按钮-EXA",
        "悬停",
        content_rect,
        4.0,
        hover,
    );
    assert_hcenter(
        "客户端按钮-EXA",
        "悬停",
        scale,
        buttons[1].2,
        bounds,
        MAX_ERR_LOGICAL,
    );

    // 选中 EXA
    clients.set_selected_plugin_id("ex-a".into());
    hover_at(main.window(), 2.0, 2.0);
    advance(550);
    let f_sel = draw();
    let bounds = visible_content(
        &f_sel,
        scale,
        "客户端按钮-EXA",
        "选中",
        content_rect,
        4.0,
        select_soft,
    );
    assert_hcenter(
        "客户端按钮-EXA",
        "选中",
        scale,
        buttons[1].2,
        bounds,
        MAX_ERR_LOGICAL,
    );

    // 复位选中“全部”
    clients.set_selected_plugin_id("".into());
    advance(550);
}

fn check_range_row_and_peak_toggle(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let bg = to_rgb(theme.get_bg());
    let surface = to_rgb(theme.get_surface());
    let hover = to_rgb(theme.get_hover_surface());

    main.set_active_preset(RangePreset::Last7d);
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
    let frame = draw();

    // 七个按钮宽度取决于翻译与本机字体；从真实按钮取得边界，独立检查行高、按钮高和墨迹。
    let names = [
        "今天",
        "24 小时",
        "近 7 天",
        "近 30 天",
        "本月",
        "全部",
        "自定义",
    ];
    let region = Rect::new(0.0, 112.0, WIN_W as f32, 154.0);
    let rendered = actual_buttons(main, region);
    let buttons = names.map(|name| unique_button(&rendered, name));
    for r in &buttons {
        assert!(
            (r.y0 - 121.0).abs() <= MAX_ERR_LOGICAL && (r.y1 - 145.0).abs() <= MAX_ERR_LOGICAL,
            "时间范围按钮应在 42px 行上下各留 9px：{r:?}"
        );
        assert!((r.x1 - r.x0 - (buttons[0].x1 - buttons[0].x0)).abs() <= MAX_ERR_LOGICAL);
    }
    for (i, label) in names.iter().enumerate() {
        let r = buttons[i];
        let state = if i == 2 { "选中" } else { "普通" };
        let chip_bg = if theme.get_dark() { bg } else { surface };
        let bounds = visible_content(
            &frame,
            scale,
            &format!("时间范围-{label}"),
            state,
            r,
            2.0,
            if i == 2 { surface } else { chip_bg },
        );
        if i == 0 {
            assert_vcenter("今天", state, scale, r, bounds);
        }
    }

    // 悬停第 0 个按钮（今天）
    let r0 = buttons[0];
    hover_at(main.window(), (r0.x0 + r0.x1) / 2.0, (r0.y0 + r0.y1) / 2.0);
    let f_hover = draw();
    visible_content(
        &f_hover,
        scale,
        "时间范围-今天",
        "悬停",
        r0,
        2.0,
        if theme.get_dark() {
            to_rgb(theme.get_hover_fill())
        } else {
            hover
        },
    );
    hover_at(main.window(), 2.0, 2.0);

    // 开关行（峰谷计价）：y=112..153（去掉底边 1 px 分隔线），右对齐
    let row_rect = Rect::new(900.0, 112.0, 1069.0, 153.0);
    let toggle_box = Rect::new(1033.0, 112.0, 1069.0, 153.0);
    visible_content(
        &frame,
        scale,
        "开关行-峰谷计价开关",
        "开启",
        toggle_box,
        1.0,
        bg,
    );
    // 开关左侧文字标签
    let label_box = Rect::new(row_rect.x0, 112.0, 1025.0, 153.0);
    visible_content(
        &frame,
        scale,
        "开关行-峰谷计价标签",
        "普通",
        label_box,
        1.0,
        bg,
    );
}

#[derive(Debug)]
struct ActualText {
    value: String,
    rect: Rect,
    align: i_slint_core::items::TextHorizontalAlignment,
    family: slint::SharedString,
    size: f32,
}

impl ActualText {
    fn baseline(&self, theme: &Theme<'_>) -> f32 {
        let em = if self.family == theme.get_font_mono() {
            theme.get_base_mono_em()
        } else {
            theme.get_base_ui_em()
        };
        (self.rect.y0 + self.rect.y1) / 2. + self.size * em
    }
}

fn actual_text(main: &MainWindow) -> Vec<ActualText> {
    window_text(main.window())
}

fn window_text(window: &slint::Window) -> Vec<ActualText> {
    use i_slint_core::{
        items::{ComplexText, ItemRc, SimpleText},
        window::WindowInner,
    };
    let mut out = Vec::new();
    let mut stack = vec![ItemRc::new_root(WindowInner::from_pub(window).component())];
    while let Some(item) = stack.pop() {
        let mut child = item.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            stack.push(next);
        }
        if !item.is_visible() {
            continue;
        }
        let (value, align, family, font_size) = if let Some(t) = item.downcast::<ComplexText>() {
            let t = t.as_pin_ref();
            (
                t.text(),
                t.horizontal_alignment(),
                t.font_family(),
                t.font_size().get(),
            )
        } else if let Some(t) = item.downcast::<SimpleText>() {
            let t = t.as_pin_ref();
            (
                t.text(),
                t.horizontal_alignment(),
                slint::SharedString::default(),
                t.font_size().get(),
            )
        } else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let size = item.geometry();
        let pos = item.map_to_window(size.origin);
        out.push(ActualText {
            value: value.to_string(),
            align,
            family,
            size: font_size,
            rect: Rect::new(pos.x, pos.y, pos.x + size.width(), pos.y + size.height()),
        });
    }
    out
}

fn find_actual<'a>(texts: &'a [ActualText], region: Rect, labels: &[&str]) -> &'a ActualText {
    let mut matches = texts.iter().filter(|t| {
        let cx = (t.rect.x0 + t.rect.x1) / 2.0;
        let cy = (t.rect.y0 + t.rect.y1) / 2.0;
        labels.contains(&t.value.as_str())
            && (region.x0..region.x1).contains(&cx)
            && (region.y0..region.y1).contains(&cy)
    });
    let first = matches
        .next()
        .unwrap_or_else(|| panic!("未找到可见文字 {labels:?} @ {region:?}"));
    assert!(matches.next().is_none(), "多处命中 {labels:?} @ {region:?}");
    first
}

fn check_readouts(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let surface = to_rgb(theme.get_surface());
    let select_soft = to_rgb(theme.get_select_soft());
    let hover = if theme.get_dark() {
        to_rgb(theme.get_hover_fill())
    } else {
        to_rgb(theme.get_hover_surface())
    };

    main.set_chart_metric(0);
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
    let f = draw();
    let texts = actual_text(main);

    // 概览 i-top：x=16, y=166, w=1053, left_w=(1053-16)*2/3=691.33
    let left_w = (1053.0 - 16.0) * 2.0 / 3.0;
    let ratios = [14.0, 14.0, 14.0, 9.0, 9.0];
    let mut x = 16.0f32;
    let mut cells = Vec::new();
    for w_ratio in ratios {
        let w = left_w * w_ratio / 60.0;
        cells.push(Rect::new(x, 166.0, x + w, 238.0));
        x += w;
    }

    for (i, &rect) in cells.iter().enumerate() {
        let bg = if i == 0 { select_soft } else { surface };
        let state = if i == 0 { "选中" } else { "普通" };
        // 读数格上部为标题区（y=166+6..），下部为大号数字区，按实际墨迹段分别校验水平左缘对齐与非空
        let title_band = Rect::new(rect.x0 + 2.0, rect.y0 + 2.0, rect.x1 - 2.0, rect.y0 + 30.0);
        let title_ink = ink_bounds(&f, scale, title_band, bg, INK_THRESHOLD)
            .unwrap_or_else(|| panic!("读数格{i} [{state}] scale={scale:.2} 标题未检测到墨迹"));
        let val_band = Rect::new(rect.x0 + 2.0, rect.y0 + 32.0, rect.x1 - 2.0, rect.y1 - 2.0);
        let val_ink = ink_bounds(&f, scale, val_band, bg, INK_THRESHOLD)
            .unwrap_or_else(|| panic!("读数格{i} [{state}] scale={scale:.2} 数值未检测到墨迹"));
        // 真实墨迹因字形的左侧留白而不同；先验证两格均实际绘制，再比较承载这些字形的排版起点。
        let labels = [
            ["折算金额", "COST"],
            ["Token 用量", "TOK"],
            ["请求数", "REQ"],
            ["缓存命中率", "HIT"],
            ["输出占比", "OUT"],
        ];
        let values = ["$128", "1.2M", "340", "82.0%", "4.5%"];
        let title = find_actual(&texts, title_band, &labels[i]);
        let value = find_actual(&texts, val_band, &[values[i]]);
        use i_slint_core::items::TextHorizontalAlignment::{Left, Start};
        for (a, ink) in [(title, title_ink), (value, val_ink)] {
            assert!(matches!(a.align, Left | Start), "{a:?} 未按起点对齐");
            let cx = ink.center_x_logical(scale);
            let cy = ink.center_y_logical(scale);
            assert!(
                (a.rect.x0..a.rect.x1).contains(&cx) && (a.rect.y0..a.rect.y1).contains(&cy),
                "墨迹中心 ({cx},{cy}) 不在 {a:?}"
            );
        }
        // 比较实绘 Text 的排版边缘：标题的字高上缘和数值基线离所在格上下边缘等距。
        // 不按字符串中的 CJK、币种或百分号自身的笔画高度改变布局。
        let top_gap = title.baseline(&theme) - title.size * theme.get_cap_ui_em() - rect.y0;
        let bottom_gap = rect.y1 - value.baseline(&theme);
        assert!(
            (top_gap - bottom_gap).abs() <= MAX_ERR_LOGICAL,
            "读数格{i} [{state}] scale={scale:.2} 标题上边距 {top_gap:.2} 与数值下边距 {bottom_gap:.2} 不等"
        );
        let shift = title.rect.x0 - value.rect.x0;
        assert!(
            shift.abs() <= MAX_ERR_LOGICAL,
            "读数格{i} [{state}] scale={scale:.2} 标题与数值排版左缘差 {shift:+.2}px，墨迹左缘={:.2}/{:.2}",
            title_ink.left_logical(scale),
            val_ink.left_logical(scale)
        );
    }

    // 悬停读数格 1
    let c1 = cells[1];
    hover_at(main.window(), (c1.x0 + c1.x1) / 2.0, (c1.y0 + c1.y1) / 2.0);
    let f_hover = draw();
    let title_band = Rect::new(c1.x0 + 2.0, c1.y0 + 2.0, c1.x1 - 2.0, c1.y0 + 30.0);
    let _ = ink_bounds(&f_hover, scale, title_band, hover, INK_THRESHOLD)
        .unwrap_or_else(|| panic!("读数格1 [悬停] scale={scale:.2} 未检测到标题墨迹"));
    hover_at(main.window(), 2.0, 2.0);
}

fn check_quota_block(main: &MainWindow, scale: f32, sample: &str) {
    let theme = Theme::get(main);
    let surface = to_rgb(theme.get_surface());
    let ok = to_rgb(theme.get_quota_ok());
    let tier_mid = to_rgb(theme.get_tier_mid());
    let f = draw();

    // 额度块右列起点 x = 16 + left_w + 16
    let left_w = (1053.0 - 16.0) * 2.0 / 3.0;
    let right_x = 16.0 + left_w + 16.0;
    // 以独立于字形的 5H / 周额度条色块定位标签行几何边界（标签行高 16、间距 4）。
    let bar_scan = Rect::new(right_x + 28.0, 175.0, 1069.0, 240.0);
    let five_h_bar = color_bounds(&f, scale, bar_scan, ok, 6)
        .unwrap_or_else(|| panic!("额度块 5H 额度条 [{sample}] scale={scale:.2} 未检测到"));
    let wk_bar = color_bounds(&f, scale, bar_scan, tier_mid, 6)
        .unwrap_or_else(|| panic!("额度块周额度条 [{sample}] scale={scale:.2} 未检测到"));
    // 用真实账户列表项的逻辑上缘确定 16px 标签行；分段条的首个着色像素随 DPI 取整，不能反推标签中心。
    let accounts = accessible_rects(
        main,
        Rect::new(right_x, 150.0, 1069.0, 250.0),
        i_slint_core::items::AccessibleRole::ListItem,
    );
    let rows: Vec<_> = accounts
        .iter()
        .filter(|(key, _)| key.contains("80%") && key.contains("60%"))
        .flat_map(|(_, rows)| rows)
        .collect();
    let [row] = rows.as_slice() else {
        panic!("没有唯一的合成双窗口账户行：{accounts:?}")
    };
    let label_height = theme.get_space_16();
    let bar_top = row.y0 + label_height + theme.get_space_4();
    assert!(
        (bar_top - five_h_bar.top_logical(scale)).abs() <= 1.0 / scale,
        "额度条实际着色上缘应与标签行下方间距对应：{row:?}、{five_h_bar:?}"
    );
    let row_box = Rect::new(
        five_h_bar.left_logical(scale),
        row.y0,
        wk_bar.left_logical(scale) - theme.get_space_16(),
        row.y0 + label_height,
    );
    let runs = ink_runs_x(&f, scale, row_box, surface, 6.);
    assert!(runs.len() >= 2, "额度标签和倒计时均须可见：{runs:?}");
    let (x0, x1) = runs[0];
    let marker = ink_bounds(
        &f,
        scale,
        Rect::new(x0, row_box.y0, x1, row_box.y1),
        surface,
        INK_THRESHOLD,
    )
    .expect("周期标签基准字");
    assert_vcenter("额度周期", sample, scale, row_box, marker);
}

/// 标题栏文字与图标在窗口上边框和底部分隔线之间居中，彼此中心一致。
fn check_titlebar_vcenter(main: &MainWindow, frame: &Frame, scale: f32) {
    let theme = Theme::get(main);
    let border = theme.get_border_width();
    let height = theme.get_titlebar_height();
    let expected = height / 2.;
    let mut centers: Vec<(String, f32)> = Vec::new();

    let texts = actual_text(main);
    for source in ["概览", "定价", "设置", "Pikatok", "0.1.0", "New"] {
        let value = app::i18n::translate(source, &[]);
        let before = centers.len();
        centers.extend(
            texts
                .iter()
                .filter(|t| t.value == value && t.rect.y0 < height / 2.)
                .map(|t| {
                    let center = t.baseline(&theme) - theme.get_cap_ui_em() * t.size / 2.;
                    (value.clone(), center)
                }),
        );
        assert!(centers.len() > before, "标题栏缺少文字 {value}");
    }

    // 只查右半部分：左侧页面按钮的标记字与“关闭”的译文相同。
    let buttons = actual_buttons(main, Rect::new(WIN_W as f32 / 2., 0., WIN_W as f32, height));
    for name in ["切换深浅色", "最小化", "最大化", "关闭"] {
        let button = unique_button(&buttons, name);
        // 扫描区避开窗口边框与底部分隔线。
        let scan = Rect::new(
            button.x0 + 2.,
            border + 1.,
            button.x1 - 2.,
            height - border - 1.,
        );
        let ink = visible_content(
            frame,
            scale,
            name,
            "图标",
            scan,
            0.,
            to_rgb(theme.get_surface()),
        );
        centers.push((name.into(), ink.center_y_logical(scale)));
    }

    for (name, center) in &centers {
        assert!(
            (center - expected).abs() <= MAX_ERR_LOGICAL,
            "标题栏 {name} @{scale} 中心 {center:.2} 偏离 {expected:.2}"
        );
    }
    let low = centers.iter().map(|c| c.1).fold(f32::MAX, f32::min);
    let high = centers.iter().map(|c| c.1).fold(f32::MIN, f32::max);
    assert!(
        high - low <= MAX_ERR_LOGICAL,
        "标题栏中心彼此不齐 @{scale}：{centers:?}"
    );
}

// 只遍历一次真实按钮树；用无障碍标签定位控件，文字墨迹仍从离屏帧独立测量。
fn actual_buttons(main: &MainWindow, region: Rect) -> BTreeMap<String, Vec<Rect>> {
    accessible_rects(main, region, i_slint_core::items::AccessibleRole::Button)
}

fn accessible_rects(
    main: &MainWindow,
    region: Rect,
    role: i_slint_core::items::AccessibleRole,
) -> BTreeMap<String, Vec<Rect>> {
    use i_slint_core::{
        accessibility::AccessibleStringProperty, items::ItemRc, window::WindowInner,
    };
    let mut stack = vec![ItemRc::new_root(
        WindowInner::from_pub(main.window()).component(),
    )];
    let mut matches: BTreeMap<String, Vec<Rect>> = BTreeMap::new();
    while let Some(item) = stack.pop() {
        let mut child = item.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            stack.push(next);
        }
        if item.accessible_role() != role || !item.is_visible() {
            continue;
        }
        let Some(label) = item.accessible_string_property(AccessibleStringProperty::Label) else {
            continue;
        };
        let size = item.geometry();
        let pos = item.map_to_window(size.origin);
        let r = Rect::new(pos.x, pos.y, pos.x + size.width(), pos.y + size.height());
        if size.width() > 0.0
            && size.height() > 0.0
            && (region.x0..region.x1).contains(&((r.x0 + r.x1) / 2.0))
            && (region.y0..region.y1).contains(&((r.y0 + r.y1) / 2.0))
        {
            matches.entry(label.to_string()).or_default().push(r);
        }
    }
    matches
}

fn unique_button(buttons: &BTreeMap<String, Vec<Rect>>, name: &str) -> Rect {
    let expected = app::i18n::translate(name, &[]);
    match buttons.get(&expected).map(Vec::as_slice) {
        Some([rect]) => *rect,
        _ => panic!("未找到唯一可见按钮 {expected}，实际：{buttons:?}"),
    }
}

fn check_ledger_toolbar_and_table(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let bg = to_rgb(theme.get_bg());
    let group_bg = if theme.get_dark() {
        bg
    } else {
        to_rgb(theme.get_surface())
    };
    let charge = to_rgb(theme.get_charge());
    let hairline = to_rgb(theme.get_hairline());

    hover_at(main.window(), 2.0, 2.0);
    let f = draw();

    // 定位概览上半区底边分隔线（y≈354）
    let lines = find_horizontal_hairlines(&f, scale, 40.0, 1040.0, 340.0, 380.0, hairline);
    assert!(!lines.is_empty(), "应定位到概览与表格工具行间的分隔线");
    let region = Rect::new(0.0, 345.0, WIN_W as f32, 400.0);
    let mut controls = Vec::new();
    let rendered = actual_buttons(main, region);
    for (name, selected) in [
        ("请求", false),
        ("模型", true),
        ("项目", false),
        ("会话", false),
        ("全部", true),
        ("未计价", false),
    ] {
        let r = unique_button(&rendered, name);
        // 按钮组在浅色用 surface、深色用 bg，本身与组外的工具行底色不同。
        let bounds = visible_content(
            &f,
            scale,
            name,
            "账本工具行",
            r,
            4.,
            if selected { charge } else { group_bg },
        );
        if name == "未计价" {
            assert_vcenter(name, "账本工具行", scale, r, bounds);
        }
        controls.push(r);
    }
    let group_y0 = controls[0].y0;
    let toolbar_y = group_y0 - (43.0 - theme.get_control_height()) * 0.5;
    // 取整的分隔线仅用来交叉确认所在工具行，不能反推包含小数的逻辑坐标。
    assert!(
        (lines[0] + theme.get_border_width() - toolbar_y).abs() <= 1.0,
        "工具行与上方分隔线位置不符"
    );
    // 表头（toolbar_y + 44，内容高 33，底边 1 px 分隔线）与首行（再下 34，内容高 33）
    let header_y0 = toolbar_y + 44.0;
    let header_box = Rect::new(0.0, header_y0, WIN_W as f32, header_y0 + 33.0);
    let row_y0 = header_y0 + 34.0;
    let row_box = Rect::new(0.0, row_y0, WIN_W as f32, row_y0 + 33.0);

    // 按真实表头/数据字段识别列，日期中的空格不会把一列拆成两列。
    // 以真实文字框核对列的左、中、右对齐，不把字形侧承当作列偏移。
    use i_slint_core::items::TextHorizontalAlignment::{Center, Left, Right};
    let texts = actual_text(main);
    let specs: [([&str; 2], [&str; 2], _); 9] = [
        (["日期", "DATE"], ["12-03 13:48", "12-03 13:48"], Left),
        (["模型", "MOD"], ["MODEL-A", "模型一"], Left),
        (["思考等级", "EFF"], ["xhigh", "xhigh"], Center),
        (["实际消耗", "COST"], ["$12.34", "$12.34"], Right),
        (["命中率", "HIT"], ["99.5%", "99.5%"], Right),
        (["新增输入", "IN"], ["1,535", "1,535"], Right),
        (["缓存输入", "CR"], ["5600", "5600"], Right),
        (["写入缓存", "CW"], ["300", "300"], Right),
        (["输出", "OUT"], ["420", "420"], Right),
    ];
    let mut baselines = Vec::new();
    for (index, (labels, values, alignment)) in specs.iter().enumerate() {
        let head = find_actual(&texts, header_box, labels);
        let data = find_actual(&texts, row_box, values);
        let edge = |item: &ActualText| {
            assert_eq!(
                item.align, *alignment,
                "账本列{index}文字对齐属性错误: {item:?}"
            );
            match alignment {
                Left => item.rect.x0,
                Center => (item.rect.x0 + item.rect.x1) / 2.0,
                Right => item.rect.x1,
                _ => unreachable!(),
            }
        };
        let delta = edge(head) - edge(data);
        assert!(
            delta.abs() <= MAX_ERR_LOGICAL,
            "账本列{index} scale={scale:.2}: 布局锚点差 {delta:+.2}px 超出 ±{MAX_ERR_LOGICAL}px，表头={head:?} 数据={data:?}"
        );
        if [1, 2, 4, 5].contains(&index) {
            baselines.push((data.value.as_str(), data.baseline(&theme)));
        }
        // 各自的真实行内容区域保持独立，不用实测文字框中心代替行中心。
        for (item, band, fill) in [
            (head, header_box, bg),
            (data, row_box, to_rgb(theme.get_row_bg())),
        ] {
            let r = Rect::new(item.rect.x0, band.y0, item.rect.x1, band.y1);
            visible_content(
                &f,
                scale,
                &format!("账本列{index} {}", item.value),
                "普通",
                r,
                0.0,
                fill,
            );
        }
    }
    for pair in baselines.windows(2) {
        let ((name_a, a), (name_b, b)) = (pair[0], pair[1]);
        assert!(
            (a - b).abs() < 0.01,
            "账本同一行 {name_a}/{name_b} 基线不同：{a}/{b} @{scale}"
        );
    }
}

fn check_request_drawer(main: &MainWindow, scale: f32, sample: &str) {
    let theme = Theme::get(main);
    let surface = to_rgb(theme.get_surface());
    let hairline = to_rgb(theme.get_hairline());
    let ledger = LedgerData::get(main);
    let session = SessionData::get(main);
    session.set_opened(false);
    ledger.set_selected_request_id(1);
    ledger.set_drawer_open(true);
    advance(400);
    let f = draw();

    // 抽屉左缘 = 16 + left_w + 8
    let left_w = (1053.0 - 16.0) * 2.0 / 3.0;
    let dx0 = 16.0 + left_w + 8.0 + 12.0;
    let dx1 = WIN_W as f32 - 12.0;
    // 抽屉标题栏底缘由独立于字形的 1 px 分隔线确定（高 36 px）
    let header_lines = find_horizontal_hairlines(&f, scale, dx0, dx1, 180.0, 200.0, hairline);
    assert!(
        !header_lines.is_empty(),
        "请求抽屉标题栏 [{sample}] scale={scale:.2} 应定位到底部 1 px 分隔线"
    );
    let header_box = Rect::new(dx0, header_lines[0] - 35.0, dx1, header_lines[0]);
    visible_content(&f, scale, "请求抽屉标题", sample, header_box, 2.0, surface);

    // 精确配对实际绘制的字段和值，各取完整字框；分段搜索会把某行截断再拼到下一行。
    let texts = actual_text(main);
    let detail = ledger.get_detail();
    let left = Rect::new(dx0, header_box.y1 + 1.0, dx0 + 102.0, 520.0);
    let right = Rect::new(left.x1, left.y0, dx1, left.y1);
    assert_eq!(theme.get_drawer_row_gap(), 6.0);
    let pairs = [
        ("客户端", detail.plugin_name),
        ("会话", detail.session_text),
        ("项目", detail.project_text),
        ("模型", detail.model_text),
        ("服务商", detail.provider_text),
    ];
    for (label, value) in &pairs {
        let translated = app::i18n::translate(label, &[]);
        let name = find_actual(&texts, left, &[&translated]);
        let same_row = Rect::new(right.x0, name.rect.y0 - 2.0, right.x1, name.rect.y1 + 2.0);
        let contents = find_actual(&texts, same_row, &[value.as_str()]);
        let region = |r: Rect| Rect::new(r.x0.max(dx0), r.y0, r.x1.min(dx1), r.y1);
        for text in [name, contents] {
            ink_bounds(&f, scale, region(text.rect), surface, INK_THRESHOLD)
                .unwrap_or_else(|| panic!("{label} 对应的文字没有绘制：{text:?}"));
        }
    }

    ledger.set_drawer_open(false);
    advance(300);
}

fn check_session_toolbar(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let surface = to_rgb(theme.get_surface());
    let charge_off = to_rgb(theme.get_charge_off());
    let session = SessionData::get(main);
    session.set_opened(true);
    session.set_filter(0);
    session.set_all_expanded(false);
    hover_at(main.window(), 2.0, 2.0);
    advance(500);
    let f = draw();

    let side = session.get_sidebar_width();
    let overlay_y = session.get_overlay_y();
    let tb_y0 =
        overlay_y + theme.get_control_height() + theme.get_space_16() + theme.get_border_width();
    let tb_box = Rect::new(
        side + theme.get_space_16(),
        tb_y0,
        WIN_W as f32 - theme.get_space_16(),
        tb_y0 + theme.get_control_height() + theme.get_space_8(),
    );
    let rendered = actual_buttons(main, tb_box);
    for (name, selected) in [
        ("全部", true),
        ("对话", false),
        ("改动", false),
        ("展开全部过程", false),
    ] {
        let r = unique_button(&rendered, name);
        let marker = visible_content(
            &f,
            scale,
            &format!("会话工具行-{name}"),
            if selected { "选中" } else { "普通" },
            r,
            1.0,
            if selected { charge_off } else { surface },
        );
        if name == "对话" {
            assert_vcenter(name, "会话工具行", scale, r, marker);
        }
    }
    // 宽屏出现的图标按钮也检查。原按顺序取四段墨迹不能区分它和“全部”选中底。
    if WIN_W as f32 - side >= theme.get_session_directory_min() {
        let r = unique_button(&rendered, "对话目录");
        visible_content(
            &f,
            scale,
            "会话工具行-对话目录",
            if session.get_directory_open() {
                "选中"
            } else {
                "普通"
            },
            r,
            4.0,
            if session.get_directory_open() {
                charge_off
            } else {
                surface
            },
        );
    }

    session.set_opened(false);
    advance(500);
}

/// 利用虚构行名找到真实项目，再检查鼠标穿过的连续悬停底色带；不会把别行的同色像素拼成一个框。
fn probe_hovered_row(
    main: &MainWindow,
    scale: f32,
    labels: &[&str],
    probe_x: f32,
    scan: std::ops::Range<f32>,
    fill: Rgb8Pixel,
) -> (Frame, Frame, Rect) {
    let mut located = None;
    for _ in 0..12 {
        hover_at(main.window(), 2.0, 2.0);
        advance(200);
        let normal = draw();
        if let Some(y) = actual_text(main)
            .into_iter()
            .filter(|t| {
                labels.contains(&t.value.as_str())
                    && (137.0..430.0).contains(&t.rect.x0)
                    && t.rect.y0 >= 78.0
                    && t.rect.y1 < WIN_H as f32 - 12.0
            })
            .map(|t| (t.rect.y0 + t.rect.y1) * 0.5)
            .min_by(f32::total_cmp)
        {
            // 读取文字几何不改变界面，保留定位成功这一帧作为悬停前的对照。
            located = Some((y, normal));
            break;
        }
        main.window()
            .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(600.0, 350.0),
                delta_x: 0.0,
                delta_y: -180.0,
            });
        advance(450);
    }
    let (y, normal) = located.unwrap_or_else(|| panic!("设置列表未定位到可见行 {labels:?}"));
    hover_at(main.window(), probe_x, y);
    advance(200);
    let hovered = draw();
    let (lo, top, hi, end) = phys_range(
        &hovered,
        scale,
        Rect::new(scan.start, y - 50.0, scan.end, y + 50.0),
    );
    let row = (y * scale).floor() as usize;
    let painted = |py| {
        (lo..hi)
            .filter(|&px| {
                let pixel = hovered.at(px, py);
                px_diff(pixel, fill) <= 4 && px_diff(normal.at(px, py), pixel) > 4
            })
            .count()
            * 2
            > hi - lo
    };
    assert!(
        painted(row),
        "实际行 {labels:?} 的中心 {y:.2} 悬停未改变底色"
    );
    let mut t = row;
    let mut b = row + 1;
    while t > top && painted(t - 1) {
        t -= 1;
    }
    while b < end && painted(b) {
        b += 1;
    }
    let h = Theme::get(main).get_row_height_list();
    assert!(
        ((b - t) as f32 / scale - h).abs() <= 1.0,
        "{labels:?} 实际悬停底高度不符：{t}..{b}，scale={scale}"
    );
    let across = Rect::new(
        137.0,
        (row as f32) / scale,
        1069.0,
        (row + 1) as f32 / scale,
    );
    let width = color_bounds(&hovered, scale, across, fill, 4).expect("实际行应呈悬停底色");
    (
        normal,
        hovered,
        Rect::new(
            width.left_logical(scale),
            t as f32 / scale,
            width.right_logical(scale),
            b as f32 / scale,
        ),
    )
}

fn check_settings_pages(main: &MainWindow, scale: f32, sample: &str) {
    let theme = Theme::get(main);
    let bg = to_rgb(theme.get_bg());
    let surface = to_rgb(theme.get_surface());
    let charge_off = to_rgb(theme.get_charge_off());
    // 目录底色与内容区相同：浅色 surface、深色 bg；悬停色随底色取值。
    let nav_bg = if theme.get_dark() { bg } else { surface };
    let hover = to_rgb(if theme.get_dark() {
        theme.get_hover_fill()
    } else {
        theme.get_hover_surface()
    });

    main.set_settings_open(true);
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
    let f = draw();
    // 目录末项下方的空白处
    let blank = (60. * scale) as usize;
    let blank_y = (600. * scale) as usize;
    assert!(
        px_diff(f.at(blank, blank_y), nav_bg) <= 2,
        "设置目录底色 @{scale}：{:?}，应为 {nav_bg:?}",
        f.at(blank, blank_y)
    );

    // 设置导航项：x=8..112，起始 y=88，每项高 28，间距 4
    let nav_names = ["常规", "插件", "账户", "配置", "数据", "关于"];
    for (i, name) in nav_names.iter().enumerate() {
        let y0 = 88.0 + i as f32 * 32.0;
        let r = Rect::new(8.0, y0, 112.0, y0 + 28.0);
        let is_sel = i == 0;
        let marker = visible_content(
            &f,
            scale,
            &format!("设置导航-{name}"),
            if is_sel { "选中" } else { "普通" },
            r,
            1.0,
            if is_sel { charge_off } else { nav_bg },
        );
        if *name == "账户" {
            assert_vcenter(name, "设置导航", scale, r, marker);
        }
    }
    // 悬停导航项 2（账户）
    let nav2 = Rect::new(8.0, 88.0 + 2.0 * 32.0, 112.0, 88.0 + 2.0 * 32.0 + 28.0);
    hover_at(main.window(), 40.0, nav2.y0 + 14.0);
    let f_nav_hover = draw();
    visible_content(
        &f_nav_hover,
        scale,
        "设置导航-账户",
        "悬停",
        nav2,
        1.0,
        hover,
    );
    hover_at(main.window(), 2.0, 2.0);

    // 常驻时浅色行为 surface、深色行透明露出 bg；悬停时整行为 row_hover。
    let row_hover = to_rgb(theme.get_row_hover());
    let normal_row_bg = if theme.get_dark() { bg } else { surface };
    let position = LogicalPosition::new(60., 134.);
    let button = slint::platform::PointerEventButton::Left;
    main.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    main.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    hover_at(main.window(), 2., 2.);
    let (plugin_normal, f_plg_hover, plugin_row_box) = probe_hovered_row(
        main,
        scale,
        &["EXA", "示例插件"],
        600.0,
        500.0..700.0,
        row_hover,
    );
    visible_content(
        &plugin_normal,
        scale,
        "设置插件行",
        &format!("普通-{sample}"),
        plugin_row_box,
        2.0,
        normal_row_bg,
    );
    visible_content(
        &f_plg_hover,
        scale,
        "设置插件行",
        &format!("悬停-{sample}"),
        plugin_row_box,
        2.0,
        row_hover,
    );

    // 滚动到账户分段并独立定位账户行悬停底矩形
    let accounts = AccountsData::get(main);
    accounts.set_reveal_seq(accounts.get_reveal_seq() + 1);
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
    let (f_acc, f_acc_hover, acc_box) = probe_hovered_row(
        main,
        scale,
        &["ACC1", "账户一"],
        480.0,
        400.0..560.0,
        row_hover,
    );
    visible_content(
        &f_acc,
        scale,
        "设置账户行",
        &format!("普通-{sample}"),
        acc_box,
        2.0,
        normal_row_bg,
    );
    visible_content(
        &f_acc_hover,
        scale,
        "设置账户行",
        &format!("悬停-{sample}"),
        acc_box,
        2.0,
        row_hover,
    );

    main.set_settings_open(false);
    advance(300);
}

fn check_update_card_buttons(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let surface = to_rgb(theme.get_surface());
    let charge = to_rgb(theme.get_charge());

    main.set_update_card_mode(true);
    main.set_update_card_visible(true);
    main.set_update_new_version("0.2.0".into());
    main.set_update_bytes_text("12.3 MB / 24.6 MB".into());
    main.set_update_progress(0.5);

    // 失败态：右下“关闭”（普通）与“重试”（主按钮）
    main.set_update_stage(4);
    main.set_update_error_message("ERROR 500".into());
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
    let f = draw();

    let region = Rect::new(400.0, 380.0, 745.0, 440.0);
    let controls = actual_buttons(main, region);
    let retry_rect = unique_button(&controls, "重试");
    let close_rect = unique_button(&controls, "关闭");
    assert!(
        (close_rect.y0 - retry_rect.y0).abs() <= MAX_ERR_LOGICAL
            && (close_rect.y1 - retry_rect.y1).abs() <= MAX_ERR_LOGICAL
    );
    // 锁定真正按钮边界并独立确认主按钮底，文字只在圆角与边线以内测量。
    let retry_fill = color_bounds(&f, scale, retry_rect, charge, 4).expect("重试主按钮应有底色");
    assert!(
        (retry_fill.center_y_logical(scale) - (retry_rect.y0 + retry_rect.y1) * 0.5).abs()
            <= MAX_ERR_LOGICAL
    );
    visible_content(
        &f,
        scale,
        "更新卡片-重试",
        "主按钮",
        retry_rect,
        4.0,
        charge,
    );
    let marker = visible_content(&f, scale, "更新卡片-关闭", "普通", close_rect, 4.0, surface);
    assert_vcenter("关闭", "普通", scale, close_rect, marker);
    hover_at(
        main.window(),
        (close_rect.x0 + close_rect.x1) * 0.5,
        (close_rect.y0 + close_rect.y1) * 0.5,
    );
    let f_hover = draw();
    visible_content(
        &f_hover,
        scale,
        "更新卡片-关闭",
        "悬停",
        close_rect,
        4.0,
        to_rgb(theme.get_hover_surface()),
    );

    main.set_update_card_mode(false);
    main.set_update_card_visible(false);
    main.set_update_stage(0);
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
}

fn check_tray_menu(mode: tray_menu_ui::ThemeMode) {
    let menu = tray_menu_ui::TrayMenuWindow::new().expect("创建 TrayMenuWindow 失败");
    let theme = menu.global::<tray_menu_ui::Theme>();
    theme.set_mode(mode);
    theme.set_reduce_motion(true);
    let surface = to_rgb(theme.get_surface());
    let hover = to_rgb(theme.get_hover_surface());

    for &scale in SCALES {
        set_window_size(menu.window(), scale, 160, 80);
        menu.set_preview_open_hover(false);
        menu.set_preview_quit_hover(false);
        advance(200);
        let f = draw();
        let marker = visible_content(
            &f,
            scale,
            "托盘菜单-打开主界面",
            "普通",
            Rect::new(0.0, 0.0, 160.0, 40.0),
            2.0,
            surface,
        );
        assert_vcenter(
            "打开主界面",
            "普通",
            scale,
            Rect::new(0., 0., 160., 40.),
            marker,
        );
        visible_content(
            &f,
            scale,
            "托盘菜单-退出",
            "普通",
            Rect::new(0., 40., 160., 80.),
            2.,
            surface,
        );
        menu.set_preview_open_hover(true);
        advance(200);
        let f_hover = draw();
        let marker = visible_content(
            &f_hover,
            scale,
            "托盘菜单-打开主界面",
            "悬停",
            Rect::new(0.0, 0.0, 160.0, 40.0),
            2.0,
            hover,
        );
        assert_vcenter(
            "打开主界面",
            "悬停",
            scale,
            Rect::new(0., 0., 160., 40.),
            marker,
        );
    }
}

// “全部”布局与可见强调条的右缘均应对齐当前语言的“定价”按钮右缘。
fn check_all_button_price_alignment(has_chinese: bool) {
    for (language, chinese) in [("中文", true), ("ASCII", false)] {
        if chinese && !has_chinese {
            eprintln!("未绘出简体字：省去中文样本，仍检验 ASCII 实际按钮边缘");
            continue;
        }
        if chinese {
            app::i18n::apply(None);
        } else {
            apply_labels(true, false);
        }
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let main = MainWindow::new().expect("创建客户端宽度实测窗口");
            let theme = Theme::get(&main);
            theme.set_mode(mode);
            theme.set_reduce_motion(true);
            seed_main_data(&main, !chinese);
            let clients = ClientBarData::get(&main);
            clients.set_items(ModelRc::from(Rc::new(VecModel::from(vec![
                ClientItem {
                    plugin_id: "".into(),
                    name: if chinese { "全部" } else { "ALL" }.into(),
                    badge: "".into(),
                    color_idx: 0,
                    cost: "$128".into(),
                },
                ClientItem {
                    plugin_id: "ex-a".into(),
                    name: "EXA".into(),
                    badge: "EA".into(),
                    color_idx: 0,
                    cost: "$84".into(),
                },
                ClientItem {
                    plugin_id: "ex-b".into(),
                    name: "EXB".into(),
                    badge: "EB".into(),
                    color_idx: 1,
                    cost: "$44".into(),
                },
            ]))));
            assert_eq!(clients.get_button_width(), 79.);

            for &scale in &[1., 1.25, 1.5, 1.75, 2.] {
                set_window_size(main.window(), scale, WIN_W, WIN_H);
                hover_at(main.window(), 2., 2.);
                advance(550);
                let frame = draw();
                let top = theme.get_titlebar_height();
                let bottom = top + theme.get_client_bar_height();
                let buttons = actual_buttons(&main, Rect::new(0., top, WIN_W as f32, bottom));
                let all = unique_button(&buttons, if chinese { "全部 $128" } else { "ALL $128" });
                let plugin = unique_button(&buttons, "EXA $84");
                if chinese {
                    let nav = actual_buttons(&main, Rect::new(0., 0., 360., top));
                    let price = unique_button(&nav, "定价");
                    assert!(
                        ((price.x1 - all.x1) * scale).abs() <= 1.,
                        "中文定价按钮右缘 {} 应与全部按钮右缘 {} 齐平",
                        price.x1,
                        all.x1
                    );
                }
                assert_eq!(
                    (all.x0, all.x1, plugin.x0, plugin.x1),
                    (0., 153., 153., 232.),
                    "{language} {mode:?} @{scale} 全部宽 153，首个软件按钮紧随其后且宽 79"
                );
                let texts = actual_text(&main);
                let all_text = find_actual(&texts, all, &[if chinese { "全部" } else { "ALL" }]);
                let all_center =
                    all_text.baseline(&theme) - theme.get_cap_ui_em() * all_text.size / 2.;
                let all_amount = find_actual(&texts, all, &["$128"]);
                let baseline = all_amount.baseline(&theme);
                for (label, amount, color) in [
                    ("EXA $84", "$84", theme.get_cat_1()),
                    ("EXB $44", "$44", theme.get_cat_2()),
                ] {
                    let button = unique_button(&buttons, label);
                    let icon = color_bounds(&frame, scale, button, to_rgb(color), 0)
                        .expect("离屏图标画布应可见");
                    let icon_center = icon.center_y_logical(scale);
                    let icon_top = icon.top_logical(scale);
                    let amount_baseline = find_actual(&texts, button, &[amount]).baseline(&theme);
                    let upper_pad = icon_top - top;
                    let lower_pad = bottom - amount_baseline;
                    assert!(
                        (amount_baseline - baseline).abs() < 0.01,
                        "{label} 与全部金额不同基线：{amount_baseline}/{baseline}"
                    );
                    assert!(
                        (all_center - icon_center).abs() <= 1.,
                        "全部文字中心 {all_center} 与 {label} 图标中心 {icon_center} 不齐"
                    );
                    assert!(
                        (upper_pad - lower_pad).abs() <= 1.,
                        "{label} 上下留白：{upper_pad}/{lower_pad}"
                    );
                }
                let stripe = color_bounds(
                    &frame,
                    scale,
                    Rect::new(
                        0.,
                        bottom - theme.get_selected_bar_width(),
                        plugin.x1,
                        bottom,
                    ),
                    to_rgb(theme.get_charge()),
                    8,
                )
                .expect("选中全部的底部强调条须真实绘出");
                assert!(
                    (stripe.right_logical(scale) - all.x1).abs() <= 0.5,
                    "{language} {mode:?} @{scale} 强调条右缘应对齐全部按钮右缘：{stripe:?}"
                );
            }
        }
    }
}

/// 只读真实 Image 项的布局矩形，不使用图片的透明边距或着色像素来求中心。
fn image_rects(main: &MainWindow, image: &slint::Image) -> Vec<Rect> {
    use i_slint_core::{
        items::{ClippedImage, ImageItem, ItemRc},
        window::WindowInner,
    };
    let mut result = Vec::new();
    let mut stack = vec![ItemRc::new_root(
        WindowInner::from_pub(main.window()).component(),
    )];
    while let Some(item) = stack.pop() {
        let mut child = item.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            stack.push(next);
        }
        if !item.is_visible() {
            continue;
        }
        let source = if let Some(img) = item.downcast::<ImageItem>() {
            img.as_pin_ref().source()
        } else if let Some(img) = item.downcast::<ClippedImage>() {
            img.as_pin_ref().source()
        } else {
            continue;
        };
        if &source == image {
            let g = item.geometry();
            let pos = item.map_to_window(g.origin);
            result.push(Rect::new(
                pos.x,
                pos.y,
                pos.x + g.width(),
                pos.y + g.height(),
            ));
        }
    }
    result
}

fn check_model_icon_row_center() {
    const TEST_SCALES: &[f32] = &[1.0, 1.25, 1.5, 1.75, 2.0];
    const NAME: &str = "gpt-6.3";
    const ICON_ID: &str = "model-ink-alignment";
    const ICON_COLOR: Rgb8Pixel = Rgb8Pixel {
        r: 23,
        g: 191,
        b: 237,
    };
    use i_slint_core::items::AccessibleRole;
    apply_labels(true, false);

    // 对称的透明 PNG 等价像素图经真实图标接口与 LetterMark 绘制。
    // 同尺寸透明图保持相同占位；切换位图时整行除实际图标区域外应不变。
    let transparent = SharedPixelBuffer::<slint::Rgba8Pixel>::new(16, 16);
    let mut opaque = transparent.clone();
    for y in 2..14 {
        for x in 2..14 {
            opaque.make_mut_slice()[y * 16 + x] =
                slint::Rgba8Pixel::new(ICON_COLOR.r, ICON_COLOR.g, ICON_COLOR.b, 255);
        }
    }
    let transparent = slint::Image::from_rgba8(transparent);
    let opaque = slint::Image::from_rgba8(opaque);
    let fixture = |name: &str, row_kind: i32, metadata_id: i32, expanded: bool| LedgerRequestItem {
        row_kind,
        group_key: "model:ink".into(),
        row_id: metadata_id,
        expanded,
        date_text: if metadata_id == 2 {
            "12-03 13:49"
        } else {
            "12-03 13:48"
        }
        .into(),
        name_text: name.into(),
        model_plugin_id: ICON_ID.into(),
        model_plugin_badge: "EX".into(),
        model_plugins: "EXAMPLE".into(),
        effort_text: "HI".into(),
        cost_text: if metadata_id == 2 { "$56.78" } else { "$12.34" }.into(),
        hit_rate_text: "82.0%".into(),
        input_text: "1200".into(),
        cache_read_text: "5600".into(),
        cache_write_text: "300".into(),
        output_text: "420".into(),
        speed_text: "120".into(),
        speed_unit: "T/S".into(),
        ..Default::default()
    };

    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        let main = MainWindow::new().expect("创建模型图标实测主窗口");
        let theme = Theme::get(&main);
        theme.set_mode(mode);
        theme.set_reduce_motion(true);
        seed_main_data(&main, true);
        let ledger = LedgerData::get(&main);
        let icons = PluginIcons::get(&main);
        let painted = Rc::new(Cell::new(false));
        icons.on_icon({
            let visible = painted.clone();
            let shown = opaque.clone();
            let hidden = transparent.clone();
            move |id| {
                if id == ICON_ID {
                    if visible.get() {
                        shown.clone()
                    } else {
                        hidden.clone()
                    }
                } else {
                    slint::Image::default()
                }
            }
        });
        let show_icon = |visible| {
            painted.set(visible);
            icons.set_revision(icons.get_revision().wrapping_add(1));
            advance(350);
            draw()
        };
        for &scale in TEST_SCALES {
            set_window_size(main.window(), scale, WIN_W, WIN_H);
            hover_at(main.window(), 2., 2.);
            for (dimension, title, sample, rows, sub_rows) in [
                (
                    LedgerDimension::Request,
                    "请求",
                    NAME,
                    vec![fixture(NAME, 1, 1, false)],
                    vec![false],
                ),
                (
                    LedgerDimension::Model,
                    "模型",
                    NAME,
                    vec![fixture(NAME, 0, -1, true), fixture(NAME, 1, 2, false)],
                    vec![false, true],
                ),
                (
                    LedgerDimension::Project,
                    "项目汇总",
                    "PROJECT",
                    vec![fixture("PROJECT", 0, -1, true), fixture(NAME, 1, 2, false)],
                    vec![false, true],
                ),
                (
                    LedgerDimension::Session,
                    "会话汇总",
                    "SESSION",
                    vec![fixture("SESSION", 0, -1, true), fixture(NAME, 1, 2, false)],
                    vec![false, true],
                ),
            ] {
                ledger.set_dimension(dimension);
                ledger.set_requests(ModelRc::from(Rc::new(VecModel::from(rows))));
                ledger.set_reset_scroll_seq(ledger.get_reset_scroll_seq() + 1);
                let base = show_icon(false);
                let before = actual_text(&main);
                let frame = show_icon(true);
                let after = actual_text(&main);
                let images = image_rects(&main, &opaque);
                let mut rows: Vec<Rect> = accessible_rects(
                    &main,
                    Rect::new(0., 345., WIN_W as f32, WIN_H as f32),
                    AccessibleRole::ListItem,
                )
                .into_iter()
                .filter(|(label, _)| label.contains(sample) || label.contains(NAME))
                .flat_map(|(_, boxes)| boxes)
                .collect();
                rows.sort_by(|a, b| a.y0.total_cmp(&b.y0));
                assert_eq!(
                    rows.len(),
                    sub_rows.len(),
                    "{title} {mode:?} @{scale} 模型测试行数量错误"
                );
                for (row, sub_row) in rows.into_iter().zip(sub_rows) {
                    let state = if sub_row { "展开明细" } else { "普通行" };
                    let sample = if sub_row { NAME } else { sample };
                    let old_name = find_actual(&before, row, &[sample]);
                    let name = find_actual(&after, row, &[sample]);
                    assert_eq!(
                        (
                            old_name.rect.x0,
                            old_name.rect.y0,
                            old_name.rect.x1,
                            old_name.rect.y1
                        ),
                        (name.rect.x0, name.rect.y0, name.rect.x1, name.rect.y1),
                        "{title} {state} @{scale} 图标不得改变模型文字框"
                    );
                    let content =
                        Rect::new(row.x0, row.y0, row.x1, row.y1 - theme.get_border_width());
                    let icon = frame_diff_bounds(&frame, &base, scale, content)
                        .unwrap_or_else(|| panic!("{title} {state} @{scale} 未检测到真实图标变化"));
                    let lane_left = name.rect.x0 - theme.get_font_size_sm() - 2. - 6.;
                    assert!(
                        icon.left_logical(scale) >= lane_left - 1. / scale
                            && icon.right_logical(scale) <= name.rect.x0,
                        "{title} {state} @{scale} 图标切换影响了模型名称或其他列：{icon:?}"
                    );
                    assert!(
                        color_bounds(&frame, scale, content, ICON_COLOR, 8).is_some(),
                        "{title} {state} @{scale} 没有绘制测试插件的真实彩色图标"
                    );
                    let mut matches = images.iter().filter(|r| {
                        let cy = (r.y0 + r.y1) / 2.;
                        (content.y0..content.y1).contains(&cy)
                            && r.x0 >= lane_left - 1.
                            && r.x0 < name.rect.x0
                    });
                    let image_rect = matches.next().expect("模型名左侧应有插件图标");
                    assert!(matches.next().is_none(), "同行模型名左侧应只有一个插件图标");
                    let icon_center = (image_rect.y0 + image_rect.y1) / 2.;
                    let expected = (content.y0 + content.y1) / 2.;
                    let delta = (icon_center - expected) * scale;
                    eprintln!(
                        "图标 {title} {state} {mode:?} @{scale}: 中心={icon_center:.3}, 行中心={expected:.3}, 偏差={delta:+.3}物理px"
                    );
                    if delta.abs() > 1. {
                        POSITION_FAULTS.with_borrow_mut(|faults| faults.push(format!(
                            "模型图标 {title} {state} {mode:?} @{scale} 图标几何中心偏差 {delta:+.3}物理px"
                        )));
                    }
                }
            }
        }
    }
}

// Change one existing model slot, as the production row-update wave does. Sampling the
// moving label and the rendered icon catches a disappearing Image underneath a still-animated gap.
fn check_model_filter_icon_motion() {
    use slint::Model as _;

    let main = MainWindow::new().expect("模型图标切换探针");
    app::bridge::main_window::ledger::bind_row_icon_motion(&main);
    let theme = Theme::get(&main);
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    seed_main_data(&main, true);
    set_window_size(main.window(), 1., WIN_W, WIN_H);

    let solid = |r, g, b| {
        let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(4, 4);
        pixels.make_mut_slice().fill(Rgb8Pixel { r, g, b });
        slint::Image::from_rgb8(pixels)
    };
    let (a, b) = (solid(23, 191, 237), solid(201, 22, 111));
    PluginIcons::get(&main).on_icon({
        let (a, b) = (a.clone(), b.clone());
        move |id| match id.as_str() {
            "filter-a" => a.clone(),
            "filter-b" => b.clone(),
            _ => slint::Image::default(),
        }
    });
    let item = |key: &str, id: &str, single: bool| LedgerRequestItem {
        name_text: "motion-model-123".into(),
        group_key: key.into(),
        icon_replacement: true,
        model_plugin_id: id.into(),
        suppress_model_icon: single,
        ..Default::default()
    };
    let rows = Rc::new(VecModel::from(vec![item("m", "filter-a", false)]));
    LedgerData::get(&main).set_requests(ModelRc::from(Rc::clone(&rows)));
    let name_x = || {
        let region = Rect::new(0., 345., WIN_W as f32, WIN_H as f32);
        find_actual(&actual_text(&main), region, &["motion-model-123"])
            .rect
            .x0
    };
    advance(350);
    let full = draw();
    let all_x = name_x();
    let icon = image_rects(&main, &a)[0];
    let sample = |frame: &Frame| {
        frame.at(
            (icon.x0 + 2.).round() as usize,
            ((icon.y0 + icon.y1) / 2.).round() as usize,
        )
    };
    // 有意让关闭减少动画与筛选变更同帧发生，动画仍应从已显示的“全部”端点开始。
    theme.set_reduce_motion(false);
    rows.set_row_data(0, item("m", "filter-b", true));
    let _ = draw();
    let half = theme.get_motion_reorder() as u64 / 2;
    advance(half);
    let mid_frame = draw();
    let mid = name_x();
    let slot = theme.get_font_size_sm() + 2. + 6.;
    assert!(
        all_x - slot < mid && mid < all_x,
        "图标应处于过渡中段: 全部={all_x}, 单插件={}, 中段={mid}, 半程={half}ms",
        all_x - slot
    );
    assert!(!image_rects(&main, &a).is_empty(), "旧首要插件应正在淡出");
    assert!(image_rects(&main, &b).is_empty(), "不能先闪现单插件的徽标");
    let background = mid_frame.at(
        (icon.x0 + 2.).round() as usize,
        (icon.y0 - 2.).round() as usize,
    );
    let mid_pixel = sample(&mid_frame);
    assert_ne!(mid_pixel, sample(&full), "退场应包含透明度变化");
    assert_ne!(mid_pixel, background, "不能瞬隐图标后只移动空占位");

    rows.set_row_data(0, item("m", "filter-a", false));
    let _ = draw();
    assert!((name_x() - mid).abs() < 1., "中途反向不能跳到两端");
    advance(half);
    let _ = draw();
    assert!(name_x() > mid && name_x() < all_x);
    theme.set_reduce_motion(true);
    rows.set_row_data(0, item("m", "filter-b", true));
    let _ = draw();
    assert!((name_x() - (all_x - slot)).abs() < 0.1);
    assert!(image_rects(&main, &a).is_empty() && image_rects(&main, &b).is_empty());
    rows.set_row_data(0, item("m", "filter-a", false));
    let _ = draw();
    assert!((name_x() - all_x).abs() < 0.1);

    // 同一槽的普通数据同步（分页、重新排序）不是切换波次。
    theme.set_reduce_motion(false);
    let mut reused = item("another-model", "filter-b", true);
    reused.icon_replacement = false;
    rows.set_row_data(0, reused);
    let _ = draw();
    advance(half);
    let _ = draw();
    assert!(image_rects(&main, &a).is_empty() && image_rects(&main, &b).is_empty());

    // 全套有向维度对；夹具每次都更换业务键。显示规则只看行数据。
    use LedgerDimension::{Model as ByModel, Project, Request, Session};
    let dims = [Request, ByModel, Project, Session];
    let fixture = |dim: LedgerDimension, id: &str, wave: bool| LedgerRequestItem {
        layout_dimension: dim,
        layout_locked: true,
        row_kind: i32::from(dim == Request),
        icon_replacement: wave,
        ..item(&format!("{dim:?}:key"), id, false)
    };
    for from in dims {
        for to in dims.into_iter().filter(|&dim| dim != from) {
            let old = if from == Project { "" } else { "filter-a" };
            let new = if to == Project { "" } else { "filter-b" };
            rows.set_row_data(0, fixture(from, old, false));
            let start = draw();
            let x0 = name_x();
            rows.set_row_data(0, fixture(to, new, true));
            let first = draw();
            assert!((name_x() - x0).abs() < 0.1, "{from:?} → {to:?} 起点");
            advance(half);
            let middle = draw();
            let xm = name_x();
            advance(half);
            let end = draw();
            let x1 = name_x();
            if old.is_empty() || new.is_empty() {
                assert!(x0.min(x1) < xm && xm < x0.max(x1), "{from:?} → {to:?}");
                assert!(((x1 - x0).abs() - slot).abs() < 0.1);
            } else {
                assert!((xm - x0).abs() < 0.1 && (x1 - x0).abs() < 0.1);
            }
            assert_eq!(sample(&first), sample(&start), "{from:?} → {to:?} 首帧");
            assert_ne!(sample(&middle), sample(&start), "{from:?} → {to:?} 旧端");
            assert_ne!(sample(&middle), sample(&end), "{from:?} → {to:?} 新端");
        }
    }

    // 同一槽换插件中途改为单插件，再反向：接住刚显示的混合像素和占位。
    rows.set_row_data(0, fixture(ByModel, "filter-a", false));
    draw();
    rows.set_row_data(0, fixture(Session, "filter-b", true));
    draw();
    advance(half);
    let blend = sample(&draw());
    assert!(!image_rects(&main, &a).is_empty() && !image_rects(&main, &b).is_empty());
    rows.set_row_data(0, item("s", "filter-b", true));
    assert_eq!(sample(&draw()), blend);
    advance(half);
    let halfway = name_x();
    let before = sample(&draw());
    rows.set_row_data(0, fixture(Request, "filter-a", true));
    assert_eq!(sample(&draw()), before);
    assert!((name_x() - halfway).abs() < 0.1);
    advance(half * 2);
    draw();
    assert!((name_x() - all_x).abs() < 0.1);

    // 让真实 ListView 从正在退场的首行滚到异色的屏外行；复用行立即到位。
    for n in 1..80 {
        let mut row = fixture(ByModel, "filter-b", true);
        row.group_key = format!("scroll-{n}").into();
        rows.push(row);
    }
    rows.set_row_data(0, fixture(Project, "", true));
    draw();
    advance(half);
    main.window()
        .dispatch_event(slint::platform::WindowEvent::PointerScrolled {
            position: LogicalPosition::new(icon.x0 + 5., icon.y0 + 5.),
            delta_x: 0.,
            delta_y: -4000.,
        });
    advance(64);
    draw();
    assert!(LedgerData::get(&main).get_list_offset() > 0.);
    assert!(image_rects(&main, &a).is_empty() && !image_rects(&main, &b).is_empty());
}

#[test]
fn ui_positions_all_surfaces() {
    install_platform();
    let has_chinese = glyphs::has_simplified_glyphs();
    check_all_button_price_alignment(has_chinese);
    check_model_icon_row_center();
    check_model_filter_icon_motion();
    POSITION_FAULTS.with_borrow_mut(|faults| {
        assert!(faults.is_empty(), "{}", faults.join("\n"));
    });
    let mut faults = Vec::new();

    for (sample, use_ascii) in [("国", false), ("H", true)] {
        if !use_ascii && !has_chinese {
            continue;
        }
        apply_labels(use_ascii, true);
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let main = MainWindow::new().expect("创建 MainWindow 失败");
            let theme = Theme::get(&main);
            theme.set_mode(mode);
            theme.set_reduce_motion(true);
            seed_main_data(&main, use_ascii);

            for &scale in SCALES {
                set_window_size(main.window(), scale, WIN_W, WIN_H);
                advance(200);
                // 分组独立汇报失败；一处几何问题不遮住后续页面或另外三种缩放的证据。
                macro_rules! check {
                    ($work:expr) => {
                        if let Err(reason) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| $work))
                        {
                            let message = reason
                                .downcast_ref::<String>()
                                .map(String::as_str)
                                .or_else(|| reason.downcast_ref::<&str>().copied())
                                .unwrap_or("未知错误");
                            faults.push(format!(
                                "{sample} {mode:?} {scale}× {}: {message}",
                                stringify!($work)
                            ));
                            main.set_settings_open(false);
                            main.set_update_card_mode(false);
                            SessionData::get(&main).set_opened(false);
                            LedgerData::get(&main).set_drawer_open(false);
                            ClientBarData::get(&main).set_selected_plugin_id("".into());
                            hover_at(main.window(), 2.0, 2.0);
                            advance(550);
                        }
                    };
                }
                check!(check_titlebar_and_nav(&main, scale));
                check!(check_client_bar(&main, scale));
                check!(check_range_row_and_peak_toggle(&main, scale));
                check!(check_readouts(&main, scale));
                check!(check_quota_block(&main, scale, sample));
                check!(check_ledger_toolbar_and_table(&main, scale));
                check!(check_request_drawer(&main, scale, sample));
                check!(check_session_toolbar(&main, scale));
                check!(check_settings_pages(&main, scale, sample));
                check!(check_update_card_buttons(&main, scale));
            }
            drop(main);

            let tray_mode = match mode {
                ThemeMode::Light => tray_menu_ui::ThemeMode::Light,
                ThemeMode::Dark => tray_menu_ui::ThemeMode::Dark,
                ThemeMode::Auto => tray_menu_ui::ThemeMode::Auto,
            };
            if let Err(reason) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                check_tray_menu(tray_mode);
            })) {
                let reason = reason
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| reason.downcast_ref::<&str>().copied())
                    .unwrap_or("托盘测量失败");
                faults.push(format!("{sample} {mode:?} 托盘: {reason}"));
            }
        }
    }

    app::i18n::apply(None);
    POSITION_FAULTS.with_borrow_mut(|ink| faults.append(ink));
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}
