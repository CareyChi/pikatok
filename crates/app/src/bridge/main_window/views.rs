//! 主窗口各视图模块的装配、事件分发与共用入口（dev-ui.md U05–U09）。
//!
//! 视图模块只在所在页面可见时收到范围与数据变更；页面变为可见时收到 `activate`，应整体读取。
//! 读取用 `store::open_read_only(&context.env.db_path)`；超过 16 ms 的查询放到后台线程，
//! 结果经通道送回，再用 `context.window.upgrade_in_event_loop` 调用本视图全局对象上的回调取走。
//! 视图模块在全局对象上注册的回调只持有自身的 `Weak`。

use std::{
    cell::{Cell, OnceCell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::Arc,
    time::Duration,
};

use crossbeam_channel::{SendError, Sender};
use jiff::Timestamp;
use model::WriteRequest;
use slint::ComponentHandle;
use store::ChangeSignal;

use super::{
    RangeRulerState,
    accounts::{AccountSettings, AccountsTarget},
    alerts::AlertSettings,
    client_bar::ClientBar,
    general::GeneralSettings,
    ledger::Ledger,
    overview::Overview,
    plugins::PluginSettings,
    pricing::Pricing,
    profiles::ProfileSettings,
    range_model::{RangeSelection, RangeSnapshot},
    ui::{ClientBarData, LedgerData, MainView, MainWindow},
};
use crate::{
    bridge::{Bridge, SettingsSaver},
    logging::Logger,
    quota_service::QuotaControl,
    settings::{Settings, WindowSettings},
    usage::UsageControl,
};

/// 主窗口主体区显示的页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Overview,
    Pricing,
    Settings,
}

/// 视图之间的跳转。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Navigation {
    /// 为汇总与明细表中的模型添加价格（ui.md §4.3）。
    Pricing {
        plugin_id: String,
        at: jiff::Timestamp,
        price_model: Option<String>,
        model: String,
    },
    /// 打开设置的账户分段（面板与概览的“添加账户”）。
    Accounts(AccountsTarget),
}

impl Navigation {
    /// 目标页面与它在主窗口上的视图；设置是覆盖层，没有对应视图。
    fn view(&self) -> (Page, Option<MainView>) {
        match self {
            Self::Pricing { .. } => (Page::Pricing, Some(MainView::Pricing)),
            Self::Accounts(_) => (Page::Settings, None),
        }
    }
}

/// 视图模块接收的事件。
pub trait ViewModule {
    /// 所在页面变为可见。
    fn activate(&mut self) {}
    /// 所在页面不再可见。
    fn deactivate(&mut self) {}
    /// 可见期间时间范围的选中项变化。
    fn range_changed(&mut self, _range: RangeSelection) {}
    /// 可见期间客户端按钮所选软件变化（ui.md §4.1）。
    fn plugin_changed(&mut self, _plugin: Option<&str>) {}
    /// 可见期间写线程发出变更信号。
    fn data_changed(&mut self, _signal: &ChangeSignal) {}
    /// 历史用量清理完成，与当前页面和窗口是否隐藏无关。
    fn purge_finished(&mut self) {}
    /// 主窗口被打开，与当前页面无关。
    fn window_shown(&mut self) {}
    /// 暂别概览与返回时不把时间推进当作用户切换筛选。
    fn pause_overview(&mut self) {
        self.deactivate();
    }
    fn resume_overview(&mut self) {
        self.activate();
    }
    fn refresh_snapshot(&mut self, _signal: Option<&ChangeSignal>) {}
    /// 其他视图跳转到本视图；随后切换页面并调用 `activate`。
    fn navigate(&mut self, _target: &Navigation) {}
    /// 界面语言变化；在所有页面（含隐藏页）重新推送文字之前使本模块的翻译缓存失效。
    fn language_changed(&mut self) {}
}

type SettingsListener = Box<dyn Fn(&Settings)>;

/// 界面与设置共用的设置值；写入经设置线程完成。
pub struct SharedSettings {
    current: RefCell<Settings>,
    saver: SettingsSaver,
    listeners: RefCell<Vec<SettingsListener>>,
}

impl SharedSettings {
    pub fn new(settings: Settings, saver: SettingsSaver) -> Rc<Self> {
        Rc::new(Self {
            current: RefCell::new(settings),
            saver,
            listeners: RefCell::default(),
        })
    }

