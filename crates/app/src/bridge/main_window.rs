//! 主窗口外壳与范围尺的桥接状态、日序列查询与窗口尺寸记忆（dev-ui.md U04、ui.md §4.1）。

pub mod accounts;
pub mod alerts;
pub mod general;
pub mod ledger;
pub mod overview;
pub mod plugin_meta;
pub mod plugins;
pub mod pricing;
pub mod profiles;
pub mod quota;
pub mod ui;
pub mod views;

use std::{
    collections::BTreeMap,
    io,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use jiff::{ToSpan, civil::Date};
use model::{Currency, TokenCounts};
use store::{ChangeSignal, CurrencyTotals, DailySeriesPoint, DateRange, StoreError};

use crate::settings::{Currency as SettingsCurrency, Money as MoneySettings, WindowSettings};

/// 主窗口默认逻辑尺寸与最小逻辑尺寸（ui.md §4）。
pub const DEFAULT_WINDOW_WIDTH: u32 = 960;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 640;
pub const MIN_WINDOW_WIDTH: u32 = 760;
pub const MIN_WINDOW_HEIGHT: u32 = 520;

/// 单次界面查询超过该阈值时转入后台线程回填（architecture.md §3）。
pub const SLOW_QUERY_THRESHOLD: Duration = Duration::from_millis(16);

/// 范围尺读取失败时的固定错误短语（ui.md §5）。
pub fn ruler_error_text() -> String {
    crate::tr!("读取失败")
}

const NANO_SCALE: i128 = 1_000_000_000;
const DEFAULT_USD_CNY_NANO: i128 = 7_200_000_000;

/// 范围尺可视跨度：30 / 90 / 365 天（ui.md §4.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulerSpan {
    Days30,
    Days90,
    Days365,
}

impl RulerSpan {
    pub const fn days(self) -> usize {
        match self {
            Self::Days30 => 30,
            Self::Days90 => 90,
            Self::Days365 => 365,
        }
    }

    /// 滚轮向上：缩小跨度（放大细节）。
    pub const fn zoom_in(self) -> Self {
        match self {
            Self::Days365 => Self::Days90,
            Self::Days90 | Self::Days30 => Self::Days30,
        }
    }

    /// 滚轮向下：扩大跨度（缩小细节）。
    pub const fn zoom_out(self) -> Self {
        match self {
            Self::Days30 => Self::Days90,
            Self::Days90 | Self::Days365 => Self::Days365,
        }
    }

    /// 点击跨度标签时循环切换：30 → 90 → 365 → 30。
    pub const fn cycle(self) -> Self {
        match self {
            Self::Days30 => Self::Days90,
            Self::Days90 => Self::Days365,
            Self::Days365 => Self::Days30,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Days30 => "30 天",
            Self::Days90 => "90 天",
            Self::Days365 => "365 天",
        }
    }
}

/// 范围尺快捷范围（ui.md §4.1）。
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

/// 传给 Slint 范围尺的单柱绘制数据。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RulerBarData {
    pub height_ratio: f32,
    pub selected: bool,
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
    span: RulerSpan,
    selected: DateRange,
    active_preset: Option<QuickRange>,
    series: Vec<DailySeriesPoint>,
    loading: bool,
    error: Option<String>,
    display_currency: Currency,
    usd_cny_nano: i128,
    listeners: Vec<RangeListener>,
}

impl RangeRulerState {
    pub fn new(today: Date, money: &MoneySettings) -> Self {
        let default_preset = QuickRange::Last7Days;
        Self {
            today,
            span: RulerSpan::Days90,
            selected: default_preset.resolve(today),
            active_preset: Some(default_preset),
            series: Vec::new(),
            loading: false,
            error: None,
            display_currency: to_model_currency(money.display),
            usd_cny_nano: parse_rate_nano(&money.usd_cny).unwrap_or(DEFAULT_USD_CNY_NANO),
            listeners: Vec::new(),
        }
    }

    /// 更新展示币种与固定汇率设置。
    pub fn update_money_settings(&mut self, money: &MoneySettings) {
        self.display_currency = to_model_currency(money.display);
        self.usd_cny_nano = parse_rate_nano(&money.usd_cny).unwrap_or(DEFAULT_USD_CNY_NANO);
    }

