//! 设置的币种、外观、启动、数据、关于、开发者分段的数据接入（ui.md §4.6）。
//!
//! 文件、注册表与数据库的读取以及启动项、桌面快捷方式的写入在一个后台线程按提交顺序执行；
//! 设置经 `SharedSettings` 写入，清理请求经写线程执行（dev-core.md K09）。

use std::{
    cell::{Cell, RefCell},
    collections::BTreeSet,
    error::Error,
    ffi::OsStr,
    io,
    path::Path,
    process::{Child, Command},
    rc::{Rc, Weak},
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{Zoned, civil::Date};
use model::{Account, WriteRequest};
use plugin::{BuiltinPlugin, HostInfo, InputType, LoadedPlugin, PluginStatus, load_plugins};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use store::{ChangeSignal, DateRange};

use super::{
    ui::{
        AboutData, AlertsData, AppearanceData, CurrencyData, DeveloperData, LedgerData, MainWindow,
        RefreshData, StartupData, StorageData, StoragePurgeState, Theme, ThemeMode,
    },
    views::{SharedSettings, ViewContext, ViewModule},
};
use crate::{
    bridge::SettingsResult,
    i18n::{self, BUILTIN_LANGUAGE, LanguagePlugin},
    logging::{Logger, log_update_opt},
    platform, price_sources, rates,
    resources::builtin_plugins,
    settings::{self, Currency, Language, Settings, TrayIconStyle, UpdateChannel},
    update_check,
    update_service::{
        AutoUpdateFailure, UpdateControl, UpdateServiceError, UpdateStage, UpdateState,
    },
    usage::read_plugin_rows,
};

const PLUGIN_API_VERSION: i64 = 1;

const THEMES: [(settings::Theme, ThemeMode); 3] = [
    (settings::Theme::System, ThemeMode::Auto),
    (settings::Theme::Light, ThemeMode::Light),
    (settings::Theme::Dark, ThemeMode::Dark),
];

/// “本机用量”刷新间隔的选项顺序，与 refresh.slint 中的选项一致：2、5（缺省）、10、30、60 秒。
const USAGE_REFRESH_CHOICES: [u64; 5] = [2, 5, 10, 30, 60];
/// “定价自动获取间隔”的选项顺序，与 developer.slint 中的选项一致：5、10、30（缺省）、60 分钟。
const PRICE_REFRESH_CHOICES: [u64; 4] = [5, 10, 30, 60];
/// “更新检测频率”的选项顺序，与 developer.slint 中的选项一致：5（缺省）、10、30、60 分钟。
const UPDATE_CHECK_CHOICES: [u64; 4] = [5, 10, 30, 60];
/// “日志保留天数”的选项顺序，与 developer.slint 中的选项一致：1、3、7（缺省）、14、30 天。
const LOG_DAYS_CHOICES: [u32; 5] = [1, 3, 7, 14, 30];
/// “日志大小上限”的选项顺序，与 developer.slint 中的选项一致：5、10（缺省）、20、50 MB。
const LOG_MAX_MB_CHOICES: [u32; 4] = [5, 10, 20, 50];
/// “托盘图标样式”的选项顺序，与 developer.slint 中的选项一致：应用图标（缺省）、额度电池。
const TRAY_ICON_CHOICES: [TrayIconStyle; 2] = [TrayIconStyle::App, TrayIconStyle::Battery];
/// “额度查询”间隔的选项顺序，与 refresh.slint 中的选项一致：缺省（按插件建议）、1、5、15、30、60 分钟、仅手动。
const QUOTA_REFRESH_CHOICES: [Option<u32>; 7] = [
    None,
    Some(60),
    Some(300),
    Some(900),
    Some(1800),
    Some(3600),
    Some(0),
];

/// 设置页“关于”分段所需的更新服务操作（ui.md §4.6）。
pub trait UpdateCommands {
    fn state(&self) -> UpdateState;
    fn check_now(&self, channel: UpdateChannel) -> Result<(), UpdateServiceError>;
    fn on_change(&self, listener: Box<dyn Fn(UpdateState) + Send>);
    fn logger(&self) -> Option<Arc<Logger>> {
        None
    }
    fn auto_failure(&self) -> Option<AutoUpdateFailure> {
        None
    }
}

impl UpdateCommands for UpdateControl {
    fn state(&self) -> UpdateState {
        Self::state(self)
    }

    fn check_now(&self, channel: UpdateChannel) -> Result<(), UpdateServiceError> {
        Self::check_now(self, channel)
    }

    fn on_change(&self, listener: Box<dyn Fn(UpdateState) + Send>) {
        Self::on_change(self, listener);
    }

    fn logger(&self) -> Option<Arc<Logger>> {
        Self::logger(self)
    }

    fn auto_failure(&self) -> Option<AutoUpdateFailure> {
        Self::auto_failure(self)
    }
}

thread_local! {
    /// 界面线程持有的更新命令弱引用，供后台状态回调回到事件循环时读取最新自动更新失败记录。
    static UPDATE_COMMANDS: RefCell<Option<Weak<dyn UpdateCommands>>> = const { RefCell::new(None) };
}

/// 把更新服务接到设置页的“关于”和“开发者”分段（ui.md §4.6）。
///
/// 写入当前状态、订阅后续变化并接入手动检查、通道切换及模拟更新；须在界面线程调用一次。
pub fn attach_update_settings(
    window: &MainWindow,
    update: Rc<dyn UpdateCommands>,
    settings: &Rc<SharedSettings>,
) {
    UPDATE_COMMANDS.set(Some(Rc::downgrade(&update)));
    let logger = update.logger();
    apply_update_state(window, &update.state(), update.auto_failure().as_ref());

    let weak = window.as_weak();
    update.on_change(Box::new(move |state| {
        let weak = weak.clone();
        // 状态回调在后台线程触发，属性写入须回到事件循环。
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(window) = weak.upgrade() {
                let failure = UPDATE_COMMANDS
                    .with_borrow(|slot| slot.as_ref().and_then(Weak::upgrade))
                    .and_then(|commands| commands.auto_failure());
                apply_update_state(&window, &state, failure.as_ref());
            }
        });
    }));

    let update_for_check = Rc::clone(&update);
    let check_settings = Rc::downgrade(settings);
    let check_logger = logger.clone();
    window.global::<AboutData>().on_check_requested(move || {
        let Some(settings) = check_settings.upgrade() else {
            return;
        };
        let channel = settings
            .get()
            .update
            .channel_for(&crate::update_service::current_version());
        if let Err(error) = update_for_check.check_now(channel) {
            log_update_opt(check_logger.as_deref(), &format!("检查更新失败：{error}"));
        }
    });

    let update_for_simulation = Rc::clone(&update);
    let simulation_settings = Rc::downgrade(settings);
    let sim_logger = logger.clone();
    window
        .global::<DeveloperData>()
        .on_simulate_toggled(move |enable| {
            let Some(settings) = simulation_settings.upgrade() else {
                return;
            };
            if let Err(error) =
                settings.update(|settings| settings.developer.simulate_update = enable)
            {
                eprintln!("保存设置失败：{error}");
                return;
            }
            if let Err(error) = update_for_simulation.check_now(
                settings
                    .get()
                    .update
                    .channel_for(&crate::update_service::current_version()),
            ) {
                log_update_opt(sim_logger.as_deref(), &format!("检查更新失败：{error}"));
            }
        });

    let last_channel = Cell::new(
        settings
            .get()
            .update
            .channel_for(&crate::update_service::current_version()),
    );
    settings.on_change(move |current| {
        let channel = current
            .update
            .channel_for(&crate::update_service::current_version());
        if last_channel.replace(channel) != channel
            && let Err(error) = update.check_now(channel)
        {
            log_update_opt(logger.as_deref(), &format!("检查更新失败：{error}"));
        }
    });
}

