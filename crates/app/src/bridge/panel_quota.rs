//! 电量面板额度区与托盘电量图标的数据、文案与装配（ui.md §3.1、§3.2 额度区；dev-ui.md U10）。
//!
//! 读取在后台线程完成（账户、额度状态、快照、插件清单与今日费用），结果送回界面线程排版。
//! 后台线程平时阻塞在请求通道上，只在下一个回满时刻与本地零点各醒一次，不做轮询。

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    io,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use jiff::{Timestamp, ToSpan, Unit as TimeUnit, Zoned};
use model::{Account, Currency, Decimal, QuotaErrorKind, Unit};
use slint::{ComponentHandle, ModelRc, PhysicalPosition, VecModel, WindowPosition};
use store::{ChangeSignal, QuotaSnapshot, QuotaState};

use crate::accounts::manual_order;
use crate::bridge::Bridge;
use crate::bridge::main_window::{
    format_nano_money,
    ledger::format::plugin_color_index,
    plugin_meta::{PluginMeta, PluginMetas, read_plugin_metas},
    ui::{PanelWindow, QuotaBalanceRow, QuotaGroup, QuotaTone, QuotaWindowRow, Theme},
};
use crate::bridge::panel::{PanelState, format_count, load_panel_data, panel_error_text};
use crate::platform::{PANEL_LOGICAL_WIDTH, PhysicalRect, PhysicalSize, resolve_panel_position};
use crate::settings::{Money as MoneySettings, QuotaOrder};
use crate::tray::{TrayHandle, TrayIconArt};

const FULL_PPM: u32 = 1_000_000;
/// 剩余不足 10% 用 `low` 色。
const LOW_PPM: u32 = 100_000;
const CELL_PPM: u32 = FULL_PPM / 10;
/// 悬停详情里错误原文的最大字符数。
const ERROR_DETAIL_CHARS: usize = 200;
/// 托盘提示里账户名与窗口名的最大字符数。
const TOOLTIP_NAME_CHARS: usize = 16;

/// 额度错误的固定短语（ui.md §5），面板与其他视图共用。
pub fn quota_error_phrase(kind: QuotaErrorKind) -> String {
    match kind {
        QuotaErrorKind::CredentialMissing => crate::tr!("凭据缺失"),
        QuotaErrorKind::CredentialExpired => crate::tr!("凭据已过期"),
        QuotaErrorKind::CredentialRejected => crate::tr!("凭据被拒绝"),
        QuotaErrorKind::RateLimited => crate::tr!("请求过于频繁"),
        QuotaErrorKind::HostNotAllowed => crate::tr!("主机不允许"),
        QuotaErrorKind::Network => crate::tr!("网络错误"),
        QuotaErrorKind::HttpStatus => crate::tr!("HTTP 错误"),
        QuotaErrorKind::Rejected => crate::tr!("服务端返回失败"),
        QuotaErrorKind::BadInput => crate::tr!("输入无效"),
        QuotaErrorKind::BadResponse => crate::tr!("响应无法解析"),
    }
}

/// 一个启用账户读出的原始数据。
#[derive(Debug)]
pub struct AccountData {
    pub account: Account,
    pub meta: PluginMeta,
    /// 从未主动查询（只有被动额度或刚添加）时为 `None`。
    pub state: Option<QuotaState>,
    /// 各项目的最近快照。
    pub snapshots: Vec<QuotaSnapshot>,
    /// 余额项目的可用天数估算（`store::query_balance_days_left`）；无从估算的项目不在其中。
    pub days_left: BTreeMap<String, u32>,
}

/// 读取全部启用账户的额度数据。
pub fn load_accounts(
    db_path: &Path,
    metas: &PluginMetas,
    now: Timestamp,
) -> Result<Vec<AccountData>, store::StoreError> {
    let connection = store::open_read_only(db_path)?;
    let mut accounts = Vec::new();
    for account in store::query_accounts(&connection)? {
        if !account.enabled {
            continue;
        }
        let snapshots = store::query_quota_snapshots(&connection, account.id)?;
        let mut days_left = BTreeMap::new();
        for snapshot in snapshots
            .iter()
            .filter(|snapshot| snapshot.amount.is_some())
        {
            let days =
                store::query_balance_days_left(&connection, account.id, &snapshot.item, now)?;
            if let Some(days) = days {
                days_left.insert(snapshot.item.clone(), days);
            }
        }
        accounts.push(AccountData {
            meta: metas.get(&account.plugin_id),
            state: store::query_quota_state(&connection, account.id)?,
            snapshots,
            days_left,
            account,
        });
    }
    Ok(accounts)
}

