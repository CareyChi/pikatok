//! 概览视图的数据接入（ui.md §4.2、§4.4；dev-ui.md U22）。
//!
//! 读数查询始终在后台线程进行；同时只有一个读取，期间的请求合并为结束后的一次。
//! 订阅额度块另行读取，不随时间范围与软件选择变化；倒计时在界面线程由缓存的账户数据换算。

use std::{
    cell::RefCell,
    path::Path,
    rc::{Rc, Weak},
    thread,
    time::Duration,
};

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use jiff::{Timestamp, Zoned};
use model::TokenCounts;
use plugin::RegistryError;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use store::{
    ChangeSignal, CurrencyTotals, OverviewReport, StoreError, query_overview_range_report,
};
use thiserror::Error;

use super::{
    accounts::AccountsTarget,
    converted_nano, format_nano_money, group_money, money_conversion,
    overview_quota::{QuotaBlockRow, QuotaTier, QuotaWindow, quota_block},
    plugin_meta::read_plugin_metas,
    range_model::{RangeSelection, RangeSnapshot},
    ui::{MainWindow, OverviewData, QuotaBlockTier, QuotaBlockTone, QuotaRowView, QuotaWindowView},
    views::{Navigation, ViewContext, ViewModule},
};
use crate::{
    bridge::{
        panel::{PANEL_EMPTY_VALUE, format_count},
        panel_quota::{AccountData, Tone, load_accounts},
    },
    quota_service::QuotaControl,
    rates::ExchangeRates,
    settings::Currency as SettingsCurrency,
};

#[derive(Debug, Error)]
enum LoadError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Plugins(#[from] RegistryError),
}

fn load(
    db_path: &Path,
    selection: RangeSnapshot,
    plugin_id: Option<&str>,
) -> Result<OverviewReport, LoadError> {
    let connection = store::open_read_only(db_path)?;
    let resolved = selection.resolve(|| store::query_first_usage_day(&connection))?;
    // 读数行不再显示与上一个范围的增减（ui.md §4.2），不需要比较范围。
    Ok(query_overview_range_report(
        &connection,
        resolved.range,
        None,
        plugin_id,
    )?)
}

fn load_quota(db_path: &Path, data_dir: &Path) -> Result<Vec<AccountData>, LoadError> {
    let metas = read_plugin_metas(data_dir)?;
    Ok(load_accounts(db_path, &metas, Timestamp::now())?)
}

fn quota_window_view(window: Option<QuotaWindow>) -> QuotaWindowView {
    window.map_or_else(QuotaWindowView::default, |window| {
        let (countdown, countdown_short) = match &window.countdown {
            Some(countdown) => (countdown.full.clone(), countdown.short.clone()),
            None => (String::new(), String::new()),
        };
        QuotaWindowView {
            present: true,
            label: window.label.into(),
            percent: window.percent.into(),
            countdown: countdown.into(),
            countdown_short: countdown_short.into(),
            fills: ModelRc::new(VecModel::from(window.fills)),
            tier: match window.tier {
                QuotaTier::Ok => QuotaBlockTier::Ok,
                QuotaTier::Mid => QuotaBlockTier::Mid,
                QuotaTier::Ahead => QuotaBlockTier::Ahead,
                QuotaTier::Low => QuotaBlockTier::Low,
            },
            tone: match window.tone {
                Tone::Charge => QuotaBlockTone::Charge,
                Tone::Ahead => QuotaBlockTone::Ahead,
                Tone::Low => QuotaBlockTone::Low,
                Tone::Stale => QuotaBlockTone::Dim,
            },
            // 小于 0 表示不画节奏刻度。
            tick: window.tick.unwrap_or(-1.0),
        }
    })
}

