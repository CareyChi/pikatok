//! 主窗口外壳与范围带的桥接状态、日序列查询与窗口尺寸记忆（dev-ui.md U04、U19；ui.md §4.1）。

pub mod accounts;
pub mod alerts;
pub mod general;
pub mod ledger;
pub mod overview;
pub mod overview_quota;
pub mod plugin_meta;
pub mod plugins;
pub mod pricing;
pub mod profiles;
pub mod quota;
pub mod range_chart;
pub mod sidebar;
pub mod ui;
pub mod views;

use std::{
    io,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use jiff::{ToSpan, civil::Date};
use model::{Currency, TokenCounts};
use store::{ChangeSignal, CurrencyTotals, DailySeriesPoint, DateRange, StoreError};

use crate::settings::{Currency as SettingsCurrency, Money as MoneySettings, WindowSettings};

use self::range_chart::{ChartData, ChartMetric};

/// 主窗口默认逻辑尺寸与最小逻辑尺寸（ui.md §4）。
pub const DEFAULT_WINDOW_WIDTH: u32 = 1160;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 640;
pub const MIN_WINDOW_WIDTH: u32 = 960;
pub const MIN_WINDOW_HEIGHT: u32 = 520;

/// 单次界面查询超过该阈值时转入后台线程回填（architecture.md §3）。
pub const SLOW_QUERY_THRESHOLD: Duration = Duration::from_millis(16);

/// 范围尺读取失败时的固定错误短语（ui.md §5）。
pub fn ruler_error_text() -> String {
    crate::tr!("读取失败")
}

const NANO_SCALE: i128 = 1_000_000_000;
const DEFAULT_USD_CNY_NANO: i128 = 7_200_000_000;

/// 范围带时间范围按钮对应的快捷范围（ui.md §4.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuickRange {
    Today,
    Last7Days,
    Last30Days,
    ThisMonth,
}

impl QuickRange {
    pub fn resolve(self, today: Date) -> DateRange {
        let start = match self {
            Self::Today => today,
            Self::Last7Days => subtract_days(today, 6),
            Self::Last30Days => subtract_days(today, 29),
            Self::ThisMonth => today.first_of_month(),
        };
        DateRange { start, end: today }
    }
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
        let width = settings
            .width
            .unwrap_or(DEFAULT_WINDOW_WIDTH)
            .max(MIN_WINDOW_WIDTH);
        let height = settings
            .height
            .unwrap_or(DEFAULT_WINDOW_HEIGHT)
            .max(MIN_WINDOW_HEIGHT);
        Self {
            width,
            height,
            x: settings.x,
            y: settings.y,
            maximized: settings.maximized,
        }
    }

    pub fn to_settings(self) -> WindowSettings {
        WindowSettings {
            width: Some(self.width.max(MIN_WINDOW_WIDTH)),
            height: Some(self.height.max(MIN_WINDOW_HEIGHT)),
            x: self.x,
            y: self.y,
            maximized: self.maximized,
        }
    }
}

type RangeListener = Box<dyn FnMut(DateRange) + 'static>;

/// 范围尺与共享选中日期范围的状态模型，供概览、账本与后续额度视图订阅。
pub struct RangeRulerState {
    today: Date,
    selected: DateRange,
    active_preset: QuickRange,
    series: Vec<DailySeriesPoint>,
    loading: bool,
    error: Option<String>,
    display_currency: Currency,
    usd_cny_nano: i128,
    /// 侧边栏所选软件；`None` 为“全部”（ui.md §4.1）。
    plugin_id: Option<String>,
    /// 范围带柱状图当前指标（ui.md §4.1）。
    chart_metric: ChartMetric,
    listeners: Vec<RangeListener>,
}

impl RangeRulerState {
    pub fn new(today: Date, money: &MoneySettings) -> Self {
        let default_preset = QuickRange::Last7Days;
        Self {
            today,
            selected: default_preset.resolve(today),
            active_preset: default_preset,
            series: Vec::new(),
            loading: false,
            error: None,
            display_currency: to_model_currency(money.display),
            usd_cny_nano: parse_rate_nano(&money.usd_cny).unwrap_or(DEFAULT_USD_CNY_NANO),
            plugin_id: None,
            chart_metric: ChartMetric::Cost,
            listeners: Vec::new(),
        }
    }

    /// 侧边栏当前选中的软件；`None` 为“全部”。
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

    /// 更新展示币种与固定汇率设置。
    pub fn update_money_settings(&mut self, money: &MoneySettings) {
        self.display_currency = to_model_currency(money.display);
        self.usd_cny_nano = parse_rate_nano(&money.usd_cny).unwrap_or(DEFAULT_USD_CNY_NANO);
    }