/// 电量格颜色档位（ui.md §3.2）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Charge,
    Ahead,
    Low,
    /// 回满时间已过、尚无新数据。
    Stale,
}

/// 额度区一个窗口行。
#[derive(Debug, Clone, PartialEq)]
pub struct WindowView {
    pub label: String,
    pub remaining_ppm: u32,
    pub tone: Tone,
    /// 窗口剩余时间比例。
    pub tick: Option<f32>,
    pub percent: String,
    pub reset: String,
    pub detail: String,
}

impl WindowView {
    /// 10 格各自的点亮比例，左起点亮。
    pub fn fills(&self) -> Vec<f32> {
        (0..10)
            .map(|cell| {
                self.remaining_ppm
                    .saturating_sub(cell * CELL_PPM)
                    .min(CELL_PPM) as f32
                    / CELL_PPM as f32
            })
            .collect()
    }
}

/// 额度区一项余额。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceView {
    pub amount: String,
    pub estimate: String,
    pub detail: String,
}

/// 额度区一个账户组。
#[derive(Debug, Clone, PartialEq)]
pub struct GroupView {
    pub account_id: i64,
    pub badge: String,
    pub color_index: i32,
    pub name: String,
    pub plan: String,
    /// 账户使用 `http://` 地址（plugin-spec.md §6.4）。
    pub unencrypted: bool,
    pub error: String,
    pub error_detail: String,
    pub windows: Vec<WindowView>,
    pub balances: Vec<BalanceView>,
}

impl GroupView {
    fn inline_balance(&self) -> bool {
        self.windows.is_empty() && self.balances.len() == 1
    }

    /// 排序依据：未过期窗口中最少的剩余比例；没有时排在最后。
    fn tightest(&self) -> u32 {
        self.windows
            .iter()
            .filter(|window| window.tone != Tone::Stale)
            .map(|window| window.remaining_ppm)
            .min()
            .unwrap_or(u32::MAX)
    }
}