    pub fn get(&self) -> Settings {
        self.current.borrow().clone()
    }

    /// 订阅 `update` 写入的修改，用于让主题、币种等立即生效。
    pub fn on_change(&self, listener: impl Fn(&Settings) + 'static) {
        self.listeners.borrow_mut().push(Box::new(listener));
    }

    /// 修改并保存设置，随后通知订阅者。
    #[allow(clippy::result_large_err)]
    pub fn update(&self, change: impl FnOnce(&mut Settings)) -> Result<(), SendError<Settings>> {
        change(&mut self.current.borrow_mut());
        let settings = self.get();
        self.saver.save(settings.clone())?;
        for listener in self.listeners.borrow().iter() {
            listener(&settings);
        }
        Ok(())
    }

    /// 保存主窗口几何尺寸，不通知订阅者。
    #[allow(clippy::result_large_err)]
    pub fn save_window(&self, window: WindowSettings) -> Result<(), SendError<Settings>> {
        self.current.borrow_mut().window = window;
        self.saver.save(self.get())
    }

    /// 保存额度查询时间，不通知订阅者。
    #[allow(clippy::result_large_err)]
    pub fn record_quota_attempt(&self, at: Timestamp) -> Result<(), SendError<Settings>> {
        self.current
            .borrow_mut()
            .quota
            .set_last_refresh_at(Some(at));
        self.saver.save(self.get())
    }
}

/// 程序装配时提供给视图模块的入口。
pub struct ViewEnv {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub writer: Sender<WriteRequest>,
    pub usage: UsageControl,
}

/// 单个视图模块持有的上下文。
#[derive(Clone)]
pub struct ViewContext {
    pub window: slint::Weak<MainWindow>,
    pub env: Rc<ViewEnv>,
    pub settings: Rc<SharedSettings>,
    range: Rc<Cell<RangeSnapshot>>,
    plugin: Rc<RefCell<Option<String>>>,
    shell: Weak<Shell>,
}

impl ViewContext {
    /// 当前范围预设。后台查询使用本次界面刷新时冻结的时刻。
    pub fn range(&self) -> RangeSelection {
        self.range.get().selection
    }

    pub(super) fn range_snapshot(&self) -> RangeSnapshot {
        self.range.get()
    }

    /// 客户端按钮当前选中的软件；`None` 为“全部”（ui.md §4.1）。
    pub fn plugin(&self) -> Option<String> {
        self.plugin.borrow().clone()
    }

    /// 选中客户端软件。在下一轮事件循环执行，可在本模块的回调中直接调用。
    pub fn select_plugin(&self, plugin: Option<String>) {
        select_plugin_later(self.shell.clone(), plugin);
    }

    pub(super) fn settings_refresh(&self) {
        if let Some(shell) = self.shell.upgrade() {
            shell.reload_snapshot(None);
        }
    }

    /// 模型移除了当前客户端。只修正筛选；排队期间主动选择了其他项时不再回退。
    pub(super) fn clear_stale_plugin(&self, removed: String) {
        let shell = self.shell.clone();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(shell) = shell.upgrade()
                && shell.plugin.borrow().as_deref() == Some(removed.as_str())
            {
                shell.update_plugin_filter(None);
            }
        });
    }

    /// 跳到另一个视图。在下一轮事件循环执行，可在本模块的回调中直接调用。
    pub fn navigate(&self, target: Navigation) {
        navigate_later(self.shell.clone(), target);
    }

    /// 界面语言变化：通知全部视图模块重新推送由 Rust 拼装的文字。
    pub fn language_changed(&self) {
        language_changed_later(self.shell.clone());
    }

    pub(super) fn invalidate_ledger_metadata(&self) {
        if let Some(shell) = self.shell.upgrade() {
            shell.invalidate_ledger_metadata();
        }
    }
}

#[derive(Default)]
struct Dispatcher {
    modules: Vec<(Page, Rc<RefCell<dyn ViewModule>>)>,
    page: Option<Page>,
}

impl Dispatcher {
    fn each_on(&self, page: Option<Page>, mut event: impl FnMut(&mut dyn ViewModule)) {
        for (owner, module) in &self.modules {
            if Some(*owner) == page {
                event(&mut *module.borrow_mut());
            }
        }
    }