/// 按当前展示币种重算并写入币种分段的汇率状态行（ui.md §4.6）。
pub fn refresh_rate_text(window: &MainWindow, settings: &SharedSettings) {
    let currency = settings.get().money.display;
    window
        .global::<CurrencyData>()
        .set_rate_text(rate_line(currency).into());
}

fn collapse_single_line(text: &str) -> String {
    text.split(['\r', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// 把更新服务状态映射为“关于”分段的结果文字与按钮状态（ui.md §4.6）。
fn apply_update_state(
    window: &MainWindow,
    state: &UpdateState,
    auto_failure: Option<&AutoUpdateFailure>,
) {
    let data = window.global::<AboutData>();
    data.set_update_busy(state.is_busy());
    match state {
        UpdateState::Idle => {
            data.set_update_text("".into());
            data.set_update_release_url("".into());
        }
        UpdateState::Checking => {
            data.set_update_text(crate::tr!("正在检查更新…").into());
            data.set_update_release_url("".into());
        }
        UpdateState::UpToDate { no_release, .. } => {
            data.set_update_text(
                if *no_release {
                    crate::tr!("暂无可用版本")
                } else {
                    crate::tr!("已是最新版本")
                }
                .into(),
            );
            data.set_update_release_url("".into());
        }
        UpdateState::Available(available) => {
            let text = match auto_failure.filter(|f| f.version == available.version) {
                Some(failure) => crate::tr!(
                    "自动更新至 {} 失败：{}",
                    available.version,
                    collapse_single_line(&failure.message)
                ),
                None => crate::tr!("发现新版本 {}", available.version),
            };
            data.set_update_text(text.into());
            // 没有当前平台的更新包时不能应用内更新，改为打开发行页（ui.md §4.9）。
            data.set_update_release_url(if available.asset.is_some() {
                "".into()
            } else {
                available.release_url.clone().into()
            });
        }
        UpdateState::Downloading { .. }
        | UpdateState::Installing { .. }
        | UpdateState::Restarting { .. } => {}
        UpdateState::Failed { stage, .. } => {
            if *stage == UpdateStage::Check {
                data.set_update_text(crate::tr!("检查更新失败").into());
                data.set_update_release_url("".into());
            }
        }
    }
}

enum Job {
    SettingsFile,
    Autostart,
    SetAutostart(bool),
    Shortcut,
    Hosts,
    Languages,
    CheckPurge(Date),
    SetLogLimits {
        logger: Arc<Logger>,
        days: u32,
        max_mb: u32,
    },
}

enum Reply {
    /// `Ok(Some((行, 列)))` 为设置文件解析失败的位置；`Err` 为无法读取。
    SettingsFile(Result<Option<(usize, usize)>, ()>),
    Autostart(Option<bool>),
    AutostartWritten {
        enable: bool,
        written: bool,
    },
    /// 桌面快捷方式是否创建成功。
    Shortcut(bool),
    Hosts(Option<Vec<String>>),
    /// 已启用的语言插件；读取失败时为空，界面用内置中文。
    Languages(Vec<LanguagePlugin>),
    Purged(bool),
    /// 设置文件写盘结果，`true` 为写入失败。
    SettingsSaved(bool),
    /// 日志限制后台应用完成。
    LogLimitsApplied,
}

/// 读取线程；模块销毁时等它做完已提交的任务并退出，之后不再占用数据库。
struct Worker {
    jobs: Option<Sender<Job>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // 关闭任务通道后线程退出
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("设置读取线程异常退出");
        }
    }
}

#[derive(Default)]
struct DeveloperUnlockClicks {
    count: u8,
    last_click: Option<Instant>,
}

impl DeveloperUnlockClicks {
    fn right_click(&mut self, now: Instant, settings_open: bool, unlocked: bool) -> bool {
        if !settings_open || unlocked {
            *self = Self::default();
            return false;
        }

        if self
            .last_click
            .is_some_and(|last| now.duration_since(last) <= Duration::from_secs(1))
        {
            self.count += 1;
        } else {
            self.count = 1;
        }
        self.last_click = Some(now);

        if self.count == 7 {
            *self = Self::default();
            return true;
        }
        false
    }
}

pub struct GeneralSettings {
    context: ViewContext,
    worker: Worker,
    replies: Receiver<Reply>,
    /// 打开文件夹或链接启动的进程，下次打开时回收已退出的。
    openers: Vec<Child>,
    /// 设置文件当前无法解析或读取，此时写入不会落盘。
    file_broken: bool,
    /// 待确认或进行中的清理截止日期。
    purge_before: Option<Date>,
    /// 最近一次设置文件写盘是否失败；页面重新显示时据此恢复保存失败状态。
    file_save_failed: bool,
    /// 已启用的语言插件，顺序即语言选项的顺序（第 0 项为内置简体中文）。
    languages: Vec<LanguagePlugin>,
    developer_unlock_clicks: DeveloperUnlockClicks,
    /// 程序日志句柄，供开发者分段修改保留天数与大小上限时立即清理。
    logger: Option<Arc<Logger>>,
}

impl GeneralSettings {
    /// 注入程序日志句柄。
    pub fn set_logger(&mut self, logger: Arc<Logger>) {
        self.logger = Some(logger);
    }

    /// 获取已注入的程序日志句柄。
    pub fn logger(&self) -> Option<&Arc<Logger>> {
        self.logger.as_ref()
    }
    /// 在此注册 各分段全局对象 上的回调。`results` 为设置线程的保存结果。
    pub fn attach(
        window: &MainWindow,
        context: ViewContext,
        results: Receiver<SettingsResult>,
    ) -> Rc<RefCell<Self>> {
        let (reply_sender, replies) = unbounded();
        spawn_save_results(results, context.window.clone(), reply_sender.clone());
        let worker = spawn_worker(&context, reply_sender.clone());

        let about = window.global::<AboutData>();
        about.set_version(crate::update_service::current_version().into());
        project_about_settings(window, &context.settings.get());
        window
            .global::<DeveloperData>()
            .set_show_animation_supported(cfg!(windows));
        let storage = window.global::<StorageData>();
        let data_dir = &context.env.data_dir;
        storage.set_data_dir(data_dir.display().to_string().into());
        let initial = context.settings.get();
        window.set_peak_pricing(initial.pricing.peak_pricing);
        window.set_tab_focus_enabled(initial.developer.tab_focus);
        window.set_enhanced_readability(initial.developer.enhanced_readability);
        window
            .global::<LedgerData>()
            .set_show_first_token(initial.general.show_first_token);

        // 主题改动立即作用于主窗口，设置页的选项同步显示
        let weak_window = context.window.clone();
        context.settings.on_change(move |settings| {
            if let Some(window) = weak_window.upgrade() {
                apply_theme(&window, settings);
                show_theme_index(&window, settings.general.theme);
                project_about_settings(&window, settings);
                window.set_peak_pricing(settings.pricing.peak_pricing);
                window.set_tab_focus_enabled(settings.developer.tab_focus);
                window.set_enhanced_readability(settings.developer.enhanced_readability);
                window
                    .global::<LedgerData>()
                    .set_show_first_token(settings.general.show_first_token);
            }
        });

        let module = Rc::new(RefCell::new(Self {
            context,
            worker,
            replies,
            openers: Vec::new(),
            file_broken: false,
            purge_before: None,
            file_save_failed: false,
            languages: Vec::new(),
            developer_unlock_clicks: DeveloperUnlockClicks::default(),
            logger: None,
        }));
        let weak = Rc::downgrade(&module);

        let currency = window.global::<CurrencyData>();
        let this = weak.clone();
        currency.on_display_selected(move |index| {
            with(&this, |module, window| {
                module.select_currency(window, index);
            });
        });
        let this = weak.clone();
        currency.on_deliver(move || with(&this, Self::receive));

        let this = weak.clone();
        window
            .global::<AppearanceData>()
            .on_theme_selected(move |index| {
                with(&this, |module, window| module.select_theme(window, index));
            });

        let this = weak.clone();
        window
            .global::<AppearanceData>()
            .on_show_first_token_toggled(move |enable| {
                with(&this, |module, window| {
                    module.toggle_show_first_token(window, enable);
                });
            });

        let this = weak.clone();
        window
            .global::<DeveloperData>()
            .on_enhanced_readability_toggled(move |enable| {
                with(&this, |module, window| {
                    module.toggle_enhanced_readability(window, enable);
                });
            });

        let this = weak.clone();
        window.on_theme_toggle_requested(move || {
            with(&this, |module, window| module.toggle_theme(window));
        });

        let this = weak.clone();
        window.on_title_right_clicked(move || with(&this, Self::unlock_developer));

        let this = weak.clone();
        window.on_peak_pricing_toggled(move |enable| {
            with(&this, |module, window| {
                module.toggle_peak_pricing(window, enable);
            });
        });

        let this = weak.clone();
        window
            .global::<DeveloperData>()
            .on_price_refresh_selected(move |index| {
                with(&this, |module, window| {
                    module.select_price_refresh(window, index);
                });
            });

        let this = weak.clone();
        window
            .global::<DeveloperData>()
            .on_update_check_selected(move |index| {
                with(&this, |module, window| {
                    module.select_update_check(window, index);
                });
            });

        let this = weak.clone();
        window
            .global::<DeveloperData>()
            .on_log_days_selected(move |index| {
                with(&this, |module, window| {
                    module.select_log_days(window, index);
                });
            });

        let this = weak.clone();
        window
            .global::<DeveloperData>()
            .on_log_max_mb_selected(move |index| {
                with(&this, |module, window| {
                    module.select_log_max_mb(window, index);
                });
            });

        let this = weak.clone();
        window
            .global::<DeveloperData>()
            .on_tab_focus_toggled(move |enable| {
                with(&this, |module, window| {
                    module.toggle_tab_focus(window, enable);
                });
            });

        let this = weak.clone();
        window
            .global::<DeveloperData>()
            .on_tray_icon_selected(move |index| {
                with(&this, |module, window| {
                    module.select_tray_icon(window, index);
                });
            });

        let this = weak.clone();
        window
            .global::<AppearanceData>()
            .on_language_selected(move |index| {
                with(&this, |module, window| {
                    module.select_language(window, index);
                });
            });

        let this = weak.clone();
        window
            .global::<StartupData>()
            .on_autostart_toggled(move |enable| {
                with(&this, |module, window| {
                    module.set_autostart(window, enable);
                });
            });

        let this = weak.clone();
        window
            .global::<RefreshData>()
            .on_usage_selected(move |index| {
                with(&this, |module, window| {
                    module.select_usage_refresh(window, index);
                });
            });

        let this = weak.clone();
        window
            .global::<RefreshData>()
            .on_quota_selected(move |index| {
                with(&this, |module, window| {
                    module.select_quota_refresh(window, index);
                });
            });

        let this = weak.clone();
        about.on_shortcut_requested(move || with(&this, Self::create_shortcut));
        let this = weak.clone();
        about.on_download_page_requested(move || with(&this, Self::open_release_page));
        let this = weak.clone();
        about.on_automatic_toggled(move |enable| {
            with(&this, |module, _| module.set_update_automatic(enable));
        });
        let this = weak.clone();
        about.on_channel_selected(move |index| {
            with(&this, |module, _| module.select_update_channel(index));
        });

        let this = weak.clone();
        storage.on_open_folder_requested(move || with(&this, Self::open_data_dir));
        let this = weak.clone();
        storage.on_purge_requested(move || with(&this, Self::request_purge));
        let this = weak.clone();
        storage.on_purge_confirmed(move || with(&this, Self::confirm_purge));
        storage.on_purge_cancelled(move || with(&weak, Self::cancel_purge));

        module
    }

    fn submit(&self, job: Job) {
        if let Some(jobs) = &self.worker.jobs
            && jobs.send(job).is_err()
        {
            eprintln!("设置读取线程已退出");
        }
    }

    /// 修改并保存设置；返回写入是否失败。
    fn save(&self, change: impl FnOnce(&mut Settings)) -> bool {
        let sent = self.context.settings.update(change);
        if let Err(error) = &sent {
            eprintln!("保存设置失败：{error}");
        }
        sent.is_err() || self.file_broken
    }

    fn select_currency(&mut self, window: &MainWindow, index: i32) {
        let Some(&currency) = Currency::ALL.get(index as usize) else {
            return;
        };
        let failed = self.save(|settings| settings.money.display = currency);
        let data = window.global::<CurrencyData>();
        data.set_save_failed(failed);
        data.set_rate_text(rate_line(currency).into());
    }

    fn select_theme(&mut self, window: &MainWindow, index: i32) {
        let theme = THEMES[index as usize].0;
        let failed = self.save(|settings| settings.general.theme = theme);
        window.global::<AppearanceData>().set_save_failed(failed);
    }

    /// 写入本机用量的刷新间隔；设置更新后用量线程按新间隔重扫。
    fn select_usage_refresh(&mut self, window: &MainWindow, index: i32) {
        let secs = usage_refresh_secs(index);
        let failed = self.save(|settings| settings.general.usage_refresh_secs = secs);
        window.global::<RefreshData>().set_save_failed(failed);
    }

    /// 切换峰谷计价；保存失败时开关滑回并走现有保存失败提示。
    fn toggle_peak_pricing(&mut self, window: &MainWindow, enable: bool) {
        let failed = if self.file_broken {
            true
        } else {
            self.save(|settings| settings.pricing.peak_pricing = enable)
        };
        if failed {
            window.set_peak_pricing(!enable);
            self.file_save_failed = true;
            show_file_save(window, true);
        }
    }

    /// 写入定价自动获取间隔；设置更新后定价来源调度器按新间隔执行。
    fn select_price_refresh(&mut self, window: &MainWindow, index: i32) {
        let minutes = price_refresh_minutes(index);
        let failed = self.save(|settings| settings.pricing.refresh_minutes = minutes);
        window.global::<DeveloperData>().set_save_failed(failed);
    }

    /// 写入更新检测频率；设置更新后更新检查调度按新频率执行。
    fn select_update_check(&mut self, window: &MainWindow, index: i32) {
        let minutes = update_check_minutes(index);
        let failed = self.save(|settings| settings.update.check_minutes = minutes);
        window.global::<DeveloperData>().set_save_failed(failed);
    }

    /// 写入日志保留天数，保存成功后在后台线程以当前两项设置调用 `Logger::set_limits`。
    fn select_log_days(&mut self, window: &MainWindow, index: i32) {
        let days = log_days_value(index);
        let previous = self.context.settings.get().developer.log_days;
        let failed = if self.file_broken {
            true
        } else {
            self.save(|settings| settings.developer.log_days = days)
        };
        if failed {
            if !self.file_broken {
                let _ = self
                    .context
                    .settings
                    .update(|settings| settings.developer.log_days = previous);
            }
            window
                .global::<DeveloperData>()
                .set_log_days_index(log_days_index(previous));
            self.file_save_failed = true;
            show_file_save(window, true);
        } else {
            window.global::<DeveloperData>().set_save_failed(false);
            self.apply_log_limits_async();
        }
    }

    /// 写入日志大小上限，保存成功后在后台线程以当前两项设置调用 `Logger::set_limits`。
    fn select_log_max_mb(&mut self, window: &MainWindow, index: i32) {
        let max_mb = log_max_mb_value(index);
        let previous = self.context.settings.get().developer.log_max_mb;
        let failed = if self.file_broken {
            true
        } else {
            self.save(|settings| settings.developer.log_max_mb = max_mb)
        };
        if failed {
            if !self.file_broken {
                let _ = self
                    .context
                    .settings
                    .update(|settings| settings.developer.log_max_mb = previous);
            }
            window
                .global::<DeveloperData>()
                .set_log_max_mb_index(log_max_mb_index(previous));
            self.file_save_failed = true;
            show_file_save(window, true);
        } else {
            window.global::<DeveloperData>().set_save_failed(false);
            self.apply_log_limits_async();
        }
    }

    fn apply_log_limits_async(&mut self) {
        let Some(logger) = self.logger.as_ref().map(Arc::clone) else {
            return;
        };
        let current = self.context.settings.get().developer;
        self.submit(Job::SetLogLimits {
            logger,
            days: current.log_days,
            max_mb: current.log_max_mb,
        });
    }

    fn toggle_enhanced_readability(&mut self, window: &MainWindow, enable: bool) {
        let failed = if self.file_broken {
            true
        } else {
            self.save(|settings| settings.developer.enhanced_readability = enable)
        };
        if failed {
            window
                .global::<DeveloperData>()
                .set_enhanced_readability(!enable);
            self.file_save_failed = true;
            show_file_save(window, true);
        } else {
            window.set_enhanced_readability(enable);
            window.global::<DeveloperData>().set_save_failed(false);
        }
    }

    fn toggle_show_first_token(&mut self, window: &MainWindow, enable: bool) {
        let failed = if self.file_broken {
            true
        } else {
            self.save(|settings| settings.general.show_first_token = enable)
        };
        if failed {
            window
                .global::<AppearanceData>()
                .set_show_first_token(!enable);
            self.file_save_failed = true;
            show_file_save(window, true);
        } else {
            window.global::<LedgerData>().set_show_first_token(enable);
            window.global::<AppearanceData>().set_save_failed(false);
        }
    }

    /// 切换 Tab 键切换焦点；保存失败时开关滑回。
    fn toggle_tab_focus(&mut self, window: &MainWindow, enable: bool) {
        let failed = if self.file_broken {
            true
        } else {
            self.save(|settings| settings.developer.tab_focus = enable)
        };
        if failed {
            window.global::<DeveloperData>().set_tab_focus(!enable);
            self.file_save_failed = true;
            show_file_save(window, true);
        } else {
            window.set_tab_focus_enabled(enable);
            window.global::<DeveloperData>().set_save_failed(false);
        }
    }

    /// 写入托盘图标样式，电量面板经设置订阅立即重绘；保存失败时选项回退。
    fn select_tray_icon(&mut self, window: &MainWindow, index: i32) {
        let style = TRAY_ICON_CHOICES[index as usize];
        let previous = self.context.settings.get().developer.tray_icon;
        let failed = if self.file_broken {
            true
        } else {
            self.save(|settings| settings.developer.tray_icon = style)
        };
        if failed {
            window
                .global::<DeveloperData>()
                .set_tray_icon_index(tray_icon_index(previous));
            self.file_save_failed = true;
            show_file_save(window, true);
        } else {
            window.global::<DeveloperData>().set_save_failed(false);
        }
    }

    /// 写入额度查询间隔；缺省按插件建议，仅手动为 0。
    fn select_quota_refresh(&mut self, window: &MainWindow, index: i32) {
        let secs = quota_refresh_secs(index);
        let failed = self.save(|settings| settings.quota.quota_refresh_secs = secs);
        window.global::<RefreshData>().set_save_failed(failed);
    }

    /// 标题栏深浅色切换：切到与当前实际显示相反的颜色，并写成对应的固定颜色（ui.md §4.1）。
    fn toggle_theme(&mut self, window: &MainWindow) {
        let theme = if window.global::<Theme>().get_dark() {
            settings::Theme::Light
        } else {
            settings::Theme::Dark
        };
        let failed = self.save(|settings| settings.general.theme = theme);
        window.global::<AppearanceData>().set_save_failed(failed);
    }

    /// 切换界面语言：写入设置后由设置订阅者（main.rs）立即生效。
    fn select_language(&mut self, window: &MainWindow, index: i32) {
        let Some(id) = self.language_id(index) else {
            return;
        };
        let failed = self.save(|settings| settings.general.language = Language::from(id));
        window.global::<AppearanceData>().set_save_failed(failed);
        self.show_languages(window);
    }

    /// 语言选项第 `index` 项的设置值；第 0 项是内置简体中文。
    fn language_id(&self, index: i32) -> Option<&str> {
        if index == 0 {
            return Some(BUILTIN_LANGUAGE);
        }
        self.languages
            .get(usize::try_from(index).ok()?.checked_sub(1)?)
            .map(|plugin| plugin.id.as_str())
    }

    /// 把语言选项与选中项写到外观分段；选项文字随当前语言变化。
    fn show_languages(&self, window: &MainWindow) {
        let appearance = window.global::<AppearanceData>();
        let mut options: Vec<SharedString> = vec![crate::tr!("简体中文").into()];
        options.extend(
            self.languages
                .iter()
                .map(|plugin| plugin.name.as_str().into()),
        );
        let current = self.context.settings.get().general.language;
        let index = if current.is_builtin() {
            0
        } else {
            self.languages
                .iter()
                .position(|plugin| plugin.id == current.as_str())
                .map_or(0, |position| position as i32 + 1)
        };
        appearance.set_language_options(ModelRc::new(VecModel::from(options)));
        appearance.set_language_index(index);
    }

    fn set_autostart(&mut self, window: &MainWindow, enable: bool) {
        let data = window.global::<StartupData>();
        data.set_ready(false);
        data.set_save_failed(false);
        self.submit(Job::SetAutostart(enable));
    }

    /// “创建桌面快捷方式”：清空上次结果，在后台线程写入。
    fn create_shortcut(&mut self, window: &MainWindow) {
        window.global::<AboutData>().set_shortcut_state(0);
        self.submit(Job::Shortcut);
    }

    fn open_data_dir(&mut self, window: &MainWindow) {
        let data_dir = self.context.env.data_dir.clone();
        let opened = self.open(data_dir.as_os_str());
        window
            .global::<StorageData>()
            .set_open_failed(opened.is_err());
        if let Err(error) = opened {
            eprintln!("打开数据目录失败：{error}");
        }
    }

    fn open(&mut self, target: &OsStr) -> io::Result<()> {
        self.openers
            .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
        self.openers.push(open_with_system(target)?);
        Ok(())
    }

    /// 打开发行页：当前平台没有可安装的更新包时由此进入（ui.md §4.9）。
    fn open_release_page(&mut self, window: &MainWindow) {
        let url = window.global::<AboutData>().get_update_release_url();
        if url.is_empty() {
            return;
        }
        let opened = self.open(OsStr::new(url.as_str()));
        window
            .global::<AboutData>()
            .set_open_failed(opened.is_err());
        if let Err(error) = opened {
            eprintln!("打开发行页失败：{error}");
        }
    }

    /// 切换“自动更新”：写入设置（更新服务由设置订阅者同步，ui.md §4.6）。
    fn set_update_automatic(&mut self, enable: bool) {
        if cfg!(windows)
            && self
                .context
                .settings
                .get()
                .update
                .channel_for(&crate::update_service::current_version())
                != UpdateChannel::Nightly
        {
            self.save(|settings| settings.update.automatic = enable);
        }
    }

    /// 切换更新通道：写入设置（更新服务同步与立即检查由设置订阅者触发，ui.md §4.6）。
    fn select_update_channel(&mut self, index: i32) {
        let Some(channel) = update_channel(index) else {
            return;
        };
        self.save(|settings| settings.update.channel = Some(channel));
    }

    fn unlock_developer(&mut self, window: &MainWindow) {
        if self.developer_unlock_clicks.right_click(
            Instant::now(),
            window.get_settings_open(),
            self.context.settings.get().developer.unlocked,
        ) {
            self.save(|settings| settings.developer.unlocked = true);
            window.global::<DeveloperData>().set_unlocked(true);
        }
    }

    fn request_purge(&mut self, window: &MainWindow) {
        let data = window.global::<StorageData>();
        if data.get_purge_state() == StoragePurgeState::Running {
            return;
        }
        data.set_purge_failed(false);
        self.purge_before = purge_date(data.get_purge_date().trim(), Zoned::now().date());
        data.set_date_invalid(self.purge_before.is_none());
        match self.purge_before {
            Some(before) => {
                data.set_confirm_date(before.to_string().into());
                data.set_purge_state(StoragePurgeState::Confirm);
            }
            None => data.set_purge_state(StoragePurgeState::Idle),
        }
    }

    fn confirm_purge(&mut self, window: &MainWindow) {
        let data = window.global::<StorageData>();
        if data.get_purge_state() != StoragePurgeState::Confirm {
            return;
        }
        let Some(before) = self.purge_before else {
            return;
        };
        match self.context.env.writer.send(WriteRequest::Purge { before }) {
            Ok(()) => data.set_purge_state(StoragePurgeState::Running),
            Err(error) => {
                eprintln!("提交清理请求失败：{error}");
                data.set_purge_state(StoragePurgeState::Idle);
                data.set_purge_failed(true);
            }
        }
    }

    fn cancel_purge(&mut self, window: &MainWindow) {
        window
            .global::<StorageData>()
            .set_purge_state(StoragePurgeState::Idle);
    }

    fn receive(&mut self, window: &MainWindow) {
        while let Ok(reply) = self.replies.try_recv() {
            self.apply(window, reply);
        }
    }

    fn apply(&mut self, window: &MainWindow, reply: Reply) {
        match reply {
            Reply::SettingsFile(result) => {
                self.file_broken = !matches!(result, Ok(None));
                let data = window.global::<CurrencyData>();
                let (line, column) = result.ok().flatten().unwrap_or_default();
                data.set_file_error_line(line as i32);
                data.set_file_error_column(column as i32);
                data.set_read_failed(result.is_err());
            }
            Reply::Autostart(enabled) => {
                let data = window.global::<StartupData>();
                if let Some(enabled) = enabled {
                    data.set_autostart(enabled);
                }
                data.set_ready(enabled.is_some());
                data.set_read_failed(enabled.is_none());
            }
            Reply::AutostartWritten { enable, written } => {
                let data = window.global::<StartupData>();
                data.set_ready(true);
                if written {
                    data.set_save_failed(self.save(|settings| settings.general.autostart = enable));
                } else {
                    data.set_autostart(!enable);
                    data.set_save_failed(true);
                }
            }
            Reply::Shortcut(created) => {
                window
                    .global::<AboutData>()
                    .set_shortcut_state(if created { 1 } else { 2 });
            }
            Reply::Languages(plugins) => {
                i18n::set_plugins(plugins.clone());
                self.languages = plugins;
                i18n::apply_language(self.context.settings.get().general.language.as_str());
                self.context.invalidate_ledger_metadata();
                self.show_languages(window);
            }
            Reply::Hosts(hosts) => {
                let data = window.global::<StorageData>();
                data.set_hosts_loading(false);
                data.set_hosts_failed(hosts.is_none());
                let hosts: Vec<SharedString> = hosts
                    .unwrap_or_default()
                    .into_iter()
                    .map(Into::into)
                    .collect();
                data.set_hosts(ModelRc::new(VecModel::from(hosts)));
            }
            Reply::Purged(done) => {
                if done {
                    finish_purge(window);
                }
            }
            Reply::SettingsSaved(failed) => {
                self.file_save_failed = failed;
                show_file_save(window, failed);
            }
            Reply::LogLimitsApplied => {}
        }
    }
}

impl ViewModule for GeneralSettings {
    fn activate(&mut self) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        let settings = self.context.settings.get();

        let currency = window.global::<CurrencyData>();
        currency.set_display_index(settings.money.display.index() as i32);
        currency.set_rate_text(rate_line(settings.money.display).into());
        currency.set_save_failed(self.file_save_failed);

        let appearance = window.global::<AppearanceData>();
        show_theme_index(&window, settings.general.theme);
        appearance.set_show_first_token(settings.general.show_first_token);
        appearance.set_save_failed(self.file_save_failed);
        self.show_languages(&window);

        let startup = window.global::<StartupData>();
        startup.set_autostart(settings.general.autostart);
        startup.set_ready(false);
        startup.set_save_failed(self.file_save_failed);
        // 提醒分段的 activate 先于本模块执行（见 views.rs 的模块顺序），在其之后恢复设置文件的失败状态。
        window
            .global::<AlertsData>()
            .set_save_failed(self.file_save_failed);

        let refresh = window.global::<RefreshData>();
        refresh.set_usage_index(usage_refresh_index(settings.general.usage_refresh_secs));
        refresh.set_quota_index(quota_refresh_index(settings.quota.quota_refresh_secs));
        refresh.set_save_failed(self.file_save_failed);

        let about = window.global::<AboutData>();
        project_about_settings(&window, &settings);
        about.set_open_failed(false);

        let developer = window.global::<DeveloperData>();
        developer.set_unlocked(settings.developer.unlocked);
        developer.set_simulate_update(settings.developer.simulate_update);
        developer.set_price_refresh_index(price_refresh_index(settings.pricing.refresh_minutes));
        developer.set_update_check_index(update_check_index(settings.update.check_minutes));
        developer.set_log_days_index(log_days_index(settings.developer.log_days));
        developer.set_log_max_mb_index(log_max_mb_index(settings.developer.log_max_mb));
        developer.set_tab_focus(settings.developer.tab_focus);
        developer.set_enhanced_readability(settings.developer.enhanced_readability);
        developer.set_tray_icon_index(tray_icon_index(settings.developer.tray_icon));
        developer.set_save_failed(self.file_save_failed);

        let storage = window.global::<StorageData>();
        storage.set_open_failed(false);
        storage.set_purge_failed(false);
        storage.set_hosts_loading(true);
        storage.set_hosts_failed(false);
        storage.set_hosts(ModelRc::default());

        self.submit(Job::SettingsFile);
        self.submit(Job::Autostart);
        self.submit(Job::Hosts);
        self.submit(Job::Languages);
        // 页面不可见期间收不到清理完成的信号
        if storage.get_purge_state() == StoragePurgeState::Running
            && let Some(before) = self.purge_before
        {
            self.submit(Job::CheckPurge(before));
        }
    }

    fn deactivate(&mut self) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        let storage = window.global::<StorageData>();
        storage.set_date_invalid(false);
        if storage.get_purge_state() != StoragePurgeState::Running {
            storage.set_purge_state(StoragePurgeState::Idle);
        }
    }

    fn purge_finished(&mut self) {
        self.purge_before = None;
        if let Some(window) = self.context.window.upgrade() {
            finish_purge(&window);
        }
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        match signal {
            ChangeSignal::Purged { .. } => finish_purge(&window),
            ChangeSignal::AccountChanged { .. } => {
                self.submit(Job::Hosts);
            }
            ChangeSignal::PluginChanged { .. } => {
                self.submit(Job::Hosts);
                self.submit(Job::Languages);
            }
            _ => {}
        }
    }
}

