//! 额度视图的数据接入（ui.md §4.4；dev-ui.md U11）。
//!
//! 读取在后台线程进行，同时只有一个，期间的请求合并为结束后的一次。
//! 折线几何与相对时间在界面线程由缓存数据换算，画布宽度变化与时间走动不重新读取。
//!
//! 装配：启动额度服务前创建 [`QuotaViewFeed`] 并把 `on_started()` 交给服务；视图创建后调用
//! [`Quota::connect_feed`]，额度控制句柄经 `MainViews::set_quota_control` 注入（注入前不显示“刷新”）。

use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::Path,
    rc::{Rc, Weak},
    sync::{Arc, Mutex, MutexGuard},
    thread,
    time::Duration,
};

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use jiff::{SignedDuration, Timestamp, Zoned, tz::TimeZone};
use model::{Account, Decimal, DecimalError, Unit};
use plugin::RegistryError;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use store::{ChangeSignal, DateRange, QuotaSnapshot, QuotaState, StoreError};
use thiserror::Error;

use super::{
    accounts::AccountsTarget,
    format_date_range, format_nano_money,
    ledger::format::plugin_color_index,
    plugin_meta::{PluginMeta, read_plugin_metas},
    ui::{MainWindow, QuotaAccount, QuotaBalanceChart, QuotaData, QuotaWindowChart},
    views::{Navigation, ViewContext, ViewModule},
};
use crate::{
    accounts::manual_order,
    bridge::{Bridge, panel::format_count, panel_quota::quota_error_phrase},
    quota_service::QuotaControl,
    settings::QuotaOrder,
};

/// 相对时间的刷新间隔。
const CLOCK_TICK: Duration = Duration::from_secs(30);
/// 错误原文摘要的最大字符数。
const ERROR_CHARS: usize = 300;
/// 孤立数据点画成的小圆半径（画布坐标）。
const DOT_RADIUS: f64 = 1.0;
/// 两条回满线的最小间距（画布坐标）。
const MARKER_GAP: f64 = 2.0;

#[derive(Default)]
struct Feed {
    /// 已开始查询、结果尚未写入的账户。
    refreshing: BTreeSet<i64>,
    window: Option<slint::Weak<MainWindow>>,
}

/// 额度服务与额度视图之间的“开始刷新”通知；在启动额度服务之前创建。
#[derive(Clone, Default)]
pub struct QuotaViewFeed(Arc<Mutex<Feed>>);

impl QuotaViewFeed {
    pub fn new() -> Self {
        Self::default()
    }

    /// 交给 `QuotaServiceConfig::on_started`。
    pub fn on_started(&self) -> Box<dyn FnMut(i64) + Send> {
        let feed = self.clone();
        Box::new(move |account_id| {
            let window = {
                let mut state = feed.lock();
                state.refreshing.insert(account_id);
                state.window.clone()
            };
            if let Some(window) = window {
                // 事件循环结束后没有需要通知的界面。
                let _ = window.upgrade_in_event_loop(|window| {
                    window.global::<QuotaData>().invoke_redraw();
                });
            }
        })
    }

    fn lock(&self) -> MutexGuard<'_, Feed> {
        self.0.lock().expect("额度刷新状态锁已损坏")
    }
}