    /// `None` 表示主窗口已隐藏。
    fn show(&mut self, page: Option<Page>) {
        self.show_with_filter(page, false);
    }

    fn show_with_filter(&mut self, page: Option<Page>, filter_changed: bool) {
        if self.page == page {
            return;
        }
        self.each_on(self.page, |module| {
            if self.page == Some(Page::Overview) && page.is_some() {
                module.pause_overview();
            } else {
                module.deactivate();
            }
        });
        self.page = page;
        self.each_on(page, |module| {
            if page == Some(Page::Overview) && !filter_changed {
                module.resume_overview();
            } else {
                module.activate();
            }
        });
    }

    fn range_changed(&self, range: RangeSelection) {
        self.each_on(self.page, |module| module.range_changed(range));
    }

    fn plugin_changed(&self, plugin: Option<&str>) {
        self.each_on(self.page, |module| module.plugin_changed(plugin));
    }

    fn data_changed(&self, signal: &ChangeSignal) {
        if matches!(signal, ChangeSignal::Purged { .. }) {
            self.purge_finished();
        }
        self.each_on(self.page, |module| module.data_changed(signal));
    }

    fn purge_finished(&self) {
        for (_, module) in &self.modules {
            module.borrow_mut().purge_finished();
        }
    }

    fn window_shown(&self) {
        for (_, module) in &self.modules {
            module.borrow_mut().window_shown();
        }
    }

    fn navigate(&self, target: &Navigation) {
        self.each_on(Some(target.view().0), |module| module.navigate(target));
    }

    /// 先通知所有页面使翻译缓存失效，再重新读取可见页面。隐藏页面在下次显示时读取。
    fn language_changed(&self) {
        for (_, module) in &self.modules {
            module.borrow_mut().language_changed();
        }
        let page = self.page;
        if page == Some(Page::Overview) {
            self.each_on(page, |module| {
                module.pause_overview();
                module.resume_overview();
            });
        } else {
            self.each_on(page, |module| module.deactivate());
            self.each_on(page, |module| module.activate());
        }
    }
}

type ChartListener = Box<dyn Fn(RangeSnapshot)>;
type PluginListener = Box<dyn Fn(Option<&str>)>;

struct Shell {
    window: slint::Weak<MainWindow>,
    visible: Cell<bool>,
    minimized: Cell<bool>,
    filter_changed_while_away: Cell<bool>,
    now: Box<dyn Fn() -> Timestamp>,
    dispatcher: RefCell<Dispatcher>,
    plugin: Rc<RefCell<Option<String>>>,
    client_bar: RefCell<Option<Rc<RefCell<ClientBar>>>>,
    range: Rc<Cell<RangeSnapshot>>,
    chart_refresh: RefCell<Option<ChartListener>>,
    plugin_listeners: RefCell<Vec<PluginListener>>,
    invalidate_metadata: OnceCell<Box<dyn Fn()>>,
}

impl Shell {
    fn begin_refresh(&self, selection: RangeSelection) -> RangeSnapshot {
        let snapshot = RangeSnapshot {
            selection,
            at: (self.now)(),
        };
        self.range.set(snapshot);
        snapshot
    }

    fn reload_client_bar(&self) {
        if let Some(client_bar) = self.client_bar.borrow().as_ref() {
            client_bar.borrow_mut().reload();
        }
    }

    fn refresh_header(&self) {
        self.reload_client_bar();
        if let Some(chart) = self.chart_refresh.borrow().as_ref() {
            chart(self.range.get());
        }
    }

    fn reload_snapshot(&self, signal: Option<&ChangeSignal>) {
        if self.dispatcher.borrow().page != Some(Page::Overview) {
            // 设置与定价页只同步插件可用性，窗口隐藏时不查询；返回概览或再次显示时一起追至新时刻。
            if self.dispatcher.borrow().page.is_some() {
                self.reload_client_bar();
            }
            return;
        }
        let snapshot = RangeSnapshot {
            selection: self.range.get().selection,
            at: (self.now)(),
        };
        if signal.is_some_and(|s| !snapshot.should_refresh(s)) {
            // 其他日期的数据也可能伴随客户端列表变化。只同步列表，不推进四处共享的时刻。
            self.reload_client_bar();
            return;
        }
        self.range.set(snapshot);
        self.dispatcher
            .borrow()
            .each_on(Some(Page::Overview), |m| m.refresh_snapshot(signal));
        self.refresh_header();
    }