/// 在模块与窗口仍存在时执行界面回调。
fn with(
    module: &Weak<RefCell<GeneralSettings>>,
    action: impl FnOnce(&mut GeneralSettings, &MainWindow),
) {
    let Some(module) = module.upgrade() else {
        return;
    };
    let mut module = module.borrow_mut();
    if let Some(window) = module.context.window.upgrade() {
        action(&mut module, &window);
    }
}

/// 把设置里的主题写到外观分段的主题选项。
fn show_theme_index(window: &MainWindow, theme: settings::Theme) {
    let index = THEMES
        .iter()
        .position(|&(candidate, _)| candidate == theme)
        .unwrap_or_default();
    window
        .global::<AppearanceData>()
        .set_theme_index(index as i32);
}

/// 手动刷新间隔的选项序号；缺省为 5 秒。
fn usage_refresh_index(secs: u64) -> i32 {
    USAGE_REFRESH_CHOICES
        .iter()
        .position(|choice| *choice == secs)
        .unwrap_or(1) as i32
}

/// 选项序号对应的手动刷新间隔（秒）。
fn usage_refresh_secs(index: i32) -> u64 {
    USAGE_REFRESH_CHOICES[index as usize]
}

/// 定价自动获取间隔的选项序号；缺省为 30 分钟。
fn price_refresh_index(minutes: u64) -> i32 {
    PRICE_REFRESH_CHOICES
        .iter()
        .position(|choice| *choice == minutes)
        .unwrap_or(2) as i32
}

