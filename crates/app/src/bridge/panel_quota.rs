//! 电量面板额度区与托盘电量图标的数据、文案与装配（ui.md §3.1、§3.2 额度区；dev-ui.md U10）。
//!
//! 读取在后台线程完成（账户、额度状态、快照、插件清单与今日费用），结果送回界面线程排版。
//! 后台线程平时阻塞在请求通道上，只在下一个回满时刻与本地零点各醒一次，不做轮询。

use std::{
    cell::RefCell,
    collections::BTreeMap,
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

use crate::bridge::Bridge;
use crate::bridge::main_window::{
    format_nano_money, format_single_money,
    ledger::format::plugin_color_index,
    money_conversion,
    overview_quota::{self, QuotaTier},
    plugin_meta::{PluginMeta, PluginMetas, read_plugin_metas},
    ui::{
        PanelWindow, QuotaBalanceRow, QuotaBlockTier, QuotaGroup, QuotaTone, QuotaWindowRow, Theme,
    },
};
use crate::bridge::panel::{PanelState, format_count, load_panel_data, panel_error_text};
#[cfg(not(windows))]
use crate::platform::resolve_panel_position;
use crate::platform::{PANEL_LOGICAL_WIDTH, PhysicalRect, PhysicalSize};
use crate::rates::ExchangeRates;
use crate::settings::{
    Currency as SettingsCurrency, Money as MoneySettings, QuotaOrder, TrayIconStyle,
};
use crate::tray::{TrayHandle, TrayIconArt};

const FULL_PPM: u32 = 1_000_000;
/// 剩余不足 10% 用 `low` 色。
const LOW_PPM: u32 = 100_000;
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
        QuotaErrorKind::ProgramMissing => crate::tr!("找不到额度程序"),
        QuotaErrorKind::ProgramFailed => crate::tr!("额度程序运行失败"),
    }
}

/// 一个启用账户读出的原始数据。
#[derive(Debug)]
pub struct AccountData {
    pub account: Account,
    pub meta: PluginMeta,
    pub group_declarations: Vec<plugin::QuotaGroup>,
    pub all_groups_hidden: bool,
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
        let declarations = metas.quota_groups(&account.plugin_id);
        let mut snapshots = store::query_quota_snapshots(&connection, account.id)?;
        let had_snapshots = !snapshots.is_empty();
        if !declarations.is_empty() {
            let overrides = store::query_quota_group_visibility(&connection, account.id)?;
            snapshots.retain(|snapshot| {
                crate::quota_service::quota_group_visible(
                    declarations,
                    &overrides,
                    snapshot.group.as_deref(),
                )
            });
        }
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
            group_declarations: declarations.to_vec(),
            all_groups_hidden: had_snapshots && snapshots.is_empty(),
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
}

impl WindowView {
    /// 4 个分块各自的点亮比例，左起点亮（复用概览实现）。
    pub fn fills(&self) -> Vec<f32> {
        overview_quota::fills(self.remaining_ppm)
    }

    /// 额度条填充色的四档（复用概览实现）。
    pub fn tier(&self) -> QuotaTier {
        overview_quota::tier(self.remaining_ppm)
    }
}

/// 额度区一项余额。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceView {
    pub amount: String,
    pub estimate: String,
}

/// 额度区一个账户组。
#[derive(Debug, Clone, PartialEq)]
pub struct GroupView {
    pub account_id: i64,
    /// 缺省表示账户原有的一行；有组名时只含该组的窗口。
    pub(crate) window_group: Option<String>,
    pub badge: String,
    /// 插件标识：清单里有图标时字母标改画图标。
    pub plugin_id: String,
    pub badge_plugin: String,
    pub color_index: i32,
    pub name: String,
    pub plan: String,
    /// 账户使用 `http://` 地址（plugin-spec.md §6.4）。
    pub unencrypted: bool,
    pub error: String,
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
    quota_groups_with_money(accounts, now, order, None)
}