fn quota_row_view(row: QuotaBlockRow) -> QuotaRowView {
    let error = row.error.unwrap_or_default();
    let hover_text = [row.name.as_str(), row.plan.as_str(), error.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    QuotaRowView {
        group_offset: 0,
        group_count: 1,
        account_id: row.account_id as i32,
        badge_plugin: row.badge_plugin.into(),
        badge: row.badge.into(),
        plugin_id: row.plugin_id.into(),
        color_index: row.color_index,
        hover_text: hover_text.into(),
        error: error.into(),
        five_hour: quota_window_view(row.five_hour),
        weekly: quota_window_view(row.weekly),
    }
}

/// 展示币种与实时汇率快照。
#[derive(Clone, Copy)]
struct Exchange {
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
}

impl Exchange {
    /// 读数行的折算金额：没有一条已计价请求时金额未知，不显示为 0（pricing.md §1、§6）。
    fn readout_cost(self, cost: CurrencyTotals, requests: u64, unpriced: u64) -> String {
        if unpriced >= requests {
            return PANEL_EMPTY_VALUE.to_string();
        }
        let format = |nano: i128, currency: SettingsCurrency| {
            let abs = nano.unsigned_abs();
            if abs > 10_000_000_000_000 {
                let tenths = (abs + 50_000_000) / 100_000_000;
                let sign = if nano < 0 { "-" } else { "" };
                group_money(&format!(
                    "{sign}{}{}.{:01}",
                    currency.symbol(),
                    tenths / 10,
                    tenths % 10
                ))
            } else {
                group_money(&format_nano_money(nano, currency))
            }
        };
        if let Some(nano) = converted_nano(cost, self.display, self.rates) {
            return format(nano, self.display);
        }
        match (cost.usd_nano != 0, cost.cny_nano != 0) {
            (true, true) => format!(
                "{} + {}",
                format(i128::from(cost.usd_nano), SettingsCurrency::Usd),
                format(i128::from(cost.cny_nano), SettingsCurrency::Cny)
            ),
            (true, false) => format(i128::from(cost.usd_nano), SettingsCurrency::Usd),
            _ => format(i128::from(cost.cny_nano), SettingsCurrency::Cny),
        }
    }
}

/// 一次读取换算出的读数行数据。
#[derive(Default)]
struct Frame {
    cost: String,
    tokens: String,
    requests: String,
    hit_rate: String,
    output_share: String,
}

fn prompt_tokens(tokens: &TokenCounts) -> u64 {
    tokens.input + tokens.cache_read + tokens.cache_write_5m + tokens.cache_write_1h
}

/// token 总量。`reasoning` 已含在 `output` 中（pricing.md §2）。
fn total_tokens(tokens: &TokenCounts) -> u64 {
    prompt_tokens(tokens) + tokens.output
}

/// 四舍五入（远离零）的整数除法，`divisor` 为正。
fn rounded(dividend: i128, divisor: i128) -> i128 {
    (dividend + dividend.signum() * (divisor / 2)) / divisor
}

/// 占比；分母为零时为 `—`。
pub(super) fn share_text(part: i128, whole: i128) -> String {
    if whole <= 0 {
        return PANEL_EMPTY_VALUE.to_string();
    }
    let tenths = rounded(part * 1_000, whole);
    let sign = if tenths < 0 { "-" } else { "" };
    let absolute = tenths.abs();
    format!("{sign}{}.{:01}%", absolute / 10, absolute % 10)
}

/// 概览读数中的 token 总量；M 档保留两位小数，所有档位均用整数四舍五入。
fn format_tokens_readout(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    if tokens < 1_000_000 {
        let tenths = (u128::from(tokens) + 50) / 100;
        if tenths < 10_000 {
            return format!("{}.{}K", tenths / 10, tenths % 10);
        }
    }
    if tokens < 1_000_000_000 {
        let hundredths = (u128::from(tokens) + 5_000) / 10_000;
        if hundredths < 100_000 {
            return format!("{}.{:02}M", hundredths / 100, hundredths % 100);
        }
    }
    let tenths = (u128::from(tokens) + 50_000_000) / 100_000_000;
    format!("{}.{}B", tenths / 10, tenths % 10)
}

fn build_frame(report: &OverviewReport, exchange: Exchange) -> Frame {
    let summary = &report.summary;
    let unpriced = &report.unpriced;
    let totals = &summary.totals;
    if totals.requests == 0 {
        let empty = || PANEL_EMPTY_VALUE.to_string();
        return Frame {
            cost: empty(),
            tokens: empty(),
            requests: empty(),
            hit_rate: empty(),
            output_share: empty(),
        };
    }

    let tokens = total_tokens(&totals.tokens);
    let prompt = i128::from(prompt_tokens(&totals.tokens));
    let cache_read = i128::from(totals.tokens.cache_read);
    let output = i128::from(totals.tokens.output);

    Frame {
        cost: exchange.readout_cost(totals.cost, totals.requests, unpriced.total),
        tokens: format_tokens_readout(tokens),
        requests: format_count(totals.requests),
        hit_rate: share_text(cache_read, prompt),
        output_share: share_text(output, i128::from(tokens)),
    }
}

/// 只改动变化的行，保留列表的滚动位置与键盘焦点。
pub(super) fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, row) in rows.into_iter().enumerate() {
        match model.row_data(index) {
            None => model.push(row),
            Some(old) if old != row => model.set_row_data(index, row),
            Some(_) => {}
        }
    }
}