/// 选项序号对应的定价自动获取间隔（分钟）。
fn price_refresh_minutes(index: i32) -> u64 {
    PRICE_REFRESH_CHOICES[index as usize]
}

/// 更新检测频率的选项序号；缺省为 5 分钟。
fn update_check_index(minutes: u64) -> i32 {
    UPDATE_CHECK_CHOICES
        .iter()
        .position(|choice| *choice == minutes)
        .unwrap_or(0) as i32
}

/// 选项序号对应的更新检测频率（分钟）。
fn update_check_minutes(index: i32) -> u64 {
    UPDATE_CHECK_CHOICES[index as usize]
}

/// 日志保留天数的选项序号；缺省为 7 天。
fn log_days_index(days: u32) -> i32 {
    LOG_DAYS_CHOICES
        .iter()
        .position(|choice| *choice == days)
        .unwrap_or(2) as i32
}

/// 选项序号对应的日志保留天数。
fn log_days_value(index: i32) -> u32 {
    LOG_DAYS_CHOICES[index as usize]
}

/// 日志大小上限的选项序号；缺省为 10 MB。
fn log_max_mb_index(mb: u32) -> i32 {
    LOG_MAX_MB_CHOICES
        .iter()
        .position(|choice| *choice == mb)
        .unwrap_or(1) as i32
}

