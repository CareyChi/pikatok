//! 电量面板读数区与底栏的状态、查询调度与文案（ui.md §3.2 读数区与底栏、§3.3 面板状态）。

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use ingest::ScanProgress;
use jiff::{ToSpan, Zoned, civil::Date, tz::TimeZone};
use model::Currency;
use store::{ChangeSignal, DateRange, PanelSummary, StoreError};

use crate::bridge::main_window::{
    SLOW_QUERY_THRESHOLD, converted_nano, format_currency_totals, format_date_range,
    money_conversion,
};
use crate::settings::Money as MoneySettings;

/// 面板读取失败时的固定错误短语，与范围尺同措辞（ui.md §5）。
pub fn panel_error_text() -> String {
    crate::tr!("读取失败")
}

/// 没有插件发现数据（ui.md §3.3）或今日请求全部未计价时的读数。
pub const PANEL_EMPTY_VALUE: &str = "—";

/// 变更信号对面板读数的影响范围。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelSignal {
    /// 指定日期有新写入的请求。
    Days(BTreeSet<Date>),
    /// 删除、清除或重新计价。
    Full,
}

impl PanelSignal {
    /// 与面板读数无关的变更返回 `None`。
    pub fn from_change(signal: &ChangeSignal) -> Option<Self> {
        match signal {
            ChangeSignal::Usage { days, .. } => Some(Self::Days(days.clone())),
            ChangeSignal::Purged { .. }
            | ChangeSignal::FileReset { .. }
            | ChangeSignal::PricerApplied
            | ChangeSignal::Repriced
            | ChangeSignal::RollupRebuilt => Some(Self::Full),
            _ => None,
        }
    }
}

/// 面板一次读取的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct PanelData {
    /// 今日等价费用、按小时费用与前 7 日日均。
    pub summary: PanelSummary,
    /// 今日未计价请求数。
    pub unpriced_count: u64,
    /// 已写入数据库的请求总数。
    pub total_requests: u64,
}

/// 在新开的只读连接上读取面板数据。
pub fn load_panel_data(
    db_path: &Path,
    today: Date,
    tz: &TimeZone,
) -> Result<PanelData, StoreError> {
    let connection = store::open_read_only(db_path)?;
    let summary = store::query_panel_summary(&connection, today, tz)?;
    let unpriced = store::query_unpriced_summary(
        &connection,
        Some(DateRange {
            start: today,
            end: today,
        }),
    )?;
    let totals = store::query_usage_totals(
        &connection,
        DateRange {
            start: Date::MIN,
            end: today,
        },
        None,
    )?;
    Ok(PanelData {
        summary,
        unpriced_count: unpriced.total,
        total_requests: totals.requests,
    })
}

/// 面板读数区与底栏的一帧界面数据。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PanelFrame {
    /// 今日等价费用；尚未读到时为空。
    pub today_value: String,
    /// 与过去 7 日日均的比较，如 `+18%`；没有日均时为空。
    pub comparison: String,
    /// 24 根小时柱的高度比例。
    pub hourly_ratios: Vec<f32>,
    /// 当前小时。
    pub highlight_hour: i32,
    /// 今日未计价请求数；没有时为空。
    pub unpriced_count: String,
    /// 最近一次读取的相对时间。
    pub updated_text: String,
    /// 悬停时显示的绝对时间。
    pub updated_absolute: String,
    /// 采集是否暂停。
    pub paused: bool,
    /// 读取失败时的固定短语。
    pub error_text: String,
    /// 正在读取或扫描。
    pub refreshing: bool,
    /// 正在导入历史。
    pub importing: bool,
    /// 导入进度（0..1）。
    pub import_ratio: f32,
    /// 已导入的请求数。
    pub imported_requests: String,
}

/// 面板读数区与底栏的状态。
pub struct PanelState {
    data: Option<PanelData>,
    loaded_at: Option<(Instant, Zoned)>,
    loading: bool,
    failed: bool,
    paused: bool,
    import_ratio: Option<f32>,
    scanning: bool,
    display_currency: Currency,
    usd_cny_nano: i128,
}

impl PanelState {
    pub fn new(money: &MoneySettings) -> Self {
        let (display_currency, usd_cny_nano) = money_conversion(money);
        Self {
            data: None,
            loaded_at: None,
            loading: false,
            failed: false,
            paused: false,
            import_ratio: None,
            scanning: false,
            display_currency,
            usd_cny_nano,
        }
    }

    /// 更新显示币种与汇率。
    pub fn update_money_settings(&mut self, money: &MoneySettings) {
        (self.display_currency, self.usd_cny_nano) = money_conversion(money);
    }