    /// 跨日后更新“今天”；选中范围随当前快捷范围同步推进。
    pub fn set_today(&mut self, today: Date) -> bool {
        if self.today == today {
            return false;
        }
        self.today = today;
        let next = self.active_preset.resolve(today);
        if next != self.selected {
            self.selected = next;
            self.notify_listeners();
        }
        true
    }

    /// 当前选中的日期范围，作为概览、账本、额度视图的共享输入。
    pub fn selected_range(&self) -> DateRange {
        self.selected
    }

    /// 订阅选中日期范围变化（供 U05 概览、U06 账本、U11 额度接入）。
    pub fn on_range_changed(&mut self, listener: impl FnMut(DateRange) + 'static) {
        self.listeners.push(Box::new(listener));
    }

    /// 当前生效的时间范围按钮（ui.md §4.1）。
    pub fn active_preset(&self) -> QuickRange {
        self.active_preset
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

    pub fn apply_series(&mut self, series: Vec<DailySeriesPoint>) {
        self.series = series;
        self.loading = false;
        self.error = None;
    }

    pub fn apply_error(&mut self, message: impl Into<String>) {
        self.loading = false;
        self.error = Some(message.into());
    }

    /// 选中时间范围按钮；返回 `true` 表示范围变化，需要重查日序列。
    pub fn select_preset(&mut self, preset: QuickRange) -> bool {
        self.active_preset = preset;
        let next = preset.resolve(self.today);
        if self.selected == next {
            return false;
        }
        self.selected = next;
        self.notify_listeners();
        true
    }

    /// 判断写线程的变更信号是否影响所选范围。
    pub fn should_refresh(&self, signal: &ChangeSignal) -> bool {
        match signal {
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => days
                .iter()
                .any(|&day| day >= self.selected.start && day <= self.selected.end),
            ChangeSignal::PricerApplied | ChangeSignal::Repriced | ChangeSignal::RollupRebuilt => {
                true
            }
            _ => false,
        }
    }

    /// 柱状图当前指标（ui.md §4.1）。
    pub fn chart_metric(&self) -> ChartMetric {
        self.chart_metric
    }

    /// 切换柱状图指标。
    pub fn set_chart_metric(&mut self, metric: ChartMetric) {
        self.chart_metric = metric;
    }

    /// 所选范围内每天一根柱的数据与纵坐标三档，最近的日期在最左（ui.md §4.1）。
    pub fn chart(&self) -> ChartData {
        range_chart::build_chart(
            &self.series,
            self.selected,
            self.chart_metric,
            self.display_currency,
            self.usd_cny_nano,
        )
    }

    fn notify_listeners(&mut self) {
        let range = self.selected;
        for listener in &mut self.listeners {
            listener(range);
        }
    }
}

/// 日序列查询调度器：快速查询（≤ 16 ms）直接走界面线程只读连接，慢查询转后台线程回填。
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

    pub fn current_request_id(&self) -> u64 {
        self.next_request_id
    }

    pub fn bump_request_id(&mut self) -> u64 {
        self.next_request_id = self.next_request_id.wrapping_add(1);
        self.next_request_id
    }

    /// 在只读连接上同步查询日序列；若单次耗时超过 16 ms，后续查询自动切至后台线程。
    pub fn query_sync(
        &mut self,
        query: impl FnOnce() -> Result<Vec<DailySeriesPoint>, StoreError>,
    ) -> Result<(Vec<DailySeriesPoint>, Duration), StoreError> {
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
        range: DateRange,
        plugin_id: Option<String>,
        on_done: impl FnOnce(u64, Result<Vec<DailySeriesPoint>, StoreError>) + Send + 'static,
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
                let result = store::open_read_only(&db_path)
                    .and_then(|conn| store::query_daily_series(&conn, range, plugin_id.as_deref()));
                on_done(request_id, result);
            })?;
        self.bg_threads.push(handle);
        Ok(request_id)
    }
}