#[derive(Debug, Error)]
enum LoadError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Plugins(#[from] RegistryError),
    #[error(transparent)]
    Time(#[from] jiff::Error),
}

/// 一个启用账户读出的原始数据。
struct AccountLoad {
    account: Account,
    meta: PluginMeta,
    state: Option<QuotaState>,
    /// 各项目的最近快照。
    latest: Vec<QuotaSnapshot>,
    /// 所选范围内的快照与各项目在范围前的最后一条，按项目、时间排列。
    history: Vec<QuotaSnapshot>,
}

struct Load {
    range: DateRange,
    accounts: Vec<AccountLoad>,
}

/// 时间轴：所选范围首日零点到末日次日零点。
#[derive(Clone, Copy)]
struct Span {
    from: Timestamp,
    end: Timestamp,
}

fn time_span(range: DateRange, zone: &TimeZone) -> Result<Span, jiff::Error> {
    Ok(Span {
        from: range.start.to_zoned(zone.clone())?.timestamp(),
        end: range.end.tomorrow()?.to_zoned(zone.clone())?.timestamp(),
    })
}

fn load(
    db_path: &Path,
    data_dir: &Path,
    range: DateRange,
    order: QuotaOrder,
) -> Result<Load, LoadError> {
    let span = time_span(range, &TimeZone::system())?;
    let last = span.end.checked_sub(SignedDuration::from_millis(1))?;
    let connection = store::open_read_only(db_path)?;
    let metas = read_plugin_metas(data_dir)?;
    let mut accounts = Vec::new();
    for account in store::query_accounts(&connection)? {
        if !account.enabled {
            continue;
        }
        accounts.push(AccountLoad {
            meta: metas.get(&account.plugin_id),
            state: store::query_quota_state(&connection, account.id)?,
            latest: store::query_quota_snapshots(&connection, account.id)?,
            history: store::query_quota_history(&connection, account.id, span.from, last)?,
            account,
        });
    }
    if order == QuotaOrder::Manual {
        accounts.sort_by_key(|data| manual_order(&data.account));
    }
    Ok(Load { range, accounts })
}

/// 折线画布。
#[derive(Clone, Copy)]
struct Canvas {
    span: Span,
    width: f64,
    height: f64,
}

impl Canvas {
    fn x(self, at: Timestamp) -> f64 {
        let elapsed = at.duration_since(self.span.from).as_secs_f64();
        let total = self.span.end.duration_since(self.span.from).as_secs_f64();
        elapsed / total * self.width
    }

    /// `ratio` 为 0..1，自下而上。
    fn y(self, ratio: f64) -> f64 {
        (1.0 - ratio) * self.height
    }
}

/// 折线上的一个快照。
struct Point {
    at: Timestamp,
    /// 纵轴比例；缺值时折线在此断开。
    ratio: Option<f64>,
    resets_at: Option<Timestamp>,
}

fn push_run(path: &mut String, run: &mut Vec<(f64, f64)>, canvas: Canvas) {
    let Some(&(x, y)) = run.first() else {
        return;
    };
    let dot = run
        .iter()
        .all(|&(next_x, next_y)| (next_x - x).abs() < 1.0 && (next_y - y).abs() < 1.0);
    if dot {
        // 前后都没有连线的点画成小圆，贴边时收进画布。
        let r = DOT_RADIUS;
        let x = x.min(canvas.width - r).max(r);
        let y = y.min(canvas.height - r).max(r);
        let (left, right) = (x - r, x + r);
        path.push_str(&format!(
            "M {left:.1} {y:.1} A {r} {r} 0 1 0 {right:.1} {y:.1} A {r} {r} 0 1 0 {left:.1} {y:.1} "
        ));
    } else {
        for (index, (x, y)) in run.iter().enumerate() {
            let command = if index == 0 { 'M' } else { 'L' };
            path.push_str(&format!("{command} {x:.1} {y:.1} "));
        }
    }
    run.clear();
}

/// 阶梯折线。快照只在变化时写入，因此每个值保持到下一条；回满时刻之后不沿用旧值。
/// `known_until` 是末条的值已确认到的时刻。
fn trace(points: &[Point], known_until: Timestamp, canvas: Canvas) -> String {
    let mut path = String::new();
    let mut run = Vec::new();
    for (index, point) in points.iter().enumerate() {
        let next = points
            .get(index + 1)
            .map_or_else(|| known_until.max(point.at), |next| next.at);
        let reset = point
            .resets_at
            .filter(|&reset| reset > point.at && reset < next);
        let start = point.at.max(canvas.span.from);
        let end = reset.unwrap_or(next).min(canvas.span.end);
        let Some(ratio) = point.ratio.filter(|_| start <= end) else {
            push_run(&mut path, &mut run, canvas);
            continue;
        };
        let y = canvas.y(ratio);
        run.push((canvas.x(start), y));
        run.push((canvas.x(end), y));
        if reset.is_some() {
            push_run(&mut path, &mut run, canvas);
        }
    }
    push_run(&mut path, &mut run, canvas);
    path.trim_end().to_string()
}

/// 回满时刻的竖线。下一条快照在回满前给出了新的数据时，旧的回满时间已作废。
fn markers(points: &[Point], canvas: Canvas) -> String {
    let mut positions: Vec<f64> = points
        .iter()
        .enumerate()
        .filter_map(|(index, point)| {
            let reset = point.resets_at?;
            let superseded = points.get(index + 1).is_some_and(|next| next.at < reset);
            (!superseded && reset >= canvas.span.from && reset <= canvas.span.end)
                .then(|| canvas.x(reset))
        })
        .collect();
    positions.sort_by(f64::total_cmp);
    positions.dedup_by(|next, kept| *next - *kept < MARKER_GAP);
    let height = canvas.height;
    positions
        .iter()
        .map(|x| format!("M {x:.1} 0 L {x:.1} {height:.1}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn amount_text(amount: Decimal, unit: Unit) -> String {
    match unit {
        Unit::Money(currency) => {
            // 定点数的小数位与纳元相同。
            let nano = Decimal::from_integer(1_000_000_000)
                .and_then(|scale| amount.checked_mul(scale))
                .and_then(Decimal::to_integer);
            match nano {
                Ok(nano) => format_nano_money(nano, currency, false),
                Err(_) => amount.to_string(),
            }
        }
        Unit::Credits => crate::tr!("{} 积分", number_text(amount)),
        Unit::Tokens => crate::tr!("{} token", number_text(amount)),
        Unit::Requests => crate::tr!("{} 次", number_text(amount)),
        Unit::Percent => format!("{}%", number_text(amount)),
    }
}

/// 整数部分加千分位，小数部分保留两位以内（截断）。
fn number_text(amount: Decimal) -> String {
    let text = amount.to_string();
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let (sign, digits) = whole
        .strip_prefix('-')
        .map_or(("", whole), |rest| ("-", rest));
    let whole = digits
        .parse::<u64>()
        .map_or_else(|_| digits.to_string(), format_count);
    let fraction = fraction.get(..2).unwrap_or(fraction);
    if fraction.is_empty() {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction}")
    }
}

/// 仅用于绘图几何。
fn plot_value(amount: Decimal) -> f64 {
    amount
        .to_string()
        .parse()
        .expect("定点数文本是合法的浮点数")
}

fn absolute(at: Timestamp, now: &Zoned) -> String {
    let at = at.to_zoned(now.time_zone().clone());
    crate::tr!(
        "{}月{}日 {}",
        at.month(),
        at.day(),
        format!("{:02}:{:02}", at.hour(), at.minute())
    )
}

/// 24 小时内用相对时间，更早显示日期（ui.md §5）。
fn relative(at: Timestamp, now: &Zoned) -> String {
    let seconds = now.timestamp().duration_since(at).as_secs();
    if seconds < 60 {
        crate::tr!("刚刚")
    } else if seconds < 3600 {
        crate::tr!("{} 分钟前", seconds / 60)
    } else if seconds < 86_400 {
        crate::tr!("{} 小时前", seconds / 3600)
    } else {
        let day = at.to_zoned(now.time_zone().clone()).date();
        format_date_range(
            DateRange {
                start: day,
                end: day,
            },
            now.year(),
        )
    }
}

/// 获取时间与来源（decisions.md D58）：快照只在变化时写入，晚于最近一次成功查询的来自本机日志。
fn origin(snapshot_at: Timestamp, fetched: Option<Timestamp>) -> (Timestamp, String) {
    match fetched {
        Some(fetched) if snapshot_at <= fetched => (fetched, crate::tr!("查询")),
        _ => (snapshot_at, crate::tr!("本机日志")),
    }
}

fn origin_text((at, source): (Timestamp, String), now: &Zoned) -> String {
    crate::tr!("获取 {}\n来源 {}", absolute(at, now), source)
}

/// 一个项目的历史与换算所需的上下文。
struct Series<'a> {
    latest: &'a QuotaSnapshot,
    history: Vec<&'a QuotaSnapshot>,
    fetched: Option<Timestamp>,
    canvas: Canvas,
}

impl Series<'_> {
    fn known_until(&self, now: &Zoned) -> Timestamp {
        let confirmed = self
            .fetched
            .map_or(self.latest.at, |fetched| fetched.max(self.latest.at));
        confirmed.min(now.timestamp()).min(self.canvas.span.end)
    }

    fn window(&self, used_ppm: u32, now: &Zoned) -> QuotaWindowChart {
        let latest = self.latest;
        let points: Vec<_> = self
            .history
            .iter()
            .map(|snapshot| Point {
                at: snapshot.at,
                ratio: snapshot
                    .used_ppm
                    .map(|ppm| (f64::from(ppm) / 1_000_000.0).min(1.0)),
                resets_at: snapshot.resets_at,
            })
            .collect();
        let path = trace(&points, self.known_until(now), self.canvas);
        let expired = latest
            .resets_at
            .is_some_and(|reset| reset <= now.timestamp());
        let mut detail = origin_text(origin(latest.at, self.fetched), now);
        if expired && let Some(reset) = latest.resets_at {
            detail = format!("{}\n{detail}", crate::tr!("回满 {}", absolute(reset, now)));
        }
        QuotaWindowChart {
            label: crate::tr!(latest.label.as_deref().unwrap_or(&latest.item)).into(),
            // 向上取整，与面板向下取整的剩余比例互补。
            used: format!("{}%", used_ppm.div_ceil(10_000)).into(),
            stale: expired,
            reset: latest
                .resets_at
                .filter(|_| !expired)
                .map_or_else(String::new, |reset| absolute(reset, now))
                .into(),
            detail: detail.into(),
            has_points: !path.is_empty(),
            path: path.into(),
            marker_path: markers(&points, self.canvas).into(),
        }
    }

    fn balance(
        &self,
        amount: Decimal,
        range: DateRange,
        now: &Zoned,
    ) -> Result<QuotaBalanceChart, DecimalError> {
        let latest = self.latest;
        let zero = Decimal::from_integer(0)?;
        let amounts = || self.history.iter().filter_map(|snapshot| snapshot.amount);
        let low = amounts().fold(zero, Decimal::min);
        let high = amounts().fold(zero, Decimal::max);
        let (bottom, top) = (plot_value(low), plot_value(high));
        let scale = if high > low { top - bottom } else { 1.0 };
        let points: Vec<_> = self
            .history
            .iter()
            .map(|snapshot| Point {
                at: snapshot.at,
                ratio: snapshot
                    .amount
                    .map(|amount| (plot_value(amount) - bottom) / scale),
                resets_at: None,
            })
            .collect();
        let path = trace(&points, self.known_until(now), self.canvas);
        let spent = daily_spent(&self.history, range, now.time_zone())?;
        let most = spent.iter().copied().fold(zero, Decimal::max);
        let heights: Vec<f32> = spent
            .iter()
            .map(|&day| {
                if most > zero {
                    (plot_value(day) / plot_value(most)) as f32
                } else {
                    0.0
                }
            })
            .collect();
        let unit = latest.unit;
        let has_points = !path.is_empty();
        let axis = |value| {
            if has_points {
                amount_text(value, unit)
            } else {
                String::new()
            }
        };
        Ok(QuotaBalanceChart {
            label: match latest.label.as_deref() {
                Some(label) => crate::tr!(label),
                None => crate::tr!("余额"),
            }
            .into(),
            amount: amount_text(amount, unit).into(),
            detail: origin_text(origin(latest.at, self.fetched), now).into(),
            has_points,
            path: path.into(),
            top: if high > low {
                axis(high)
            } else {
                String::new()
            }
            .into(),
            bottom: axis(low).into(),
            spent: ModelRc::from(Rc::new(VecModel::from(heights))),
            spent_top: if most > zero {
                amount_text(most, unit).into()
            } else {
                Default::default()
            },
        })
    }
}

