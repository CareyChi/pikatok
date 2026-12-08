//! 主窗口各视图模块的装配、事件分发与共用入口（dev-ui.md U05–U09）。
//!
//! 视图模块只在所在页面可见时收到范围与数据变更；页面变为可见时收到 `activate`，应整体读取。
//! 读取用 `store::open_read_only(&context.env.db_path)`；超过 16 ms 的查询放到后台线程，
//! 结果经通道送回，再用 `context.window.upgrade_in_event_loop` 调用本视图全局对象上的回调取走。
//! 视图模块在全局对象上注册的回调只持有自身的 `Weak`。

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    time::Duration,
};

use crossbeam_channel::{SendError, Sender};
use model::WriteRequest;
use slint::ComponentHandle;
use store::{ChangeSignal, DateRange};

use super::{
    RangeRulerState,
    accounts::{AccountSettings, AccountsTarget},
    alerts::AlertSettings,
    general::GeneralSettings,
    ledger::Ledger,
    overview::Overview,
    plugins::PluginSettings,
    pricing::Pricing,
    profiles::ProfileSettings,
    quota::Quota,
    sidebar::Sidebar,
    ui::{MainView, MainWindow, SidebarData},
};
use crate::{
    bridge::{Bridge, SettingsSaver},
    quota_service::QuotaControl,
    settings::{Settings, WindowSettings},
    usage::UsageControl,
};

/// 主窗口主体区显示的页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Overview,
    Ledger,
    Quota,
    Pricing,
    Settings,
}

/// 跳到账本时附带的筛选（ui.md §4.2）。客户端由侧边栏选择，不在此列。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerFilter {
    /// 模型展示名称。
    Model(String),
    HighTier,
    Unpriced,
}

/// 视图之间的跳转。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Navigation {
    Ledger(LedgerFilter),
    /// 为账本中的模型添加价格（ui.md §4.3）。
    Pricing {
        provider: Option<String>,
        model: String,
    },
    /// 打开设置的账户分段（面板的“添加账户”、额度视图的“编辑”）。
    Accounts(AccountsTarget),
}