/// 后台单并发读取的代次与排队状态：同时只跑一次读取，期间新请求递增代次并排队，
/// 旧代次结果返回时丢弃，不写入界面模型。
pub(super) struct LoadSlot<T> {
    generation: u64,
    pending: Option<Receiver<(u64, T)>>,
    queued: bool,
}

impl<T> Default for LoadSlot<T> {
    fn default() -> Self {
        Self {
            generation: 0,
            pending: None,
            queued: false,
        }
    }
}

pub(super) enum PollOutcome<T> {
    /// 没有在途读取或结果尚未就绪。
    Empty,
    /// 最新代次的结果已就绪。
    Ready(T),
    /// 旧代次的结果已过期，应丢弃且不写入模型。
    Stale,
    /// 最新代次的后台线程异常断开。
    Disconnected,
}

impl<T> LoadSlot<T> {
    /// 递增代次；若当前已有在途读取则记下排队并返回 `None`，否则返回本次读取的代次。
    pub(super) fn begin(&mut self) -> Option<u64> {
        self.generation = self.generation.wrapping_add(1);
        if self.pending.is_some() {
            self.queued = true;
            return None;
        }
        Some(self.generation)
    }

    pub(super) fn attach(&mut self, receiver: Receiver<(u64, T)>) {
        self.pending = Some(receiver);
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// 非阻塞取回结果，同时返回是否需要立即发起排队中的下一次读取。
    pub(super) fn poll(&mut self) -> (PollOutcome<T>, bool) {
        let Some(pending) = &self.pending else {
            return (PollOutcome::Empty, false);
        };
        let received = match pending.try_recv() {
            Ok(item) => Some(item),
            Err(TryRecvError::Empty) => return (PollOutcome::Empty, false),
            Err(TryRecvError::Disconnected) => None,
        };
        self.pending = None;
        let need_reload = std::mem::take(&mut self.queued);
        let outcome = match received {
            Some((generation, value)) if generation == self.generation => PollOutcome::Ready(value),
            Some(_) => PollOutcome::Stale,
            None if need_reload => PollOutcome::Stale,
            None => PollOutcome::Disconnected,
        };
        (outcome, need_reload)
    }
}

thread_local! {
    /// 本线程装配的概览视图；账户拖动排序时按窗口找到它。
    static ATTACHED: RefCell<Vec<Weak<RefCell<Overview>>>> = const { RefCell::new(Vec::new()) };
}

fn with_attached(window: &MainWindow, mut action: impl FnMut(&mut Overview)) {
    let modules: Vec<_> =
        ATTACHED.with(|list| list.borrow().iter().filter_map(Weak::upgrade).collect());
    for module in modules {
        let mut module = module.borrow_mut();
        let own = module.context.window.upgrade();
        if own.is_some_and(|own| std::ptr::eq(own.window(), window.window())) {
            action(&mut module);
        }
    }
}

/// 账户顺序开始保存：缓存的账户快照与额度行立即换成新顺序。
pub(super) fn begin_account_order(window: &MainWindow, order: &[i64]) {
    with_attached(window, |module| module.begin_account_order(order));
}

/// 一次账户顺序保存结束（成功或失败），按库中顺序重读。
pub(super) fn finish_account_order(window: &MainWindow) {
    with_attached(window, Overview::finish_account_order);
}

pub struct Overview {
    pub context: ViewContext,
    load_slot: LoadSlot<Result<OverviewReport, LoadError>>,
    quota_rows: Rc<VecModel<QuotaRowView>>,
    /// 最近一次读出的额度账户；倒计时重排不重新读取。
    accounts: Option<Vec<AccountData>>,
    quota_pending: Option<Receiver<Result<Vec<AccountData>, LoadError>>>,
    quota_queued: bool,
    /// 尚未保存完成的账户排序数。
    reorders: u32,
    /// 在途的额度读取发起于排序保存完成之前，结果丢弃。
    quota_outdated: bool,
    clock: slint::Timer,
    /// 倒计时重排间隔（秒），取设置里的“本机用量”刷新间隔（ui.md §4.6）。
    clock_secs: u64,
    /// 页面是否可见；不可见时计时器不跑。
    active: bool,
    /// 尚未结束的读取线程；释放前等它们结束，避免数据库连接在模块消失后仍被占用。
    bg_threads: Vec<thread::JoinHandle<()>>,
}

impl Drop for Overview {
    fn drop(&mut self) {
        for handle in self.bg_threads.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Overview {
    pub(super) fn set_quota_control(window: &MainWindow, quota: QuotaControl) {
        let weak = window.as_weak();
        window
            .global::<OverviewData>()
            .on_reorder_quota(move |from, to| {
                if let Some(window) = weak.upgrade() {
                    window
                        .global::<super::ui::AccountsData>()
                        .invoke_reorder_overview(from, to);
                }
            });
        window.global::<OverviewData>().on_refresh_quota(move || {
            if let Err(error) = quota.refresh_all() {
                eprintln!("请求刷新额度失败：{error}");
            }
        });
    }

    /// 在此注册 `OverviewData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let settings = Rc::clone(&context.settings);
        let module = Rc::new(RefCell::new(Self {
            context,
            load_slot: LoadSlot::default(),
            quota_rows: Rc::default(),
            accounts: None,
            quota_pending: None,
            quota_queued: false,
            reorders: 0,
            quota_outdated: false,
            clock: slint::Timer::default(),
            clock_secs: 0,
            active: false,
            bg_threads: Vec::new(),
        }));
        ATTACHED.with(|list| {
            let mut list = list.borrow_mut();
            list.retain(|module| module.strong_count() > 0);
            list.push(Rc::downgrade(&module));
        });
        let data = window.global::<OverviewData>();
        {
            let this = module.borrow();
            data.set_quota_rows(ModelRc::from(Rc::clone(&this.quota_rows)));
        }

        // 设置里的“本机用量”刷新间隔变化后，倒计时按新间隔重排（ui.md §4.6）。
        let weak = Rc::downgrade(&module);
        settings.on_change(move |settings| {
            if let Some(module) = Weak::upgrade(&weak) {
                module
                    .borrow_mut()
                    .set_clock_interval(settings.general.usage_refresh_secs);
            }
        });

        let weak = Rc::downgrade(&module);
        data.on_quota_results_ready(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow_mut().poll_quota();
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_quota_redraw(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().render_quota();
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_add_account_activated(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module
                    .borrow()
                    .context
                    .navigate(Navigation::Accounts(AccountsTarget::Add));
            }
        });

        let weak = Rc::downgrade(&module);
        data.on_results_ready(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow_mut().poll();
            }
        });
        module
    }

