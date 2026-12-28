//! 主窗口外壳与时间范围的桥接状态、日序列查询与窗口尺寸记忆（dev-ui.md U04、U19；ui.md §4.1）。

pub mod accounts;
pub mod alerts;
pub mod client_bar;
pub mod date_range;
pub mod general;
pub mod ledger;
pub mod overview;
pub mod overview_quota;
pub mod plugin_meta;
pub mod plugins;
pub mod pricing;
pub mod profiles;
pub mod range_chart;
pub mod range_model;
pub mod ui;
pub mod update_ui;
pub mod views;

use std::{
    io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use model::TokenCounts;
use store::{ChangeSignal, CurrencyTotals, DailySeriesPoint, HourlySeriesPoint, StoreError};

pub use crate::rates::parse_rate_nano;
use crate::{
    rates::{ExchangeRates, convert_nano_with, current_snapshot},
    settings::{Currency as SettingsCurrency, Money as MoneySettings, WindowSettings},
};
use slint::{ComponentHandle as _, Model, ModelExt, ModelRc, SharedString};

use self::{
    range_chart::{ChartData, ChartMetric, HeatmapData},
    range_model::{RangeSelection, RangeSnapshot, ResolvedRange},
};

/// 主窗口默认逻辑尺寸与最小逻辑尺寸（ui.md §4；decisions.md D116）。
pub const DEFAULT_WINDOW_WIDTH: u32 = 1085;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 732;
pub const MIN_WINDOW_WIDTH: u32 = DEFAULT_WINDOW_WIDTH;
pub const MIN_WINDOW_HEIGHT: u32 = DEFAULT_WINDOW_HEIGHT;

/// 活动字段独占的票据；Slint 销毁条件块或重复行时一并释放，不轮询控件树。
struct SelectFieldLease<F: FnOnce()> {
    ticket: i32,
    released: Option<F>,
}

impl<F: FnOnce() + 'static> Model for SelectFieldLease<F> {
    type Data = i32;
    fn row_count(&self) -> usize {
        1
    }
    fn row_data(&self, row: usize) -> Option<i32> {
        (row == 0).then_some(self.ticket)
    }
    fn model_tracker(&self) -> &dyn slint::ModelTracker {
        &()
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl<F: FnOnce()> Drop for SelectFieldLease<F> {
    fn drop(&mut self) {
        if let Some(released) = self.released.take() {
            released();
        }
    }
}

/// 字段销毁回调只收到票号，不持有窗口或控件的强引用。
pub fn select_field_lease(ticket: i32, released: impl FnOnce() + 'static) -> ModelRc<i32> {
    ModelRc::new(SelectFieldLease {
        ticket,
        released: Some(released),
    })
}

/// 对实际选项内容建立依赖；更换相同内容的模型不等于换了来源。
pub fn select_option_key(rows: &ModelRc<SharedString>) -> SharedString {
    use std::fmt::Write as _;
    let mut key = String::new();
    rows.model_tracker().track_row_count_changes();
    for i in 0..rows.row_count() {
        if let Some(row) = rows.row_data_tracked(i) {
            write!(&mut key, "{}:{}", row.len(), row).expect("写入字符串");
        }
    }
    key.into()
}

/// 给主窗口唯一的选择浮层接入原生生命周期，避开 Slint 控件析构期间的重入。
pub fn attach_select_ui(window: &ui::MainWindow) {
    let popup = window.global::<ui::SelectPopupData>();
    let weak = window.as_weak();
    popup.on_option_key(|rows| select_option_key(&rows));
    popup.on_retain_field(move |ticket| {
        let weak = weak.clone();
        select_field_lease(ticket, move || {
            if weak.upgrade().is_none() {
                return;
            }
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(window) = weak.upgrade() {
                    let popup = window.global::<ui::SelectPopupData>();
                    if popup.get_ticket() == ticket {
                        popup.invoke_dismiss();
                    }
                }
            });
        })
    });
}

/// 逻辑像素尺寸（宽高均为正整数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogicalDimensions {
    pub width: u32,
    pub height: u32,
}

/// 将显示器物理工作区宽高按 DPI 缩放比例换算为逻辑像素尺寸（向下取整，确保不超出工作区）。
pub fn work_area_logical_size(
    work_width_px: i32,
    work_height_px: i32,
    scale_factor: f32,
) -> Option<LogicalDimensions> {
    if work_width_px <= 0 || work_height_px <= 0 {
        return None;
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        f64::from(scale_factor)
    } else {
        1.0
    };
    let width = (f64::from(work_width_px) / scale).floor().max(1.0) as u32;
    let height = (f64::from(work_height_px) / scale).floor().max(1.0) as u32;
    Some(LogicalDimensions { width, height })
}