    /// 采集暂停状态（托盘“暂停采集”）。
    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// 由扫描进度得出导入与扫描状态：启动阶段（首次导入、重读与补读）显示导入进度，
    /// 之后的全量扫描只算刷新中。
    pub fn set_scan(&mut self, startup_done: bool, progress: &ScanProgress) {
        let files_total = progress.files_total.load(Ordering::Relaxed);
        let files_done = progress.files_done.load(Ordering::Relaxed);
        let bytes_total = progress.bytes_total.load(Ordering::Relaxed);
        let bytes_done = progress.bytes_done.load(Ordering::Relaxed);
        self.import_ratio = (!startup_done && files_total > 0).then(|| {
            if bytes_total > 0 {
                bytes_done as f32 / bytes_total as f32
            } else {
                files_done as f32 / files_total as f32
            }
        });
        self.scanning = startup_done && files_done < files_total;
    }

    /// 开始读取；已有读数保留。
    pub fn begin_load(&mut self) {
        self.loading = true;
    }

    pub fn apply_data(&mut self, data: PanelData, now: Instant, at: Zoned) {
        self.data = Some(data);
        self.loaded_at = Some((now, at));
        self.loading = false;
        self.failed = false;
    }

    /// 读取失败：保留上一次的读数。
    pub fn apply_error(&mut self) {
        self.loading = false;
        self.failed = true;
    }

    /// 没有任何插件发现数据（ui.md §3.3）；导入进行中不算。
    pub fn has_no_data(&self) -> bool {
        self.import_ratio.is_none()
            && self
                .data
                .as_ref()
                .is_some_and(|data| data.total_requests == 0)
    }

    /// 变更是否影响面板：今日与前 7 个完整日；导入中或尚无数据时，任何日期的写入都改变读数区。
    pub fn needs_reload(&self, signal: &PanelSignal, today: Date) -> bool {
        match signal {
            PanelSignal::Full => true,
            PanelSignal::Days(days) => {
                let start = today.saturating_sub(7.days());
                self.import_ratio.is_some()
                    || self
                        .data
                        .as_ref()
                        .is_none_or(|data| data.total_requests == 0)
                    || days.range(start..=today).next().is_some()
            }
        }
    }

    pub fn frame(&self, now: Instant, current_hour: i32) -> PanelFrame {
        let mut frame = PanelFrame {
            highlight_hour: current_hour,
            paused: self.paused,
            refreshing: self.loading || self.scanning,
            importing: self.import_ratio.is_some(),
            import_ratio: self.import_ratio.unwrap_or_default(),
            ..PanelFrame::default()
        };
        if self.failed {
            frame.error_text = panel_error_text();
        }
        if let Some((loaded, at)) = &self.loaded_at {
            frame.updated_text = relative_time(now.saturating_duration_since(*loaded), at);
            frame.updated_absolute = absolute_time(at);
        }
        let Some(data) = &self.data else {
            return frame;
        };
        frame.imported_requests = format_count(data.total_requests);
        if data.unpriced_count > 0 {
            frame.unpriced_count = format_count(data.unpriced_count);
        }
        if data.total_requests == 0 {
            frame.today_value = PANEL_EMPTY_VALUE.to_string();
            return frame;
        }
        let summary = &data.summary;
        // 今日有请求但没有一条可计价时，金额与比较都无从得出。
        if summary.today_requests > 0 && data.unpriced_count >= summary.today_requests {
            frame.today_value = PANEL_EMPTY_VALUE.to_string();
            frame.hourly_ratios = self.hourly_ratios(summary);
            return frame;
        }
        frame.today_value = format_currency_totals(
            i128::from(summary.today_cost.usd_nano),
            i128::from(summary.today_cost.cny_nano),
            self.display_currency,
            self.usd_cny_nano,
        );
        frame.comparison = self.comparison_text(summary);
        frame.hourly_ratios = self.hourly_ratios(summary);
        frame
    }

    /// 与过去 7 日日均的比较，百分比用整数运算（四舍五入）。
    fn comparison_text(&self, summary: &PanelSummary) -> String {
        let today = converted_nano(summary.today_cost, self.display_currency, self.usd_cny_nano);
        let average = converted_nano(
            summary.prev_7d_daily_avg_cost,
            self.display_currency,
            self.usd_cny_nano,
        );
        if average <= 0 {
            return String::new();
        }
        let delta = (today - average) * 100;
        let percent = (delta + delta.signum() * (average / 2)) / average;
        if percent > 0 {
            format!("+{percent}%")
        } else {
            format!("{percent}%")
        }
    }