    /// 跨日后更新“今天”；若原选中范围对应快捷范围，则同步推进。
    pub fn set_today(&mut self, today: Date) -> bool {
        if self.today == today {
            return false;
        }
        self.today = today;
        if let Some(preset) = self.active_preset {
            let next = preset.resolve(today);
            if next != self.selected {
                self.selected = next;
                self.notify_listeners();
            }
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

    pub fn span(&self) -> RulerSpan {
        self.span
    }

    pub fn active_preset(&self) -> Option<QuickRange> {
        self.active_preset
    }

    pub fn window_range(&self) -> DateRange {
        DateRange {
            start: subtract_days(self.today, (self.span.days() - 1) as i64),
            end: self.today,
        }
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

    /// 选中快捷范围；返回 `true` 表示可视跨度扩大，需要重查日序列。
    pub fn select_preset(&mut self, preset: QuickRange) -> bool {
        let next = preset.resolve(self.today);
        let mut span_changed = false;
        if next.start < self.window_range().start {
            self.span = RulerSpan::Days90;
            span_changed = true;
        }
        self.active_preset = Some(preset);
        if self.selected != next {
            self.selected = next;
            self.notify_listeners();
        }
        span_changed
    }

    /// 按范围尺柱索引（`0..span.days()`）更新选中范围；支持单击与正反向拖选。
    pub fn select_indices(&mut self, start_idx: usize, end_idx: usize) {
        let max_idx = self.span.days().saturating_sub(1);
        let lo = start_idx.min(end_idx).min(max_idx);
        let hi = start_idx.max(end_idx).min(max_idx);
        let window_start = self.window_range().start;
        let next = DateRange {
            start: add_days(window_start, lo as i64),
            end: add_days(window_start, hi as i64),
        };
        self.active_preset = match_preset(next, self.today);
        if self.selected != next {
            self.selected = next;
            self.notify_listeners();
        }
    }

    /// 滚轮缩放范围尺（`delta < 0` 放大细节至 30 天，`delta > 0` 缩小至 365 天）。
    /// 返回 `true` 表示跨度实际发生变化，需要重新查询日序列。
    pub fn zoom(&mut self, delta: i32) -> bool {
        let next_span = if delta < 0 {
            self.span.zoom_in()
        } else if delta > 0 {
            self.span.zoom_out()
        } else {
            self.span
        };
        self.set_span(next_span)
    }

    /// 循环切换范围尺跨度（30 → 90 → 365 → 30）。
    pub fn cycle_span(&mut self) -> bool {
        self.set_span(self.span.cycle())
    }

    fn set_span(&mut self, next_span: RulerSpan) -> bool {
        if next_span == self.span {
            return false;
        }
        self.span = next_span;
        let win = self.window_range();
        let clamped_start = self.selected.start.clamp(win.start, win.end);
        let clamped_end = self.selected.end.clamp(clamped_start, win.end);
        let clamped = DateRange {
            start: clamped_start,
            end: clamped_end,
        };
        if clamped != self.selected {
            self.selected = clamped;
            self.active_preset = match_preset(clamped, self.today);
            self.notify_listeners();
        }
        true
    }

    /// 判断写线程的变更信号是否影响当前范围尺可视窗口。
    pub fn should_refresh(&self, signal: &ChangeSignal) -> bool {
        let win = self.window_range();
        match signal {
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => {
                days.iter().any(|&day| day >= win.start && day <= win.end)
            }
            ChangeSignal::PricerApplied | ChangeSignal::Repriced | ChangeSignal::RollupRebuilt => {
                true
            }
            _ => false,
        }
    }

    /// 计算范围尺每根日柱的高度比例（0..=1）与选中态；金额计算全部使用整数。
    pub fn bars(&self) -> Vec<RulerBarData> {
        let win = self.window_range();
        let count = self.span.days();
        let mut by_day: BTreeMap<Date, i128> = BTreeMap::new();
        for point in &self.series {
            if point.day < win.start || point.day > win.end {
                continue;
            }
            let cost_nano =
                converted_nano(point.totals.cost, self.display_currency, self.usd_cny_nano);
            *by_day.entry(point.day).or_insert(0) += cost_nano.max(0);
        }

        let max_nano = by_day.values().copied().max().unwrap_or(0);
        let mut bars = Vec::with_capacity(count);
        for offset in 0..count {
            let day = add_days(win.start, offset as i64);
            let nano = by_day.get(&day).copied().unwrap_or(0);
            let height_ratio = if max_nano > 0 && nano > 0 {
                (nano as f64 / max_nano as f64) as f32
            } else {
                0.0
            };
            let selected = day >= self.selected.start && day <= self.selected.end;
            bars.push(RulerBarData {
                height_ratio,
                selected,
            });
        }
        bars
    }

    /// 返回当前选中范围在可视柱数组中的起止索引（闭区间）。
    pub fn selection_indices(&self) -> Option<(usize, usize)> {
        let win = self.window_range();
        if self.selected.end < win.start || self.selected.start > win.end {
            return None;
        }
        let clamped_start = self.selected.start.max(win.start);
        let clamped_end = self.selected.end.min(win.end);
        let start_idx = days_between(win.start, clamped_start) as usize;
        let end_idx = days_between(win.start, clamped_end) as usize;
        Some((start_idx, end_idx))
    }

    /// 格式化所选范围的日期、合计等价费用与 token 总量（ui.md §4.1、§5）。
    pub fn summary_text(&self) -> String {
        let date_label = format_date_range(self.selected, self.today.year());
        let mut requests = 0_u64;
        let mut tokens = 0_u64;
        let mut usd_nano = 0_i128;
        let mut cny_nano = 0_i128;

        for point in &self.series {
            if point.day < self.selected.start || point.day > self.selected.end {
                continue;
            }
            requests = requests.saturating_add(point.totals.requests);
            tokens = tokens.saturating_add(sum_tokens(&point.totals.tokens));
            usd_nano = usd_nano.saturating_add(i128::from(point.totals.cost.usd_nano));
            cny_nano = cny_nano.saturating_add(i128::from(point.totals.cost.cny_nano));
        }

        if requests == 0 && tokens == 0 && usd_nano == 0 && cny_nano == 0 {
            return format!("{date_label} · —");
        }

        let cost_label =
            format_currency_totals(usd_nano, cny_nano, self.display_currency, self.usd_cny_nano);
        let tokens_label = format_tokens_short(tokens);
        format!("{date_label} · {cost_label} · {tokens_label}")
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
}

impl DailySeriesLoader {
    pub fn new(db_path: Option<PathBuf>) -> Self {
        Self {
            db_path,
            next_request_id: 0,
            prefer_background: false,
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
        on_done: impl FnOnce(u64, Result<Vec<DailySeriesPoint>, StoreError>) + Send + 'static,
    ) -> io::Result<u64> {
        let db_path = self
            .db_path
            .clone()
            .ok_or_else(|| io::Error::other("缺少数据库路径，无法执行后台查询"))?;
        let request_id = self.bump_request_id();
        thread::Builder::new()
            .name("pikatok-ruler-query".into())
            .spawn(move || {
                let result = store::open_read_only(&db_path)
                    .and_then(|conn| store::query_daily_series(&conn, range));
                on_done(request_id, result);
            })?;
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

fn add_days(date: Date, days: i64) -> Date {
    date.checked_add(days.days()).unwrap_or(date)
}

fn days_between(start: Date, end: Date) -> i64 {
    start
        .until(end)
        .map(|span| span.get_days() as i64)
        .unwrap_or(0)
}

fn match_preset(range: DateRange, today: Date) -> Option<QuickRange> {
    [
        QuickRange::Today,
        QuickRange::Last7Days,
        QuickRange::Last30Days,
        QuickRange::ThisMonth,
    ]
    .into_iter()
    .find(|preset| preset.resolve(today) == range)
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
            format_nano_money(combined, display, true)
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
    use std::{
        collections::BTreeSet,
        sync::{Arc, Mutex},
    };

    use jiff::civil::date;
    use store::UsageTotals;

    use super::*;

    fn sample_point(
        day: Date,
        requests: u64,
        input: u64,
        usd_nano: i64,
        cny_nano: i64,
    ) -> DailySeriesPoint {
        DailySeriesPoint {
            day,
            totals: UsageTotals {
                requests,
                tokens: TokenCounts {
                    input,
                    cache_read: 0,
                    cache_write_5m: 0,
                    cache_write_1h: 0,
                    output: 0,
                    reasoning: 0,
                },
                cost: CurrencyTotals { usd_nano, cny_nano },
            },
        }
    }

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
    fn ruler_selection_drag_click_and_listener_notification() {
        let today = date(2026, 12, 7);
        let mut state = RangeRulerState::new(today, &MoneySettings::default());
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed);
        state.on_range_changed(move |range| {
            observed_clone.lock().unwrap().push(range);
        });

        // 90 天窗口，索引 89 为今天，索引 83 为 12 月 1 日
        assert_eq!(state.selection_indices(), Some((83, 89)));

        // 单击今天
        state.select_indices(89, 89);
        assert_eq!(state.active_preset(), Some(QuickRange::Today));
        assert_eq!(
            state.selected_range(),
            DateRange {
                start: today,
                end: today,
            }
        );

        // 反向拖选（85 -> 80）自动规范化
        state.select_indices(85, 80);
        assert_eq!(state.active_preset(), None);
        assert_eq!(state.selection_indices(), Some((80, 85)));
        assert_eq!(observed.lock().unwrap().len(), 2);
    }

    #[test]
    fn ruler_zoom_transitions_between_30_90_365_and_clamps_selection() {
        let today = date(2026, 12, 7);
        let mut state = RangeRulerState::new(today, &MoneySettings::default());
        assert_eq!(state.span(), RulerSpan::Days90);

        // 选中 90 天窗口最早的 5 天
        state.select_indices(0, 4);
        assert!(state.zoom(-1));
        assert_eq!(state.span(), RulerSpan::Days30);
        // 缩小至 30 天后，选中范围约束至新窗口内
        let win = state.window_range();
        assert!(state.selected_range().start >= win.start);
        assert!(state.selected_range().end <= win.end);

        // 已在 30 天继续放大不再变化
        assert!(!state.zoom(-1));
        assert!(state.zoom(1));
        assert_eq!(state.span(), RulerSpan::Days90);
        assert!(state.zoom(1));
        assert_eq!(state.span(), RulerSpan::Days365);
        assert!(!state.zoom(1));
    }

    #[test]
    fn change_signal_only_refreshes_overlapping_days() {
        let today = date(2026, 12, 7);
        let state = RangeRulerState::new(today, &MoneySettings::default());
        let win = state.window_range();

        let in_window = BTreeSet::from([win.start]);
        assert!(state.should_refresh(&ChangeSignal::Usage {
            plugin_id: "p".into(),
            days: in_window,
        }));

        let before_window = BTreeSet::from([subtract_days(win.start, 1)]);
        assert!(!state.should_refresh(&ChangeSignal::Usage {
            plugin_id: "p".into(),
            days: before_window,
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
    fn summary_and_bars_reflect_series_and_empty_state() {
        let today = date(2026, 12, 7);
        let mut state = RangeRulerState::new(today, &MoneySettings::default());
        assert_eq!(state.summary_text(), "12月1日 – 12月7日 · —");
        assert_eq!(state.bars().len(), 90);
        assert!(state.bars().iter().all(|b| b.height_ratio == 0.0));

        state.apply_series(vec![
            sample_point(date(2026, 12, 1), 10, 400_000, 24_100_000_000, 0),
            sample_point(date(2026, 12, 7), 20, 800_000, 60_000_000_000, 0),
        ]);
        assert_eq!(state.summary_text(), "12月1日 – 12月7日 · $84.10 · 1.2M");
        let bars = state.bars();
        assert!((bars[89].height_ratio - 1.0).abs() < 1e-5);
        assert!(bars[89].selected);
        assert!(bars[83].height_ratio > 0.3 && bars[83].height_ratio < 0.5);
        assert!(!bars[82].selected);
    }

    #[test]
    fn summary_tokens_count_reasoning_once() {
        let mut state = RangeRulerState::new(date(2026, 12, 7), &MoneySettings::default());
        // output 已含 reasoning（pricing.md §2）：合计为 1000 + 400，不再加 300
        let mut point = sample_point(date(2026, 12, 7), 1, 1_000, 0, 0);
        point.totals.tokens.output = 400;
        point.totals.tokens.reasoning = 300;
        state.apply_series(vec![point]);
        assert!(state.summary_text().ends_with("· 1.4K"));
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