/// 额度区内容：按剩余比例升序（最紧张的在最上）或手动顺序。
pub fn quota_groups(accounts: &[AccountData], now: &Zoned, order: QuotaOrder) -> Vec<GroupView> {
    let mut groups: Vec<_> = accounts
        .iter()
        .map(|data| (manual_order(&data.account), group_view(data, now)))
        .collect();
    match order {
        QuotaOrder::Remaining => {
            groups.sort_by_key(|((_, sort, id), group)| (group.tightest(), *sort, *id));
        }
        QuotaOrder::Manual => groups.sort_by_key(|(manual, _)| *manual),
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

fn group_view(data: &AccountData, now: &Zoned) -> GroupView {
    let state = data.state.as_ref();
    let fetched = state.and_then(|state| state.fetched_at);
    let mut snapshots: Vec<_> = data.snapshots.iter().collect();
    snapshots.sort_by_key(|snapshot| (snapshot.window_minutes.unwrap_or(u32::MAX), &snapshot.item));
    let mut windows = Vec::new();
    let mut balances = Vec::new();
    for snapshot in snapshots {
        // 来源按 decisions.md D58 判定：快照只在变化时写入，晚于最近一次成功查询的来自本机日志。
        let (at, source) = match fetched {
            Some(fetched) if snapshot.at <= fetched => (fetched, crate::tr!("查询")),
            _ => (snapshot.at, crate::tr!("本机日志")),
        };
        let origin = crate::tr!("获取 {}\n来源 {}", absolute(at, now), source);
        if let Some(used) = snapshot.used_ppm {
            windows.push(window_view(snapshot, used, &origin, now));
        } else if let Some(amount) = snapshot.amount {
            // 余额名是清单中的显示文字，同样按原文整串查找。
            let label = snapshot
                .label
                .as_deref()
                .map_or_else(String::new, |label| format!("{}\n", crate::tr!(label)));
            balances.push(BalanceView {
                amount: amount_text(amount, snapshot.unit),
                estimate: data
                    .days_left
                    .get(&snapshot.item)
                    .map_or_else(String::new, |days| crate::tr!("按 7 日均约 {} 天", days)),
                detail: format!("{label}{origin}"),
            });
        }
    }
    let (error, error_detail) = state
        .and_then(|state| Some((state.error_kind?, state)))
        .map_or_else(Default::default, |(kind, state)| {
            (quota_error_phrase(kind), error_detail(state, now))
        });
    GroupView {
        account_id: data.account.id,
        badge: data.meta.badge.clone(),
        color_index: plugin_color_index(&data.account.plugin_id),
        name: data.account.label.clone(),
        plan: state
            .and_then(|state| state.plan.clone())
            .unwrap_or_default(),
        unencrypted: data.account.inputs.values().any(|value| {
            value
                .get(..7)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        }),
        error,
        error_detail,
        windows,
        balances,
    }
}

/// 窗口剩余比例（ppm）；用量超过上限时为 0。
pub(crate) fn remaining_ppm(used_ppm: u32) -> u32 {
    FULL_PPM.saturating_sub(used_ppm)
}

/// 回满时间已过、尚无新数据。
pub(crate) fn window_expired(snapshot: &QuotaSnapshot, now: Timestamp) -> bool {
    snapshot.resets_at.is_some_and(|reset| reset <= now)
}

fn window_view(snapshot: &QuotaSnapshot, used: u32, origin: &str, now: &Zoned) -> WindowView {
    // 窗口名是清单中的显示文字，同样按原文整串查找。
    let label = crate::tr!(snapshot.label.as_deref().unwrap_or(&snapshot.item));
    let remaining = remaining_ppm(used);
    let now_at = now.timestamp();
    let expired = window_expired(snapshot, now_at);
    let tick = match (snapshot.resets_at, snapshot.window_minutes) {
        (Some(reset), Some(minutes)) if !expired && minutes > 0 => {
            let left = reset.duration_since(now_at).as_secs_f32();
            Some((left / (minutes as f32 * 60.0)).clamp(0.0, 1.0))
        }
        _ => None,
    };
    let tone = if expired {
        Tone::Stale
    } else if remaining < LOW_PPM {
        Tone::Low
    } else if tick.is_some_and(|tick| (remaining as f32) < tick * FULL_PPM as f32) {
        Tone::Ahead
    } else {
        Tone::Charge
    };
    let reset_line = snapshot.resets_at.map_or_else(String::new, |reset| {
        format!("{}\n", crate::tr!("回满 {}", absolute(reset, now)))
    });
    WindowView {
        remaining_ppm: remaining,
        tone,
        tick,
        // 向下取整，不高报剩余量。
        percent: format!("{}%", remaining / 10_000),
        reset: snapshot
            .resets_at
            .filter(|_| !expired)
            .map_or_else(String::new, |reset| reset_text(reset, now)),
        detail: format!("{label}\n{reset_line}{origin}"),
        label,
    }
}

fn error_detail(state: &QuotaState, now: &Zoned) -> String {
    let mut lines = Vec::new();
    if let Some(message) = state
        .error_message
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        lines.push(clip(message, ERROR_DETAIL_CHARS));
    }
    if let Some(at) = state.error_at {
        lines.push(crate::tr!("失败 {}", absolute(at, now)));
    }
    if let Some(at) = state.fetched_at {
        lines.push(crate::tr!("获取 {}", absolute(at, now)));
    }
    lines.join("\n")
}

fn clip(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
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

/// 24 小时内显示倒计时，7 天内显示星期，更远显示日期。
fn reset_text(reset: Timestamp, now: &Zoned) -> String {
    let seconds = reset.duration_since(now.timestamp()).as_secs();
    if seconds < 86_400 {
        let minutes = (seconds.max(0) + 59) / 60;
        let minutes = minutes.max(1);
        return crate::tr!("{}:{} 后", minutes / 60, format!("{:02}", minutes % 60));
    }
    let date = reset.to_zoned(now.time_zone().clone()).date();
    let days = now
        .date()
        .until((TimeUnit::Day, date))
        .map_or(i32::MAX, |span| span.get_days());
    if days < 7 {
        match date.weekday().to_monday_zero_offset() {
            0 => crate::tr!("周一"),
            1 => crate::tr!("周二"),
            2 => crate::tr!("周三"),
            3 => crate::tr!("周四"),
            4 => crate::tr!("周五"),
            5 => crate::tr!("周六"),
            _ => crate::tr!("周日"),
        }
    } else {
        crate::tr!("{}月{}日", date.month(), date.day())
    }
}

fn amount_text(amount: Decimal, unit: Unit) -> String {
    match unit {
        Unit::Money(currency) => money_text(amount, currency),
        Unit::Credits => crate::tr!("{} 积分", number_text(amount)),
        Unit::Tokens => crate::tr!("{} token", number_text(amount)),
        Unit::Requests => crate::tr!("{} 次", number_text(amount)),
        Unit::Percent => crate::tr!("{}%", number_text(amount)),
    }
}

fn money_text(amount: Decimal, currency: Currency) -> String {
    // 定点数的小数位与纳元相同。
    let nano = Decimal::from_integer(1_000_000_000)
        .and_then(|scale| amount.checked_mul(scale))
        .and_then(Decimal::to_integer);
    match nano {
        Ok(nano) => format_nano_money(nano, currency, false),
        Err(_) => amount.to_string(),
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

/// 托盘图标档位与悬停提示（ui.md §3.1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraySummary {
    /// 剩余最少的窗口；没有可用的窗口数据时为 `None`，托盘显示静态标志。
    pub level: Option<(u32, Tone)>,
    pub tooltip: String,
}

/// 取剩余最少的两个窗口；回满时间已过的窗口不参与。`today_cost` 为空时不写费用。
pub fn tray_summary(groups: &[GroupView], today_cost: &str) -> TraySummary {
    let mut windows: Vec<_> = groups
        .iter()
        .flat_map(|group| group.windows.iter().map(move |window| (group, window)))
        .filter(|(_, window)| window.tone != Tone::Stale)
        .collect();
    windows.sort_by_key(|(_, window)| window.remaining_ppm);
    let level = windows
        .first()
        .map(|(_, window)| (window.remaining_ppm, window.tone));
    let mut parts: Vec<_> = windows
        .iter()
        .take(2)
        .map(|(group, window)| {
            crate::tr!(
                "{} {} {}",
                clip(&group.name, TOOLTIP_NAME_CHARS),
                clip(&window.label, TOOLTIP_NAME_CHARS),
                window.percent
            )
        })
        .collect();
    if !today_cost.is_empty() {
        parts.push(crate::tr!("今日 {}", today_cost));
    }
    let tooltip = if parts.is_empty() {
        "pikatok".to_string()
    } else {
        parts.join(" · ")
    };
    TraySummary { level, tooltip }
}

enum Request {
    /// 账户或快照变化。
    Reload,
    /// 用量或价格变化，今日费用需要重算。
    Cost,
    Started(i64),
    Finished(i64),
    Money(MoneySettings),
}

/// 额度服务与界面之间的请求通道；在启动额度服务之前创建。
pub struct QuotaFeed {
    sender: Sender<Request>,
    requests: Receiver<Request>,
}

impl Default for QuotaFeed {
    fn default() -> Self {
        let (sender, requests) = unbounded();
        Self { sender, requests }
    }
}

impl QuotaFeed {
    pub fn new() -> Self {
        Self::default()
    }

    /// 交给 `QuotaServiceConfig::on_started`。
    pub fn on_started(&self) -> Box<dyn FnMut(i64) + Send> {
        let sender = self.sender.clone();
        Box::new(move |id| {
            // 接收端随界面退出释放。
            let _ = sender.send(Request::Started(id));
        })
    }
}

/// 装配参数。
pub struct QuotaUiConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub money: MoneySettings,
}

/// 后台线程送回界面线程的一次读取结果。
struct Update {
    /// 读取失败时为 `None`，界面保留上一次的内容。
    accounts: Option<Vec<AccountData>>,
    today_cost: String,
    refreshing: bool,
}

struct Loader {
    data_dir: PathBuf,
    db_path: PathBuf,
    money: MoneySettings,
    refreshing: HashSet<i64>,
    metas: Option<PluginMetas>,
}

impl Loader {
    fn run(mut self, requests: &Receiver<Request>, deliver: impl Fn(Update)) {
        let mut wake_at: Option<Instant> = None;
        // 启动后先读一次。
        let mut first = Some(Request::Reload);
        loop {
            let request = match (first.take(), wake_at) {
                (Some(request), _) => request,
                (None, Some(deadline)) => match requests.recv_deadline(deadline) {
                    Ok(request) => request,
                    Err(RecvTimeoutError::Timeout) => Request::Cost,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                (None, None) => match requests.recv() {
                    Ok(request) => request,
                    Err(_) => break,
                },
            };
            self.handle(request);
            for request in requests.try_iter() {
                self.handle(request);
            }
            let (update, next) = self.load(&Zoned::now());
            wake_at = next.map(|wait| Instant::now() + wait);
            deliver(update);
        }
    }

    fn handle(&mut self, request: Request) {
        match request {
            Request::Cost => {}
            Request::Reload => self.metas = None,
            Request::Started(id) => {
                self.refreshing.insert(id);
            }
            Request::Finished(id) => {
                self.refreshing.remove(&id);
            }
            Request::Money(money) => self.money = money,
        }
    }

    /// 读取一次，并给出下次需要自行醒来的间隔（最近的回满时刻或本地零点）。
    fn load(&mut self, now: &Zoned) -> (Update, Option<Duration>) {
        if self.metas.is_none() {
            match read_plugin_metas(&self.data_dir) {
                Ok(metas) => self.metas = Some(metas),
                Err(error) => eprintln!("读取插件清单失败：{error}"),
            }
        }
        let metas = self.metas.clone().unwrap_or_default();
        let accounts = load_accounts(&self.db_path, &metas, now.timestamp())
            .inspect_err(|error| eprintln!("查询额度失败：{error}"))
            .ok();
        if let Some(accounts) = &accounts {
            // 查询途中删除或停用的账户不会再有结束信号。
            self.refreshing
                .retain(|id| accounts.iter().any(|data| data.account.id == *id));
        }
        let next = next_wake(accounts.as_deref().unwrap_or_default(), now);
        let update = Update {
            today_cost: self.today_cost(now),
            refreshing: !self.refreshing.is_empty(),
            accounts,
        };
        (update, next)
    }

    /// 今日等价费用，口径与面板读数一致。
    fn today_cost(&self, now: &Zoned) -> String {
        match load_panel_data(&self.db_path, now.date(), now.time_zone()) {
            Ok(data) => {
                let mut state = PanelState::new(&self.money);
                let instant = Instant::now();
                state.apply_data(data, instant, now.clone());
                state.frame(instant, 0).today_value
            }
            Err(error) => {
                eprintln!("查询今日费用失败：{error}");
                String::new()
            }
        }
    }
}

fn next_wake(accounts: &[AccountData], now: &Zoned) -> Option<Duration> {
    let midnight = now
        .date()
        .checked_add(1.day())
        .ok()
        .and_then(|date| date.to_zoned(now.time_zone().clone()).ok())
        .map(|zoned| zoned.timestamp());
    accounts
        .iter()
        .flat_map(|data| &data.snapshots)
        .filter_map(|snapshot| snapshot.resets_at)
        .chain(midnight)
        .filter(|at| *at > now.timestamp())
        .min()
        .map(|at| {
            Duration::try_from(at.duration_since(now.timestamp())).unwrap_or_default()
                + Duration::from_secs(1)
        })
}

struct UiState {
    panel: slint::Weak<PanelWindow>,
    tray: Option<Rc<TrayHandle>>,
    requests: Sender<Request>,
    accounts: Vec<AccountData>,
    /// 至少成功读到过一次账户列表。
    ready: bool,
    failed: bool,
    today_cost: String,
    refreshing: bool,
    order: QuotaOrder,
    anchor: Option<PhysicalRect>,
    shown: Option<Vec<GroupView>>,
    shown_tray: Option<(TrayIconArt, String)>,
}

impl UiState {
    fn apply(&mut self, update: Update) {
        self.failed = update.accounts.is_none();
        if let Some(accounts) = update.accounts {
            self.accounts = accounts;
            self.ready = true;
        }
        self.today_cost = update.today_cost;
        self.refreshing = update.refreshing;
        self.render();
    }

    fn render(&mut self) {
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let groups = quota_groups(&self.accounts, &Zoned::now(), self.order);
        show_quota(
            &panel,
            self.ready,
            self.failed,
            self.refreshing,
            // 与上次相同则不换模型，保住悬停与滚动位置。
            (self.shown.as_ref() != Some(&groups)).then_some(groups.as_slice()),
        );
        self.render_tray(&panel, &groups);
        self.shown = Some(groups);
    }

    fn render_tray(&mut self, panel: &PanelWindow, groups: &[GroupView]) {
        let Some(tray) = &self.tray else {
            return;
        };
        let summary = tray_summary(groups, &self.today_cost);
        let theme = panel.global::<Theme>();
        let art = tray_art(&theme, summary.level);
        let next = (art, summary.tooltip);
        if self.shown_tray.as_ref() == Some(&next) {
            return;
        }
        match tray.set_status(next.0, &next.1) {
            Ok(()) => self.shown_tray = Some(next),
            Err(error) => eprintln!("{error}"),
        }
    }
}

/// 按主题变量取托盘图标颜色。
pub fn tray_art(theme: &Theme<'_>, level: Option<(u32, Tone)>) -> TrayIconArt {
    let rgb = |color: slint::Color| [color.red(), color.green(), color.blue()];
    let frame = rgb(theme.get_text_dim());
    match level {
        None => TrayIconArt::Mark {
            frame,
            accent: rgb(theme.get_charge()),
        },
        Some((remaining_ppm, tone)) => TrayIconArt::Battery {
            remaining_ppm,
            frame,
            fill: rgb(match tone {
                Tone::Charge => theme.get_charge(),
                Tone::Ahead => theme.get_ahead(),
                Tone::Low => theme.get_low(),
                Tone::Stale => theme.get_text_dim(),
            }),
        },
    }
}

/// 把额度区写入面板；`groups` 为 `None` 时保留现有账户组。
pub fn show_quota(
    panel: &PanelWindow,
    ready: bool,
    failed: bool,
    refreshing: bool,
    groups: Option<&[GroupView]>,
) {
    if let Some(groups) = groups {
        let rows: Vec<_> = groups.iter().map(slint_group).collect();
        panel.set_quota_groups(ModelRc::new(VecModel::from(rows)));
    }
    panel.set_quota_ready(ready);
    panel.set_quota_error(
        if failed {
            panel_error_text()
        } else {
            String::new()
        }
        .into(),
    );
    panel.set_quota_refreshing(refreshing);
}

fn slint_group(group: &GroupView) -> QuotaGroup {
    let windows: Vec<_> = group
        .windows
        .iter()
        .map(|window| QuotaWindowRow {
            label: window.label.as_str().into(),
            fills: ModelRc::new(VecModel::from(window.fills())),
            tone: match window.tone {
                Tone::Charge => QuotaTone::Charge,
                Tone::Ahead => QuotaTone::Ahead,
                Tone::Low => QuotaTone::Low,
                Tone::Stale => QuotaTone::Dim,
            },
            tick: window.tick.unwrap_or(-1.0),
            percent: window.percent.as_str().into(),
            reset: window.reset.as_str().into(),
            exhausted: window.remaining_ppm == 0,
            detail: window.detail.as_str().into(),
        })
        .collect();
    let balances: Vec<_> = group
        .balances
        .iter()
        .map(|balance| QuotaBalanceRow {
            amount: balance.amount.as_str().into(),
            estimate: balance.estimate.as_str().into(),
            detail: balance.detail.as_str().into(),
        })
        .collect();
    QuotaGroup {
        badge: group.badge.as_str().into(),
        color_index: group.color_index,
        name: group.name.as_str().into(),
        plan: group.plan.as_str().into(),
        unencrypted: group.unencrypted,
        error: group.error.as_str().into(),
        error_detail: group.error_detail.as_str().into(),
        empty: group.windows.is_empty() && group.balances.is_empty(),
        inline_balance: group.inline_balance(),
        windows: ModelRc::new(VecModel::from(windows)),
        balances: ModelRc::new(VecModel::from(balances)),
    }
}

fn place(panel: &PanelWindow, anchor: Option<PhysicalRect>) {
    let scale = panel.window().scale_factor().max(1.0);
    let size = PhysicalSize {
        width: (PANEL_LOGICAL_WIDTH * scale).round() as i32,
        height: (panel.get_panel_height() * scale).round() as i32,
    };
    if let Some(position) = resolve_panel_position(panel.window(), anchor, size, scale) {
        panel
            .window()
            .set_position(WindowPosition::Physical(PhysicalPosition::new(
                position.x, position.y,
            )));
    }
}

thread_local! {
    // 后台线程经事件循环回到界面线程时从这里取得状态；弱引用，不延长托盘的存活期。
    static UI: RefCell<Weak<RefCell<UiState>>> = RefCell::default();
}

/// 界面线程上的额度区与托盘状态。
#[derive(Clone)]
pub struct QuotaUi(Rc<RefCell<UiState>>);

impl QuotaUi {
    /// 面板显示前调用：按当前时间重排额度区（面板据此定高），并在后台重读一次。
    pub fn panel_shown(&self, anchor: Option<PhysicalRect>) {
        let mut state = self.0.borrow_mut();
        state.anchor = anchor;
        state.render();
        // 接收端随后台线程存活。
        let _ = state.requests.send(Request::Reload);
    }

    /// 面板可见期间随面板定时器调用，更新倒计时与节奏刻度。
    pub fn sync(&self) {
        self.0.borrow_mut().render();
    }

    /// 账户排序方式：装配后以当前设置调用一次，此后随设置变化调用。
    pub fn update_order(&self, order: QuotaOrder) {
        let mut state = self.0.borrow_mut();
        if state.order != order {
            state.order = order;
            state.render();
        }
    }

    /// 展示币种或汇率变化。
    pub fn update_money(&self, money: &MoneySettings) {
        let _ = self.0.borrow().requests.send(Request::Money(money.clone()));
    }

    /// 界面语言变化：按当前语言重排额度区与托盘提示。
    pub fn update_language(&self) {
        self.0.borrow_mut().render();
    }
}

/// 启动读取线程，接上变更信号与主题变化。须在界面线程调用一次。
pub fn attach<C>(
    panel: &PanelWindow,
    tray: Option<Rc<TrayHandle>>,
    bridge: &Bridge<C>,
    feed: QuotaFeed,
    config: QuotaUiConfig,
) -> io::Result<QuotaUi> {
    let QuotaFeed { sender, requests } = feed;
    let ui = QuotaUi(Rc::new(RefCell::new(UiState {
        panel: panel.as_weak(),
        tray,
        requests: sender.clone(),
        accounts: Vec::new(),
        ready: false,
        failed: false,
        today_cost: String::new(),
        refreshing: false,
        order: QuotaOrder::default(),
        anchor: None,
        shown: None,
        shown_tray: None,
    })));
    UI.set(Rc::downgrade(&ui.0));

    let weak = Rc::downgrade(&ui.0);
    panel.on_theme_changed(move || {
        if let Some(state) = weak.upgrade() {
            state.borrow_mut().render();
        }
    });

    // 面板可见时高度变化，按本次弹出的锚点重新贴边。
    let weak = Rc::downgrade(&ui.0);
    let window = panel.as_weak();
    panel.on_height_changed(move || {
        if let (Some(state), Some(panel)) = (weak.upgrade(), window.upgrade())
            && panel.get_panel_visible()
        {
            place(&panel, state.borrow().anchor);
        }
    });

    bridge.on_refresh(move |signal| {
        let request = match signal {
            // 今日费用只随今天的记录变化；历史导入的批次不触发读取。
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days }
                if !days.contains(&Zoned::now().date()) =>
            {
                return;
            }
            ChangeSignal::QuotaChanged { account_id } => Request::Finished(*account_id),
            ChangeSignal::AccountChanged { .. }
            | ChangeSignal::SnapshotsPruned
            | ChangeSignal::PluginChanged { .. } => Request::Reload,
            ChangeSignal::Usage { .. }
            | ChangeSignal::Purged { .. }
            | ChangeSignal::FileReset { .. }
            | ChangeSignal::PricerApplied
            | ChangeSignal::Repriced
            | ChangeSignal::RollupRebuilt => Request::Cost,
            // 提醒去重记录不影响面板；信号类型允许扩展。
            _ => return,
        };
        let _ = sender.send(request);
    });

    let loader = Loader {
        data_dir: config.data_dir,
        db_path: config.db_path,
        money: config.money,
        refreshing: HashSet::new(),
        metas: None,
    };
    thread::Builder::new()
        .name("pikatok-panel-quota".into())
        .spawn(move || {
            loader.run(&requests, |update| {
                // 只在事件循环结束后失败，此时没有界面需要更新。
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(state) = UI.with_borrow(Weak::upgrade) {
                        state.borrow_mut().apply(update);
                    }
                });
            });
        })?;
    Ok(ui)
}