    fn window_shown(&self) {
        self.minimized.set(false);
        self.dispatcher.borrow().window_shown();
        if !self.sync() {
            self.reload_snapshot(None);
        }
    }

    fn range_changed(&self, range: RangeSelection) {
        self.begin_refresh(range);
        if self.dispatcher.borrow().page != Some(Page::Overview) {
            self.filter_changed_while_away.set(true);
        }
        self.dispatcher.borrow().range_changed(range);
        if self.dispatcher.borrow().page.is_some() {
            self.reload_client_bar();
        }
        // 范围尺此时仍在执行 select；返回后装配层用同一快照重载柱图。
    }

    fn data_changed(&self, signal: &ChangeSignal) {
        if super::client_bar::affects(signal) {
            self.reload_snapshot(Some(signal));
            if self.dispatcher.borrow().page != Some(Page::Overview) {
                self.dispatcher.borrow().data_changed(signal);
            } else if matches!(signal, ChangeSignal::Purged { .. }) {
                self.dispatcher.borrow().purge_finished();
            }
        } else {
            self.dispatcher.borrow().data_changed(signal);
        }
    }

    fn invalidate_ledger_metadata(&self) {
        self.invalidate_metadata.get().expect("账本已装配")();
    }

    fn language_changed(&self) {
        let overview = self.dispatcher.borrow().page == Some(Page::Overview);
        if overview {
            self.begin_refresh(self.range.get().selection);
        }
        self.dispatcher.borrow().language_changed();
        if overview {
            self.refresh_header();
        } else {
            self.reload_client_bar();
        }
    }

    /// 选中客户端软件：写入选择并通知可见页面与柱状图；
    /// 设置与定价视图不按软件筛选，切到概览（ui.md §4.1）。
    fn select_plugin(&self, plugin: Option<&str>) {
        self.update_plugin_filter(plugin);
        if let Some(window) = self.window.upgrade()
            && (window.get_settings_open() || window.get_active_view() == MainView::Pricing)
        {
            window.invoke_switch_view(MainView::Overview);
        }
    }

    fn update_plugin_filter(&self, plugin: Option<&str>) {
        if self.plugin.borrow().as_deref() == plugin {
            return;
        }
        *self.plugin.borrow_mut() = plugin.map(str::to_owned);
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window
            .global::<ClientBarData>()
            .set_selected_plugin_id(plugin.unwrap_or_default().into());
        for listener in self.plugin_listeners.borrow().iter() {
            listener(plugin);
        }
        if self.dispatcher.borrow().page == Some(Page::Overview) {
            self.begin_refresh(self.range.get().selection);
            self.dispatcher.borrow().plugin_changed(plugin);
            self.refresh_header();
        } else {
            // 切回概览时统一取时并按新的用户筛选首次载入。
            self.filter_changed_while_away.set(true);
        }
    }

    /// 按窗口状态更新可见页面。
    fn sync(&self) -> bool {
        let page = self
            .window
            .upgrade()
            .filter(|_| self.visible.get())
            .map(|window| {
                if window.get_settings_open() {
                    return Page::Settings;
                }
                match window.get_active_view() {
                    MainView::Overview => Page::Overview,
                    MainView::Pricing => Page::Pricing,
                }
            });
        if self.dispatcher.borrow().page == page {
            return false;
        }
        if page == Some(Page::Overview) {
            self.begin_refresh(self.range.get().selection);
        }
        if page == Some(Page::Overview) && self.filter_changed_while_away.replace(false) {
            // 按新筛选重载数据；表格恢复保存的位置，只在偏移超出新列表末尾时夹取。
            self.dispatcher.borrow_mut().show_with_filter(page, true);
        } else {
            self.dispatcher.borrow_mut().show(page);
        }
        if page == Some(Page::Overview) {
            self.refresh_header();
        }
        page == Some(Page::Overview)
    }
}

// 设置订阅者同步执行，此时发起切换的模块仍持有可变借用。
fn language_changed_later(shell: Weak<Shell>) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(shell) = shell.upgrade() {
            shell.language_changed();
        }
    });
}

