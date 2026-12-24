//! 全界面元素可见像素位置与对齐测量测试（dev-ui.md U144）。
//!
//! 用虚构数据离屏渲染真实 `MainWindow` 与 `TrayMenuWindow`，在 1.0、1.25、1.5、2.0
//! 四种缩放下按主题颜色定位容器并测量可见墨迹边界，断言：
//! - 单行文字与图标在所在按钮、行、单元格（有 1 px 分隔线时按分隔线以外区域）内
//!   垂直中心偏差 ≤ 0.5 逻辑 px；
//! - 标题栏名称与版本整体相对窗口水平与垂直居中，偏差 ≤ 0.5 逻辑 px；
//! - 客户端按钮的图标与金额整体在按钮内水平与垂直居中，偏差 ≤ 0.5 逻辑 px；
//! - 账本表头与首行各列对齐边（左缘/中心/右缘）差 ≤ 0.5 逻辑 px。
//!
//! 真实页面先按内置中文渲染（覆盖中文与数字），再注入英文大写与数字样本，
//! 不静默跳过中文，也不用 ASCII 冒充中文。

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
    MainView, MainWindow, OverviewData, PluginGroup, PluginOrigin, PluginRow, PluginsData,
    QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView, RangeBar, RangePreset,
    SessionData, SessionModelRow, SessionRow, SessionTurn, Theme, ThemeMode,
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

    fn bottom_logical(self, scale: f32) -> f32 {
        (self.y1 + 1) as f32 / scale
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

/// 检查包围盒垂直中心是否在容器中心 ±MAX_ERR_LOGICAL 内。
fn check_vcenter(
    element: &str,
    state: &str,
    scale: f32,
    box_rect: Rect,
    bounds: Bounds,
) -> Result<(), String> {
    let expected = (box_rect.y0 + box_rect.y1) / 2.0;
    let center = bounds.center_y_logical(scale);
    let err = center - expected;
    if err.abs() <= MAX_ERR_LOGICAL {
        return Ok(());
    }
    let top_pad = bounds.top_logical(scale) - box_rect.y0;
    let bottom_pad = box_rect.y1 - bounds.bottom_logical(scale);
    Err(format!(
        "{element} [{state}] scale={scale:.2}: 垂直中心偏差 {err:+.2}px 超出 ±{MAX_ERR_LOGICAL}px \
         (center={center:.2}, expected={expected:.2}, 上留白={top_pad:.2}px, 下留白={bottom_pad:.2}px, \
         box={:.2}..{:.2})",
        box_rect.y0, box_rect.y1,
    ))
}

fn assert_vcenter(element: &str, state: &str, scale: f32, box_rect: Rect, bounds: Bounds) {
    if let Err(msg) = check_vcenter(element, state, scale, box_rect, bounds) {
        panic!("{msg}");
    }
}

fn assert_hcenter(element: &str, state: &str, scale: f32, box_rect: Rect, bounds: Bounds) {
    let expected = (box_rect.x0 + box_rect.x1) / 2.0;
    let center = bounds.center_x_logical(scale);
    let err = center - expected;
    let left_pad = bounds.left_logical(scale) - box_rect.x0;
    let right_pad = box_rect.x1 - bounds.right_logical(scale);
    assert!(
        err.abs() <= MAX_ERR_LOGICAL,
        "{element} [{state}] scale={scale:.2}: 水平中心偏差 {err:+.2}px 超出 ±{MAX_ERR_LOGICAL}px \
         (center={center:.2}, expected={expected:.2}, 左留白={left_pad:.2}px, 右留白={right_pad:.2}px, \
         box={:.2}..{:.2})",
        box_rect.x0,
        box_rect.x1,
    );
}

fn measure_vcenter(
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
    let bounds = ink_bounds(frame, scale, scan, bg, INK_THRESHOLD).unwrap_or_else(|| {
        panic!(
            "{element} [{state}] scale={scale:.2}: 区域 ({:.1},{:.1})..({:.1},{:.1}) 未检测到墨迹",
            scan.x0, scan.y0, scan.x1, scan.y1
        )
    });
    assert_vcenter(element, state, scale, box_rect, bounds);
    bounds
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

fn apply_ascii_labels() {
    app::i18n::apply(Some(BTreeMap::from([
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
        ("插件".into(), "PLG".into()),
        ("账户".into(), "ACC".into()),
        ("提醒".into(), "ALR".into()),
        ("刷新".into(), "REF".into()),
        ("配置".into(), "CFG".into()),
        ("币种".into(), "CUR".into()),
        ("外观".into(), "APP".into()),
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
    ])));
}

fn seed_main_data(main: &MainWindow, use_ascii: bool) {
    let (all_name, req_name, plugin_name, account_name, five_label, five_cd, wk_label, wk_cd) =
        if use_ascii {
            ("ALL", "HHH01", "EXA", "ACC1", "5H", "2H 10M", "WK", "3D 4H")
        } else {
            (
                "全部",
                "模型一",
                "示例插件",
                "账户一",
                "5小时",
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
        hover_text: account_name.into(),
        error: "".into(),
        five_hour: QuotaWindowView {
            present: true,
            label: five_label.into(),
            percent: "80%".into(),
            countdown: five_cd.into(),
            countdown_short: "2H".into(),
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
            countdown_short: "3D".into(),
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
            group_key: "model:HHH".into(),
            row_id: 1,
            date_text: "12-03 13:48".into(),
            name_text: req_name.into(),
            effort_text: "HI".into(),
            cost_text: "$12.34".into(),
            hit_rate_text: "82.0%".into(),
            input_text: "1200".into(),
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
    detail.project_text = "P01".into();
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

    // 标题栏内容区：底边 1 px hairline 以上（0..39）
    let title_box = Rect::new(0.0, 0.0, WIN_W as f32, 39.0);
    // 名称 + 版本整体水平与垂直居中（相对整窗宽 1085 与内容高 39）
    let title_group = ink_bounds(
        &normal,
        scale,
        Rect::new(350.0, 1.0, 735.0, 38.0),
        surface,
        INK_THRESHOLD,
    )
    .expect("标题栏名称与版本应有墨迹");
    assert_hcenter(
        "标题栏名称与版本整体",
        "普通",
        scale,
        title_box,
        title_group,
    );
    assert_vcenter(
        "标题栏名称与版本整体",
        "普通",
        scale,
        title_box,
        title_group,
    );

    // 定位左侧三个导航按钮（按竖向 hairline 分隔线划分）
    let mut dividers = Vec::new();
    let (px0, py0, px1, py1) = phys_range(&normal, scale, Rect::new(0.0, 2.0, 320.0, 37.0));
    for x in px0..px1 {
        let hits = (py0..py1)
            .filter(|&y| px_diff(normal.at(x, y), hairline) <= 12)
            .count();
        if hits * 4 >= (py1 - py0) * 3 {
            let lx = x as f32 / scale;
            if dividers
                .last()
                .is_none_or(|prev: &f32| (lx - *prev).abs() > 2.0)
            {
                dividers.push(lx);
            }
        }
    }
    assert!(
        dividers.len() >= 2,
        "标题栏导航应至少有两条分隔线，scale={scale:.2} 实际={dividers:?}"
    );
    let right_end = color_bounds(
        &normal,
        scale,
        Rect::new(dividers[1] + 2.0, 1.0, 360.0, 38.0),
        surface,
        6,
    )
    .map(|b| b.left_logical(scale))
    .unwrap_or(dividers[1] + 80.0);
    let nav_rects = [
        ("概览", Rect::new(0.0, 0.0, dividers[0], 39.0)),
        ("定价", Rect::new(dividers[0] + 1.0, 0.0, dividers[1], 39.0)),
        (
            "设置",
            Rect::new(
                dividers[1] + 1.0,
                0.0,
                right_end.max(dividers[1] + 60.0),
                39.0,
            ),
        ),
    ];

    // 选中态（概览）
    measure_vcenter(
        &normal,
        scale,
        "标题栏导航-概览",
        "选中",
        nav_rects[0].1,
        1.0,
        charge,
    );
    // 普通态（定价、设置）
    measure_vcenter(
        &normal,
        scale,
        "标题栏导航-定价",
        "普通",
        nav_rects[1].1,
        1.0,
        surface,
    );
    measure_vcenter(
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
    measure_vcenter(
        &hovered,
        scale,
        "标题栏导航-定价",
        "悬停",
        nav_rects[1].1,
        1.0,
        hover,
    );
    hover_at(main.window(), 2.0, 2.0);
}

fn check_client_bar(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let surface = to_rgb(theme.get_surface());
    let select_soft = to_rgb(theme.get_select_soft());
    let hover = to_rgb(theme.get_hover_surface());
    let clients = ClientBarData::get(main);

    let buttons: &[(&str, &str, Rect)] = &[
        ("客户端按钮-全部", "", Rect::new(0.0, 40.0, 135.0, 110.0)),
        (
            "客户端按钮-EXA",
            "ex-a",
            Rect::new(135.0, 40.0, 214.0, 110.0),
        ),
        (
            "客户端按钮-EXB",
            "ex-b",
            Rect::new(214.0, 40.0, 293.0, 110.0),
        ),
    ];

    // 选中“全部”时的普通/选中态
    clients.set_selected_plugin_id("".into());
    hover_at(main.window(), 2.0, 2.0);
    advance(550);
    let f_all = draw();
    for (name, id, rect) in buttons {
        let bg = if id.is_empty() { select_soft } else { surface };
        let state = if id.is_empty() { "选中" } else { "普通" };
        // 客户端按钮图标上方多留 8 px（ui.md §4.1），水平居中于按钮宽，整体垂直居中于内容区（含 8 px 顶部留白后）
        let content_rect = Rect::new(rect.x0, rect.y0 + 8.0, rect.x1, rect.y1);
        let bounds = measure_vcenter(&f_all, scale, name, state, content_rect, 2.0, bg);
        assert_hcenter(name, state, scale, *rect, bounds);
    }

    // 悬停 EXA
    hover_at(main.window(), 174.0, 76.0);
    let f_hover = draw();
    let content_rect = Rect::new(135.0, 48.0, 214.0, 110.0);
    let bounds = measure_vcenter(
        &f_hover,
        scale,
        "客户端按钮-EXA",
        "悬停",
        content_rect,
        2.0,
        hover,
    );
    assert_hcenter("客户端按钮-EXA", "悬停", scale, buttons[1].2, bounds);

    // 选中 EXA
    clients.set_selected_plugin_id("ex-a".into());
    hover_at(main.window(), 2.0, 2.0);
    advance(550);
    let f_sel = draw();
    let bounds = measure_vcenter(
        &f_sel,
        scale,
        "客户端按钮-EXA",
        "选中",
        content_rect,
        2.0,
        select_soft,
    );
    assert_hcenter("客户端按钮-EXA", "选中", scale, buttons[1].2, bounds);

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

    // 时间范围行：y=112..154，按钮 y=121..145（高 24），左起 16，等宽 ≥ 76，间距 4
    let chip_rect = |i: usize| {
        let w = 76.0;
        let x0 = 16.0 + i as f32 * (w + 4.0);
        Rect::new(x0, 121.0, x0 + w, 145.0)
    };
    let names = [
        "今天",
        "24小时",
        "近7天",
        "近30天",
        "本月",
        "全部",
        "自定义",
    ];
    for (i, label) in names.iter().enumerate() {
        let r = chip_rect(i);
        let state = if i == 2 { "选中" } else { "普通" };
        let chip_bg = if theme.get_dark() { bg } else { surface };
        measure_vcenter(
            &frame,
            scale,
            &format!("时间范围-{label}"),
            state,
            r,
            2.0,
            if i == 2 { surface } else { chip_bg },
        );
    }

    // 悬停第 0 个按钮（今天）
    let r0 = chip_rect(0);
    hover_at(main.window(), (r0.x0 + r0.x1) / 2.0, (r0.y0 + r0.y1) / 2.0);
    let f_hover = draw();
    measure_vcenter(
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
    measure_vcenter(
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
    measure_vcenter(
        &frame,
        scale,
        "开关行-峰谷计价标签",
        "普通",
        label_box,
        1.0,
        bg,
    );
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
        assert!(
            (title_ink.left_logical(scale) - val_ink.left_logical(scale)).abs() <= 1.5,
            "读数格{i} [{state}] scale={scale:.2} 标题与数值左缘偏移过大: title={:.2}, value={:.2}",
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
    let ok = to_rgb(theme.get_ok());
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
    let bar_top = five_h_bar.top_logical(scale);
    let row_box = Rect::new(
        five_h_bar.left_logical(scale),
        bar_top - 20.0,
        wk_bar.left_logical(scale) - 16.0,
        bar_top - 4.0,
    );
    // 确认窗口行标签与倒计时相对独立标签行几何垂直居中
    let runs = ink_runs_x(&f, scale, row_box, surface, 6.0);
    assert!(
        runs.len() >= 2,
        "额度块账户行 [{sample}] scale={scale:.2} 应至少包含周期标签与倒计时两段墨迹，实际={runs:?}"
    );
    let left_run = runs[0];
    let right_run = (runs[1].0, runs[runs.len() - 1].1);
    let left_ink = ink_bounds(
        &f,
        scale,
        Rect::new(left_run.0, row_box.y0, left_run.1, row_box.y1),
        surface,
        INK_THRESHOLD,
    )
    .expect("周期标签墨迹");
    let right_ink = ink_bounds(
        &f,
        scale,
        Rect::new(right_run.0, row_box.y0, right_run.1, row_box.y1),
        surface,
        INK_THRESHOLD,
    )
    .expect("倒计时墨迹");
    assert_vcenter("额度块-5H标签", sample, scale, row_box, left_ink);
    assert_vcenter("额度块-5H倒计时", sample, scale, row_box, right_ink);
}

fn check_ledger_toolbar_and_table(main: &MainWindow, scale: f32) {
    let theme = Theme::get(main);
    let bg = to_rgb(theme.get_bg());
    let surface = to_rgb(theme.get_surface());
    let group_bg = if theme.get_dark() { bg } else { surface };
    let charge = to_rgb(theme.get_charge());
    let hairline = to_rgb(theme.get_hairline());

    hover_at(main.window(), 2.0, 2.0);
    let f = draw();

    // 定位概览上半区底边分隔线（y≈354）
    let lines = find_horizontal_hairlines(&f, scale, 40.0, 1040.0, 340.0, 380.0, hairline);
    assert!(!lines.is_empty(), "应定位到概览与表格工具行间的分隔线");
    let toolbar_y = lines[0] + 1.0;
    let toolbar_content_h = 43.0;
    let group_y0 = toolbar_y + (toolbar_content_h - 28.0) / 2.0;
    let group_rect = Rect::new(12.0, group_y0, 340.0, group_y0 + 28.0);
    let runs = ink_runs_x(&f, scale, group_rect, group_bg, 10.0);
    assert!(
        runs.len() >= 4,
        "表格工具行左侧维度组应检测到 4 段按钮文字，scale={scale:.2} 实际={runs:?}"
    );
    let dim_names = ["请求", "模型", "项目", "会话"];
    for (i, (x0, x1)) in runs.iter().take(4).enumerate() {
        let is_sel = i == 1; // LedgerDimension::Model
        let r = Rect::new(*x0 - 4.0, group_y0, *x1 + 4.0, group_y0 + 28.0);
        measure_vcenter(
            &f,
            scale,
            &format!("工具行-{}", dim_names[i]),
            if is_sel { "选中" } else { "普通" },
            r,
            1.0,
            if is_sel { charge } else { group_bg },
        );
    }

    // 状态切换按钮组（右侧）
    let status_rect = Rect::new(900.0, group_y0, 1073.0, group_y0 + 28.0);
    let sruns = ink_runs_x(&f, scale, status_rect, group_bg, 10.0);
    assert!(
        sruns.len() >= 2,
        "表格工具行右侧状态组应检测到 2 段按钮文字，scale={scale:.2} 实际={sruns:?}"
    );
    for (i, (x0, x1)) in sruns.iter().take(2).enumerate() {
        let r = Rect::new(*x0 - 4.0, group_y0, *x1 + 4.0, group_y0 + 28.0);
        measure_vcenter(
            &f,
            scale,
            if i == 0 {
                "工具行-全部"
            } else {
                "工具行-未计价"
            },
            if i == 0 { "选中" } else { "普通" },
            r,
            1.0,
            if i == 0 { charge } else { group_bg },
        );
    }

    // 表头（toolbar_y + 44，内容高 33，底边 1 px 分隔线）与首行（再下 34，内容高 33）
    let header_y0 = toolbar_y + 44.0;
    let header_box = Rect::new(0.0, header_y0, WIN_W as f32, header_y0 + 33.0);
    let row_y0 = header_y0 + 34.0;
    let row_box = Rect::new(0.0, row_y0, WIN_W as f32, row_y0 + 33.0);

    let hruns = ink_runs_x(
        &f,
        scale,
        Rect::new(28.0, header_box.y0 + 2.0, 1055.0, header_box.y1 - 2.0),
        bg,
        8.0,
    );
    let rruns = ink_runs_x(
        &f,
        scale,
        Rect::new(28.0, row_box.y0 + 2.0, 1055.0, row_box.y1 - 2.0),
        to_rgb(theme.get_row_bg()),
        8.0,
    );
    assert!(
        hruns.len() >= 9 && rruns.len() >= 9,
        "表头与首行应至少有 9 列墨迹，scale={scale:.2} header={} row={}",
        hruns.len(),
        rruns.len()
    );

    for (idx, ((hx0, hx1), (rx0, rx1))) in hruns.iter().zip(rruns.iter()).take(9).enumerate() {
        let hb = measure_vcenter(
            &f,
            scale,
            &format!("账本表头列{idx}"),
            "普通",
            Rect::new(*hx0 - 2.0, header_box.y0, *hx1 + 2.0, header_box.y1),
            0.0,
            bg,
        );
        let rb = measure_vcenter(
            &f,
            scale,
            &format!("账本首行列{idx}"),
            "普通",
            Rect::new(*rx0 - 2.0, row_box.y0, *rx1 + 2.0, row_box.y1),
            0.0,
            to_rgb(theme.get_row_bg()),
        );
        // 第 0、1 列左对齐，第 2 列（思考等级）居中，其余列右对齐
        let (align_name, diff) = if idx <= 1 {
            ("左缘", hb.left_logical(scale) - rb.left_logical(scale))
        } else if idx == 2 {
            (
                "中心",
                hb.center_x_logical(scale) - rb.center_x_logical(scale),
            )
        } else {
            ("右缘", hb.right_logical(scale) - rb.right_logical(scale))
        };
        assert!(
            diff.abs() <= MAX_ERR_LOGICAL,
            "账本列{idx} scale={scale:.2}: 表头与数据{align_name}差 {diff:+.2}px 超出 ±{MAX_ERR_LOGICAL}px"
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
    measure_vcenter(&f, scale, "请求抽屉标题", sample, header_box, 2.0, surface);

    // 抽屉字段行无独立固定高度或行间分隔线，这里校验同行标签与值的垂直中心一致。
    let fields_area = Rect::new(dx0, 260.0, dx1, 520.0);
    let mut y = fields_area.y0;
    let mut checked = 0usize;
    while y + 16.0 <= fields_area.y1 && checked < 6 {
        let band = Rect::new(dx0, y, dx1, y + 18.0);
        if let Some(ink) = ink_bounds(&f, scale, band, surface, INK_THRESHOLD) {
            let row_y0 = ink.top_logical(scale);
            let row_y1 = ink.bottom_logical(scale);
            let runs = ink_runs_x(
                &f,
                scale,
                Rect::new(dx0, row_y0 - 1.0, dx1, row_y1 + 1.0),
                surface,
                16.0,
            );
            if runs.len() >= 2 {
                let lb = ink_bounds(
                    &f,
                    scale,
                    Rect::new(runs[0].0, row_y0 - 2.0, runs[0].1, row_y1 + 2.0),
                    surface,
                    INK_THRESHOLD,
                )
                .unwrap();
                let vb = ink_bounds(
                    &f,
                    scale,
                    Rect::new(
                        runs[runs.len() - 1].0,
                        row_y0 - 2.0,
                        runs[runs.len() - 1].1,
                        row_y1 + 2.0,
                    ),
                    surface,
                    INK_THRESHOLD,
                )
                .unwrap();
                let diff = vb.center_y_logical(scale) - lb.center_y_logical(scale);
                assert!(
                    diff.abs() <= MAX_ERR_LOGICAL,
                    "请求抽屉字段行{checked} [{sample}] scale={scale:.2}: 标签与值垂直中心差 {diff:+.2}px 超出 ±{MAX_ERR_LOGICAL}px"
                );
                checked += 1;
            }
            y = row_y1 + 6.0;
        } else {
            y += 4.0;
        }
    }
    assert!(
        checked >= 3,
        "请求抽屉 [{sample}] 应至少检查 3 条字段行，实际={checked}"
    );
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
    advance(500);
    let f = draw();

    let side = session.get_sidebar_width();
    let overlay_y = session.get_overlay_y();
    // 会话工具行紧接摘要 header（高 44）和 1 px 分隔线之下，高 36
    let tb_y0 = overlay_y + 45.0;
    let tb_box = Rect::new(side + 16.0, tb_y0, WIN_W as f32 - 16.0, tb_y0 + 36.0);
    let runs = ink_runs_x(&f, scale, tb_box, surface, 12.0);
    assert!(
        runs.len() >= 4,
        "会话页工具行应至少检测到 4 段按钮文字，scale={scale:.2} 实际={runs:?}"
    );
    for (i, (x0, x1)) in runs.iter().take(4).enumerate() {
        let state = if i == 0 { "选中" } else { "普通" };
        let bg = if i == 0 { charge_off } else { surface };
        measure_vcenter(
            &f,
            scale,
            &format!("会话工具行按钮{i}"),
            state,
            Rect::new(*x0 - 2.0, tb_box.y0 + 4.0, *x1 + 2.0, tb_box.y1 - 4.0),
            0.0,
            bg,
        );
    }

    session.set_opened(false);
    advance(500);
}

/// 在无字形与子控件的纯背景条带上悬停探测高 42 px 的列表行 Rectangle 边界。
#[allow(clippy::too_many_arguments)]
fn probe_hovered_row(
    main: &MainWindow,
    scale: f32,
    element: &str,
    probe_x: f32,
    scan_x0: f32,
    scan_x1: f32,
    y_min: f32,
    y_max: f32,
    charge_off: Rgb8Pixel,
) -> (Frame, Rect) {
    let mut y = y_min + 12.0;
    while y < y_max {
        hover_at(main.window(), probe_x, y);
        let f = draw();
        if let Some(bounds) = color_bounds(
            &f,
            scale,
            Rect::new(scan_x0, y_min - 16.0, scan_x1, y_max + 16.0),
            charge_off,
            4,
        ) {
            let row_h = bounds.bottom_logical(scale) - bounds.top_logical(scale);
            if (row_h - 42.0).abs() <= 1.0 {
                return (
                    f,
                    Rect::new(
                        137.0,
                        bounds.top_logical(scale),
                        1069.0,
                        bounds.bottom_logical(scale),
                    ),
                );
            }
        }
        y += 16.0;
    }
    panic!("{element} scale={scale:.2}: 未能在 y={y_min}..{y_max} 定位到高 42px 的悬停行边界");
}

fn check_settings_pages(main: &MainWindow, scale: f32, sample: &str) {
    let theme = Theme::get(main);
    let bg = to_rgb(theme.get_bg());
    let surface = to_rgb(theme.get_surface());
    let charge_off = to_rgb(theme.get_charge_off());
    let hover = to_rgb(theme.get_hover_fill());

    main.set_settings_open(true);
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
    let f = draw();

    // 设置导航项：x=8..112，起始 y=88，每项高 28，间距 4
    let nav_names = [
        "插件", "账户", "提醒", "刷新", "配置", "币种", "外观", "启动", "数据", "关于",
    ];
    for (i, name) in nav_names.iter().enumerate() {
        let y0 = 88.0 + i as f32 * 32.0;
        let r = Rect::new(8.0, y0, 112.0, y0 + 28.0);
        let is_sel = i == 0;
        measure_vcenter(
            &f,
            scale,
            &format!("设置导航-{name}"),
            if is_sel { "选中" } else { "普通" },
            r,
            1.0,
            if is_sel { charge_off } else { bg },
        );
    }
    // 悬停导航项 2（提醒）
    let nav2 = Rect::new(8.0, 88.0 + 2.0 * 32.0, 112.0, 88.0 + 2.0 * 32.0 + 28.0);
    hover_at(main.window(), 40.0, nav2.y0 + 14.0);
    let f_nav_hover = draw();
    measure_vcenter(
        &f_nav_hover,
        scale,
        "设置导航-提醒",
        "悬停",
        nav2,
        1.0,
        hover,
    );
    hover_at(main.window(), 2.0, 2.0);

    // PluginHeader 与 AutoAccount 的未悬停底色均为 Theme.surface，悬停底色均为 Theme.charge_off。
    let (f_plg_hover, plugin_row_box) = probe_hovered_row(
        main,
        scale,
        &format!("设置插件行 [{sample}]"),
        600.0,
        500.0,
        700.0,
        130.0,
        260.0,
        charge_off,
    );
    measure_vcenter(
        &f,
        scale,
        "设置插件行",
        &format!("普通-{sample}"),
        plugin_row_box,
        2.0,
        surface,
    );
    measure_vcenter(
        &f_plg_hover,
        scale,
        "设置插件行",
        &format!("悬停-{sample}"),
        plugin_row_box,
        2.0,
        charge_off,
    );

    // 滚动到账户分段并独立定位账户行悬停底矩形
    let accounts = AccountsData::get(main);
    accounts.set_reveal_seq(accounts.get_reveal_seq() + 1);
    hover_at(main.window(), 2.0, 2.0);
    advance(300);
    let f_acc = draw();
    let (f_acc_hover, acc_box) = probe_hovered_row(
        main,
        scale,
        &format!("设置账户行 [{sample}]"),
        480.0,
        400.0,
        560.0,
        120.0,
        310.0,
        charge_off,
    );
    measure_vcenter(
        &f_acc,
        scale,
        "设置账户行",
        &format!("普通-{sample}"),
        acc_box,
        2.0,
        surface,
    );
    measure_vcenter(
        &f_acc_hover,
        scale,
        "设置账户行",
        &format!("悬停-{sample}"),
        acc_box,
        2.0,
        charge_off,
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

    // 卡片居中：x=352.5..732.5, y=286..446；内边距 24，底部按钮高 28 -> y=394..422
    let retry_box = color_bounds(&f, scale, Rect::new(560.0, 386.0, 720.0, 434.0), charge, 10)
        .expect("更新卡片应找到重试主按钮底色");
    let retry_rect = Rect::new(
        retry_box.left_logical(scale),
        retry_box.top_logical(scale),
        retry_box.right_logical(scale),
        retry_box.bottom_logical(scale),
    );
    measure_vcenter(
        &f,
        scale,
        "更新卡片-重试",
        "主按钮",
        retry_rect,
        2.0,
        charge,
    );

    // 左侧“关闭”按钮与重试按钮同高
    let close_scan = Rect::new(480.0, retry_rect.y0, retry_rect.x0 - 12.0, retry_rect.y1);
    measure_vcenter(&f, scale, "更新卡片-关闭", "普通", close_scan, 2.0, surface);

    // 悬停“关闭”
    hover_at(
        main.window(),
        (close_scan.x0 + close_scan.x1) / 2.0,
        (close_scan.y0 + close_scan.y1) / 2.0,
    );
    let f_hover = draw();
    measure_vcenter(
        &f_hover,
        scale,
        "更新卡片-关闭",
        "悬停",
        close_scan,
        2.0,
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
        measure_vcenter(
            &f,
            scale,
            "托盘菜单-打开主界面",
            "普通",
            Rect::new(0.0, 0.0, 160.0, 40.0),
            2.0,
            surface,
        );
        measure_vcenter(
            &f,
            scale,
            "托盘菜单-退出",
            "普通",
            Rect::new(0.0, 40.0, 160.0, 80.0),
            2.0,
            surface,
        );

        menu.set_preview_open_hover(true);
        advance(200);
        let f_hover = draw();
        measure_vcenter(
            &f_hover,
            scale,
            "托盘菜单-打开主界面",
            "悬停",
            Rect::new(0.0, 0.0, 160.0, 40.0),
            2.0,
            hover,
        );
    }
}

#[test]
fn vcenter_uses_outer_edges_and_rejects_1px_shift() {
    let single = Bounds {
        x0: 10,
        y0: 14,
        x1: 10,
        y1: 14,
    };
    assert!((single.center_x_logical(1.0) - 10.5).abs() < 1e-5);
    assert!((single.center_y_logical(1.0) - 14.5).abs() < 1e-5);

    let box_rect = Rect::new(0.0, 0.0, 160.0, 28.0);
    for &scale in SCALES {
        // 理想字形物理外缘 [y0, y1 + 1] 居中于容器中心 14.0 逻辑 px。
        let h_px = (12.0 * scale).round() as usize;
        let y0 = (8.0 * scale).round() as usize;
        let centered = Bounds {
            x0: 10,
            y0,
            x1: 50,
            y1: y0 + h_px - 1,
        };
        assert!(
            check_vcenter("样本", "居中", scale, box_rect, centered).is_ok(),
            "scale={scale:.2} 居中外缘应通过"
        );
        let shift_px = scale.round() as usize;
        let shifted = Bounds {
            y0: centered.y0 + shift_px,
            y1: centered.y1 + shift_px,
            ..centered
        };
        assert!(
            check_vcenter("样本", "下移1px", scale, box_rect, shifted).is_err(),
            "scale={scale:.2} 整体下移 1 逻辑 px 必须失败"
        );
    }
}

#[test]
fn ui_positions_all_surfaces() {
    install_platform();

    // 真实页面分别用内置中文和英文大写/数字样本验证，不静默跳过中文。
    for (sample, use_ascii) in [("中文", false), ("大写数字", true)] {
        if use_ascii {
            apply_ascii_labels();
        } else {
            app::i18n::apply(None);
        }

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let main = MainWindow::new().expect("创建 MainWindow 失败");
            let theme = Theme::get(&main);
            theme.set_mode(mode);
            theme.set_reduce_motion(true);
            seed_main_data(&main, use_ascii);

            for &scale in SCALES {
                set_window_size(main.window(), scale, WIN_W, WIN_H);
                advance(200);
                check_titlebar_and_nav(&main, scale);
                check_client_bar(&main, scale);
                check_range_row_and_peak_toggle(&main, scale);
                check_readouts(&main, scale);
                check_quota_block(&main, scale, sample);
                check_ledger_toolbar_and_table(&main, scale);
                check_request_drawer(&main, scale, sample);
                check_session_toolbar(&main, scale);
                check_settings_pages(&main, scale, sample);
                check_update_card_buttons(&main, scale);
            }
            drop(main);

            let tray_mode = match mode {
                ThemeMode::Light => tray_menu_ui::ThemeMode::Light,
                ThemeMode::Dark => tray_menu_ui::ThemeMode::Dark,
                ThemeMode::Auto => tray_menu_ui::ThemeMode::Auto,
            };
            check_tray_menu(tray_mode);
        }
    }

    app::i18n::apply(None);
}