/// 范围内每天的消耗：相邻快照的下降量记在后一条所在日期，充值不抵扣。
fn daily_spent(
    history: &[&QuotaSnapshot],
    range: DateRange,
    zone: &TimeZone,
) -> Result<Vec<Decimal>, DecimalError> {
    let days = (range.end - range.start).get_days() as usize + 1;
    let mut spent = vec![Decimal::from_integer(0)?; days];
    let mut previous: Option<Decimal> = None;
    for snapshot in history {
        let Some(amount) = snapshot.amount else {
            continue;
        };
        if let Some(previous) = previous.replace(amount)
            && previous > amount
        {
            let day = snapshot.at.to_zoned(zone.clone()).date();
            let slot = usize::try_from((day - range.start).get_days())
                .ok()
                .and_then(|index| spent.get_mut(index));
            if let Some(slot) = slot {
                *slot = slot.checked_add(previous.checked_sub(amount)?)?;
            }
        }
    }
    Ok(spent)
}

/// 一个账户的界面数据。
fn account_row(
    data: &AccountLoad,
    range: DateRange,
    canvas: Canvas,
    now: &Zoned,
    refreshing: bool,
) -> Result<QuotaAccount, DecimalError> {
    let state = data.state.as_ref();
    let fetched = state.and_then(|state| state.fetched_at);
    let mut latest: Vec<_> = data.latest.iter().collect();
    latest.sort_by_key(|snapshot| (snapshot.window_minutes.unwrap_or(u32::MAX), &snapshot.item));
    let mut windows = Vec::new();
    let mut balances = Vec::new();
    for snapshot in &latest {
        let series = Series {
            latest: snapshot,
            history: data
                .history
                .iter()
                .filter(|row| row.item == snapshot.item)
                .collect(),
            fetched,
            canvas,
        };
        if let Some(used) = snapshot.used_ppm {
            windows.push(series.window(used, now));
        } else if let Some(amount) = snapshot.amount {
            balances.push(series.balance(amount, range, now)?);
        }
    }

    let newest = latest.iter().map(|snapshot| snapshot.at).max();
    let last = match (newest, fetched) {
        (Some(at), _) => Some(origin(at, fetched)),
        (None, fetched) => fetched.map(|at| (at, crate::tr!("查询"))),
    };
    let error = state.and_then(|state| Some((state.error_kind?, state)));
    let error_at = error.and_then(|(_, state)| state.error_at);
    let message = error
        .and_then(|(_, state)| state.error_message.as_deref())
        .unwrap_or_default();
    let mut summary: String = message.chars().take(ERROR_CHARS).collect();
    if summary.len() < message.len() {
        summary.push('…');
    }
    Ok(QuotaAccount {
        badge: data.meta.badge.as_str().into(),
        color_index: plugin_color_index(&data.account.plugin_id),
        name: data.account.label.as_str().into(),
        plan: state
            .and_then(|state| state.plan.as_deref())
            .unwrap_or_default()
            .into(),
        fetched: last
            .as_ref()
            .map_or_else(String::new, |(at, _)| relative(*at, now))
            .into(),
        fetched_detail: last
            .map_or_else(String::new, |last| origin_text(last, now))
            .into(),
        refreshing,
        error: error
            .map_or_else(String::new, |(kind, _)| quota_error_phrase(kind))
            .into(),
        error_time: error_at
            .map_or_else(String::new, |at| relative(at, now))
            .into(),
        error_time_detail: error_at
            .map_or_else(String::new, |at| absolute(at, now))
            .into(),
        error_message: summary.into(),
        windows: ModelRc::from(Rc::new(VecModel::from(windows))),
        balances: ModelRc::from(Rc::new(VecModel::from(balances))),
    })
}