fn select_plugin_later(shell: Weak<Shell>, plugin: Option<String>) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(shell) = shell.upgrade() {
            shell.select_plugin(plugin.as_deref());
        }
    });
}

fn navigate_later(shell: Weak<Shell>, target: Navigation) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(shell) = shell.upgrade() else {
            return;
        };
        shell.dispatcher.borrow().navigate(&target);
        let Some(window) = shell.window.upgrade() else {
            return;
        };
        match target.view().1 {
            Some(view) => window.invoke_switch_view(view),
            None => {
                if !window.get_settings_open() {
                    window.invoke_focus_shortcuts();
                }
                window.set_settings_open(true);
                window.invoke_settings_toggled(true);
            }
        }
    });
}

thread_local! {
    // 变更信号回调要求 `Send`，它在界面线程执行时从这里取得分发器。
    static SHELL: RefCell<Weak<Shell>> = RefCell::default();
}

/// 主窗口的视图模块集合。
pub struct MainViews {
    shell: Rc<Shell>,
    range: Rc<Cell<RangeSnapshot>>,
    plugin: Rc<RefCell<Option<String>>>,
    plugins: Rc<RefCell<PluginSettings>>,
    pricing: Rc<RefCell<Pricing>>,
    accounts: Rc<RefCell<AccountSettings>>,
    alerts: Rc<RefCell<AlertSettings>>,
    profiles: Rc<RefCell<ProfileSettings>>,
    general: Rc<RefCell<GeneralSettings>>,
}

impl MainViews {
    /// 创建各视图模块并接上页面切换、时间范围与变更信号。须在界面线程调用一次。
    pub fn attach<C>(
        window: &MainWindow,
        bridge: &Bridge<C>,
        env: ViewEnv,
        settings: Rc<SharedSettings>,
        ruler: &mut RangeRulerState,
    ) -> Self {
        Self::attach_with_clock(window, bridge, env, settings, ruler, Timestamp::now)
    }

    /// 使用同一时钟冻结刷新边界；测试可在离屏窗口中精确推进时刻。
    pub fn attach_with_clock<C>(
        window: &MainWindow,
        bridge: &Bridge<C>,
        env: ViewEnv,
        settings: Rc<SharedSettings>,
        ruler: &mut RangeRulerState,
        now: impl Fn() -> Timestamp + 'static,
    ) -> Self {
        // 启动时选中“全部”（ui.md §4.1）
        let plugin = Rc::new(RefCell::new(None));
        let range = Rc::new(Cell::new(RangeSnapshot {
            selection: ruler.selection(),
            at: now(),
        }));
        let shell = Rc::new(Shell {
            window: window.as_weak(),
            visible: Cell::new(false),
            minimized: Cell::new(false),
            filter_changed_while_away: Cell::new(false),
            now: Box::new(now),
            dispatcher: RefCell::default(),
            plugin: Rc::clone(&plugin),
            client_bar: RefCell::default(),
            range: Rc::clone(&range),
            chart_refresh: RefCell::default(),
            plugin_listeners: RefCell::default(),
            invalidate_metadata: OnceCell::new(),
        });
        let context = ViewContext {
            window: window.as_weak(),
            env: Rc::new(env),
            settings,
            range: Rc::clone(&range),
            plugin: Rc::clone(&plugin),
            shell: Rc::downgrade(&shell),
        };
        crate::wire_date_range!(window, crate::bridge::main_window::ui);
        let client_bar = ClientBar::attach(window, context.clone());
        *shell.client_bar.borrow_mut() = Some(client_bar);
        let plugins = PluginSettings::attach(window, context.clone());
        let pricing = Pricing::attach(window, context.clone());
        let accounts = AccountSettings::attach(window, &context);
        let alerts = AlertSettings::attach(window, context.clone());
        let profiles = ProfileSettings::attach(window, &context);
        let ledger = Ledger::attach(window, context.clone());
        let general =
            GeneralSettings::attach(window, context.clone(), bridge.settings_results.clone());
        shell
            .invalidate_metadata
            .get_or_init(|| Box::new(ledger.borrow().metadata_marker()));
        bridge.on_refresh(ledger.borrow().metadata_invalidator());
        shell.dispatcher.borrow_mut().modules = vec![
            (Page::Overview, Overview::attach(window, context.clone())),
            (Page::Overview, ledger),
            (Page::Pricing, pricing.clone()),
            (Page::Settings, plugins.clone()),
            (Page::Settings, accounts.clone()),
            (Page::Settings, alerts.clone()),
            (Page::Settings, profiles.clone()),
            (Page::Settings, general.clone()),
        ];

        let weak = Rc::downgrade(&shell);
        window.on_view_changed(move |_| {
            if let Some(shell) = weak.upgrade() {
                shell.sync();
            }
        });
        let weak = Rc::downgrade(&shell);
        window.on_settings_toggled(move |_| {
            if let Some(shell) = weak.upgrade() {
                shell.sync();
            }
        });

        let weak = Rc::downgrade(&shell);
        ruler.on_range_changed(move |next| {
            if let Some(shell) = weak.upgrade() {
                shell.range_changed(next);
            }
        });

        SHELL.set(Rc::downgrade(&shell));
        bridge.on_refresh(|signal| {
            if let Some(shell) = SHELL.with_borrow(Weak::upgrade) {
                shell.data_changed(signal);
            }
        });

        Self {
            shell,
            range,
            plugin,
            plugins,
            pricing,
            accounts,
            alerts,
            profiles,
            general,
        }
    }