/// 选项序号对应的日志大小上限（MB）。
fn log_max_mb_value(index: i32) -> u32 {
    LOG_MAX_MB_CHOICES[index as usize]
}

/// 托盘图标样式的选项序号；缺省为应用图标。
fn tray_icon_index(style: TrayIconStyle) -> i32 {
    TRAY_ICON_CHOICES
        .iter()
        .position(|choice| *choice == style)
        .unwrap_or(0) as i32
}

/// 额度查询间隔的选项序号；缺省按插件建议。
fn quota_refresh_index(secs: Option<u32>) -> i32 {
    QUOTA_REFRESH_CHOICES
        .iter()
        .position(|choice| *choice == secs)
        .unwrap_or(0) as i32
}

/// 选项序号对应的额度查询间隔；第 0 项为缺省，第 6 项为仅手动。
fn quota_refresh_secs(index: i32) -> Option<u32> {
    QUOTA_REFRESH_CHOICES[index as usize]
}

/// 汇率状态行文字（ui.md §4.6）：从未取得汇率时给出提示。
fn rate_line(currency: Currency) -> String {
    let text = rates::format_rate_status(
        currency,
        &rates::current_snapshot(),
        &jiff::tz::TimeZone::system(),
    );
    if text.is_empty() {
        crate::tr!("从未取得汇率")
    } else {
        text
    }
}