/// 内容未变时沿用原模型，使界面不重建对应的图表。
fn keep<T: Clone + 'static>(old: &ModelRc<T>, new: &mut ModelRc<T>, same: impl Fn(&T, &T) -> bool) {
    if old.row_count() == new.row_count()
        && old
            .iter()
            .zip(new.iter())
            .all(|(old, new)| same(&old, &new))
    {
        *new = old.clone();
    }
}

fn same_balance(old: &QuotaBalanceChart, new: &QuotaBalanceChart) -> bool {
    let mut new = new.clone();
    keep(&old.spent, &mut new.spent, |old, new| old == new);
    *old == new
}

/// 只改动变化的行，保留滚动位置与键盘焦点。
fn sync_rows(model: &VecModel<QuotaAccount>, rows: Vec<QuotaAccount>) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, mut row) in rows.into_iter().enumerate() {
        let Some(old) = model.row_data(index) else {
            model.push(row);
            continue;
        };
        keep(&old.windows, &mut row.windows, |old, new| old == new);
        keep(&old.balances, &mut row.balances, same_balance);
        if old != row {
            model.set_row_data(index, row);
        }
    }
}

pub struct Quota {
    context: ViewContext,
    rows: Rc<VecModel<QuotaAccount>>,
    data: Option<Load>,
    pending: Option<Receiver<Result<Load, LoadError>>>,
    queued: bool,
    feed: QuotaViewFeed,
    control: Option<QuotaControl>,
    clock: slint::Timer,
    /// 尚未结束的读取线程；释放前等它们结束，避免数据库连接在模块消失后仍被占用。
    bg_threads: Vec<thread::JoinHandle<()>>,
}