    fn reload(&mut self) {
        let Some(generation) = self.load_slot.begin() else {
            return;
        };
        let (sender, receiver) = bounded(1);
        let db_path = self.context.env.db_path.clone();
        let selection = self.context.range_snapshot();
        let plugin = self.context.plugin();
        let window = self.context.window.clone();
        self.bg_threads.retain(|handle| !handle.is_finished());
        let spawned = thread::Builder::new()
            .name("pikatok-overview-query".into())
            .spawn(move || {
                // 接收端随视图模块释放时结果丢弃。
                let _ = sender.send((generation, load(&db_path, selection, plugin.as_deref())));
                if let Err(error) = window.upgrade_in_event_loop(|window| {
                    window.global::<OverviewData>().invoke_results_ready();
                }) {
                    eprintln!("回填概览读数失败：{error}");
                }
            });
        match spawned {
            Ok(handle) => {
                self.load_slot.attach(receiver);
                self.bg_threads.push(handle);
            }
            Err(error) => {
                eprintln!("启动概览后台查询失败：{error}");
                self.set_failed();
            }
        }
    }

    fn poll(&mut self) {
        let (outcome, need_reload) = self.load_slot.poll();
        match outcome {
            PollOutcome::Empty => return,
            PollOutcome::Ready(Ok(report)) => self.apply(&report),
            PollOutcome::Ready(Err(error)) => {
                eprintln!("查询概览读数失败：{error}");
                self.set_failed();
            }
            PollOutcome::Disconnected => self.set_failed(),
            PollOutcome::Stale => {}
        }
        if need_reload {
            self.reload();
        }
    }