    /// 装配层注入程序日志句柄，供设置页在日志上限变更时调用 `Logger::set_limits`。
    pub fn set_logger(&self, logger: Arc<Logger>) {
        self.general.borrow_mut().set_logger(logger);
    }

    /// 配置模块，供装配层启动配置线程、接上托盘子菜单（`ProfileSettings::start`）。
    pub fn profiles(&self) -> &Rc<RefCell<ProfileSettings>> {
        &self.profiles
    }

    /// 装配层在额度服务启动后注入，供概览和设置的账户、提醒分段使用。
    pub fn set_quota_control(&self, quota: QuotaControl) {
        if let Some(window) = self.shell.window.upgrade() {
            Overview::set_quota_control(&window, quota.clone());
        }
        self.accounts.borrow_mut().set_quota_control(quota.clone());
        self.alerts.borrow_mut().set_quota_control(quota);
    }

    /// 插件设置模块，装配层用它订阅插件配置变化（`PluginSettings::on_changed`）。
    pub fn plugin_settings(&self) -> &Rc<RefCell<PluginSettings>> {
        &self.plugins
    }

    /// 价格模块，供装配层注入重算服务和转发进度。
    pub fn pricing(&self) -> &Rc<RefCell<Pricing>> {
        &self.pricing
    }

    /// 主窗口打开后调用；调用方先设置好目标页面。
    pub fn window_shown(&self) {
        self.shell.visible.set(true);
        self.shell.window_shown();
    }

    /// 最小化事件不清空选区或当前表格。
    pub fn window_minimized(&self) {
        self.shell.minimized.set(true);
    }

    /// 系统任务栏还原与重复的尺寸通知分开处理；托盘主动唤起已消费此标记。
    pub fn window_restored(&self) {
        if self.shell.visible.get() && self.shell.minimized.replace(false) {
            self.shell.window_shown();
        }
    }

    /// 主窗口隐藏后调用。
    pub fn window_hidden(&self) {
        let dispatcher = self.shell.dispatcher.borrow();
        if matches!(dispatcher.page, Some(Page::Settings | Page::Pricing)) {
            // 暂停的概览可能仍保存打开的阅读器；关闭窗口时必须释放正文预览。
            dispatcher.each_on(Some(Page::Overview), |module| module.deactivate());
            if let Some(window) = self.shell.window.upgrade() {
                // 只清除阅读器侧栏位移，保留普通表的待恢复滚动位置。
                window.global::<LedgerData>().set_resume_side_offset(-1.0);
            }
        }
        drop(dispatcher);
        self.shell.visible.set(false);
        self.shell.sync();
    }

    /// 从主窗口之外跳到指定视图。
    pub fn navigate(&self, target: Navigation) {
        navigate_later(Rc::downgrade(&self.shell), target);
    }

    pub fn range_snapshot(&self) -> RangeSnapshot {
        self.range.get()
    }