/// 更新通道选项序号对应的设置值；第 0 项为正式版，第 1 项为每日构建。
fn update_channel(index: i32) -> Option<UpdateChannel> {
    match index {
        0 => Some(UpdateChannel::Release),
        1 => Some(UpdateChannel::Nightly),
        _ => None,
    }
}

/// 更新通道设置值对应的选项序号。
fn project_about_settings(window: &MainWindow, settings: &Settings) {
    let about = window.global::<AboutData>();
    let version = crate::update_service::current_version();
    let channel = settings.update.channel_for(&version);
    about.set_update_automatic_supported(cfg!(windows));
    about.set_update_automatic_locked(channel == UpdateChannel::Nightly);
    about.set_update_automatic(settings.update.automatic_for(&version));
    about.set_update_channel_index(update_channel_index(channel));
}

fn update_channel_index(channel: UpdateChannel) -> i32 {
    match channel {
        UpdateChannel::Release => 0,
        UpdateChannel::Nightly => 1,
    }
}

fn apply_theme(window: &MainWindow, settings: &Settings) {
    if let Some(&(_, mode)) = THEMES
        .iter()
        .find(|&&(theme, _)| theme == settings.general.theme)
    {
        window.global::<Theme>().set_mode(mode);
    }
}

fn finish_purge(window: &MainWindow) {
    let data = window.global::<StorageData>();
    if data.get_purge_state() == StoragePurgeState::Running {
        data.set_purge_state(StoragePurgeState::Done);
    }
}

/// 设置文件写盘结果显示在写设置的各分段上（decisions.md D62）。
/// 启动分段的标志同时表示启动项写入失败，成功的设置保存不清除它。
fn show_file_save(window: &MainWindow, failed: bool) {
    window.global::<CurrencyData>().set_save_failed(failed);
    window.global::<AppearanceData>().set_save_failed(failed);
    window.global::<AlertsData>().set_save_failed(failed);
    window.global::<RefreshData>().set_save_failed(failed);
    window.global::<DeveloperData>().set_save_failed(failed);
    if failed {
        window.global::<StartupData>().set_save_failed(true);
    }
}

/// 设置线程的保存结果转给界面线程，投递方式与读取线程相同。
fn spawn_save_results(
    results: Receiver<SettingsResult>,
    window: slint::Weak<MainWindow>,
    replies: Sender<Reply>,
) {
    thread::Builder::new()
        .name("pikatok-settings-saves".into())
        .spawn(move || {
            for result in results {
                let Some(reply) = save_reply(result) else {
                    continue;
                };
                if replies.send(reply).is_err() {
                    break;
                }
                let delivered = window.upgrade_in_event_loop(|window| {
                    window.global::<CurrencyData>().invoke_deliver();
                });
                if delivered.is_err() {
                    break;
                }
            }
        })
        .expect("启动设置保存结果线程失败");
}