    fn reload_quota(&mut self) {
        if self.quota_pending.is_some() {
            self.quota_queued = true;
            return;
        }
        let (sender, receiver) = bounded(1);
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let window = self.context.window.clone();
        self.bg_threads.retain(|handle| !handle.is_finished());
        let spawned = thread::Builder::new()
            .name("pikatok-overview-quota".into())
            .spawn(move || {
                // 接收端随视图模块释放时结果丢弃。
                let _ = sender.send(load_quota(&db_path, &data_dir));
                if let Err(error) = window.upgrade_in_event_loop(|window| {
                    window.global::<OverviewData>().invoke_quota_results_ready();
                }) {
                    eprintln!("回填概览订阅额度失败：{error}");
                }
            });
        match spawned {
            Ok(handle) => {
                self.quota_pending = Some(receiver);
                self.bg_threads.push(handle);
            }
            Err(error) => {
                eprintln!("启动概览订阅额度读取失败：{error}");
                self.set_quota_failed(true);
            }
        }
    }

    fn poll_quota(&mut self) {
        let Some(pending) = &self.quota_pending else {
            return;
        };
        let result = match pending.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => None,
        };
        self.quota_pending = None;
        // 排序保存完成前读出的账户可能仍是旧顺序。
        let outdated = std::mem::take(&mut self.quota_outdated) || self.reorders > 0;
        match result {
            _ if outdated => {}
            Some(Ok(accounts)) => {
                self.accounts = Some(accounts);
                self.set_quota_failed(false);
                self.render_quota();
            }
            Some(Err(error)) => {
                eprintln!("读取概览订阅额度失败：{error}");
                self.set_quota_failed(true);
            }
            None => self.set_quota_failed(true),
        }
        if std::mem::take(&mut self.quota_queued) {
            self.reload_quota();
        }
    }

    fn begin_account_order(&mut self, order: &[i64]) {
        self.reorders += 1;
        if let Some(accounts) = &mut self.accounts {
            for data in accounts.iter_mut() {
                let rank = order.iter().position(|&id| id == data.account.id);
                data.account.sort = rank.unwrap_or(order.len()) as i32;
            }
            self.render_quota();
        }
    }

    fn finish_account_order(&mut self) {
        self.reorders -= 1;
        if self.reorders > 0 {
            return;
        }
        if self.quota_pending.is_some() {
            self.quota_outdated = true;
            self.quota_queued = true;
        } else {
            self.reload_quota();
        }
    }

    /// 读取失败时保留上一次的额度数据。
    fn set_quota_failed(&self, failed: bool) {
        if let Some(window) = self.context.window.upgrade() {
            window.global::<OverviewData>().set_quota_failed(failed);
        }
    }

    fn render_quota(&self) {
        let (Some(window), Some(accounts)) = (self.context.window.upgrade(), &self.accounts) else {
            return;
        };
        let order = self.context.settings.get().quota.order;
        let block = quota_block(accounts, &Zoned::now(), order);
        let data = window.global::<OverviewData>();
        data.set_has_accounts(block.has_accounts);
        let mut rows: Vec<_> = block.rows.into_iter().map(quota_row_view).collect();
        // 同一账户已按规则相邻；一次线性扫描给 UI 稳定的整组拖动边界。
        for group in rows.chunk_by_mut(|a, b| a.account_id == b.account_id) {
            let count = group.len() as i32;
            for (offset, row) in group.iter_mut().enumerate() {
                row.group_offset = offset as i32;
                row.group_count = count;
            }
        }
        sync_rows(&self.quota_rows, rows);
        data.set_quota_loaded(true);
    }

    /// 读取失败时保留上一次的读数。
    fn set_failed(&self) {
        if let Some(window) = self.context.window.upgrade() {
            window.global::<OverviewData>().set_failed(true);
        }
    }

    /// 启动倒计时重排；间隔取设置里的“本机用量”刷新间隔（ui.md §4.6）。
    fn start_clock(&mut self) {
        let window = self.context.window.clone();
        self.clock.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(self.clock_secs),
            move || {
                if let Some(window) = window.upgrade() {
                    window.global::<OverviewData>().invoke_quota_redraw();
                }
            },
        );
    }

    /// 设置里的刷新间隔变化后按新间隔重排倒计时。
    fn set_clock_interval(&mut self, secs: u64) {
        if self.clock_secs == secs {
            return;
        }
        self.clock_secs = secs;
        if self.active {
            self.start_clock();
        }
    }

    fn apply(&mut self, report: &OverviewReport) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        let (display, rates) = money_conversion(&self.context.settings.get().money);
        let frame = build_frame(report, Exchange { display, rates });
        let data = window.global::<OverviewData>();
        data.set_failed(false);
        data.set_cost(frame.cost.into());
        data.set_tokens(frame.tokens.into());
        data.set_requests(frame.requests.into());
        data.set_hit_rate(frame.hit_rate.into());
        data.set_output_share(frame.output_share.into());
        data.set_loaded(true);
    }
}