impl Navigation {
    /// 目标页面与它在主窗口上的视图；设置是覆盖层，没有对应视图。
    fn view(&self) -> (Page, Option<MainView>) {
        match self {
            Self::Ledger(_) => (Page::Ledger, Some(MainView::Ledger)),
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
    /// 可见期间范围尺选中范围变化。
    fn range_changed(&mut self, _range: DateRange) {}
    /// 可见期间侧边栏所选软件变化（ui.md §4.1）。
    fn plugin_changed(&mut self, _plugin: Option<&str>) {}
    /// 可见期间写线程发出变更信号。
    fn data_changed(&mut self, _signal: &ChangeSignal) {}
    /// 主窗口被打开，与当前页面无关。
    fn window_shown(&mut self) {}
    /// 其他视图跳转到本视图；随后切换页面并调用 `activate`。
    fn navigate(&mut self, _target: &Navigation) {}
    /// 界面语言变化；重新推送由 Rust 拼装的文字。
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
    range: Rc<Cell<DateRange>>,
    plugin: Rc<RefCell<Option<String>>>,
    shell: Weak<Shell>,
}

impl ViewContext {
    /// 范围尺当前选中的日期范围。
    pub fn range(&self) -> DateRange {
        self.range.get()
    }

    /// 侧边栏当前选中的软件；`None` 为“全部”（ui.md §4.1）。
    pub fn plugin(&self) -> Option<String> {
        self.plugin.borrow().clone()
    }

    /// 在侧边栏选中软件。在下一轮事件循环执行，可在本模块的回调中直接调用。
    pub fn select_plugin(&self, plugin: Option<String>) {
        select_plugin_later(self.shell.clone(), plugin);
    }

    /// 跳到另一个视图。在下一轮事件循环执行，可在本模块的回调中直接调用。
    pub fn navigate(&self, target: Navigation) {
        navigate_later(self.shell.clone(), target);
    }

    /// 界面语言变化：通知全部视图模块重新推送由 Rust 拼装的文字。
    pub fn language_changed(&self) {
        if let Some(shell) = self.shell.upgrade() {
            shell.dispatcher.borrow().language_changed();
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
        if self.page == page {
            return;
        }
        self.each_on(self.page, |module| module.deactivate());
        self.page = page;
        self.each_on(page, |module| module.activate());
    }

    fn range_changed(&self, range: DateRange) {
        self.each_on(self.page, |module| module.range_changed(range));
    }

    fn plugin_changed(&self, plugin: Option<&str>) {
        self.each_on(self.page, |module| module.plugin_changed(plugin));
    }

    fn data_changed(&self, signal: &ChangeSignal) {
        self.each_on(self.page, |module| module.data_changed(signal));
    }

    fn window_shown(&self) {
        for (_, module) in &self.modules {
            module.borrow_mut().window_shown();
        }
    }

    fn navigate(&self, target: &Navigation) {
        self.each_on(Some(target.view().0), |module| module.navigate(target));
    }

    /// 界面语言变化：可见页面重新读取（`activate` 应整体读取）；隐藏页面在下次显示时读取。
    fn language_changed(&self) {
        let page = self.page;
        self.each_on(page, |module| module.deactivate());
        self.each_on(page, |module| module.activate());
    }
}

type PluginListener = Box<dyn Fn(Option<&str>)>;

struct Shell {
    window: slint::Weak<MainWindow>,
    visible: Cell<bool>,
    dispatcher: RefCell<Dispatcher>,
    plugin: Rc<RefCell<Option<String>>>,
    sidebar: RefCell<Option<Rc<RefCell<Sidebar>>>>,
    plugin_listeners: RefCell<Vec<PluginListener>>,
}

impl Shell {
    fn reload_sidebar(&self) {
        if let Some(sidebar) = self.sidebar.borrow().as_ref() {
            sidebar.borrow_mut().reload();
        }
    }

    fn window_shown(&self) {
        self.dispatcher.borrow().window_shown();
        self.reload_sidebar();
        self.sync();
    }

    fn range_changed(&self, range: DateRange) {
        self.dispatcher.borrow().range_changed(range);
        self.reload_sidebar();
    }

    fn data_changed(&self, signal: &ChangeSignal) {
        self.dispatcher.borrow().data_changed(signal);
        if let Some(sidebar) = self.sidebar.borrow().as_ref() {
            sidebar.borrow_mut().data_changed(signal);
        }
    }

    fn language_changed(&self) {
        self.dispatcher.borrow().language_changed();
        self.reload_sidebar();
    }

    /// 侧边栏选中软件：写入选择并通知可见页面与范围尺；
    /// 设置、额度与价格视图不按软件筛选，切到概览（ui.md §4.1）。
    fn select_plugin(&self, plugin: Option<&str>) {
        *self.plugin.borrow_mut() = plugin.map(str::to_owned);
        let Some(window) = self.window.upgrade() else {
            return;
        };
        window
            .global::<SidebarData>()
            .set_selected_plugin_id(plugin.unwrap_or_default().into());
        self.dispatcher.borrow().plugin_changed(plugin);
        for listener in self.plugin_listeners.borrow().iter() {
            listener(plugin);
        }
        if window.get_settings_open()
            || matches!(
                window.get_active_view(),
                MainView::Quota | MainView::Pricing
            )
        {
            window.invoke_switch_view(MainView::Overview);
        }
    }

    /// 按窗口状态更新可见页面。
    fn sync(&self) {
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
                    MainView::Ledger => Page::Ledger,
                    MainView::Quota => Page::Quota,
                    MainView::Pricing => Page::Pricing,
                }
            });
        self.dispatcher.borrow_mut().show(page);
    }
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
    range: Rc<Cell<DateRange>>,
    plugin: Rc<RefCell<Option<String>>>,
    plugins: Rc<RefCell<PluginSettings>>,
    pricing: Rc<RefCell<Pricing>>,
    accounts: Rc<RefCell<AccountSettings>>,
    alerts: Rc<RefCell<AlertSettings>>,
    profiles: Rc<RefCell<ProfileSettings>>,
    quota: Rc<RefCell<Quota>>,
}