    /// 24 根小时柱相对当日最高小时的高度比例。
    fn hourly_ratios(&self, summary: &PanelSummary) -> Vec<f32> {
        let values = summary
            .hourly_cost
            .map(|totals| converted_nano(totals, self.display_currency, self.usd_cny_nano));
        let max = values.into_iter().fold(0, i128::max);
        values
            .iter()
            .map(|&value| {
                if max > 0 {
                    (value as f64 / max as f64) as f32
                } else {
                    0.0
                }
            })
            .collect()
    }
}

/// 24 小时内用相对时间，之后用日期（ui.md §5）。
fn relative_time(elapsed: Duration, at: &Zoned) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        crate::tr!("刚刚")
    } else if seconds < 3600 {
        crate::tr!("{} 分钟前", seconds / 60)
    } else if seconds < 86400 {
        crate::tr!("{} 小时前", seconds / 3600)
    } else {
        let day = at.date();
        format_date_range(
            DateRange {
                start: day,
                end: day,
            },
            Zoned::now().year(),
        )
    }
}

fn absolute_time(at: &Zoned) -> String {
    crate::tr!(
        "{}月{}日 {}",
        at.month(),
        at.day(),
        format!("{:02}:{:02}", at.hour(), at.minute())
    )
}

/// 千分位整数。
pub fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

type PanelQuery = Arc<dyn Fn() -> Result<PanelData, StoreError> + Send + Sync>;

/// 面板查询调度：先在界面线程读取，单次超过 16 ms 后改到后台线程。
/// 同时只有一个后台查询，期间的刷新请求合并为查询结束后的一次。
pub struct PanelController {
    pub state: PanelState,
    query: PanelQuery,
    use_background: bool,
    pending: Option<Receiver<Result<PanelData, StoreError>>>,
    queued: bool,
    notify: Arc<dyn Fn() + Send + Sync>,
}

impl PanelController {
    pub fn new(
        money: &MoneySettings,
        query: impl Fn() -> Result<PanelData, StoreError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            state: PanelState::new(money),
            query: Arc::new(query),
            use_background: false,
            pending: None,
            queued: false,
            notify: Arc::new(|| {}),
        }
    }

    /// 后台查询结束、结果可经 [`Self::poll`] 取走时，在查询线程调用 `notify`。
    pub fn with_notify(mut self, notify: impl Fn() + Send + Sync + 'static) -> Self {
        self.notify = Arc::new(notify);
        self
    }

    pub fn reload(&mut self) {
        if self.pending.is_some() {
            self.queued = true;
            return;
        }
        self.state.begin_load();
        if !self.use_background {
            let started = Instant::now();
            let result = (self.query)();
            self.use_background = started.elapsed() > SLOW_QUERY_THRESHOLD;
            self.apply(result);
            return;
        }
        let (tx, rx) = bounded(1);
        let query = Arc::clone(&self.query);
        let notify = Arc::clone(&self.notify);
        let spawned = thread::Builder::new()
            .name("pikatok-panel-query".into())
            .spawn(move || {
                // 接收端随控制器释放时结果丢弃。
                let _ = tx.send(query());
                notify();
            });
        match spawned {
            Ok(_) => self.pending = Some(rx),
            Err(error) => {
                eprintln!("启动面板后台查询失败：{error}");
                self.state.apply_error();
            }
        }
    }

    /// 回填后台查询结果。
    pub fn poll(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        match pending.try_recv() {
            Ok(result) => {
                self.pending = None;
                self.apply(result);
                if std::mem::take(&mut self.queued) {
                    self.reload();
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                self.state.apply_error();
            }
        }
    }

    /// 一批变更信号至多触发一次读取。
    pub fn on_signals(&mut self, signals: impl IntoIterator<Item = PanelSignal>, today: Date) {
        let mut affected = false;
        for signal in signals {
            affected |= self.state.needs_reload(&signal, today);
        }
        if affected {
            self.reload();
        }
    }

    fn apply(&mut self, result: Result<PanelData, StoreError>) {
        match result {
            Ok(data) => self.state.apply_data(data, Instant::now(), Zoned::now()),
            Err(error) => {
                eprintln!("查询面板读数失败：{error}");
                self.state.apply_error();
            }
        }
    }
}

/// 面板读取使用的数据库查询：每次取当时的本地日期。
pub fn database_query(
    db_path: PathBuf,
    tz: TimeZone,
) -> impl Fn() -> Result<PanelData, StoreError> + Send + Sync + 'static {
    move || {
        let today = jiff::Timestamp::now().to_zoned(tz.clone()).date();
        load_panel_data(&db_path, today, &tz)
    }
}