/// 按当前工作区（逻辑像素）计算主窗口有效最小尺寸（同时也是默认尺寸，ui.md §4）。
/// 工作区未知时返回 `1085 × 732`；工作区某轴更小时取工作区对应轴。
pub fn effective_min_window_size(work_area: Option<LogicalDimensions>) -> LogicalDimensions {
    match work_area {
        Some(work) => LogicalDimensions {
            width: MIN_WINDOW_WIDTH.min(work.width.max(1)),
            height: MIN_WINDOW_HEIGHT.min(work.height.max(1)),
        },
        None => LogicalDimensions {
            width: MIN_WINDOW_WIDTH,
            height: MIN_WINDOW_HEIGHT,
        },
    }
}

/// 将窗口逻辑尺寸约束在 `[effective_min, work_area]` 范围内。
pub fn clamp_window_size(
    width: u32,
    height: u32,
    work_area: Option<LogicalDimensions>,
) -> LogicalDimensions {
    let min_size = effective_min_window_size(work_area);
    match work_area {
        Some(work) => LogicalDimensions {
            width: width.clamp(min_size.width, work.width.max(min_size.width)),
            height: height.clamp(min_size.height, work.height.max(min_size.height)),
        },
        None => LogicalDimensions {
            width: width.max(min_size.width),
            height: height.max(min_size.height),
        },
    }
}

/// 单次界面查询超过该阈值时转入后台线程回填（architecture.md §3）。
pub const SLOW_QUERY_THRESHOLD: Duration = Duration::from_millis(16);

/// 把更新服务状态接到主窗口标题栏的版本号、New 标签与更新浮窗（ui.md §4.1）。
pub fn attach_update_ui(window: &ui::MainWindow, update: &crate::update_service::UpdateHandle) {
    update_ui::attach(window, update);
}

/// 范围尺读取失败时的固定错误短语（ui.md §5）。
pub fn ruler_error_text() -> String {
    crate::tr!("读取失败")
}

/// 主窗口几何尺寸记忆（逻辑宽高 + 物理位置 + 最大化标记）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeometry {
    pub width: u32,
    pub height: u32,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
}

impl Default for WindowGeometry {
    fn default() -> Self {
        Self {
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            x: None,
            y: None,
            maximized: false,
        }
    }
}

impl WindowGeometry {
    pub fn from_settings(settings: &WindowSettings) -> Self {
        Self::from_settings_in_work_area(settings, None)
    }

    pub fn from_settings_in_work_area(
        settings: &WindowSettings,
        work_area: Option<LogicalDimensions>,
    ) -> Self {
        let clamped = clamp_window_size(
            settings.width.unwrap_or(DEFAULT_WINDOW_WIDTH),
            settings.height.unwrap_or(DEFAULT_WINDOW_HEIGHT),
            work_area,
        );
        Self {
            width: clamped.width,
            height: clamped.height,
            x: settings.x,
            y: settings.y,
            maximized: settings.maximized,
        }
    }

    pub fn clamped_for_work_area(self, work_area: Option<LogicalDimensions>) -> Self {
        let clamped = clamp_window_size(self.width, self.height, work_area);
        Self {
            width: clamped.width,
            height: clamped.height,
            ..self
        }
    }

    pub fn to_settings(self) -> WindowSettings {
        WindowSettings {
            width: Some(self.width.max(1)),
            height: Some(self.height.max(1)),
            x: self.x,
            y: self.y,
            maximized: self.maximized,
        }
    }
}

type RangeListener = Box<dyn FnMut(RangeSelection) + 'static>;

/// 保留日序列和小时序列各自的原生粒度；没有记录的桶由图表补齐。
pub enum RangePoints {
    Daily(Vec<DailySeriesPoint>),
    Hourly(Vec<HourlySeriesPoint>, TimeZone),
}

impl From<Vec<DailySeriesPoint>> for RangePoints {
    fn from(points: Vec<DailySeriesPoint>) -> Self {
        Self::Daily(points)
    }
}