impl MainViews {
    /// 创建各视图模块并接上页面切换、范围尺与变更信号。须在界面线程调用一次。
    pub fn attach<C>(
        window: &MainWindow,
        bridge: &Bridge<C>,
        env: ViewEnv,
        settings: Rc<SharedSettings>,
        ruler: &mut RangeRulerState,
    ) -> Self {
        // 启动时选中“全部”（ui.md §4.1）
        let plugin = Rc::new(RefCell::new(None));
        let shell = Rc::new(Shell {
            window: window.as_weak(),
            visible: Cell::new(false),
            dispatcher: RefCell::default(),
            plugin: Rc::clone(&plugin),
            sidebar: RefCell::default(),
            plugin_listeners: RefCell::default(),
        });
        let range = Rc::new(Cell::new(ruler.selected_range()));
        let context = ViewContext {
            window: window.as_weak(),
            env: Rc::new(env),
            settings,
            range: Rc::clone(&range),
            plugin: Rc::clone(&plugin),
            shell: Rc::downgrade(&shell),
        };
        let sidebar = Sidebar::attach(window, context.clone());
        *shell.sidebar.borrow_mut() = Some(sidebar);
        let plugins = PluginSettings::attach(window, context.clone());
        let pricing = Pricing::attach(window, context.clone());
        let accounts = AccountSettings::attach(window, &context);
        let alerts = AlertSettings::attach(window, context.clone());
        let profiles = ProfileSettings::attach(window, &context);
        let quota = Quota::attach(window, context.clone());
        shell.dispatcher.borrow_mut().modules = vec![
            (Page::Overview, Overview::attach(window, context.clone())),
            (Page::Ledger, Ledger::attach(window, context.clone())),
            (Page::Quota, quota.clone()),
            (Page::Pricing, pricing.clone()),
            (Page::Settings, plugins.clone()),
            (Page::Settings, accounts.clone()),
            (Page::Settings, alerts.clone()),
            (Page::Settings, profiles.clone()),
            (
                Page::Settings,
                GeneralSettings::attach(window, context, bridge.settings_results.clone()),
            ),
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
        let selected = Rc::clone(&range);
        ruler.on_range_changed(move |next| {
            selected.set(next);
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
            quota,
        }
    }

    /// 配置模块，供装配层启动配置线程、接上托盘子菜单（`ProfileSettings::start`）。
    pub fn profiles(&self) -> &Rc<RefCell<ProfileSettings>> {
        &self.profiles
    }

    /// 装配层在额度服务启动后注入，供额度视图与设置的账户、提醒分段使用。
    pub fn set_quota_control(&self, quota: QuotaControl) {
        self.accounts.borrow_mut().set_quota_control(quota.clone());
        self.alerts.borrow_mut().set_quota_control(quota.clone());
        self.quota.borrow_mut().set_quota_control(quota);
    }

    /// 额度模块，供装配层接入“开始刷新”通知（`Quota::connect_feed`）。
    pub fn quota(&self) -> &Rc<RefCell<Quota>> {
        &self.quota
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

    /// 主窗口隐藏后调用。
    pub fn window_hidden(&self) {
        self.shell.visible.set(false);
        self.shell.sync();
    }

    /// 从主窗口之外跳到指定视图。
    pub fn navigate(&self, target: Navigation) {
        navigate_later(Rc::downgrade(&self.shell), target);
    }

    /// 当前可见页面；主窗口隐藏时为 `None`。
    pub fn page(&self) -> Option<Page> {
        self.shell.dispatcher.borrow().page
    }

    /// 视图模块看到的选中日期范围。
    pub fn range(&self) -> DateRange {
        self.range.get()
    }

    /// 界面语言变化：通知全部视图模块重新推送由 Rust 拼装的文字。
    pub fn language_changed(&self) {
        self.shell.language_changed();
    }

    /// 侧边栏当前选中的软件；`None` 为“全部”。
    pub fn plugin(&self) -> Option<String> {
        self.plugin.borrow().clone()
    }

    /// 在侧边栏选中软件；`None` 为“全部”。
    pub fn select_plugin(&self, plugin: Option<String>) {
        select_plugin_later(Rc::downgrade(&self.shell), plugin);
    }

    /// 订阅侧边栏所选软件的变化；装配层用它按软件重查范围尺日序列（ui.md §4.1）。
    pub fn on_plugin_changed(&self, listener: impl Fn(Option<&str>) + 'static) {
        self.shell
            .plugin_listeners
            .borrow_mut()
            .push(Box::new(listener));
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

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
        fn range_changed(&mut self, _range: DateRange) {
            self.record("range");
        }
        fn plugin_changed(&mut self, plugin: Option<&str>) {
            self.record(plugin.unwrap_or("全部"));
        }
        fn data_changed(&mut self, _signal: &ChangeSignal) {
            self.record("data");
        }
        fn window_shown(&mut self) {
            self.record("shown");
        }
        fn navigate(&mut self, _target: &Navigation) {
            self.record("navigate");
        }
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
                (Page::Ledger, module("ledger")),
                (Page::Settings, module("plugins")),
                (Page::Settings, module("general")),
            ],
            page: None,
        };
        let day = date(2026, 12, 7);
        let range = DateRange {
            start: day,
            end: day,
        };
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
                "overview range",
                "overview example",
                "overview 全部",
                "overview data"
            ]
        );

        dispatcher.navigate(&Navigation::Ledger(LedgerFilter::Unpriced));
        dispatcher.show(Some(Page::Settings));
        assert_eq!(
            take(),
            [
                "ledger navigate",
                "overview deactivate",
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
                "plugins shown",
                "general shown"
            ]
        );
    }
}