fn to_model_currency(currency: SettingsCurrency) -> Currency {
    match currency {
        SettingsCurrency::Usd => Currency::Usd,
        SettingsCurrency::Cny => Currency::Cny,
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

/// 将正十进制汇率字符串解析为纳元定点值（1.0 = 1_000_000_000），纯整数运算。
pub fn parse_rate_nano(text: &str) -> Option<i128> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    let (whole, frac) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || (trimmed.contains('.') && frac.is_empty())
        || frac.len() > 9
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut value = 0_i128;
    for byte in whole
        .bytes()
        .chain(frac.bytes())
        .chain(std::iter::repeat_n(b'0', 9 - frac.len()))
    {
        value = value
            .checked_mul(10)?
            .checked_add(i128::from(byte - b'0'))?;
    }
    (value > 0).then_some(value)
}

/// 展示币种与固定汇率，面板与范围尺共用同一换算（ui.md 3.2 读数区）。
pub fn money_conversion(money: &MoneySettings) -> (Currency, i128) {
    (
        to_model_currency(money.display),
        parse_rate_nano(&money.usd_cny).unwrap_or(DEFAULT_USD_CNY_NANO),
    )
}

/// 把分币种合计换算为展示币种的纳元金额，纯整数运算。
pub fn converted_nano(totals: CurrencyTotals, display: Currency, usd_cny_nano: i128) -> i128 {
    let usd = i128::from(totals.usd_nano);
    let cny = i128::from(totals.cny_nano);
    let rate = usd_cny_nano.max(1);
    match display {
        Currency::Usd => {
            if cny == 0 {
                usd
            } else {
                usd.saturating_add(div_round_nearest(cny.saturating_mul(NANO_SCALE), rate))
            }
        }
        Currency::Cny => {
            if usd == 0 {
                cny
            } else {
                cny.saturating_add(div_round_nearest(usd.saturating_mul(rate), NANO_SCALE))
            }
        }
    }
}

fn div_round_nearest(dividend: i128, divisor: i128) -> i128 {
    let half = divisor / 2;
    if dividend >= 0 {
        (dividend + half) / divisor
    } else {
        (dividend - half) / divisor
    }
}

/// 按 ui.md §3.2、§5 格式化分币种合计金额：单币种原样显示，多币种换算并标 `≈`。
pub fn format_currency_totals(
    usd_nano: i128,
    cny_nano: i128,
    display: Currency,
    usd_cny_nano: i128,
) -> String {
    format_totals(usd_nano, cny_nano, display, usd_cny_nano, true)
}

/// 同 [`format_currency_totals`]，但多币种换算后不标 `≈`（ui.md §4.1 侧边栏金额）。
pub fn format_currency_totals_plain(
    usd_nano: i128,
    cny_nano: i128,
    display: Currency,
    usd_cny_nano: i128,
) -> String {
    format_totals(usd_nano, cny_nano, display, usd_cny_nano, false)
}

fn format_totals(
    usd_nano: i128,
    cny_nano: i128,
    display: Currency,
    usd_cny_nano: i128,
    approx: bool,
) -> String {
    match (usd_nano != 0, cny_nano != 0) {
        (true, false) => format_nano_money(usd_nano, Currency::Usd, false),
        (false, true) => format_nano_money(cny_nano, Currency::Cny, false),
        (false, false) => format_nano_money(0, display, false),
        (true, true) => {
            let totals = CurrencyTotals {
                usd_nano: usd_nano.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
                cny_nano: cny_nano.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
            };
            let combined = converted_nano(totals, display, usd_cny_nano);
            format_nano_money(combined, display, approx)
        }
    }
}

/// 按 ui.md §5 格式化金额：美元 `$12.48`、人民币 `¥86.20`，小于 0.01 时显示 4 位小数。
pub fn format_nano_money(nano: i128, currency: Currency, approx: bool) -> String {
    let symbol = match currency {
        Currency::Usd => "$",
        Currency::Cny => "¥",
    };
    let sign = if nano < 0 { "-" } else { "" };
    let abs = nano.unsigned_abs();
    let suffix = if approx { "≈" } else { "" };

    if abs > 0 && abs < 10_000_000 {
        let scaled = (abs + 50_000) / 100_000;
        if scaled >= 100 {
            let whole = scaled / 10_000;
            let cents = (scaled / 100) % 100;
            return format!("{sign}{symbol}{whole}.{cents:02}{suffix}");
        }
        let whole = scaled / 10_000;
        let frac = scaled % 10_000;
        return format!("{sign}{symbol}{whole}.{frac:04}{suffix}");
    }

    let scaled = (abs + 5_000_000) / 10_000_000;
    let whole = scaled / 100;
    let frac = scaled % 100;
    format!("{sign}{symbol}{whole}.{frac:02}{suffix}")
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

/// 格式化中文日期范围（同一年省略年份，跨年或非本年附年份）。
pub fn format_date_range(range: DateRange, current_year: i16) -> String {
    let show_year = range.start.year() != current_year || range.end.year() != current_year;
    if range.start == range.end {
        return format_single_date(range.start, show_year);
    }
    format!(
        "{} – {}",
        format_single_date(range.start, show_year),
        format_single_date(range.end, show_year)
    )
}

fn format_single_date(date: Date, with_year: bool) -> String {
    if with_year {
        crate::tr!("{}年{}月{}日", date.year(), date.month(), date.day())
    } else {
        crate::tr!("{}月{}日", date.month(), date.day())
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::BTreeSet, rc::Rc};

    use jiff::civil::date;

    use super::*;

    #[test]
    fn quick_presets_resolve_expected_ranges() {
        let today = date(2026, 12, 7);
        assert_eq!(
            QuickRange::Today.resolve(today),
            DateRange {
                start: date(2026, 12, 7),
                end: date(2026, 12, 7),
            }
        );
        assert_eq!(
            QuickRange::Last7Days.resolve(today),
            DateRange {
                start: date(2026, 12, 1),
                end: date(2026, 12, 7),
            }
        );
        assert_eq!(
            QuickRange::Last30Days.resolve(today),
            DateRange {
                start: date(2026, 11, 8),
                end: date(2026, 12, 7),
            }
        );
        assert_eq!(
            QuickRange::ThisMonth.resolve(today),
            DateRange {
                start: date(2026, 12, 1),
                end: date(2026, 12, 7),
            }
        );
    }

    #[test]
    fn presets_notify_listeners_and_follow_the_day_rollover() {
        let today = date(2026, 12, 7);
        let mut state = RangeRulerState::new(today, &MoneySettings::default());
        assert_eq!(state.active_preset(), QuickRange::Last7Days);
        assert_eq!(state.selected_range(), QuickRange::Last7Days.resolve(today));

        let observed = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&observed);
        state.on_range_changed(move |range| sink.borrow_mut().push(range));

        assert!(state.select_preset(QuickRange::Today));
        assert_eq!(state.active_preset(), QuickRange::Today);
        assert_eq!(
            state.selected_range(),
            DateRange {
                start: today,
                end: today
            }
        );
        // 同一个按钮再点一次不重复通知
        assert!(!state.select_preset(QuickRange::Today));

        // 跨日：选中范围随当前按钮推进
        let tomorrow = date(2026, 12, 8);
        assert!(state.set_today(tomorrow));
        assert_eq!(
            state.selected_range(),
            DateRange {
                start: tomorrow,
                end: tomorrow
            }
        );
        assert!(!state.set_today(tomorrow));

        assert_eq!(
            *observed.borrow(),
            vec![
                DateRange {
                    start: today,
                    end: today
                },
                DateRange {
                    start: tomorrow,
                    end: tomorrow
                },
            ]
        );
    }

    #[test]
    fn change_signal_only_refreshes_the_selected_range() {
        let today = date(2026, 12, 7);
        let mut state = RangeRulerState::new(today, &MoneySettings::default());
        state.select_preset(QuickRange::Today);

        assert!(state.should_refresh(&ChangeSignal::Usage {
            plugin_id: "p".into(),
            days: BTreeSet::from([today]),
        }));

        let yesterday = subtract_days(today, 1);
        assert!(!state.should_refresh(&ChangeSignal::Usage {
            plugin_id: "p".into(),
            days: BTreeSet::from([yesterday]),
        }));

        assert!(state.should_refresh(&ChangeSignal::Repriced));
        assert!(state.should_refresh(&ChangeSignal::RollupRebuilt));
        assert!(!state.should_refresh(&ChangeSignal::PluginChanged { id: "p".into() }));
    }

    #[test]
    fn money_and_token_formatting_matches_spec() {
        assert_eq!(
            format_nano_money(12_480_000_000, Currency::Usd, false),
            "$12.48"
        );
        assert_eq!(
            format_nano_money(86_200_000_000, Currency::Cny, false),
            "¥86.20"
        );
        assert_eq!(
            format_nano_money(4_200_000, Currency::Usd, false),
            "$0.0042"
        );
        assert_eq!(
            format_currency_totals(10_000_000_000, 7_200_000_000, Currency::Usd, 7_200_000_000),
            "$11.00≈"
        );
        assert_eq!(
            format_currency_totals(10_000_000_000, 7_200_000_000, Currency::Cny, 7_200_000_000),
            "¥79.20≈"
        );
        assert_eq!(format_tokens_short(0), "0");
        assert_eq!(format_tokens_short(999), "999");
        assert_eq!(format_tokens_short(38_400), "38.4K");
        assert_eq!(format_tokens_short(1_200_000), "1.2M");
    }

    #[test]
    fn sidebar_amounts_omit_the_approx_marker() {
        assert_eq!(
            format_currency_totals_plain(
                10_000_000_000,
                7_200_000_000,
                Currency::Usd,
                7_200_000_000
            ),
            "$11.00"
        );
        assert_eq!(
            format_currency_totals_plain(0, 86_200_000_000, Currency::Cny, 7_200_000_000),
            "¥86.20"
        );
        assert_eq!(
            format_currency_totals_plain(0, 0, Currency::Usd, 7_200_000_000),
            "$0.00"
        );
    }

    #[test]
    fn plugin_selection_reports_only_real_changes() {
        let mut state = RangeRulerState::new(date(2026, 12, 7), &MoneySettings::default());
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