/// 写设置的结果转为界面回复；读取结果由 `Bridge::load_settings` 产生，本模块不处理。
fn save_reply(result: SettingsResult) -> Option<Reply> {
    let SettingsResult::Saved(outcome) = result else {
        return None;
    };
    if let Err(error) = &outcome {
        eprintln!("写入设置文件失败：{error}");
    }
    Some(Reply::SettingsSaved(outcome.is_err()))
}

fn spawn_worker(context: &ViewContext, replies: Sender<Reply>) -> Worker {
    let (jobs, queue) = unbounded();
    let window = context.window.clone();
    let data_dir = context.env.data_dir.clone();
    let db_path = context.env.db_path.clone();
    let thread = thread::Builder::new()
        .name("pikatok-general-settings".into())
        .spawn(move || {
            for job in queue {
                let reply = run_job(job, &data_dir, &db_path);
                if replies.send(reply).is_err() {
                    break;
                }
                let delivered = window.upgrade_in_event_loop(|window| {
                    window.global::<CurrencyData>().invoke_deliver();
                });
                if delivered.is_err() {
                    break;
                }
            }
        })
        .expect("启动设置读取线程失败");
    Worker {
        jobs: Some(jobs),
        thread: Some(thread),
    }
}

fn run_job(job: Job, data_dir: &Path, db_path: &Path) -> Reply {
    match job {
        Job::SettingsFile => Reply::SettingsFile(
            Settings::load(&data_dir.join("settings.toml"))
                .map(|(_, issue)| issue.map(|issue| (issue.line, issue.column)))
                .map_err(|error| eprintln!("读取设置文件失败：{error}")),
        ),
        Job::Autostart => Reply::Autostart(
            platform::autostart_enabled()
                .map_err(|error| eprintln!("读取启动项失败：{error}"))
                .ok(),
        ),
        Job::SetAutostart(enable) => {
            let result = if enable {
                platform::enable_autostart()
            } else {
                platform::disable_autostart()
            };
            if let Err(error) = &result {
                eprintln!("写入启动项失败：{error}");
            }
            Reply::AutostartWritten {
                enable,
                written: result.is_ok(),
            }
        }
        Job::Shortcut => {
            let result = platform::create_desktop_shortcut();
            if let Err(error) = &result
                && let Err(log_error) = Logger::init(data_dir).and_then(|logger| {
                    logger.write_line(&format!(
                        "创建桌面快捷方式失败：{}",
                        error.to_string().replace(['\r', '\n'], " ")
                    ))
                })
            {
                eprintln!("写入应用日志失败：{log_error}");
            }
            Reply::Shortcut(result.is_ok())
        }
        Job::Hosts => Reply::Hosts(
            load_hosts(data_dir, db_path)
                .map_err(|error| eprintln!("读取出站主机失败：{error}"))
                .ok(),
        ),
        Job::Languages => Reply::Languages(
            i18n::load_language_plugins(data_dir, db_path)
                .map_err(|error| eprintln!("读取语言插件失败：{error}"))
                .unwrap_or_default(),
        ),
        Job::CheckPurge(before) => Reply::Purged(
            nothing_before(db_path, before)
                .map_err(|error| eprintln!("核对清理结果失败：{error}"))
                .unwrap_or(false),
        ),
        Job::SetLogLimits {
            logger,
            days,
            max_mb,
        } => {
            if let Err(error) = logger.set_limits(days, max_mb) {
                let line = format!(
                    "日志清理失败：{}",
                    error.to_string().replace(['\r', '\n'], " ")
                );
                if let Err(log_error) = logger.write_line(&line) {
                    eprintln!("写入应用日志失败：{log_error}");
                }
            }
            Reply::LogLimitsApplied
        }
    }
}

/// 汇总表中是否已没有早于 `before` 的请求。
fn nothing_before(db_path: &Path, before: Date) -> Result<bool, Box<dyn Error>> {
    let range = DateRange {
        start: Date::MIN,
        end: before.yesterday()?,
    };
    let totals = store::query_usage_totals(&store::open_read_only(db_path)?, range, None)?;
    Ok(totals.requests == 0)
}