impl RangePoints {
    pub fn len(&self) -> usize {
        match self {
            Self::Daily(rows) => rows.len(),
            Self::Hourly(rows, _) => rows.len(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub struct RangeSeries {
    pub resolved: ResolvedRange,
    pub points: RangePoints,
}

impl RangeSeries {
    pub fn hourly(resolved: ResolvedRange, points: Vec<HourlySeriesPoint>, zone: TimeZone) -> Self {
        Self {
            resolved,
            points: RangePoints::Hourly(points, zone),
        }
    }
}

/// 独立读取时以调用时刻为准；同一次刷新改用带快照的入口。
pub fn range_series_reader(
    db_path: &Path,
) -> Result<
    impl Fn(RangeSelection, Option<&str>) -> Result<RangeSeries, StoreError> + use<>,
    StoreError,
> {
    let read = range_series_reader_at(db_path)?;
    Ok(move |selection: RangeSelection, plugin_id: Option<&str>| {
        read(
            RangeSnapshot {
                selection,
                at: Timestamp::now(),
            },
            plugin_id,
        )
    })
}

/// 用调度方捕获的时刻解析，只执行所需粒度的一次序列查询。
pub fn range_series_reader_at(
    db_path: &Path,
) -> Result<
    impl Fn(RangeSnapshot, Option<&str>) -> Result<RangeSeries, StoreError> + use<>,
    StoreError,
> {
    let connection = store::open_read_only(db_path)?;
    Ok(move |snapshot: RangeSnapshot, plugin_id: Option<&str>| {
        let resolved = snapshot.resolve(|| store::query_first_usage_day(&connection))?;
        if let Some(hours) = resolved.hours {
            let rows = store::query_hourly_series(
                &connection,
                hours.start,
                hours.end,
                hours.count,
                plugin_id,
            )?;
            Ok(RangeSeries::hourly(resolved, rows, TimeZone::system()))
        } else {
            Ok(RangeSeries {
                points: store::query_daily_series(&connection, resolved.range, plugin_id)?.into(),
                resolved,
            })
        }
    })
}

/// 时间范围的选中项与柱状图状态。选中项变化经监听者通知各视图。
pub struct RangeRulerState {
    selection: RangeSelection,
    /// 最近一次读到的日序列；首次读取前为空。
    series: Option<RangeSeries>,
    /// 小时查询等待时，其间的设置、语言或指标重绘仍使用现有图形。
    series_is_heatmap: bool,
    loading: bool,
    error: Option<String>,
    display_currency: SettingsCurrency,
    rates: Option<ExchangeRates>,
    /// 客户端按钮所选软件；`None` 为“全部”（ui.md §4.1）。
    plugin_id: Option<String>,
    /// 柱状图当前指标（ui.md §4.1）。
    chart_metric: ChartMetric,
    listeners: Vec<RangeListener>,
}

impl RangeRulerState {
    pub fn new(selection: RangeSelection, money: &MoneySettings) -> Self {
        let (display_currency, rates) = money_conversion(money);
        Self {
            selection,
            series: None,
            series_is_heatmap: false,
            loading: false,
            error: None,
            display_currency,
            rates,
            plugin_id: None,
            chart_metric: ChartMetric::Cost,
            listeners: Vec::new(),
        }
    }

    /// 客户端按钮当前选中的软件；`None` 为“全部”。
    pub fn plugin_id(&self) -> Option<&str> {
        self.plugin_id.as_deref()
    }

    /// 切换所选软件；返回 `true` 表示发生变化，需要重查日序列。
    pub fn set_plugin_id(&mut self, plugin_id: Option<String>) -> bool {
        if self.plugin_id == plugin_id {
            return false;
        }
        self.plugin_id = plugin_id;
        true
    }

    /// 更新展示币种与实时汇率快照。
    pub fn update_money_settings(&mut self, money: &MoneySettings) {
        (self.display_currency, self.rates) = money_conversion(money);
    }

    /// 时间范围行当前的选中项。
    pub fn selection(&self) -> RangeSelection {
        self.selection
    }

    /// 订阅时间范围选中项的变化。
    pub fn on_range_changed(&mut self, listener: impl FnMut(RangeSelection) + 'static) {
        self.listeners.push(Box::new(listener));
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn apply_series(&mut self, series: RangeSeries) {
        self.series_is_heatmap = self.selection == RangeSelection::All;
        self.series = Some(series);
        self.loading = false;
        self.error = None;
    }

    pub fn apply_error(&mut self, message: impl Into<String>) {
        self.loading = false;
        self.error = Some(message.into());
    }

    /// 切换时间范围；返回 `true` 表示选中项变化，需要重查日序列。
    pub fn select(&mut self, selection: RangeSelection) -> bool {
        if self.selection == selection {
            return false;
        }
        self.selection = selection;
        for listener in &mut self.listeners {
            listener(selection);
        }
        true
    }

    /// 判断写线程的变更信号是否影响所选范围。
    pub fn should_refresh(&self, signal: &ChangeSignal) -> bool {
        RangeSnapshot {
            selection: self.selection,
            at: Timestamp::now(),
        }
        .should_refresh(signal)
    }

    /// 柱状图当前指标（ui.md §4.1）。
    pub fn chart_metric(&self) -> ChartMetric {
        self.chart_metric
    }

    /// 切换柱状图指标。
    pub fn set_chart_metric(&mut self, metric: ChartMetric) {
        self.chart_metric = metric;
    }

    /// 范围内每天一根柱的数据与纵坐标三档，最近的日期在最左（ui.md §4.1）。
    pub fn chart(&self) -> ChartData {
        match &self.series {
            Some(series) => match &series.points {
                RangePoints::Daily(points) => range_chart::build_chart(
                    points,
                    series.resolved.days,
                    self.chart_metric,
                    self.display_currency,
                    self.rates,
                ),
                RangePoints::Hourly(points, tz) => range_chart::build_hour_chart(
                    points,
                    series.resolved.hours.expect("小时序列包含小时范围"),
                    tz,
                    self.chart_metric,
                    self.display_currency,
                    self.rates,
                ),
            },
            None => ChartData {
                metric: self.chart_metric,
                bars: Vec::new(),
                axis_zero: String::new(),
                axis_half: String::new(),
                axis_max: String::new(),
            },
        }
    }

    /// 范围为“全部”时热力图的块与月份标签（ui.md §4.2）；
    /// 其他范围与尚无日序列时为 `None`，图表位置画柱状图。
    pub fn heatmap(&self) -> Option<HeatmapData> {
        let keep_heatmap = matches!(
            self.selection,
            RangeSelection::Today | RangeSelection::Last24Hours
        ) && self.series_is_heatmap;
        if self.selection != RangeSelection::All && !keep_heatmap {
            return None;
        }
        let series = self.series.as_ref()?;
        let RangePoints::Daily(points) = &series.points else {
            return None;
        };
        Some(range_chart::build_heatmap(
            points,
            series.resolved.days,
            self.chart_metric,
            self.display_currency,
            self.rates,
        ))
    }
}

/// 小时序列一律在后台查询；日序列在一次查询超过 16 ms 后转后台。
pub struct DailySeriesLoader {
    db_path: Option<PathBuf>,
    next_request_id: u64,
    prefer_background: bool,
    /// 尚未结束的查询线程；释放前等它们结束，避免数据库连接在调度器消失后仍被占用。
    bg_threads: Vec<thread::JoinHandle<()>>,
}

impl Drop for DailySeriesLoader {
    fn drop(&mut self) {
        for handle in self.bg_threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl DailySeriesLoader {
    pub fn new(db_path: Option<PathBuf>) -> Self {
        Self {
            db_path,
            next_request_id: 0,
            prefer_background: false,
            bg_threads: Vec::new(),
        }
    }

    pub fn should_use_background(&self) -> bool {
        self.prefer_background && self.db_path.is_some()
    }

    /// 同步日序列直接绘制；后台结果到达前不改图形或设置加载状态。
    pub fn load_at(
        &mut self,
        window: &ui::MainWindow,
        ruler: &mut RangeRulerState,
        snapshot: RangeSnapshot,
        read_sync: impl FnOnce(RangeSnapshot, Option<&str>) -> Result<RangeSeries, StoreError>,
        on_done: impl FnOnce(u64, Result<RangeSeries, StoreError>) + Send + 'static,
    ) -> Result<(), StoreError> {
        if matches!(
            snapshot.selection,
            RangeSelection::Today | RangeSelection::Last24Hours
        ) || self.should_use_background()
        {
            self.spawn_background_at(snapshot, ruler.plugin_id().map(str::to_owned), on_done)?;
        } else {
            self.bump_request_id();
            let (series, _) = self.query_sync(|| read_sync(snapshot, ruler.plugin_id()))?;
            ruler.apply_series(series);
            range_chart::sync_chart(window, ruler);
        }
        Ok(())
    }

    pub fn current_request_id(&self) -> u64 {
        self.next_request_id
    }

    pub fn bump_request_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.wrapping_add(1);
        self.next_request_id
    }

    /// 在只读连接上同步查询日序列；若单次耗时超过 16 ms，后续查询自动切至后台线程。
    pub fn query_sync<T>(
        &mut self,
        query: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<(T, Duration), StoreError> {
        let started = Instant::now();
        let series = query()?;
        let elapsed = started.elapsed();
        if elapsed > SLOW_QUERY_THRESHOLD {
            self.prefer_background = true;
        }
        Ok((series, elapsed))
    }

    /// 启动按需后台线程打开只读连接执行日序列查询，结果通过 `on_done` 回传（带请求序号去旧）。
    pub fn spawn_background(
        &mut self,
        selection: RangeSelection,
        plugin_id: Option<String>,
        on_done: impl FnOnce(u64, Result<RangeSeries, StoreError>) + Send + 'static,
    ) -> io::Result<u64> {
        self.spawn_background_at(
            RangeSnapshot {
                selection,
                at: Timestamp::now(),
            },
            plugin_id,
            on_done,
        )
    }

    pub fn spawn_background_at(
        &mut self,
        snapshot: RangeSnapshot,
        plugin_id: Option<String>,
        on_done: impl FnOnce(u64, Result<RangeSeries, StoreError>) + Send + 'static,
    ) -> io::Result<u64> {
        let db_path = self
            .db_path
            .clone()
            .ok_or_else(|| io::Error::other("缺少数据库路径，无法执行后台查询"))?;
        let request_id = self.bump_request_id();
        self.bg_threads.retain(|handle| !handle.is_finished());
        let handle = thread::Builder::new()
            .name("pikatok-ruler-query".into())
            .spawn(move || {
                let result = range_series_reader_at(&db_path)
                    .and_then(|read| read(snapshot, plugin_id.as_deref()));
                on_done(request_id, result);
            })?;
        self.bg_threads.push(handle);
        Ok(request_id)
    }
}

fn subtract_days(date: Date, days: i64) -> Date {
    date.checked_sub(days.days()).unwrap_or(date)
}

fn days_between(start: Date, end: Date) -> i64 {
    start
        .until(end)
        .map(|span| span.get_days() as i64)
        .unwrap_or(0)
}

/// token 总量。`reasoning` 已含在 `output` 中，不重复计入（pricing.md §2）。
fn sum_tokens(tokens: &TokenCounts) -> u64 {
    tokens
        .input
        .saturating_add(tokens.cache_read)
        .saturating_add(tokens.cache_write_5m)
        .saturating_add(tokens.cache_write_1h)
        .saturating_add(tokens.output)
}

/// 展示币种与当前实时汇率快照，面板与范围尺共用同一换算（ui.md §4.6）。
pub fn money_conversion(money: &MoneySettings) -> (SettingsCurrency, Option<ExchangeRates>) {
    (money.display, current_snapshot().rates)
}

/// 把分币种合计折算为展示币种的纳元金额（原币种 → USD → 展示币种，整数四舍六入五成双）。
/// 从未取得汇率且存在与展示币种不同的非零金额时返回 `None`。
pub fn converted_nano(
    totals: CurrencyTotals,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> Option<i128> {
    let usd = convert_nano_with(
        i128::from(totals.usd_nano),
        SettingsCurrency::Usd,
        display,
        rates,
    )?;
    let cny = convert_nano_with(
        i128::from(totals.cny_nano),
        SettingsCurrency::Cny,
        display,
        rates,
    )?;
    Some(usd.saturating_add(cny))
}

/// 按 ui.md §4.6、§5 格式化分币种合计金额：全体金额按实时汇率折算为展示币种；
/// 从未取得汇率时保持原币种显示。
pub fn format_currency_totals(
    usd_nano: i128,
    cny_nano: i128,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> String {
    format_totals(usd_nano, cny_nano, display, rates)
}

/// 同 [`format_currency_totals`]（全仓统一不生成近似符号）。
pub fn format_currency_totals_plain(
    usd_nano: i128,
    cny_nano: i128,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> String {
    format_totals(usd_nano, cny_nano, display, rates)
}

fn format_totals(
    usd_nano: i128,
    cny_nano: i128,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> String {
    if usd_nano == 0 && cny_nano == 0 {
        return format_nano_money(0, display);
    }
    if let Some(rates) = rates {
        let usd = rates.convert_nano(usd_nano, SettingsCurrency::Usd, display);
        let cny = rates.convert_nano(cny_nano, SettingsCurrency::Cny, display);
        return format_nano_money(usd.saturating_add(cny), display);
    }
    match (usd_nano != 0, cny_nano != 0) {
        (true, false) => format_nano_money(usd_nano, SettingsCurrency::Usd),
        (false, true) => format_nano_money(cny_nano, SettingsCurrency::Cny),
        (true, true) => format!(
            "{} + {}",
            format_nano_money(usd_nano, SettingsCurrency::Usd),
            format_nano_money(cny_nano, SettingsCurrency::Cny)
        ),
        (false, false) => format_nano_money(0, display),
    }
}

/// 将单币种纳元金额折算为展示币种并格式化；从未取得汇率时保持原币种显示。
pub fn format_single_money(
    nano: i128,
    from: SettingsCurrency,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> String {
    match convert_nano_with(nano, from, display, rates) {
        Some(converted) => format_nano_money(converted, display),
        None => format_nano_money(nano, from),
    }
}

/// 按 ui.md §5 格式化金额：币种符号随展示币种，小于 0.01 时显示 4 位小数。
pub fn format_nano_money(nano: i128, currency: SettingsCurrency) -> String {
    let symbol = currency.symbol();
    let sign = if nano < 0 { "-" } else { "" };
    let abs = nano.unsigned_abs();

    if abs > 0 && abs < 10_000_000 {
        let scaled = (abs + 50_000) / 100_000;
        if scaled >= 100 {
            let whole = scaled / 10_000;
            let cents = (scaled / 100) % 100;
            return format!("{sign}{symbol}{whole}.{cents:02}");
        }
        let whole = scaled / 10_000;
        let frac = scaled % 10_000;
        return format!("{sign}{symbol}{whole}.{frac:04}");
    }

    let scaled = (abs + 5_000_000) / 10_000_000;
    let whole = scaled / 100;
    let frac = scaled % 100;
    format!("{sign}{symbol}{whole}.{frac:02}")
}

/// 按 ui.md §5 简写 token 总量（`1.2M`、`38.4K`）。
pub fn format_tokens_short(tokens: u64) -> String {
    if tokens >= 1_000_000_000 {
        let tenths = (u128::from(tokens) + 50_000_000) / 100_000_000;
        return format!("{}.{}B", tenths / 10, tenths % 10);
    }
    if tokens >= 1_000_000 {
        let tenths = (u128::from(tokens) + 50_000) / 100_000;
        if tenths >= 10_000 {
            let b_tenths = (u128::from(tokens) + 50_000_000) / 100_000_000;
            return format!("{}.{}B", b_tenths / 10, b_tenths % 10);
        }
        return format!("{}.{}M", tenths / 10, tenths % 10);
    }
    if tokens >= 1_000 {
        let tenths = (u128::from(tokens) + 50) / 100;
        if tenths >= 10_000 {
            let m_tenths = (u128::from(tokens) + 50_000) / 100_000;
            return format!("{}.{}M", m_tenths / 10, m_tenths % 10);
        }
        return format!("{}.{}K", tenths / 10, tenths % 10);
    }
    tokens.to_string()
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

    use jiff::civil::date;

    use super::*;

    #[test]
    fn first_hourly_selection_keeps_drawn_bars_until_the_worker_returns() {
        use slint::{
            ComponentHandle, Model,
            platform::{
                Platform, PlatformError, WindowAdapter,
                software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
            },
        };
        struct Offscreen(Rc<MinimalSoftwareWindow>);
        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }
        }
        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(Offscreen(adapter))).unwrap();
        let window = ui::MainWindow::new().unwrap();
        let dir =
            std::env::temp_dir().join(format!("pikatok-hourly-dispatch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("test.db");
        drop(store::open(&db).unwrap());
        let at: Timestamp = "2026-12-08T03:40:00Z".parse().unwrap();
        for (previous_selection, selection) in [
            (RangeSelection::Last7Days, RangeSelection::Today),
            (RangeSelection::All, RangeSelection::Last24Hours),
        ] {
            let mut loader = DailySeriesLoader::new(Some(db.clone()));
            let mut ruler = RangeRulerState::new(previous_selection, &MoneySettings::default());
            let previous = RangeSnapshot {
                selection: ruler.selection(),
                at,
            };
            ruler.apply_series(range_series_reader_at(&db).unwrap()(previous, None).unwrap());
            range_chart::sync_chart(&window, &ruler);
            let old_bars: Vec<_> = window.get_chart_bars().iter().collect();
            let heat = window.global::<ui::HeatmapData>();
            let was_heatmap = heat.get_active();
            assert_eq!(was_heatmap, previous_selection == RangeSelection::All);
            let old_cells: Vec<_> = heat.get_cells().iter().collect();
            if !was_heatmap {
                assert_eq!(old_bars.len(), 7);
            }
            ruler.select(selection);
            // 实际保存新预设会通知设置订阅，重绘发生在查询开始之前。
            range_chart::sync_chart(&window, &ruler);
            let snapshot = RangeSnapshot { selection, at };
            let (tx, rx) = std::sync::mpsc::channel();
            loader
                .load_at(
                    &window,
                    &mut ruler,
                    snapshot,
                    |_, _| panic!("首次小时查询不可在界面线程同步读取"),
                    move |id, result| tx.send((thread::current().id(), id, result)).unwrap(),
                )
                .unwrap();
            assert!(!ruler.is_loading() && !window.get_ruler_loading());
            range_chart::sync_chart(&window, &ruler);
            assert_eq!(heat.get_active(), was_heatmap);
            if was_heatmap {
                assert_eq!(heat.get_cells().iter().collect::<Vec<_>>(), old_cells);
            } else {
                assert_eq!(window.get_chart_bars().iter().collect::<Vec<_>>(), old_bars);
            }
            let (worker, id, result) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_ne!(worker, thread::current().id());
            assert_eq!(id, loader.current_request_id());
            let series = result.unwrap();
            assert!(matches!(series.points, RangePoints::Hourly(_, _)));
            let expected = snapshot.resolve(|| Ok(None)).unwrap().hours.unwrap().count;
            ruler.apply_series(series);
            range_chart::sync_chart(&window, &ruler);
            assert!(!heat.get_active());
            assert_eq!(window.get_chart_bars().row_count(), expected);
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn range_changes_notify_listeners_once() {
        let mut state = RangeRulerState::new(RangeSelection::Last7Days, &MoneySettings::default());
        let observed = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&observed);
        state.on_range_changed(move |selection| sink.borrow_mut().push(selection));

        assert!(state.select(RangeSelection::Today));
        assert_eq!(state.selection(), RangeSelection::Today);
        // 同一个按钮再点一次不重复通知
        assert!(!state.select(RangeSelection::Today));
        assert_eq!(*observed.borrow(), vec![RangeSelection::Today]);
    }

    #[test]
    fn rolling_window_reloads_on_in_range_usage() {
        let today = jiff::Zoned::now().date();
        let state = RangeRulerState::new(RangeSelection::Last24Hours, &MoneySettings::default());
        let usage = |d| ChangeSignal::Purged {
            days: [d].into_iter().collect(),
        };
        assert!(state.should_refresh(&usage(today)));
        assert!(state.should_refresh(&usage(today - 1.day())));
        assert!(!state.should_refresh(&usage(today - 7.days())));
    }

    #[test]
    fn change_signal_only_refreshes_the_selected_range() {
        // 固定起止的自定义范围不随当前时刻变化
        let day = date(2026, 12, 7);
        let state = RangeRulerState::new(
            RangeSelection::Custom {
                start: day.at(0, 0, 0, 0),
                end: Some(date(2026, 12, 8).at(0, 0, 0, 0)),
            },
            &MoneySettings::default(),
        );
        let usage = |day| ChangeSignal::Usage {
            plugin_id: "p".into(),
            days: BTreeSet::from([day]),
        };

        assert!(state.should_refresh(&usage(day)));
        // 比较范围内的变更也要重读，更早与更晚的不重读
        assert!(state.should_refresh(&usage(date(2026, 12, 6))));
        assert!(!state.should_refresh(&usage(date(2026, 12, 5))));
        assert!(!state.should_refresh(&usage(date(2026, 12, 8))));

        assert!(state.should_refresh(&ChangeSignal::Repriced));
        assert!(state.should_refresh(&ChangeSignal::RollupRebuilt));
        assert!(state.should_refresh(&ChangeSignal::PluginChanged { id: "p".into() }));
        assert!(state.should_refresh(&ChangeSignal::FileReset {
            plugin_id: "p".into(),
            stream_id: "main".into(),
        }));
    }

    fn sample_rates() -> ExchangeRates {
        ExchangeRates::from_usd_rates(
            jiff::Timestamp::from_millisecond(1_765_326_600_000).unwrap(),
            &[
                (SettingsCurrency::Cny, 7_200_000_000),
                (SettingsCurrency::Eur, 950_000_000),
                (SettingsCurrency::Jpy, 150_000_000_000),
                (SettingsCurrency::Gbp, 780_000_000),
                (SettingsCurrency::Hkd, 7_800_000_000),
                (SettingsCurrency::Twd, 32_000_000_000),
                (SettingsCurrency::Krw, 1_400_000_000_000),
                (SettingsCurrency::Sgd, 1_340_000_000),
            ],
        )
        .unwrap()
    }

    #[test]
    fn money_and_token_formatting_matches_spec() {
        let rates = Some(sample_rates());
        assert_eq!(
            format_nano_money(12_480_000_000, SettingsCurrency::Usd),
            "$12.48"
        );
        assert_eq!(
            format_nano_money(86_200_000_000, SettingsCurrency::Cny),
            "¥86.20"
        );
        assert_eq!(
            format_nano_money(4_200_000, SettingsCurrency::Usd),
            "$0.0042"
        );
        assert_eq!(
            format_nano_money(10_000_000_000, SettingsCurrency::Eur),
            "€10.00"
        );
        assert_eq!(
            format_nano_money(150_000_000_000, SettingsCurrency::Jpy),
            "円150.00"
        );
        assert_eq!(
            format_currency_totals(10_000_000_000, 7_200_000_000, SettingsCurrency::Usd, rates),
            "$11.00"
        );
        assert_eq!(
            format_currency_totals(10_000_000_000, 7_200_000_000, SettingsCurrency::Cny, rates),
            "¥79.20"
        );
        assert_eq!(
            format_currency_totals(10_000_000_000, 0, SettingsCurrency::Eur, rates),
            "€9.50"
        );
        // 从未取得汇率时保持原币种显示
        assert_eq!(
            format_currency_totals(10_000_000_000, 0, SettingsCurrency::Cny, None),
            "$10.00"
        );
        assert_eq!(
            format_currency_totals(0, 7_200_000_000, SettingsCurrency::Usd, None),
            "¥7.20"
        );
        assert_eq!(
            format_currency_totals(10_000_000_000, 7_200_000_000, SettingsCurrency::Eur, None),
            "$10.00 + ¥7.20"
        );
        assert_eq!(format_tokens_short(0), "0");
        assert_eq!(format_tokens_short(999), "999");
        assert_eq!(format_tokens_short(38_400), "38.4K");
        assert_eq!(format_tokens_short(1_200_000), "1.2M");
    }

    #[test]
    fn client_button_amounts_convert_and_omit_approx() {
        let rates = Some(sample_rates());
        assert_eq!(
            format_currency_totals_plain(
                10_000_000_000,
                7_200_000_000,
                SettingsCurrency::Usd,
                rates
            ),
            "$11.00"
        );
        assert_eq!(
            format_currency_totals_plain(0, 86_200_000_000, SettingsCurrency::Cny, rates),
            "¥86.20"
        );
        assert_eq!(
            format_currency_totals_plain(0, 0, SettingsCurrency::Usd, rates),
            "$0.00"
        );
    }

    #[test]
    fn plugin_selection_reports_only_real_changes() {
        let mut state = RangeRulerState::new(RangeSelection::Today, &MoneySettings::default());
        assert_eq!(state.plugin_id(), None);
        assert!(state.set_plugin_id(Some("example".into())));
        assert_eq!(state.plugin_id(), Some("example"));
        assert!(!state.set_plugin_id(Some("example".into())));
        assert!(state.set_plugin_id(None));
        assert_eq!(state.plugin_id(), None);
    }

    #[test]
    fn window_geometry_clamps_to_minimum_dimensions() {
        let geom = WindowGeometry::from_settings(&WindowSettings {
            width: Some(300),
            height: Some(200),
            x: Some(-100),
            y: Some(50),
            maximized: false,
        });
        assert_eq!(geom.width, MIN_WINDOW_WIDTH);
        assert_eq!(geom.height, MIN_WINDOW_HEIGHT);
        assert_eq!(geom.x, Some(-100));
        assert_eq!(geom.y, Some(50));
    }
}