fn quota_groups_with_money(
    accounts: &[AccountData],
    now: &Zoned,
    order: QuotaOrder,
    money: Option<(SettingsCurrency, Option<ExchangeRates>)>,
) -> Vec<GroupView> {
    let mut groups: Vec<_> = accounts
        .iter()
        .flat_map(|data| {
            let mut buckets: BTreeMap<Option<&str>, Vec<&QuotaSnapshot>> = BTreeMap::new();
            for snapshot in &data.snapshots {
                buckets
                    .entry(snapshot.group.as_deref())
                    .or_default()
                    .push(snapshot);
            }
            if buckets.is_empty() && !data.all_groups_hidden {
                buckets.insert(None, Vec::new());
            }
            let mut groups: Vec<_> = buckets
                .into_iter()
                .map(|(key, windows)| {
                    let position = data
                        .group_declarations
                        .iter()
                        .find(|entry| Some(entry.name.as_str()) == key)
                        .map(|entry| entry.order);
                    (position, group_view(data, key, windows, now, money))
                })
                .collect();
            groups.sort_by_key(|(position, _)| (position.is_none(), position.unwrap_or_default()));
            let tightest = groups
                .iter()
                .map(|(_, group)| group.tightest())
                .min()
                .unwrap_or(u32::MAX);
            groups
                .into_iter()
                .map(move |(_, group)| ((data.account.sort, data.account.id), tightest, group))
        })
        .collect();
    match order {
        QuotaOrder::Remaining => {
            groups.sort_by_key(|((sort, id), tightest, _)| (*tightest, *sort, *id));
        }
        QuotaOrder::Manual => groups.sort_by_key(|(manual, _, _)| *manual),
    }
    groups.into_iter().map(|(_, _, group)| group).collect()
}