impl ViewModule for Overview {
    fn activate(&mut self) {
        self.active = true;
        self.clock_secs = self.context.settings.get().general.usage_refresh_secs;
        self.start_clock();
        self.reload();
        self.reload_quota();
    }

    fn deactivate(&mut self) {
        self.active = false;
        self.clock.stop();
    }

    fn range_changed(&mut self, _range: RangeSelection) {
        self.reload();
    }

    fn plugin_changed(&mut self, _plugin: Option<&str>) {
        self.reload();
    }

    fn refresh_snapshot(&mut self, signal: Option<&ChangeSignal>) {
        self.reload();
        if let Some(signal) = signal {
            self.data_changed(signal);
        }
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if matches!(
            signal,
            ChangeSignal::QuotaChanged { .. }
                | ChangeSignal::AccountChanged { .. }
                | ChangeSignal::SnapshotsPruned
                | ChangeSignal::PluginChanged { .. }
        ) {
            self.reload_quota();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use jiff::civil::date;
    use store::{OverviewSummary, OverviewUnpriced, UsageTotals};

    use super::*;

    #[test]
    fn readout_amounts_use_grouping_and_original_threshold() {
        let exchange = Exchange {
            display: SettingsCurrency::Usd,
            rates: None,
        };
        for (nano, expected) in [
            (12_345_670_000_000, "$12,345.7"),
            (1_234_567_890_000_000, "$1,234,567.9"),
            (9_999_990_000_000, "$9,999.99"),
            (10_000_000_000_000, "$10,000.00"),
            (4_200_000, "$0.0042"),
            (-10_000_050_000_000, "-$10,000.1"),
        ] {
            assert_eq!(
                exchange.readout_cost(
                    CurrencyTotals {
                        usd_nano: nano,
                        cny_nano: 0
                    },
                    1,
                    0
                ),
                expected
            );
        }
        assert_eq!(
            exchange.readout_cost(
                CurrencyTotals {
                    usd_nano: 0,
                    cny_nano: 0
                },
                1,
                1
            ),
            "—"
        );
    }

    fn usd_exchange() -> Exchange {
        Exchange {
            display: SettingsCurrency::Usd,
            rates: Some(
                ExchangeRates::from_usd_rates(
                    Timestamp::from_millisecond(1_765_326_600_000).unwrap(),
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
                .unwrap(),
            ),
        }
    }

    fn totals(requests: u64, usd_nano: i64, cny_nano: i64) -> UsageTotals {
        UsageTotals {
            requests,
            cost: CurrencyTotals { usd_nano, cny_nano },
            ..UsageTotals::default()
        }
    }

    #[test]
    fn usage_changes_in_the_range_or_its_comparison_drive_refresh() {
        let selection = RangeSnapshot {
            selection: RangeSelection::Custom {
                start: date(2026, 12, 1).at(0, 0, 0, 0),
                end: Some(date(2026, 12, 8).at(0, 0, 0, 0)),
            },
            at: Timestamp::now(),
        };
        let usage = |day| ChangeSignal::Usage {
            plugin_id: "example".into(),
            days: BTreeSet::from([day]),
        };
        assert!(selection.should_refresh(&usage(date(2026, 11, 24))));
        assert!(!selection.should_refresh(&usage(date(2026, 11, 23))));
        assert!(selection.should_refresh(&ChangeSignal::Repriced));
    }

    #[test]
    fn unpriced_amounts_are_unknown_rather_than_zero() {
        let report = OverviewReport {
            summary: OverviewSummary {
                totals: totals(3, 0, 0),
                ..OverviewSummary::default()
            },
            unpriced: OverviewUnpriced {
                total: 3,
                ..OverviewUnpriced::default()
            },
            previous: totals(2, 5_000_000_000, 0),
            previous_unpriced: 0,
        };
        let frame = build_frame(&report, usd_exchange());
        assert_eq!(frame.cost, "—");
        assert_eq!(frame.requests, "3");
        // 没有 token 时输出占比与命中率无分母。
        assert_eq!(frame.hit_rate, "—");
        assert_eq!(frame.output_share, "—");
    }

    #[test]
    fn mixed_currency_readout_omits_approx_marker() {
        let report = OverviewReport {
            summary: OverviewSummary {
                totals: totals(2, 10_000_000_000, 7_200_000_000),
                ..OverviewSummary::default()
            },
            ..OverviewReport::default()
        };
        let frame = build_frame(&report, usd_exchange());
        assert_eq!(frame.cost, "$11.00");
    }

    #[test]
    fn shares_show_one_decimal_and_keep_nonpositive_denominators_empty() {
        assert_eq!(share_text(9_725, 10_000), "97.3%");
        assert_eq!(share_text(1, 100), "1.0%");
        assert_eq!(share_text(0, 100), "0.0%");
        assert_eq!(share_text(0, 0), "—");
        assert_eq!(share_text(0, -1), "—");
        // 半个十分之一百分点按现有规则远离零取整。
        assert_eq!(share_text(-1, 2_000), "-0.1%");
    }

    #[test]
    fn token_readout_uses_two_decimals_for_millions_and_carries_tiers() {
        assert_eq!(format_tokens_readout(999), "999");
        assert_eq!(format_tokens_readout(1_000), "1.0K");
        assert_eq!(format_tokens_readout(999_949), "999.9K");
        assert_eq!(format_tokens_readout(999_950), "1.00M");
        assert_eq!(format_tokens_readout(1_000_000), "1.00M");
        assert_eq!(format_tokens_readout(5_500_000), "5.50M");
        assert_eq!(format_tokens_readout(999_994_999), "999.99M");
        assert_eq!(format_tokens_readout(999_995_000), "1.0B");
        assert_eq!(format_tokens_readout(5_500_000_000), "5.5B");
    }

    #[test]
    fn stale_generation_result_is_discarded_and_triggers_queued_reload() {
        let mut slot: LoadSlot<&'static str> = LoadSlot::default();

        // 发起第一次请求（例如“近 7 天”）
        let gen1 = slot.begin().expect("首次请求应立即启动");
        let (tx1, rx1) = bounded(1);
        slot.attach(rx1);

        // 第一次尚未返回前发起第二次请求（例如“全部”）
        assert_eq!(slot.begin(), None);

        // 第一次旧结果返回：代次不匹配，应丢弃且不写入，同时要求补发第二次请求
        tx1.send((gen1, "7d")).unwrap();
        let (outcome, need_reload) = slot.poll();
        assert!(matches!(outcome, PollOutcome::Stale));
        assert!(need_reload);

        // 按 need_reload 发起第二次请求并返回最新结果
        let gen2 = slot.begin().expect("排队请求应立即启动");
        assert_ne!(gen1, gen2);
        let (tx2, rx2) = bounded(1);
        slot.attach(rx2);
        tx2.send((gen2, "all")).unwrap();
        let (outcome, need_reload) = slot.poll();
        assert!(matches!(outcome, PollOutcome::Ready("all")));
        assert!(!need_reload);
    }

    #[test]
    fn stale_disconnected_request_does_not_report_failure() {
        let mut slot: LoadSlot<&'static str> = LoadSlot::default();
        let _gen1 = slot.begin().unwrap();
        let (tx1, rx1) = bounded(1);
        slot.attach(rx1);
        assert_eq!(slot.begin(), None);

        drop(tx1);
        let (outcome, need_reload) = slot.poll();
        assert!(matches!(outcome, PollOutcome::Stale));
        assert!(need_reload);
    }
}