    /// 写线程信号分发至各视图后，把同一快照交给柱状图。
    pub fn on_chart_refresh(&self, refresh: impl Fn(RangeSnapshot) + 'static) {
        self.shell.chart_refresh.replace(Some(Box::new(refresh)));
    }

    /// 当前可见页面；主窗口隐藏时为 `None`。
    pub fn page(&self) -> Option<Page> {
        self.shell.dispatcher.borrow().page
    }

    /// 视图模块看到的时间范围选中项。
    pub fn range(&self) -> RangeSelection {
        self.range.get().selection
    }

    /// 界面语言变化：通知全部视图模块重新推送由 Rust 拼装的文字。
    pub fn language_changed(&self) {
        language_changed_later(Rc::downgrade(&self.shell));
    }

    /// 只标脏，下一次账本查询重读价格与插件信息。
    pub fn invalidate_ledger_metadata(&self) {
        self.shell.invalidate_ledger_metadata();
    }

    /// 客户端按钮当前选中的软件；`None` 为“全部”。
    pub fn plugin(&self) -> Option<String> {
        self.plugin.borrow().clone()
    }

    /// 选中客户端软件；`None` 为“全部”。
    pub fn select_plugin(&self, plugin: Option<String>) {
        select_plugin_later(Rc::downgrade(&self.shell), plugin);
    }

    /// 订阅所选软件的变化；装配层用它按软件重查柱状图日序列（ui.md §4.1）。
    pub fn on_plugin_changed(&self, listener: impl Fn(Option<&str>) + 'static) {
        self.shell
            .plugin_listeners
            .borrow_mut()
            .push(Box::new(listener));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_attempt_is_saved_without_notifying_listeners() {
        let (tx, rx) = crossbeam_channel::unbounded();
        let settings = SharedSettings::new(Settings::default(), SettingsSaver { tx });
        let calls = Rc::new(Cell::new(0));
        let listener_calls = Rc::clone(&calls);
        settings.on_change(move |_| listener_calls.set(listener_calls.get() + 1));
        let at: Timestamp = "2026-12-12T03:30:05Z".parse().unwrap();

        settings.record_quota_attempt(at).unwrap();

        assert_eq!(settings.get().quota.last_refresh_at(), Some(at));
        let crate::bridge::SettingsRequest::Save(saved) = rx.try_recv().unwrap() else {
            panic!("预期保存设置请求");
        };
        assert_eq!(saved.quota.last_refresh_at(), Some(at));
        assert!(rx.try_recv().is_err());
        assert_eq!(calls.get(), 0);
    }

    struct Recorder {
        name: &'static str,
        log: Rc<RefCell<Vec<String>>>,
    }

    impl Recorder {
        fn record(&self, event: &str) {
            self.log.borrow_mut().push(format!("{} {event}", self.name));
        }
    }

    impl ViewModule for Recorder {
        fn activate(&mut self) {
            self.record("activate");
        }
        fn deactivate(&mut self) {
            self.record("deactivate");
        }
        fn range_changed(&mut self, _range: RangeSelection) {
            self.record("range");
        }
        fn plugin_changed(&mut self, plugin: Option<&str>) {
            self.record(plugin.unwrap_or("全部"));
        }
        fn data_changed(&mut self, _signal: &ChangeSignal) {
            self.record("data");
        }
        fn purge_finished(&mut self) {
            self.record("purge_finished");
        }
        fn window_shown(&mut self) {
            self.record("shown");
        }
        fn navigate(&mut self, _target: &Navigation) {
            self.record("navigate");
        }
        fn language_changed(&mut self) {
            self.record("language");
        }
    }

    #[test]
    fn language_change_notifies_hidden_pages_before_any_visible_reload() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let module = |name| -> Rc<RefCell<dyn ViewModule>> {
            Rc::new(RefCell::new(Recorder {
                name,
                log: Rc::clone(&log),
            }))
        };
        let mut dispatcher = Dispatcher {
            modules: vec![
                (Page::Overview, module("overview")),
                (Page::Overview, module("ledger")),
                (Page::Settings, module("general")),
            ],
            page: Some(Page::Settings),
        };
        let take = || log.borrow_mut().drain(..).collect::<Vec<_>>();
        dispatcher.language_changed();
        assert_eq!(
            take(),
            [
                "overview language",
                "ledger language",
                "general language",
                "general deactivate",
                "general activate",
            ]
        );

        dispatcher.show(Some(Page::Overview));
        let _ = take();
        dispatcher.language_changed();
        assert_eq!(
            take(),
            [
                "overview language",
                "ledger language",
                "general language",
                "overview deactivate",
                "overview activate",
                "ledger deactivate",
                "ledger activate",
            ]
        );

        dispatcher.show(None);
        let _ = take();
        dispatcher.language_changed();
        assert_eq!(
            take(),
            ["overview language", "ledger language", "general language"]
        );
    }