fn group_view(
    data: &AccountData,
    group: Option<&str>,
    mut snapshots: Vec<&QuotaSnapshot>,
    now: &Zoned,
    money: Option<(SettingsCurrency, Option<ExchangeRates>)>,
) -> GroupView {
    let state = data.state.as_ref();
    snapshots.sort_by_key(|snapshot| (snapshot.window_minutes.unwrap_or(u32::MAX), &snapshot.item));
    let mut windows = Vec::new();
    let mut balances = Vec::new();
    for snapshot in snapshots {
        if let Some(used) = snapshot.used_ppm {
            windows.push(window_view(snapshot, used, now));
        } else if let Some(amount) = snapshot.amount {
            balances.push(BalanceView {
                amount: amount_text(amount, snapshot.unit, money),
                estimate: data
                    .days_left
                    .get(&snapshot.item)
                    .map_or_else(String::new, |days| crate::tr!("按 7 日均约 {} 天", days)),
            });
        }
    }
    let error = state
        .and_then(|state| state.error_kind)
        .map_or_else(String::new, quota_error_phrase);
    GroupView {
        account_id: data.account.id,
        window_group: group.map(str::to_owned),
        badge: data.meta.badge.clone(),
        plugin_id: data.account.plugin_id.clone(),
        badge_plugin: data
            .group_declarations
            .iter()
            .find(|entry| Some(entry.name.as_str()) == group)
            .and_then(|entry| entry.badge_plugin.clone())
            .unwrap_or_default(),
        color_index: plugin_color_index(&data.account.plugin_id),
        name: group.unwrap_or(&data.account.label).to_owned(),
        plan: state
            .and_then(|state| state.plan.clone())
            .unwrap_or_default(),
        unencrypted: data.account.inputs.values().any(|value| {
            value
                .get(..7)
                .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
        }),
        error,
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

/// 引擎按时长生成的窗口名（`5h`、`7d`）换成界面写法；清单给出的名称按原文整串查找。
pub(crate) fn window_label(snapshot: &QuotaSnapshot) -> String {
    let name = snapshot.label.as_deref().unwrap_or(&snapshot.item);
    match snapshot.window_minutes {
        Some(minutes) if minutes > 0 && name == format!("{}d", minutes / 1440) => {
            match minutes / 1440 {
                7 => crate::tr!("周"),
                days => crate::tr!("{}天", days),
            }
        }
        Some(minutes) if minutes > 0 && name == format!("{}h", minutes / 60) => {
            crate::tr!("{}小时", minutes / 60)
        }
        _ => crate::tr!(name),
    }
}

fn window_view(snapshot: &QuotaSnapshot, used: u32, now: &Zoned) -> WindowView {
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
    WindowView {
        label: window_label(snapshot),
        remaining_ppm: remaining,
        tone,
        tick,
        // 向下取整，不高报剩余量。
        percent: format!("{}%", remaining / 10_000),
        reset: snapshot
            .resets_at
            .filter(|_| !expired)
            .map_or_else(String::new, |reset| reset_text(reset, now)),
    }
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

/// 24 小时内显示倒计时，7 天内显示星期，更远显示日期。
fn reset_text(reset: Timestamp, now: &Zoned) -> String {
    const MINUTE_NS: i128 = 60_000_000_000;
    let nanos = reset.as_nanosecond() - now.timestamp().as_nanosecond();
    let minutes = ((nanos + MINUTE_NS - 1) / MINUTE_NS).max(1);
    if minutes < 24 * 60 {
        return match (minutes / 60, minutes % 60) {
            (0, m) => crate::tr!("{}min", m),
            (h, 0) => crate::tr!("{}h", h),
            (h, m) => crate::tr!("{}h{}min", h, m),
        };
    }
    let date = reset.to_zoned(now.time_zone().clone()).date();
    if minutes == 24 * 60 && date == now.date() {
        return crate::tr!("{}h", 24);
    }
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

pub(crate) fn amount_text(
    amount: Decimal,
    unit: Unit,
    money: Option<(SettingsCurrency, Option<ExchangeRates>)>,
) -> String {
    match unit {
        Unit::Money(currency) => money_text(amount, currency, money),
        Unit::Credits => crate::tr!("{} 积分", number_text(amount)),
        Unit::Tokens => crate::tr!("{} token", number_text(amount)),
        Unit::Requests => crate::tr!("{} 次", number_text(amount)),
        Unit::Percent => crate::tr!("{}%", number_text(amount)),
    }
}

fn money_text(
    amount: Decimal,
    currency: Currency,
    money: Option<(SettingsCurrency, Option<ExchangeRates>)>,
) -> String {
    // 定点数的小数位与纳元相同。
    let nano = Decimal::from_integer(1_000_000_000)
        .and_then(|scale| amount.checked_mul(scale))
        .and_then(Decimal::to_integer);
    match nano {
        Ok(nano) => {
            let from = SettingsCurrency::from_model(currency);
            match money {
                Some((display, rates)) => format_single_money(nano, from, display, rates),
                None => format_nano_money(nano, from),
            }
        }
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
    /// 剩余最少的窗口；没有可用的窗口数据时为 `None`，额度电池样式显示静态标志。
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
    /// 账户或插件变化：连同插件清单重读。
    Reload,
    /// 额度、用量或价格变化。
    Read,
    Money(MoneySettings),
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
}

struct Loader {
    data_dir: PathBuf,
    db_path: PathBuf,
    money: MoneySettings,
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
                    Err(RecvTimeoutError::Timeout) => Request::Read,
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
            Request::Read => {}
            Request::Reload => self.metas = None,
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
        let next = next_wake(accounts.as_deref().unwrap_or_default(), now);
        let update = Update {
            today_cost: self.today_cost(now),
            accounts,
        };
        (update, next)
    }

    /// 今日等价费用，口径与面板读数一致。
    fn today_cost(&self, now: &Zoned) -> String {
        match load_panel_data(&self.db_path, now.date(), now.time_zone()) {
            Ok(data) => {
                let mut state = PanelState::new(&self.money);
                state.apply_data(data);
                state.frame(0).today_value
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
    money: MoneySettings,
    order: QuotaOrder,
    tray_icon: TrayIconStyle,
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
        self.render();
    }

    fn render(&mut self) {
        let Some(panel) = self.panel.upgrade() else {
            return;
        };
        let conversion = money_conversion(&self.money);
        let groups =
            quota_groups_with_money(&self.accounts, &Zoned::now(), self.order, Some(conversion));
        show_quota(
            &panel,
            self.ready,
            self.failed,
            // 与上次相同则不换模型，保住滚动位置。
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
        let art = match self.tray_icon {
            TrayIconStyle::App => TrayIconArt::App,
            TrayIconStyle::Battery => tray_art(&panel.global::<Theme>(), summary.level),
        };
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

/// 额度电池样式的图标；按目标主题变量取颜色，不随渐变产生中间帧。
pub fn tray_art(theme: &Theme<'_>, level: Option<(u32, Tone)>) -> TrayIconArt {
    let rgb = |color: slint::Color| [color.red(), color.green(), color.blue()];
    let frame = rgb(theme.get_final_text_dim());
    match level {
        None => TrayIconArt::Mark {
            frame,
            accent: rgb(theme.get_final_charge()),
        },
        Some((remaining_ppm, tone)) => TrayIconArt::Battery {
            remaining_ppm,
            frame,
            fill: rgb(match tone {
                Tone::Charge => theme.get_final_charge(),
                Tone::Ahead => theme.get_final_ahead(),
                Tone::Low => theme.get_final_low(),
                Tone::Stale => theme.get_final_text_dim(),
            }),
        },
    }
}

/// 把额度区写入面板；`groups` 为 `None` 时保留现有账户组。
pub fn show_quota(panel: &PanelWindow, ready: bool, failed: bool, groups: Option<&[GroupView]>) {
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
}

fn slint_group(group: &GroupView) -> QuotaGroup {
    let windows: Vec<_> = group
        .windows
        .iter()
        .map(|window| QuotaWindowRow {
            label: window.label.as_str().into(),
            fills: ModelRc::new(VecModel::from(window.fills())),
            tier: match window.tier() {
                QuotaTier::Ok => QuotaBlockTier::Ok,
                QuotaTier::Mid => QuotaBlockTier::Mid,
                QuotaTier::Ahead => QuotaBlockTier::Ahead,
                QuotaTier::Low => QuotaBlockTier::Low,
            },
            tone: match window.tone {
                Tone::Charge => QuotaTone::Charge,
                Tone::Ahead => QuotaTone::Ahead,
                Tone::Low => QuotaTone::Low,
                Tone::Stale => QuotaTone::Dim,
            },
            percent: window.percent.as_str().into(),
            reset: window.reset.as_str().into(),
            exhausted: window.remaining_ppm == 0,
        })
        .collect();
    let balances: Vec<_> = group
        .balances
        .iter()
        .map(|balance| QuotaBalanceRow {
            amount: balance.amount.as_str().into(),
            estimate: balance.estimate.as_str().into(),
        })
        .collect();
    QuotaGroup {
        badge: group.badge.as_str().into(),
        badge_plugin: group.badge_plugin.as_str().into(),
        plugin_id: group.plugin_id.as_str().into(),
        color_index: group.color_index,
        name: group.name.as_str().into(),
        plan: group.plan.as_str().into(),
        unencrypted: group.unencrypted,
        error: group.error.as_str().into(),
        empty: group.windows.is_empty() && group.balances.is_empty(),
        inline_balance: group.inline_balance(),
        windows: ModelRc::new(VecModel::from(windows)),
        balances: ModelRc::new(VecModel::from(balances)),
    }
}

/// 实例化冷启动时尚未参与布局的条件项与账户行，然后再读取首帧高度。
pub fn measure_panel(panel: &PanelWindow) -> f32 {
    i_slint_core::window::WindowInner::from_pub(panel.window()).ensure_tree_instantiated();
    panel.get_panel_height()
}

/// 首次显示及可见时的内容变化共用同一个定界操作。
pub fn place(panel: &PanelWindow, anchor: Option<PhysicalRect>, height: f32) -> io::Result<()> {
    let window = panel.window();
    let scale = window.scale_factor().max(1.0);
    #[cfg(windows)]
    let scale = anchor
        .and_then(crate::platform::windows::tray_monitor_scale)
        .unwrap_or(scale);
    let size = PhysicalSize {
        width: (PANEL_LOGICAL_WIDTH * scale).round() as i32,
        height: (height * scale).round() as i32,
    };
    #[cfg(windows)]
    if let Some((anchor, work_area)) = anchor.and_then(|anchor| {
        crate::platform::windows::query_monitor_work_area(anchor).map(|work| (anchor, work))
    }) {
        use slint::winit_030::WinitWindowAccessor;
        let bounds = crate::platform::windows::fit_panel_bounds(anchor, work_area, size, scale);
        panel.set_placed_height(bounds.height as f32 / scale);
        panel.set_placed_width(bounds.width as f32 / scale);
        if window.has_winit_window() {
            return crate::platform::windows::set_panel_bounds(window, bounds);
        }
        window.set_position(WindowPosition::Physical(PhysicalPosition::new(
            bounds.x, bounds.y,
        )));
        window.set_size(slint::PhysicalSize::new(
            bounds.width as u32,
            bounds.height as u32,
        ));
        return Ok(());
    }

    panel.set_placed_height(height);
    panel.set_placed_width(PANEL_LOGICAL_WIDTH);
    #[cfg(not(windows))]
    if let Some(pos) = resolve_panel_position(window, anchor, size, scale) {
        window.set_position(WindowPosition::Physical(PhysicalPosition::new(
            pos.x, pos.y,
        )));
    }
    window.set_size(slint::PhysicalSize::new(
        size.width as u32,
        size.height as u32,
    ));
    Ok(())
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

    /// 面板可见期间随面板定时器调用，更新倒计时。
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

    /// 托盘图标样式：装配后以当前设置调用一次，此后随设置变化调用。
    pub fn update_tray_icon(&self, style: TrayIconStyle) {
        let mut state = self.0.borrow_mut();
        if state.tray_icon != style {
            state.tray_icon = style;
            state.render();
        }
    }

    /// 展示币种或汇率变化。
    pub fn update_money(&self, money: &MoneySettings) {
        let mut state = self.0.borrow_mut();
        state.money = money.clone();
        let _ = state.requests.send(Request::Money(money.clone()));
        state.render();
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
    config: QuotaUiConfig,
) -> io::Result<QuotaUi> {
    let (sender, requests) = unbounded();
    let ui = QuotaUi(Rc::new(RefCell::new(UiState {
        panel: panel.as_weak(),
        tray,
        requests: sender.clone(),
        accounts: Vec::new(),
        ready: false,
        failed: false,
        today_cost: String::new(),
        money: config.money.clone(),
        order: QuotaOrder::default(),
        tray_icon: TrayIconStyle::default(),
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
            && let Err(error) = place(&panel, state.borrow().anchor, panel.get_panel_height())
        {
            eprintln!("更新面板位置失败：{error}");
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
            ChangeSignal::AccountChanged { .. }
            | ChangeSignal::SnapshotsPruned
            | ChangeSignal::PluginChanged { .. } => Request::Reload,
            ChangeSignal::QuotaChanged { .. }
            | ChangeSignal::Usage { .. }
            | ChangeSignal::Purged { .. }
            | ChangeSignal::FileReset { .. }
            | ChangeSignal::PricerApplied
            | ChangeSignal::Repriced
            | ChangeSignal::RollupRebuilt => Request::Read,
            // 提醒去重记录不影响面板；信号类型允许扩展。
            _ => return,
        };
        let _ = sender.send(request);
    });

    let loader = Loader {
        data_dir: config.data_dir,
        db_path: config.db_path,
        money: config.money,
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