impl Drop for Quota {
    fn drop(&mut self) {
        for handle in self.bg_threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Quota {
    /// 在此注册 `QuotaData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let module = Rc::new(RefCell::new(Self {
            context,
            rows: Rc::default(),
            data: None,
            pending: None,
            queued: false,
            feed: QuotaViewFeed::new(),
            control: None,
            clock: slint::Timer::default(),
            bg_threads: Vec::new(),
        }));
        let data = window.global::<QuotaData>();
        data.set_accounts(ModelRc::from(Rc::clone(&module.borrow().rows)));

        let weak = Rc::downgrade(&module);
        data.on_results_ready(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow_mut().poll();
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_redraw(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().render();
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_refresh(move |index| {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().refresh(index);
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_edit(move |index| {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().edit(index);
            }
        });
        module
    }

    /// 接入“开始刷新”通知。`feed` 与交给额度服务 `on_started` 的是同一个。
    pub fn connect_feed<C>(&mut self, feed: &QuotaViewFeed, bridge: &Bridge<C>) {
        self.feed = feed.clone();
        feed.lock().window = Some(self.context.window.clone());
        let finished = feed.clone();
        // 页面不可见时也要结束“刷新中”，因此不经视图分发。
        bridge.on_refresh(move |signal| {
            if let ChangeSignal::QuotaChanged { account_id } = signal {
                finished.lock().refreshing.remove(account_id);
            }
        });
        self.render();
    }

    pub fn set_quota_control(&mut self, control: QuotaControl) {
        self.control = Some(control);
        if let Some(window) = self.context.window.upgrade() {
            window.global::<QuotaData>().set_can_refresh(true);
        }
    }

    fn account_id(&self, index: i32) -> Option<i64> {
        let index = usize::try_from(index).ok()?;
        Some(self.data.as_ref()?.accounts.get(index)?.account.id)
    }

    fn refresh(&self, index: i32) {
        if let (Some(control), Some(account_id)) = (&self.control, self.account_id(index))
            && let Err(error) = control.refresh(account_id)
        {
            eprintln!("请求刷新额度失败：{error}");
        }
    }

    fn edit(&self, index: i32) {
        if let Some(account_id) = self.account_id(index) {
            self.context
                .navigate(Navigation::Accounts(AccountsTarget::Edit(account_id)));
        }
    }

    fn reload(&mut self) {
        if self.pending.is_some() {
            self.queued = true;
            return;
        }
        let (sender, receiver) = bounded(1);
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let range = self.context.range();
        let order = self.context.settings.get().quota.order;
        let window = self.context.window.clone();
        self.bg_threads.retain(|handle| !handle.is_finished());
        let spawned = thread::Builder::new()
            .name("pikatok-quota-view".into())
            .spawn(move || {
                // 接收端随窗口释放。
                let _ = sender.send(load(&db_path, &data_dir, range, order));
                if let Err(error) = window.upgrade_in_event_loop(|window| {
                    window.global::<QuotaData>().invoke_results_ready();
                }) {
                    eprintln!("回填额度数据失败：{error}");
                }
            });
        match spawned {
            Ok(handle) => {
                self.pending = Some(receiver);
                self.bg_threads.push(handle);
            }
            Err(error) => {
                eprintln!("启动额度后台读取失败：{error}");
                self.set_failed();
            }
        }
    }

    fn poll(&mut self) {
        let Some(receiver) = &self.pending else {
            return;
        };
        let result = match receiver.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => None,
        };
        self.pending = None;
        match result {
            Some(Ok(data)) => {
                self.data = Some(data);
                self.render();
            }
            Some(Err(error)) => {
                eprintln!("读取额度数据失败：{error}");
                self.set_failed();
            }
            None => self.set_failed(),
        }
        if std::mem::take(&mut self.queued) {
            self.reload();
        }
    }

    /// 读取失败时保留已显示的内容。
    fn set_failed(&self) {
        if let Some(window) = self.context.window.upgrade() {
            window.global::<QuotaData>().set_failed(true);
        }
    }

    fn render(&self) {
        let (Some(load), Some(window)) = (&self.data, self.context.window.upgrade()) else {
            return;
        };
        let now = Zoned::now();
        let view = window.global::<QuotaData>();
        let rows = time_span(load.range, now.time_zone())
            .map_err(|error| error.to_string())
            .and_then(|span| {
                let canvas = Canvas {
                    span,
                    width: f64::from(view.get_plot_width()),
                    height: f64::from(view.get_plot_height()),
                };
                let refreshing = self.feed.lock().refreshing.clone();
                load.accounts
                    .iter()
                    .map(|data| {
                        let refreshing = refreshing.contains(&data.account.id);
                        account_row(data, load.range, canvas, &now, refreshing)
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|error| error.to_string())
            });
        match rows {
            Ok(rows) => {
                let (start, end) = axis_labels(load.range, now.year());
                view.set_axis_start(start.into());
                view.set_axis_end(end.into());
                sync_rows(&self.rows, rows);
                view.set_failed(false);
                view.set_loaded(true);
            }
            Err(error) => {
                eprintln!("换算额度数据失败：{error}");
                view.set_failed(true);
            }
        }
    }
}

/// 时间轴两端：单日用时刻，多日用日期。
fn axis_labels(range: DateRange, current_year: i16) -> (String, String) {
    if range.start == range.end {
        return ("00:00".to_string(), "24:00".to_string());
    }
    let day = |date| {
        format_date_range(
            DateRange {
                start: date,
                end: date,
            },
            current_year,
        )
    };
    (day(range.start), day(range.end))
}

impl ViewModule for Quota {
    fn activate(&mut self) {
        let window = self.context.window.clone();
        self.clock
            .start(slint::TimerMode::Repeated, CLOCK_TICK, move || {
                if let Some(window) = window.upgrade() {
                    window.global::<QuotaData>().invoke_redraw();
                }
            });
        self.reload();
    }

    fn deactivate(&mut self) {
        self.clock.stop();
    }

    fn range_changed(&mut self, _range: DateRange) {
        self.reload();
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if matches!(
            signal,
            ChangeSignal::QuotaChanged { .. }
                | ChangeSignal::AccountChanged { .. }
                | ChangeSignal::SnapshotsPruned
                | ChangeSignal::PluginChanged { .. }
        ) {
            self.reload();
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn at(hour: i64) -> Timestamp {
        Timestamp::from_second(hour * 3600).unwrap()
    }

    /// 0–100 小时对应 100×100 的画布，坐标即小时数。
    fn canvas() -> Canvas {
        Canvas {
            span: Span {
                from: at(0),
                end: at(100),
            },
            width: 100.0,
            height: 100.0,
        }
    }

    fn point(hour: i64, ratio: f64, reset: Option<i64>) -> Point {
        Point {
            at: at(hour),
            ratio: Some(ratio),
            resets_at: reset.map(at),
        }
    }

    #[test]
    fn line_holds_each_value_until_the_next_and_breaks_at_reset() {
        let points = [
            point(-5, 0.2, None),
            point(10, 0.5, Some(20)),
            point(30, 0.9, None),
        ];
        assert_eq!(
            trace(&points, at(40), canvas()),
            "M 0.0 80.0 L 10.0 80.0 L 10.0 50.0 L 20.0 50.0 M 30.0 10.0 L 40.0 10.0"
        );
        // 范围前就已回满的旧值不画。
        assert_eq!(trace(&[point(-9, 0.4, Some(-1))], at(40), canvas()), "");
    }

    #[test]
    fn isolated_point_is_a_dot_inside_the_canvas() {
        assert_eq!(
            trace(&[point(100, 1.0, None)], at(100), canvas()),
            "M 98.0 1.0 A 1 1 0 1 0 100.0 1.0 A 1 1 0 1 0 98.0 1.0"
        );
    }

    #[test]
    fn markers_skip_reset_times_replaced_before_they_arrived() {
        let points = [
            point(0, 0.1, Some(8)),
            // 回满前数据给出了新的回满时间，旧的 8 作废。
            point(4, 0.2, Some(12)),
            point(20, 0.3, Some(25)),
            point(60, 0.4, Some(130)),
        ];
        assert_eq!(
            markers(&points, canvas()),
            "M 12.0 0 L 12.0 100.0 M 25.0 0 L 25.0 100.0"
        );
    }

    #[test]
    fn daily_spent_counts_decreases_only_on_days_in_range() {
        let snapshot = |hour: i64, amount: &str| QuotaSnapshot {
            item: "balance:wallet".into(),
            at: at(hour),
            label: None,
            used_ppm: None,
            used: None,
            limit: None,
            unit: Unit::Credits,
            window_minutes: None,
            resets_at: None,
            amount: Some(amount.parse().unwrap()),
            total: None,
        };
        let history = [
            snapshot(1, "10"),
            snapshot(25, "7.5"),
            snapshot(26, "20"),
            snapshot(30, "18"),
            snapshot(50, "17"),
        ];
        let range = DateRange {
            start: date(1970, 1, 2),
            end: date(1970, 1, 3),
        };
        let spent = daily_spent(&history.iter().collect::<Vec<_>>(), range, &TimeZone::UTC);
        let spent: Vec<_> = spent.unwrap().iter().map(Decimal::to_string).collect();
        assert_eq!(spent, ["4.5", "1"]);
    }

    #[test]
    fn amounts_follow_unit_formats() {
        let amount = |text: &str| text.parse::<Decimal>().unwrap();
        assert_eq!(number_text(amount("-1234567.456")), "-1,234,567.45");
        assert_eq!(amount_text(amount("1200"), Unit::Credits), "1,200 积分");
    }
}