    #[test]
    fn events_reach_only_the_modules_they_concern() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let module = |name| -> Rc<RefCell<dyn ViewModule>> {
            Rc::new(RefCell::new(Recorder {
                name,
                log: Rc::clone(&log),
            }))
        };
        let mut dispatcher = Dispatcher {
            modules: vec![
                (Page::Overview, module("overview")),
                (Page::Overview, module("ledger")),
                (Page::Pricing, module("pricing")),
                (Page::Settings, module("plugins")),
                (Page::Settings, module("general")),
            ],
            page: None,
        };
        let range = RangeSelection::Today;
        let take = || log.borrow_mut().drain(..).collect::<Vec<_>>();

        dispatcher.range_changed(range);
        dispatcher.data_changed(&ChangeSignal::Repriced);
        assert!(take().is_empty());

        dispatcher.show(Some(Page::Overview));
        dispatcher.show(Some(Page::Overview));
        dispatcher.range_changed(range);
        dispatcher.plugin_changed(Some("example"));
        dispatcher.plugin_changed(None);
        dispatcher.data_changed(&ChangeSignal::Repriced);
        assert_eq!(
            take(),
            [
                "overview activate",
                "ledger activate",
                "overview range",
                "ledger range",
                "overview example",
                "ledger example",
                "overview 全部",
                "ledger 全部",
                "overview data",
                "ledger data"
            ]
        );

        dispatcher.navigate(&Navigation::Pricing {
            plugin_id: "plugin".into(),
            at: jiff::Timestamp::UNIX_EPOCH,
            price_model: None,
            model: "example".into(),
        });
        dispatcher.show(Some(Page::Settings));
        assert_eq!(
            take(),
            [
                "pricing navigate",
                "overview deactivate",
                "ledger deactivate",
                "plugins activate",
                "general activate"
            ]
        );

        dispatcher.show(None);
        assert_eq!(take(), ["plugins deactivate", "general deactivate"]);

        dispatcher.window_shown();
        assert_eq!(
            take(),
            [
                "overview shown",
                "ledger shown",
                "pricing shown",
                "plugins shown",
                "general shown"
            ]
        );
    }

    #[test]
    fn purged_signal_reaches_purge_finished_regardless_of_page_or_visibility() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let module = |name| -> Rc<RefCell<dyn ViewModule>> {
            Rc::new(RefCell::new(Recorder {
                name,
                log: Rc::clone(&log),
            }))
        };
        let mut dispatcher = Dispatcher {
            modules: vec![
                (Page::Overview, module("overview")),
                (Page::Pricing, module("pricing")),
                (Page::Settings, module("general")),
            ],
            page: None,
        };
        let take = || log.borrow_mut().drain(..).collect::<Vec<_>>();
        let purged = ChangeSignal::Purged {
            days: std::collections::BTreeSet::new(),
        };

        // 窗口隐藏时也通知 purge_finished，但不触发 data_changed。
        dispatcher.data_changed(&purged);
        assert_eq!(
            take(),
            [
                "overview purge_finished",
                "pricing purge_finished",
                "general purge_finished",
            ]
        );

        // 位于定价页时，除当前页 data_changed 外，隐藏页仍收到 purge_finished。
        dispatcher.show(Some(Page::Pricing));
        let _ = take();
        dispatcher.data_changed(&purged);
        assert_eq!(
            take(),
            [
                "overview purge_finished",
                "pricing purge_finished",
                "general purge_finished",
                "pricing data",
            ]
        );

        // 其他信号仍只投递给当前页。
        dispatcher.data_changed(&ChangeSignal::Repriced);
        assert_eq!(take(), ["pricing data"]);
    }
}