fn load_hosts(data_dir: &Path, db_path: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let rows = read_plugin_rows(db_path)?;
    let builtin: Vec<_> = builtin_plugins()
        .iter()
        .map(|&(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect();
    let host = HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: env!("CARGO_PKG_VERSION").parse()?,
        other_ids: Vec::new(),
    };
    let plugins = load_plugins(&builtin, &data_dir.join("plugins"), &host, &rows)?;
    let accounts = store::query_accounts(&store::open_read_only(db_path)?)?;
    Ok(outbound_hosts(&accounts, &plugins))
}

/// 程序可能访问的主机（architecture.md §6.2）：版本检查、更新包下载、价格表更新与汇率查询主机，
/// 以及已启用账户额度查询的插件声明主机与账户填写的 `url` 输入的主机。
fn outbound_hosts(accounts: &[Account], plugins: &[LoadedPlugin]) -> Vec<String> {
    let mut hosts = BTreeSet::from([
        update_check::API_HOST.to_owned(),
        rates::API_HOST.to_owned(),
    ]);
    hosts.extend(update_check::DOWNLOAD_HOSTS.map(str::to_owned));
    if let Ok((official, third)) = price_sources::declared_sources(plugins) {
        hosts.extend(
            official
                .iter()
                .chain(&third)
                .flat_map(|source| source.hosts().unwrap_or_default()),
        );
    }
    for account in accounts.iter().filter(|account| account.enabled) {
        let Some(manifest) = plugins
            .iter()
            .find(|plugin| plugin.id == account.plugin_id && plugin.status == PluginStatus::Enabled)
            .and_then(|plugin| plugin.manifest.as_ref())
        else {
            continue;
        };
        let Some(quota) = &manifest.quota else {
            continue;
        };
        hosts.extend(quota.hosts.iter().map(|host| host.to_ascii_lowercase()));
        hosts.extend(
            manifest
                .input
                .iter()
                .filter(|input| matches!(input.r#type, InputType::Url))
                .filter_map(|input| url_host(account.inputs.get(&input.id)?)),
        );
    }
    hosts.into_iter().collect()
}

/// `http(s)` 地址中的主机与端口；额度引擎拒绝请求的地址返回 `None`。
fn url_host(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let accepted = (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && !authority.is_empty()
        && !authority.contains('@');
    accepted.then(|| authority.to_ascii_lowercase())
}

/// 只接受 `YYYY-MM-DD` 且不晚于今天的日期：清理截止日期只前进不回退（K09），
/// 晚于今天会使此后产生的记录一直被丢弃。
fn purge_date(text: &str, today: Date) -> Option<Date> {
    let date: Date = text.parse().ok()?;
    (date.to_string() == text && date <= today).then_some(date)
}

/// 用系统默认程序打开目录或链接。
fn open_with_system(target: &OsStr) -> io::Result<Child> {
    let program = if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    Command::new(program).arg(target).spawn()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use jiff::civil::date;

    use super::*;
    use crate::settings::SettingsError;

    #[test]
    fn developer_unlock_requires_seven_rapid_right_clicks() {
        let mut clicks = DeveloperUnlockClicks::default();
        let start = Instant::now();
        for index in 0..7 {
            let now = start + Duration::from_millis(index * 500);
            assert_eq!(clicks.right_click(now, true, false), index == 6);
        }
    }

    #[test]
    fn developer_unlock_restarts_after_a_long_gap() {
        let mut clicks = DeveloperUnlockClicks::default();
        let start = Instant::now();
        for index in 0..6 {
            let now = start + Duration::from_millis(index * 500);
            assert!(!clicks.right_click(now, true, false));
        }
        let restart = start + Duration::from_secs(4);
        for index in 0..7 {
            let now = restart + Duration::from_secs(index);
            assert_eq!(clicks.right_click(now, true, false), index == 6);
        }
    }

    #[test]
    fn developer_unlock_discards_clicks_while_settings_are_closed() {
        let mut clicks = DeveloperUnlockClicks::default();
        let start = Instant::now();
        assert!(!clicks.right_click(start, true, false));
        for index in 1..=7 {
            let now = start + Duration::from_millis(index * 100);
            assert!(!clicks.right_click(now, false, false));
        }
        let reopened = start + Duration::from_millis(800);
        for index in 0..7 {
            let now = reopened + Duration::from_millis(index * 100);
            assert_eq!(clicks.right_click(now, true, false), index == 6);
        }
    }

    #[test]
    fn developer_unlock_ignores_clicks_once_unlocked() {
        let mut clicks = DeveloperUnlockClicks::default();
        let start = Instant::now();
        for index in 0..7 {
            let now = start + Duration::from_millis(index * 500);
            assert_eq!(clicks.right_click(now, true, false), index == 6);
        }
        for index in 7..14 {
            let now = start + Duration::from_millis(index * 500);
            assert!(!clicks.right_click(now, true, true));
        }
    }

    const MANIFEST: &str = r#"
[plugin]
api_version = 1
id = "example-relay"
name = "Example Relay"
version = "1.0.0"
kind = "service"

[[input]]
id = "base"
label = "地址"
type = "url"

[quota]
hosts = ["api.example.com"]
account = "manual"

[[quota.request]]
id = "usage"
method = "GET"
url = "{{input.base}}/usage"

[[quota.report.window]]
id = "primary"
label = "示例窗口"
used_percent = { response = "usage", path = "/used" }
"#;

    fn account(enabled: bool, base: &str) -> Account {
        Account {
            id: 1,
            plugin_id: "example-relay".into(),
            auto: false,
            label: "示例账户".into(),
            inputs: BTreeMap::from([("base".into(), base.into())]),
            secret_refs: BTreeMap::new(),
            refresh_secs: None,
            enabled,
            sort: 0,
        }
    }

    #[test]
    fn outbound_hosts_cover_enabled_accounts_only() {
        let host = HostInfo {
            api_version: PLUGIN_API_VERSION,
            version: env!("CARGO_PKG_VERSION").parse().unwrap(),
            other_ids: Vec::new(),
        };
        let builtin = [BuiltinPlugin {
            directory: "example-relay",
            manifest: MANIFEST,
        }];
        let plugins = load_plugins(&builtin, Path::new("no-user-plugins"), &host, &[]).unwrap();
        assert_eq!(plugins[0].status, PluginStatus::Enabled);

        let accounts = [
            account(true, "https://Relay.example.com:8443/v1"),
            account(true, "http://lan.example.com"),
            account(false, "https://off.example.com"),
        ];
        let hosts = outbound_hosts(&accounts, &plugins);
        assert!(hosts.iter().any(|h| h == "api.example.com"));
        assert!(hosts.iter().any(|h| h == "relay.example.com:8443"));
        assert!(hosts.iter().any(|h| h == "lan.example.com"));
        assert!(!hosts.iter().any(|h| h == "off.example.com"));
        let idle = outbound_hosts(&accounts[2..], &plugins);
        for host in [
            "api.frankfurter.dev",
            "api.github.com",
            "github.com",
            "release-assets.githubusercontent.com",
            "models.dev",
            "openrouter.ai",
            "raw.githubusercontent.com",
        ] {
            assert!(idle.iter().any(|h| h == host), "{host}");
        }
        assert!(
            !idle
                .iter()
                .any(|h| h == "api.example.com" || h == "off.example.com")
        );
    }

    #[test]
    fn purge_date_must_be_canonical_and_not_in_the_future() {
        let today = date(2026, 12, 7);
        assert_eq!(purge_date("2026-06-01", today), Some(date(2026, 6, 1)));
        assert_eq!(purge_date("2026-12-07", today), Some(today));
        for text in [
            "",
            "2026-12-08",
            "2026-6-1",
            "20260601",
            "2026-02-30",
            "2026-06-01T00:00",
        ] {
            assert_eq!(purge_date(text, today), None, "{text}");
        }
    }

    #[test]
    fn only_settings_writes_are_reported_as_save_results() {
        let failed = SettingsError::Io(io::Error::other("只读"));
        assert!(matches!(
            save_reply(SettingsResult::Saved(Ok(()))),
            Some(Reply::SettingsSaved(false))
        ));
        assert!(matches!(
            save_reply(SettingsResult::Saved(Err(failed))),
            Some(Reply::SettingsSaved(true))
        ));
        let loaded = SettingsResult::Loaded(Box::new(Ok((Settings::default(), None))));
        assert!(save_reply(loaded).is_none());
    }

    #[test]
    fn refresh_intervals_map_to_settings_both_ways() {
        // 本机用量：2、5（缺省）、10、30、60 秒
        assert_eq!(usage_refresh_index(5), 1);
        assert_eq!(usage_refresh_secs(1), 5);
        for (index, secs) in [2u64, 5, 10, 30, 60].into_iter().enumerate() {
            assert_eq!(usage_refresh_index(secs), index as i32);
            assert_eq!(usage_refresh_secs(index as i32), secs);
        }

        // 额度查询：缺省（按插件建议）、1、5、15、30、60 分钟、仅手动
        assert_eq!(quota_refresh_index(None), 0);
        assert_eq!(quota_refresh_secs(0), None);
        assert_eq!(quota_refresh_index(Some(0)), 6);
        assert_eq!(quota_refresh_secs(6), Some(0));
        for (index, secs) in [60u32, 300, 900, 1800, 3600].into_iter().enumerate() {
            assert_eq!(quota_refresh_index(Some(secs)), index as i32 + 1);
            assert_eq!(quota_refresh_secs(index as i32 + 1), Some(secs));
        }

        // 定价自动获取：5、10、30（缺省）、60 分钟
        assert_eq!(price_refresh_index(30), 2);
        assert_eq!(price_refresh_minutes(2), 30);
        for (index, minutes) in [5u64, 10, 30, 60].into_iter().enumerate() {
            assert_eq!(price_refresh_index(minutes), index as i32);
            assert_eq!(price_refresh_minutes(index as i32), minutes);
        }

        // 更新检测频率：5（缺省）、10、30、60 分钟
        assert_eq!(update_check_index(5), 0);
        assert_eq!(update_check_minutes(0), 5);
        for (index, minutes) in [5u64, 10, 30, 60].into_iter().enumerate() {
            assert_eq!(update_check_index(minutes), index as i32);
            assert_eq!(update_check_minutes(index as i32), minutes);
        }

        // 日志保留天数：1、3、7（缺省）、14、30 天
        assert_eq!(log_days_index(7), 2);
        assert_eq!(log_days_value(2), 7);
        for (index, days) in [1u32, 3, 7, 14, 30].into_iter().enumerate() {
            assert_eq!(log_days_index(days), index as i32);
            assert_eq!(log_days_value(index as i32), days);
        }

        // 日志大小上限：5、10（缺省）、20、50 MB
        assert_eq!(log_max_mb_index(10), 1);
        assert_eq!(log_max_mb_value(1), 10);
        for (index, mb) in [5u32, 10, 20, 50].into_iter().enumerate() {
            assert_eq!(log_max_mb_index(mb), index as i32);
            assert_eq!(log_max_mb_value(index as i32), mb);
        }
    }
}
