//! 软件更新后台服务：串联检查、下载、安装、交接与启动交接处理（C09d；ui.md §4.1、§4.9）。

use std::{
    collections::{HashSet, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{RecvTimeoutError, Sender, unbounded};
use jiff::Timestamp;
use quota::{HttpClient, HttpRequest, HttpResponse, QuotaError, UreqClient};

use crate::{
    bridge::SettingsFile,
    logging::{Logger, log_update_opt},
    settings::{UpdateChannel, UpdateSettings, WindowSettings},
    update_check::{
        self, UpdateAvailable, UpdateCheckError, UpdateCheckOutcome,
        download::{self, DownloadError, Progress},
    },
};

/// 更新暂存目录与备份目录在安装目录下的专属子目录名（D134）。
pub const UPDATE_DIR_NAME: &str = ".pikatok-update";

static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 返回指定安装目录对应的更新工作根目录（`<安装目录>/.pikatok-update`）。
pub fn update_root_dir(install_dir: &Path) -> PathBuf {
    install_dir.join(UPDATE_DIR_NAME)
}

fn default_install_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

/// 当前运行版本号：若编译期提供合法的 `PIKATOK_BUILD_VERSION`（`X.Y.Z+<8 位小写十六进制>`），
/// 原样使用；否则取 `CARGO_PKG_VERSION`（D135）。
pub fn current_version() -> String {
    resolve_current_version(
        option_env!("PIKATOK_BUILD_VERSION"),
        env!("CARGO_PKG_VERSION"),
    )
}

/// 交接未成功时不生成新标记，手动交接成功后清除旧标记。
pub fn handoff_notice(restore: Option<RestartPresentation>, succeeded: bool) -> Option<String> {
    (succeeded && restore.is_some()).then(current_version)
}

#[derive(Debug, PartialEq, Eq)]
pub enum NoticeAction {
    Wait,
    Delete,
    Show(String),
}

#[derive(Default)]
pub struct NoticeWindow {
    pub visible: bool,
    pub minimized: bool,
    pub focused: bool,
    pub painted: bool,
    pub card_mode: bool,
}

impl NoticeWindow {
    pub fn consume(&self, pending: &mut Option<String>) -> NoticeAction {
        if !self.visible || self.minimized || !self.focused || !self.painted || self.card_mode {
            return NoticeAction::Wait;
        }
        match pending.take() {
            Some(version) if version == current_version() => NoticeAction::Show(version),
            Some(_) => NoticeAction::Delete,
            None => NoticeAction::Wait,
        }
    }
}

fn resolve_current_version(build_version: Option<&str>, pkg_version: &str) -> String {
    match build_version.map(str::trim) {
        Some(value) if is_valid_build_version(value) => value.to_owned(),
        _ => pkg_version.to_owned(),
    }
}

pub(crate) fn is_valid_build_version(value: &str) -> bool {
    let Some((base, commit)) = value.split_once('+') else {
        return false;
    };
    if commit.len() != 8
        || !commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return false;
    }
    let mut parts = base.split('.');
    let valid_part = |part: Option<&str>| {
        part.is_some_and(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u64>().is_ok()
        })
    };
    valid_part(parts.next())
        && valid_part(parts.next())
        && valid_part(parts.next())
        && parts.next().is_none()
}

/// 更新失败所处的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateStage {
    Check,
    Download,
    Install,
    Handoff,
}

/// 更新服务的对外状态快照（ui.md §4.1、§4.9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking,
    UpToDate {
        checked_at: Timestamp,
        /// `true` 表示所选通道下暂无任何可用发行版本。
        no_release: bool,
    },
    Available(UpdateAvailable),
    Downloading {
        version: String,
        progress: Progress,
    },
    Installing {
        version: String,
    },
    Restarting {
        version: String,
    },
    Failed {
        stage: UpdateStage,
        message: String,
    },
}

impl UpdateState {
    /// 是否正处于更新流程（下载、安装、重启交接）中（ui.md §4.9）。
    pub fn is_updating(&self) -> bool {
        matches!(
            self,
            Self::Downloading { .. } | Self::Installing { .. } | Self::Restarting { .. }
        )
    }

    /// 是否正在检查或更新中。
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Checking) || self.is_updating()
    }
}

/// 旧进程最后显示的交接阶段；未携带字段的旧版本已显示重启。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HandoffCardStage {
    Installing,
    Restarting,
}

/// 新进程由更新交接启动时记录的信息，供更新卡片（U36）读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupHandoff {
    pub restore: Option<RestartPresentation>,
    pub old_version: String,
    pub new_version: String,
    pub card_stage: HandoffCardStage,
}

/// 静默重启沿用的窗口状态；未指定表示原有手动更新交接。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RestartPresentation {
    Hidden,
    Minimized { page: RestartPage },
    Unfocused { page: RestartPage },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum RestartPage {
    Overview,
    Pricing,
    Settings,
}

/// 最近一次静默自动更新失败的记录（仅存内存，供界面显示失败提示与原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoUpdateFailure {
    pub version: String,
    pub message: String,
}

/// 自动安装被阻止的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoUpdateBlock {
    Disabled,
    FailedThisRun,
    Foreground,
    IdleTooShort,
    PanelOpen,
    TrayMenuOpen,
    HandoffBusy,
    Importing,
    AccountForm,
    AccountConfirm,
    ProfileForm,
    ProfileConfirm,
    ProfileSwitching,
    PluginDialog,
    PricingEditing,
    Repricing,
    Purging,
}

impl AutoUpdateBlock {
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Disabled => "自动更新未开启",
            Self::FailedThisRun => "本次运行已失败过",
            Self::Foreground => "主窗口在前台",
            Self::IdleTooShort => "闲置时间不足",
            Self::PanelOpen => "面板打开",
            Self::TrayMenuOpen => "托盘菜单打开",
            Self::HandoffBusy => "交接未完成",
            Self::Importing => "导入中",
            Self::AccountForm => "账户表单",
            Self::AccountConfirm => "账户确认框",
            Self::ProfileForm => "配置方案表单",
            Self::ProfileConfirm => "配置方案确认框",
            Self::ProfileSwitching => "配置切换",
            Self::PluginDialog => "插件授权/清除确认/选择目录",
            Self::PricingEditing => "定价编辑",
            Self::Repricing => "重算",
            Self::Purging => "清理",
        }
    }
}

#[derive(Clone)]
pub struct AutoUpdateSnapshot {
    pub presentation: RestartPresentation,
    pub geometry: WindowSettings,
    pub idle_for: Duration,
    pub blocked: Option<AutoUpdateBlock>,
}

impl AutoUpdateSnapshot {
    pub fn block_reason(&self) -> Option<AutoUpdateBlock> {
        if let Some(reason) = self.blocked {
            return Some(reason);
        }
        let required = if self.presentation == RestartPresentation::Hidden {
            Duration::from_secs(120)
        } else {
            Duration::from_secs(600)
        };
        (self.idle_for < required).then_some(AutoUpdateBlock::IdleTooShort)
    }

    pub fn eligible(&self) -> bool {
        self.block_reason().is_none()
    }
}

/// 自动更新门闩在界面线程采样后的返回结果。
#[derive(Clone)]
pub enum AutoUpdateGateOutcome {
    Ready(AutoUpdateSnapshot),
    Blocked(AutoUpdateBlock),
    Unavailable,
}

type AutoUpdateGate = Arc<dyn Fn(UpdateChannel) -> AutoUpdateGateOutcome + Send + Sync>;
type HandoffGeometrySource = Box<dyn Fn() -> Result<WindowSettings, String> + Send + Sync>;

/// 更新服务调用错误。
#[derive(Debug, thiserror::Error)]
pub enum UpdateServiceError {
    #[error("更新服务已关闭")]
    Closed,
    #[error("当前平台不支持自动下载与安装更新，请打开发行页手动更新")]
    UnsupportedPlatform,
    #[error("当前没有可安装的更新版本")]
    NoUpdateAvailable,
    #[error("可更新版本所属通道与当前设置不一致")]
    ChannelMismatch,
    #[error("已有更新或检查操作正在进行")]
    Busy,
    #[error("无法启动更新服务线程: {0}")]
    Spawn(#[source] io::Error),
    #[error("更新服务线程发生 panic")]
    Panicked,
}

/// 更新服务配置。
pub struct UpdateServiceConfig {
    pub settings_file: SettingsFile,
    /// 当前程序安装目录（含 `pikatok.exe` 与 `data/builtin/`）。
    pub install_dir: PathBuf,
    /// 下载暂存与备份的根目录；默认位于安装目录下的 `.pikatok-update`。
    pub temp_dir: PathBuf,
    /// 当前运行版本号。
    pub current_version: String,
    /// 当前系统名（默认 `std::env::consts::OS`）。
    pub os: String,
    /// 当前架构名（默认 `std::env::consts::ARCH`）。
    pub arch: String,
    /// 初始更新设置。
    pub settings: UpdateSettings,
    pub simulate_update: bool,
    /// 是否允许应用内自动下载与安装（仅 Windows 为 `true`）。
    pub allow_self_update: bool,
    /// 本进程是否由更新交接启动。
    pub handoff: Option<StartupHandoff>,
    /// 程序日志；测试可置 `None`。
    pub logger: Option<Arc<Logger>>,
}

impl Default for UpdateServiceConfig {
    fn default() -> Self {
        let install_dir = default_install_dir();
        let temp_dir = update_root_dir(&install_dir);
        Self {
            settings_file: SettingsFile::new(install_dir.join("data").join("settings.toml")),
            install_dir,
            temp_dir,
            current_version: current_version(),
            os: std::env::consts::OS.to_owned(),
            arch: std::env::consts::ARCH.to_owned(),
            settings: UpdateSettings::default(),
            simulate_update: false,
            allow_self_update: cfg!(windows),
            handoff: None,
            logger: None,
        }
    }
}

type ChangeListener = Box<dyn Fn(UpdateState) + Send>;
type HandoffReadyListener = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Availability {
    update: Option<UpdateAvailable>,
    settings_generation: u64,
}

struct UpdateCandidate {
    update: UpdateAvailable,
    settings_generation: u64,
}

struct Shared {
    state: RwLock<UpdateState>,
    available: RwLock<Availability>,
    auto_failure: RwLock<Option<AutoUpdateFailure>>,
    channel: RwLock<UpdateChannel>,
    listeners: Mutex<Vec<ChangeListener>>,
    handoff_ready: Mutex<Option<HandoffReadyListener>>,
    cancel: AtomicBool,
    update_queued: AtomicBool,
    silent_update: AtomicBool,
    auto_gate: OnceLock<AutoUpdateGate>,
    handoff_geometry_source: OnceLock<HandoffGeometrySource>,
    allow_self_update: bool,
    handoff: Option<StartupHandoff>,
    logger: Option<Arc<Logger>>,
}

impl Shared {
    fn state(&self) -> UpdateState {
        self.state
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    fn available(&self) -> Option<UpdateAvailable> {
        self.available
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .update
            .clone()
    }

    fn candidate(&self) -> Option<UpdateCandidate> {
        let available = self
            .available
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Some(UpdateCandidate {
            update: available.update.clone()?,
            settings_generation: available.settings_generation,
        })
    }

    fn candidate_settings_match(&self, candidate: &UpdateCandidate) -> bool {
        self.available
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .settings_generation
            == candidate.settings_generation
    }

    fn set_available(&self, value: Option<UpdateAvailable>) {
        self.available
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .update = value;
    }

    fn invalidate_available(&self) {
        let mut available = self
            .available
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // 仅设置失效才推进代号；普通周期结果不会使已点击的真实版本失效。
        available.settings_generation = available.settings_generation.wrapping_add(1);
        available.update = None;
    }

    fn channel(&self) -> UpdateChannel {
        self.channel
            .read()
            .map(|guard| *guard)
            .unwrap_or_else(|poisoned| *poisoned.into_inner())
    }

    fn set_channel(&self, channel: UpdateChannel) {
        match self.channel.write() {
            Ok(mut guard) => *guard = channel,
            Err(poisoned) => *poisoned.into_inner() = channel,
        }
    }

    fn auto_failure(&self) -> Option<AutoUpdateFailure> {
        self.auto_failure
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn set_auto_failure(&self, failure: Option<AutoUpdateFailure>) -> bool {
        let mut guard = self
            .auto_failure
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *guard == failure {
            return false;
        }
        *guard = failure;
        true
    }

    fn clear_auto_failure_if_different(&self, version: &str) -> bool {
        let mut guard = self
            .auto_failure
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard
            .as_ref()
            .is_some_and(|failure| failure.version != version)
        {
            *guard = None;
            return true;
        }
        false
    }

    fn set_state(&self, next: UpdateState) -> bool {
        let notify = {
            let mut guard = match self.state.write() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if *guard == next {
                return false;
            }
            *guard = next;
            guard.clone()
        };
        if self.silent_update.load(Ordering::Acquire) {
            return false;
        }
        self.notify(&notify);
        true
    }

    fn notify(&self, notify: &UpdateState) {
        let listeners = match self.listeners.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        for listener in listeners.iter() {
            listener(notify.clone());
        }
    }

    fn on_change(&self, listener: ChangeListener) {
        match self.listeners.lock() {
            Ok(mut guard) => guard.push(listener),
            Err(poisoned) => poisoned.into_inner().push(listener),
        }
    }
}

#[derive(Clone, Copy)]
enum CheckKind {
    Startup,
    Manual(UpdateChannel),
    Periodic,
}

enum Command {
    Check(CheckKind),
    ApplySettings(UpdateSettings, bool),
    StartUpdate(UpdateCandidate, Option<WindowSettings>),
    TryAutomatic,
    PeriodicFinished(PeriodicCheckResult),
    WindowGeometry(WindowSettings),
    Stop,
}

/// 可克隆的更新服务控制句柄，供界面与事件循环闭包持有。
#[derive(Clone)]
pub struct UpdateControl {
    tx: Sender<Command>,
    shared: Arc<Shared>,
}

impl UpdateControl {
    /// 获取当前状态快照。
    pub fn state(&self) -> UpdateState {
        self.shared.state()
    }

    /// 获取最近一次发现的可更新版本（失败时保留，供标题栏维持 New 标签与重试）。
    pub fn available(&self) -> Option<UpdateAvailable> {
        self.shared.available()
    }

    /// 获取最近一次静默自动更新失败记录。
    pub fn auto_failure(&self) -> Option<AutoUpdateFailure> {
        self.shared.auto_failure()
    }

    /// 获取更新服务关联的程序日志句柄。
    pub fn logger(&self) -> Option<Arc<Logger>> {
        self.shared.logger.clone()
    }

    /// 本进程是否由更新交接启动。
    pub fn is_handoff_launch(&self) -> bool {
        self.shared.handoff.is_some()
    }

    /// 若本进程由更新交接启动，返回交接版本信息。
    pub fn startup_handoff(&self) -> Option<StartupHandoff> {
        self.shared.handoff.clone()
    }

    /// 手动检查指定通道的更新（设置页“检查版本更新”或切换通道时调用）。
    pub fn check_now(&self, channel: UpdateChannel) -> Result<(), UpdateServiceError> {
        // 同通道合并；切换通道不能被旧的“正在检查”吞掉。
        let state = self.shared.state();
        if state == UpdateState::Checking && channel == self.shared.channel() {
            return Ok(());
        }
        self.tx
            .send(Command::Check(CheckKind::Manual(channel)))
            .map_err(|_| UpdateServiceError::Closed)
    }

    /// 启动后界面空闲时触发一次自动检查（自动检查或模拟更新开启且空闲时实际请求）。
    pub fn trigger_auto_check(&self) -> Result<(), UpdateServiceError> {
        if self.shared.state().is_busy() {
            return Ok(());
        }
        self.tx
            .send(Command::Check(CheckKind::Startup))
            .map_err(|_| UpdateServiceError::Closed)
    }

    /// 同步最新的更新设置与模拟更新开关。
    pub fn apply_settings(
        &self,
        settings: UpdateSettings,
        simulate_update: bool,
    ) -> Result<(), UpdateServiceError> {
        self.tx
            .send(Command::ApplySettings(settings, simulate_update))
            .map_err(|_| UpdateServiceError::Closed)
    }

    /// 开始下载、安装并交接重启（仅 Windows 支持；Linux 返回 `UnsupportedPlatform`）。
    pub fn start_update(&self) -> Result<(), UpdateServiceError> {
        self.queue_update(None)
    }

    pub fn start_update_with_geometry(
        &self,
        geometry: WindowSettings,
    ) -> Result<(), UpdateServiceError> {
        self.queue_update(Some(geometry))
    }

    // 仅 Windows 界面注册。门闩必须在每次调用时取得当前界面状态。
    pub fn set_auto_gate(
        &self,
        gate: impl Fn(UpdateChannel) -> AutoUpdateGateOutcome + Send + Sync + 'static,
    ) {
        let _ = self.shared.auto_gate.set(Arc::new(gate));
    }

    pub fn try_automatic(&self) {
        if self.shared.allow_self_update
            && !self.shared.update_queued.load(Ordering::SeqCst)
            && matches!(self.shared.state(), UpdateState::Available(_))
        {
            let _ = self.tx.send(Command::TryAutomatic);
        }
    }

    fn queue_update(&self, geometry: Option<WindowSettings>) -> Result<(), UpdateServiceError> {
        if !self.shared.allow_self_update {
            return Err(UpdateServiceError::UnsupportedPlatform);
        }
        if self.shared.state().is_busy() {
            return Err(UpdateServiceError::Busy);
        }
        let Some(candidate) = self.shared.candidate() else {
            return Err(UpdateServiceError::NoUpdateAvailable);
        };
        if candidate.update.channel != self.shared.channel() {
            return Err(UpdateServiceError::ChannelMismatch);
        }
        if self.shared.update_queued.swap(true, Ordering::SeqCst) {
            return Err(UpdateServiceError::Busy);
        }
        self.shared.cancel.store(false, Ordering::SeqCst);
        self.tx
            .send(Command::StartUpdate(candidate, geometry))
            .map_err(|_| {
                self.shared.update_queued.store(false, Ordering::SeqCst);
                UpdateServiceError::Closed
            })
    }

    /// 下载时允许移动，安装和手动交接时锁住实际窗口。
    pub fn allows_window_drag(&self) -> bool {
        self.shared.silent_update.load(Ordering::Acquire)
            || !matches!(
                self.state(),
                UpdateState::Installing { .. } | UpdateState::Restarting { .. }
            )
    }

    /// 前台交接前在界面线程捕获冻结后的最终窗口几何。
    pub fn set_handoff_geometry_source(
        &self,
        capture: impl Fn() -> Result<WindowSettings, String> + Send + Sync + 'static,
    ) {
        let _ = self.shared.handoff_geometry_source.set(Box::new(capture));
    }

    pub fn update_window_geometry(
        &self,
        geometry: WindowSettings,
    ) -> Result<(), UpdateServiceError> {
        self.tx
            .send(Command::WindowGeometry(geometry))
            .map_err(|_| UpdateServiceError::Closed)
    }

    /// 取消正在进行的下载。
    pub fn cancel(&self) {
        self.shared.cancel.store(true, Ordering::SeqCst);
    }

    /// 注册状态变化回调（在后台线程触发，界面线程须自行转发到事件循环）。
    pub fn on_change(&self, listener: ChangeListener) {
        self.shared.on_change(listener);
    }
}

/// 软件更新后台服务句柄。
pub struct UpdateHandle {
    control: UpdateControl,
    thread: JoinHandle<()>,
}

impl UpdateHandle {
    /// 获取可克隆的控制句柄。
    pub fn control(&self) -> UpdateControl {
        self.control.clone()
    }

    /// 获取当前状态快照。
    pub fn state(&self) -> UpdateState {
        self.control.state()
    }

    /// 获取最近一次发现的可更新版本。
    pub fn available(&self) -> Option<UpdateAvailable> {
        self.control.available()
    }

    /// 获取最近一次静默自动更新失败记录。
    pub fn auto_failure(&self) -> Option<AutoUpdateFailure> {
        self.control.auto_failure()
    }

    /// 本进程是否由更新交接启动。
    pub fn is_handoff_launch(&self) -> bool {
        self.control.is_handoff_launch()
    }

    /// 若本进程由更新交接启动，返回交接版本信息。
    pub fn startup_handoff(&self) -> Option<StartupHandoff> {
        self.control.startup_handoff()
    }

    /// 手动检查指定通道的更新。
    pub fn check_now(&self, channel: UpdateChannel) -> Result<(), UpdateServiceError> {
        self.control.check_now(channel)
    }

    /// 启动后界面空闲时触发一次自动检查。
    pub fn trigger_auto_check(&self) -> Result<(), UpdateServiceError> {
        self.control.trigger_auto_check()
    }

    /// 同步最新的更新设置。
    pub fn apply_settings(
        &self,
        settings: UpdateSettings,
        simulate_update: bool,
    ) -> Result<(), UpdateServiceError> {
        self.control.apply_settings(settings, simulate_update)
    }

    /// 开始下载、安装并交接重启。
    pub fn start_update(&self) -> Result<(), UpdateServiceError> {
        self.control.start_update()
    }

    /// 取消正在进行的下载。
    pub fn cancel(&self) {
        self.control.cancel();
    }

    /// 注册状态变化回调。
    pub fn on_change(&self, listener: ChangeListener) {
        self.control.on_change(listener);
    }

    /// 新进程确认首帧、发出就绪信号后，只调用一次。
    pub fn on_handoff_ready(&self, listener: impl FnOnce() + Send + 'static) {
        *self.control.shared.handoff_ready.lock().unwrap() = Some(Box::new(listener));
    }

    /// 停止后台更新服务线程并等待其退出。
    pub fn stop(self) -> Result<(), UpdateServiceError> {
        self.control.shared.cancel.store(true, Ordering::SeqCst);
        let _ = self.control.tx.send(Command::Stop);
        self.thread.join().map_err(|_| UpdateServiceError::Panicked)
    }
}

/// 安装或交接失败时的结构化回滚状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RollbackStatus {
    /// 失败前未移动过文件（或交接阶段尚未执行回滚）。
    NotMoved,
    /// 已回滚成功。
    RolledBack,
    /// 回滚失败，须保留备份与尚未完成逆向移动的解压目录。
    #[cfg(any(windows, test))]
    RollbackFailed,
}

/// 安装或交接步骤的失败结果，携带结构化回滚状态。
struct StepFailure {
    message: String,
    rollback: RollbackStatus,
}

#[cfg(windows)]
fn map_rollback_status(status: update_check::apply::RollbackStatus) -> RollbackStatus {
    match status {
        update_check::apply::RollbackStatus::NotMoved => RollbackStatus::NotMoved,
        update_check::apply::RollbackStatus::RolledBack => RollbackStatus::RolledBack,
        update_check::apply::RollbackStatus::RollbackFailed => RollbackStatus::RollbackFailed,
    }
}

type CheckResult = Result<UpdateCheckOutcome, UpdateCheckError>;

struct PeriodicCheckResult {
    real: CheckResult,
    simulated: Option<CheckResult>,
}

impl PeriodicCheckResult {
    fn resolve(self, simulate: bool) -> CheckResult {
        if simulate {
            self.simulated.unwrap_or(self.real)
        } else {
            self.real
        }
    }
}

// 每个检查持有自己的一份答复；两次本地解析共用同一次 HTTPS 请求。
struct ReleaseResponse<'a> {
    client: &'a dyn HttpClient,
    response: OnceLock<HttpResponse>,
}

impl HttpClient for ReleaseResponse<'_> {
    fn send(&self, request: &HttpRequest, timeout: Duration) -> Result<HttpResponse, QuotaError> {
        let fetched;
        let response = if let Some(response) = self.response.get() {
            response
        } else {
            fetched = self.client.send(request, timeout)?;
            self.response.get_or_init(|| fetched)
        };
        Ok(HttpResponse {
            status: response.status,
            location: response.location.clone(),
            body: response.body.clone(),
        })
    }
}

fn check_periodic(
    http: &dyn HttpClient,
    channel: UpdateChannel,
    current_version: &str,
    os: &str,
    arch: &str,
) -> PeriodicCheckResult {
    let http = ReleaseResponse {
        client: http,
        response: OnceLock::new(),
    };
    let real = update_check::check_update(&http, channel, current_version, os, arch, false);
    // 只有“已经最新”可能因模拟开关而改变；保留真实结果供静默检查采用。
    let simulated = matches!(real, Ok(UpdateCheckOutcome::UpToDate))
        .then(|| update_check::check_update(&http, channel, current_version, os, arch, true));
    PeriodicCheckResult { real, simulated }
}

/// 供状态机调用的外部操作抽象，便于测试注入假实现。
trait UpdateOps: Send + Sync + 'static {
    type Receipt: Send + 'static;

    fn check(
        &self,
        channel: UpdateChannel,
        current_version: &str,
        os: &str,
        arch: &str,
        simulate: bool,
    ) -> Result<UpdateCheckOutcome, UpdateCheckError>;

    fn check_periodic(
        &self,
        channel: UpdateChannel,
        current_version: &str,
        os: &str,
        arch: &str,
    ) -> PeriodicCheckResult;

    fn download(
        &self,
        update: &UpdateAvailable,
        staging_dir: &Path,
        progress: &mut dyn FnMut(Progress),
        cancel: &AtomicBool,
    ) -> Result<PathBuf, DownloadError>;

    fn install(
        &self,
        package_dir: &Path,
        install_dir: &Path,
        backup_dir: &Path,
    ) -> Result<Self::Receipt, StepFailure>;

    fn handoff(
        &self,
        receipt: &Self::Receipt,
        old_version: &str,
        new_version: &str,
        restore: Option<RestartPresentation>,
    ) -> Result<(), StepFailure>;

    fn rollback(&self, receipt: &Self::Receipt) -> Result<(), String>;

    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

struct SystemUpdateOps;

#[cfg(windows)]
type SystemReceipt = update_check::apply::InstallReceipt;
#[cfg(not(windows))]
type SystemReceipt = ();

impl UpdateOps for SystemUpdateOps {
    type Receipt = SystemReceipt;

    fn check(
        &self,
        channel: UpdateChannel,
        current_version: &str,
        os: &str,
        arch: &str,
        simulate: bool,
    ) -> Result<UpdateCheckOutcome, UpdateCheckError> {
        update_check::check_update(&UreqClient, channel, current_version, os, arch, simulate)
    }

    fn check_periodic(
        &self,
        channel: UpdateChannel,
        current_version: &str,
        os: &str,
        arch: &str,
    ) -> PeriodicCheckResult {
        check_periodic(&UreqClient, channel, current_version, os, arch)
    }

    fn download(
        &self,
        update: &UpdateAvailable,
        staging_dir: &Path,
        progress: &mut dyn FnMut(Progress),
        cancel: &AtomicBool,
    ) -> Result<PathBuf, DownloadError> {
        download::download_and_extract(update, staging_dir, progress, cancel)
    }

    #[cfg(windows)]
    fn install(
        &self,
        package_dir: &Path,
        install_dir: &Path,
        backup_dir: &Path,
    ) -> Result<Self::Receipt, StepFailure> {
        update_check::apply::install(package_dir, install_dir, backup_dir).map_err(|err| {
            StepFailure {
                rollback: map_rollback_status(err.rollback_status()),
                message: err.to_string(),
            }
        })
    }

    #[cfg(not(windows))]
    fn install(
        &self,
        _package_dir: &Path,
        _install_dir: &Path,
        _backup_dir: &Path,
    ) -> Result<Self::Receipt, StepFailure> {
        Err(StepFailure {
            message: UpdateServiceError::UnsupportedPlatform.to_string(),
            rollback: RollbackStatus::NotMoved,
        })
    }

    #[cfg(windows)]
    fn handoff(
        &self,
        receipt: &Self::Receipt,
        old_version: &str,
        new_version: &str,
        restore: Option<RestartPresentation>,
    ) -> Result<(), StepFailure> {
        match update_check::apply::handoff_and_launch_presenting(
            receipt,
            old_version,
            new_version,
            restore,
        ) {
            Ok(_) => Ok(()),
            Err(err) => Err(StepFailure {
                rollback: map_rollback_status(err.rollback_status()),
                message: err.to_string(),
            }),
        }
    }

    #[cfg(not(windows))]
    fn handoff(
        &self,
        _receipt: &Self::Receipt,
        _old_version: &str,
        _new_version: &str,
        _restore: Option<RestartPresentation>,
    ) -> Result<(), StepFailure> {
        Err(StepFailure {
            message: UpdateServiceError::UnsupportedPlatform.to_string(),
            rollback: RollbackStatus::RolledBack,
        })
    }

    #[cfg(windows)]
    fn rollback(&self, receipt: &Self::Receipt) -> Result<(), String> {
        update_check::apply::rollback(receipt).map_err(|err| err.to_string())
    }

    #[cfg(not(windows))]
    fn rollback(&self, _receipt: &Self::Receipt) -> Result<(), String> {
        Ok(())
    }
}

/// 启动软件更新后台服务。
pub fn spawn(config: UpdateServiceConfig) -> Result<UpdateHandle, UpdateServiceError> {
    spawn_with_ops(config, SystemUpdateOps)
}

fn spawn_with_ops<O: UpdateOps>(
    config: UpdateServiceConfig,
    ops: O,
) -> Result<UpdateHandle, UpdateServiceError> {
    let interval = Duration::from_secs(config.settings.check_minutes * 60);
    spawn_with_interval(config, ops, interval)
}

fn rescheduled_deadline(last_check_started: Instant, interval: Duration) -> Instant {
    last_check_started + interval
}

/// 跳过同步下载、安装或重启占用的全部周期，不补发，保留既有检查节拍。
fn skip_busy_deadlines(due: Instant, finished: Instant, interval: Duration) -> Instant {
    if finished < due {
        return due;
    }
    // 余数小于检查周期（生产值 300 秒）。
    let remainder = (finished - due).as_nanos() % interval.as_nanos();
    finished + (interval - Duration::from_nanos(remainder as u64))
}

fn spawn_with_interval<O: UpdateOps>(
    config: UpdateServiceConfig,
    ops: O,
    interval: Duration,
) -> Result<UpdateHandle, UpdateServiceError> {
    let (tx, rx) = unbounded();
    let shared = Arc::new(Shared {
        state: RwLock::new(UpdateState::Idle),
        available: RwLock::new(Availability::default()),
        auto_failure: RwLock::new(None),
        channel: RwLock::new(config.settings.channel_for(&config.current_version)),
        listeners: Mutex::new(Vec::new()),
        handoff_ready: Mutex::new(None),
        cancel: AtomicBool::new(false),
        update_queued: AtomicBool::new(false),
        silent_update: AtomicBool::new(false),
        auto_gate: OnceLock::new(),
        handoff_geometry_source: OnceLock::new(),
        allow_self_update: config.allow_self_update,
        handoff: config.handoff.clone(),
        logger: config.logger.clone(),
    });
    let worker_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("pikatok-update-service".into())
        .spawn(move || thread::scope(|scope| {
            let (finished, replies) = unbounded();
            // 一个在途周期请求；None 的归属表示请求已让位，迟到结果只能丢弃。
            let mut flight: Option<(UpdateChannel, Option<CheckKind>)> = None;
            let mut settings = config.settings.clone();
            let mut simulate_update = config.simulate_update;
            let mut pending = VecDeque::new();
            // 首次检查由界面发起，周期检查不受自动安装偏好影响。
            let interval_per_minute = interval / settings.check_minutes as u32;
            let mut interval = interval;
            let mut last_check_started = Instant::now();
            let mut rescheduled_during_flight = false;
            let mut deadline = Some(last_check_started + interval);
            let mut auto_failures = HashSet::new();
            let mut last_auto_block: Option<AutoUpdateBlock> = None;
            loop {
                let command = if let Some(command) = pending.pop_front() {
                    command
                } else if flight.is_some() {
                    crossbeam_channel::select_biased! {
                        recv(rx) -> msg => match msg { Ok(cmd) => cmd, Err(_) => break },
                        recv(replies) -> result => Command::PeriodicFinished(result.expect("周期检查发送端仍在")),
                    }
                } else if let Some(due) = deadline {
                    match rx.recv_deadline(due) {
                        Ok(command) => command,
                        Err(RecvTimeoutError::Timeout) => Command::Check(CheckKind::Periodic),
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                } else {
                    let Ok(command) = rx.recv() else { break };
                    command
                };
                match command {
                    Command::Stop => break,
                    Command::ApplySettings(next, simulate) => {
                        let channel_changed = next.channel_for(&config.current_version)
                            != settings.channel_for(&config.current_version);
                        let simulation_disabled = simulate_update && !simulate;
                        if next.check_minutes != settings.check_minutes {
                            interval = interval_per_minute * next.check_minutes as u32;
                            deadline = Some(rescheduled_deadline(last_check_started, interval));
                            rescheduled_during_flight = flight.is_some();
                        }
                        if channel_changed
                            && let Some((_, owner)) = &mut flight
                            && matches!(owner.take(), Some(CheckKind::Manual(_)))
                        {
                            worker_shared.set_state(UpdateState::Idle);
                        }
                        settings = next;
                        simulate_update = simulate;
                        worker_shared.set_channel(settings.channel_for(&config.current_version));
                        if (channel_changed || simulation_disabled)
                            && !worker_shared.state().is_updating()
                        {
                            last_auto_block = None;
                            let failure_changed = worker_shared.set_auto_failure(None);
                            worker_shared.invalidate_available();
                            if !worker_shared.state().is_busy() {
                                let notified = worker_shared.set_state(UpdateState::Idle);
                                if failure_changed
                                    && !notified
                                    && !worker_shared.silent_update.load(Ordering::Acquire)
                                {
                                    worker_shared.notify(&worker_shared.state());
                                }
                            } else if failure_changed
                                && !worker_shared.silent_update.load(Ordering::Acquire)
                            {
                                worker_shared.notify(&worker_shared.state());
                            }
                        }
                    }
                    Command::PeriodicFinished(result) => {
                        if let Some((_, Some(owner))) = flight.take() {
                            let simulate = simulate_update && matches!(owner, CheckKind::Manual(_));
                            apply_check_result(
                                &worker_shared,
                                &ops,
                                config.logger.as_deref(),
                                owner,
                                result.resolve(simulate),
                            );
                            if !worker_shared
                                .available()
                                .is_some_and(|item| item.asset.is_some())
                            {
                                last_auto_block = None;
                            }
                            if rescheduled_during_flight {
                                rescheduled_during_flight = false;
                            } else {
                                deadline = Some(Instant::now() + interval);
                            }
                        } else if let Some(due) = deadline {
                            deadline = Some(skip_busy_deadlines(due, Instant::now(), interval));
                        }
                    }
                    Command::Check(kind) => {
                        let channel = match kind {
                            CheckKind::Manual(channel) => channel,
                            CheckKind::Startup | CheckKind::Periodic => settings.channel_for(&config.current_version),
                        };
                        if let Some((running_channel, owner)) = &mut flight {
                            if matches!(kind, CheckKind::Startup | CheckKind::Periodic) {
                                continue;
                            }
                            if *running_channel == channel && owner.is_some() {
                                *owner = Some(kind);
                                worker_shared.set_state(UpdateState::Checking);
                                continue;
                            }
                            // 切换通道后的真实手动检查不能复用旧通道结果。
                            if matches!(owner.take(), Some(CheckKind::Manual(_))) {
                                worker_shared.set_state(UpdateState::Idle);
                            }
                        }
                        if worker_shared.state().is_busy() {
                            if let Some(due) = deadline {
                                deadline = Some(skip_busy_deadlines(due, Instant::now(), interval));
                            }
                        } else if matches!(kind, CheckKind::Periodic) {
                            last_check_started = Instant::now();
                            rescheduled_during_flight = false;
                            flight = Some((channel, Some(kind)));
                            let (ops, config, finished) = (&ops, &config, finished.clone());
                            scope.spawn(move || {
                                let result = ops.check_periodic(channel, &config.current_version, &config.os, &config.arch);
                                let _ = finished.send(result);
                            });
                        } else {
                            worker_shared.set_state(UpdateState::Checking);
                            last_check_started = Instant::now();
                            let result = ops.check(channel, &config.current_version, &config.os, &config.arch, simulate_update);
                            apply_check_result(
                                &worker_shared,
                                &ops,
                                config.logger.as_deref(),
                                kind,
                                result,
                            );
                            if !worker_shared
                                .available()
                                .is_some_and(|item| item.asset.is_some())
                            {
                                last_auto_block = None;
                            }
                            deadline = Some(Instant::now() + interval);
                        }
                    }
                    Command::StartUpdate(candidate, mut geometry) => {
                        if !config.allow_self_update
                            || worker_shared.state().is_busy()
                            || !worker_shared.candidate_settings_match(&candidate)
                        {
                            worker_shared.update_queued.store(false, Ordering::SeqCst);
                            continue;
                        }
                        if let Some((_, owner)) = &mut flight {
                            *owner = None;
                        }
                        last_auto_block = None;
                        let _ = worker_shared.set_auto_failure(None);
                        run_update(&worker_shared, &ops, &config, settings.channel_for(&config.current_version), candidate.update, None, || {
                            // 下载与安装在此线程执行，交接前取走期间收到的最新几何。
                            for command in rx.try_iter() {
                                match command {
                                    Command::WindowGeometry(next) => geometry = Some(next),
                                    other => pending.push_back(other),
                                }
                            }
                            geometry
                        });
                        worker_shared.update_queued.store(false, Ordering::SeqCst);
                        // 同步下载/安装期间没有消费超时；跨过的截止点跳过，不排队补查。
                        if let Some(due) = deadline {
                            deadline = Some(skip_busy_deadlines(due, Instant::now(), interval));
                        }
                    }
                    Command::TryAutomatic => {
                        if !config.allow_self_update || simulate_update
                            || worker_shared.state().is_busy()
                        {
                            continue;
                        }
                        let channel = settings.channel_for(&config.current_version);
                        let Some(candidate) = worker_shared.candidate() else {
                            last_auto_block = None;
                            continue;
                        };
                        if candidate.update.channel != channel || candidate.update.asset.is_none() {
                            last_auto_block = None;
                            continue;
                        }
                        let record_block = |last: &mut Option<AutoUpdateBlock>,
                                            reason: AutoUpdateBlock| {
                            if *last != Some(reason) {
                                *last = Some(reason);
                                log_update_opt(
                                    config.logger.as_deref(),
                                    &format!(
                                        "自动安装被阻止（{}）：{}",
                                        candidate.update.version,
                                        reason.reason()
                                    ),
                                );
                            }
                        };
                        if !settings.automatic_for(&config.current_version) {
                            record_block(&mut last_auto_block, AutoUpdateBlock::Disabled);
                            continue;
                        }
                        if auto_failures.contains(&candidate.update.version) {
                            record_block(&mut last_auto_block, AutoUpdateBlock::FailedThisRun);
                            continue;
                        }
                        let Some(gate) = worker_shared.auto_gate.get() else { continue };
                        match gate(channel) {
                            AutoUpdateGateOutcome::Unavailable => continue,
                            AutoUpdateGateOutcome::Blocked(reason) => {
                                record_block(&mut last_auto_block, reason);
                                continue;
                            }
                            AutoUpdateGateOutcome::Ready(snapshot) => {
                                if let Some(reason) = snapshot.block_reason() {
                                    record_block(&mut last_auto_block, reason);
                                    continue;
                                }
                            }
                        }
                        if worker_shared.update_queued.swap(true, Ordering::SeqCst) {
                            continue;
                        }
                        last_auto_block = None;
                        if let Some((_, owner)) = &mut flight {
                            *owner = None;
                        }
                        worker_shared.cancel.store(false, Ordering::SeqCst);
                        worker_shared.silent_update.store(true, Ordering::Release);
                        let available = candidate.update;
                        run_update(&worker_shared, &ops, &config, channel, available.clone(), Some(gate.as_ref()), || None);
                        let result = worker_shared.state();
                        if let UpdateState::Failed { message, .. } = &result {
                            auto_failures.insert(available.version.clone());
                            worker_shared.set_auto_failure(Some(AutoUpdateFailure {
                                version: available.version.clone(),
                                message: message.clone(),
                            }));
                        }
                        if !matches!(result, UpdateState::Restarting { .. }) {
                            worker_shared.set_state(UpdateState::Available(available));
                            worker_shared.silent_update.store(false, Ordering::Release);
                            worker_shared.update_queued.store(false, Ordering::SeqCst);
                            worker_shared.notify(&worker_shared.state());
                        }
                        if let Some(due) = deadline {
                            deadline = Some(skip_busy_deadlines(due, Instant::now(), interval));
                        }
                    }
                    Command::WindowGeometry(_) => {}
                }
            }
        }))
        .map_err(UpdateServiceError::Spawn)?;

    Ok(UpdateHandle {
        control: UpdateControl { tx, shared },
        thread,
    })
}

fn check_kind_label(kind: CheckKind) -> &'static str {
    match kind {
        CheckKind::Startup => "启动检查",
        CheckKind::Manual(_) => "手动检查",
        CheckKind::Periodic => "周期检查",
    }
}

fn apply_check_result<O: UpdateOps>(
    shared: &Shared,
    ops: &O,
    logger: Option<&Logger>,
    kind: CheckKind,
    result: Result<UpdateCheckOutcome, UpdateCheckError>,
) {
    let label = check_kind_label(kind);
    match result {
        Ok(UpdateCheckOutcome::Available(available)) => {
            log_update_opt(
                logger,
                &format!("{label}：发现新版本 {}", available.version),
            );
            let failure_changed = shared.clear_auto_failure_if_different(&available.version);
            shared.set_available(Some(available.clone()));
            let notified = shared.set_state(UpdateState::Available(available));
            if failure_changed && !notified && !shared.silent_update.load(Ordering::Acquire) {
                shared.notify(&shared.state());
            }
        }
        Ok(UpdateCheckOutcome::UpToDate) => {
            log_update_opt(logger, &format!("{label}：已是最新"));
            let failure_changed = shared.set_auto_failure(None);
            shared.set_available(None);
            let notified = shared.set_state(UpdateState::UpToDate {
                checked_at: ops.now(),
                no_release: false,
            });
            if failure_changed && !notified && !shared.silent_update.load(Ordering::Acquire) {
                shared.notify(&shared.state());
            }
        }
        Ok(UpdateCheckOutcome::NoRelease) => {
            log_update_opt(logger, &format!("{label}：暂无可用版本"));
            let failure_changed = shared.set_auto_failure(None);
            shared.set_available(None);
            let notified = shared.set_state(UpdateState::UpToDate {
                checked_at: ops.now(),
                no_release: true,
            });
            if failure_changed && !notified && !shared.silent_update.load(Ordering::Acquire) {
                shared.notify(&shared.state());
            }
        }
        Err(error) => {
            log_update_opt(logger, &format!("{label}失败：{error}"));
            match kind {
                CheckKind::Manual(_) => {
                    shared.set_state(UpdateState::Failed {
                        stage: UpdateStage::Check,
                        message: error.to_string(),
                    });
                }
                CheckKind::Startup => {
                    shared.set_state(UpdateState::Idle);
                }
                CheckKind::Periodic => {}
            }
        }
    }
}

fn run_update<O: UpdateOps>(
    shared: &Shared,
    ops: &O,
    config: &UpdateServiceConfig,
    current_channel: UpdateChannel,
    available: UpdateAvailable,
    auto_gate: Option<&(dyn Fn(UpdateChannel) -> AutoUpdateGateOutcome + Send + Sync)>,
    latest_geometry: impl FnOnce() -> Option<WindowSettings>,
) {
    let mode = if auto_gate.is_some() {
        "自动更新"
    } else {
        "手动更新"
    };
    let logger = config.logger.as_deref();
    if available.channel != current_channel {
        let message = UpdateServiceError::ChannelMismatch.to_string();
        log_update_opt(
            logger,
            &format!("{mode}失败（检查阶段，未修改旧版本）：{message}"),
        );
        shared.set_state(UpdateState::Failed {
            stage: UpdateStage::Check,
            message,
        });
        return;
    }
    shared.set_available(Some(available.clone()));
    let version = available.version.clone();
    let total = available.asset.as_ref().map_or(0, |asset| asset.size);
    log_update_opt(logger, &format!("{mode}开始：{version}"));

    shared.set_state(UpdateState::Downloading {
        version: version.clone(),
        progress: Progress {
            downloaded: 0,
            total,
        },
    });

    #[cfg(windows)]
    if let Err(error) = update_check::apply::verify_update_paths(&config.temp_dir) {
        let message = format!("暂存目录无效：{error}");
        log_update_opt(
            logger,
            &format!("{mode}失败（下载阶段，未修改旧版本）：{message}"),
        );
        shared.set_state(UpdateState::Failed {
            stage: UpdateStage::Download,
            message,
        });
        return;
    }
    let staging_dir = config.temp_dir.join("staging");
    let mut on_progress = |progress: Progress| {
        shared.set_state(UpdateState::Downloading {
            version: version.clone(),
            progress,
        });
        // 下载完整落盘后即进入更新阶段；校验、解压、替换都不是重新启动。
        if progress.total > 0 && progress.downloaded == progress.total {
            shared.set_state(UpdateState::Installing {
                version: version.clone(),
            });
        }
    };

    let package_dir = match ops.download(&available, &staging_dir, &mut on_progress, &shared.cancel)
    {
        Ok(dir) => {
            log_update_opt(logger, &format!("{mode}下载完成：{version}"));
            dir
        }
        Err(DownloadError::Cancelled) => {
            log_update_opt(logger, &format!("{mode}已取消：{version}"));
            // ui.md §4.9：用户取消不提示，恢复到可用状态保留 New 标签。
            shared.set_state(UpdateState::Available(available));
            return;
        }
        Err(error) => {
            let message = error.to_string();
            log_update_opt(
                logger,
                &format!("{mode}失败（下载阶段，未修改旧版本）：{message}"),
            );
            shared.set_state(UpdateState::Failed {
                stage: UpdateStage::Download,
                message,
            });
            return;
        }
    };

    if shared.cancel.load(Ordering::SeqCst) {
        log_update_opt(logger, &format!("{mode}已取消：{version}"));
        let _ = fs::remove_dir_all(&package_dir);
        shared.set_state(UpdateState::Available(available));
        return;
    }

    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup_dir = config
        .temp_dir
        .join(format!("backup-{}-{seq}", std::process::id()));
    if let Err(error) = fs::create_dir(&backup_dir) {
        let _ = fs::remove_dir_all(&package_dir);
        let message = format!("创建备份目录失败：{error}");
        log_update_opt(
            logger,
            &format!("{mode}失败（安装阶段，未修改旧版本）：{message}"),
        );
        shared.set_state(UpdateState::Failed {
            stage: UpdateStage::Install,
            message,
        });
        return;
    }

    // 下载后在作出任何替换之前重新取界面快照；前台或事务繁忙就放弃本次。
    let restore = match auto_gate {
        Some(gate) => match gate(current_channel) {
            AutoUpdateGateOutcome::Ready(snapshot) => match snapshot.block_reason() {
                None => Some(snapshot),
                Some(reason) => {
                    log_update_opt(
                        logger,
                        &format!("自动更新放弃（{version}）：{}", reason.reason()),
                    );
                    let _ = fs::remove_dir_all(&package_dir);
                    let _ = fs::remove_dir(&backup_dir);
                    remove_empty_update_dirs(&config.temp_dir);
                    shared.set_state(UpdateState::Available(available));
                    return;
                }
            },
            AutoUpdateGateOutcome::Blocked(reason) => {
                log_update_opt(
                    logger,
                    &format!("自动更新放弃（{version}）：{}", reason.reason()),
                );
                let _ = fs::remove_dir_all(&package_dir);
                let _ = fs::remove_dir(&backup_dir);
                remove_empty_update_dirs(&config.temp_dir);
                shared.set_state(UpdateState::Available(available));
                return;
            }
            AutoUpdateGateOutcome::Unavailable => {
                log_update_opt(
                    logger,
                    &format!("自动更新放弃（{version}）：无法确认界面状态"),
                );
                let _ = fs::remove_dir_all(&package_dir);
                let _ = fs::remove_dir(&backup_dir);
                remove_empty_update_dirs(&config.temp_dir);
                shared.set_state(UpdateState::Available(available));
                return;
            }
        },
        None => None,
    };
    shared.set_state(UpdateState::Installing {
        version: version.clone(),
    });
    log_update_opt(logger, &format!("{mode}开始安装：{version}"));

    let receipt = match ops.install(&package_dir, &config.install_dir, &backup_dir) {
        Ok(receipt) => receipt,
        Err(failure) => {
            let (restored, message) = match failure.rollback {
                RollbackStatus::NotMoved => {
                    let _ = fs::remove_dir_all(&package_dir);
                    let _ = fs::remove_dir_all(&backup_dir);
                    ("未修改旧版本", failure.message)
                }
                RollbackStatus::RolledBack => {
                    let _ = fs::remove_dir_all(&package_dir);
                    let _ = fs::remove_dir_all(&backup_dir);
                    ("已恢复旧版本", failure.message)
                }
                #[cfg(any(windows, test))]
                RollbackStatus::RollbackFailed => (
                    "恢复旧版本失败",
                    format!(
                        "{}；备份已保留在：{}；解压目录：{}",
                        failure.message,
                        backup_dir.display(),
                        package_dir.display()
                    ),
                ),
            };
            log_update_opt(
                logger,
                &format!("{mode}失败（安装阶段，{restored}）：{message}"),
            );
            shared.set_state(UpdateState::Failed {
                stage: UpdateStage::Install,
                message,
            });
            return;
        }
    };

    // 静默更新保留后台完成标记；前台旧窗口保持安装态，直到新窗口呈现并通知就绪。
    if restore.is_some() {
        shared.set_state(UpdateState::Restarting {
            version: version.clone(),
        });
    }
    // 交接失败时回滚需要把新版文件逆向移回解压目录，不能提前移除。
    let presentation = restore.as_ref().map(|state| state.presentation);
    let geometry = match restore {
        Some(state) => Ok(Some(state.geometry)),
        None => {
            // 先消费下载期间的消息。实际界面存在时，冻结后重新取最终几何，
            // 避免最后一次原生拖动尚未退出或其结束消息尚未送达。
            let queued = latest_geometry();
            match shared.handoff_geometry_source.get() {
                Some(capture) => capture().map(Some),
                None => Ok(queued),
            }
        }
    };
    let handoff = geometry
        .and_then(|geometry| {
            config
                .settings_file
                .save_handoff_geometry(geometry)
                .map_err(|error| error.to_string())
        })
        .map_err(|error| StepFailure {
            message: format!("保存更新窗口几何失败：{error}"),
            rollback: RollbackStatus::NotMoved,
        })
        .and_then(|()| {
            log_update_opt(logger, &format!("{mode}启动新进程：{version}"));
            ops.handoff(&receipt, &config.current_version, &version, presentation)
        });
    match handoff {
        Ok(()) => {
            log_update_opt(logger, &format!("{mode}新进程已就绪：{version}"));
            let _ = fs::remove_dir_all(&package_dir);
            let listener = shared.handoff_ready.lock().unwrap().take();
            if let Some(listener) = listener {
                listener();
            }
        }
        Err(failure) => {
            config.settings_file.clear_handoff_geometry();
            let (restored, message) = match failure.rollback {
                RollbackStatus::RolledBack => {
                    let _ = fs::remove_dir_all(&package_dir);
                    let _ = fs::remove_dir_all(&backup_dir);
                    ("已恢复旧版本", failure.message)
                }
                #[cfg(any(windows, test))]
                RollbackStatus::RollbackFailed => (
                    "恢复旧版本失败",
                    format!(
                        "{}；备份已保留在：{}；解压目录：{}",
                        failure.message,
                        backup_dir.display(),
                        package_dir.display()
                    ),
                ),
                RollbackStatus::NotMoved => match ops.rollback(&receipt) {
                    Ok(()) => {
                        let _ = fs::remove_dir_all(&package_dir);
                        let _ = fs::remove_dir_all(&backup_dir);
                        ("已恢复旧版本", failure.message)
                    }
                    Err(rollback_err) => (
                        "恢复旧版本失败",
                        format!(
                            "{}；回滚失败：{rollback_err}；备份已保留在：{}；解压目录：{}",
                            failure.message,
                            backup_dir.display(),
                            package_dir.display()
                        ),
                    ),
                },
            };
            log_update_opt(
                logger,
                &format!("{mode}失败（交接阶段，{restored}）：{message}"),
            );
            shared.set_state(UpdateState::Failed {
                stage: UpdateStage::Handoff,
                message,
            });
        }
    }
}

/// 静默安装放弃后只移除空暂存目录，不触及先前保留的备份。
fn remove_empty_update_dirs(root: &Path) {
    #[cfg(windows)]
    if update_check::apply::verify_update_paths(root).is_err() {
        return;
    }
    let _ = fs::remove_dir(root.join("staging"));
    let _ = fs::remove_dir(root);
}

/// 从命令行参数中解析 `--update-handoff <路径>`（D132）。
#[cfg(windows)]
pub fn parse_handoff_arg<I, S>(args: I) -> Option<PathBuf>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let flag = std::ffi::OsStr::new(update_check::apply::HANDOFF_ARG);
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        if arg.as_ref() == flag {
            return iter.next().map(|value| PathBuf::from(value.as_ref()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{
        collections::VecDeque,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use crossbeam_channel::{Receiver, Sender, unbounded};

    use super::*;
    use crate::{
        logging::tests::TempDir,
        update_check::{UpdateAsset, UpdateAvailable},
    };

    #[test]
    fn only_successful_automatic_handoff_sets_notice() {
        let automatic = Some(RestartPresentation::Hidden);
        assert_eq!(handoff_notice(automatic, true), Some(current_version()));
        assert_eq!(handoff_notice(None, true), None);
        assert_eq!(handoff_notice(automatic, false), None);
    }

    #[test]
    fn restored_notice_waits_for_foreground_and_is_consumed_once() {
        let mut pending = Some(current_version());
        let mut window = NoticeWindow {
            focused: true,
            painted: true,
            ..Default::default()
        };
        assert_eq!(window.consume(&mut pending), NoticeAction::Wait);
        window.visible = true;
        window.minimized = true;
        assert_eq!(window.consume(&mut pending), NoticeAction::Wait);
        window.minimized = false;
        window.focused = false;
        assert_eq!(window.consume(&mut pending), NoticeAction::Wait);
        window.focused = true;
        window.painted = false;
        assert_eq!(window.consume(&mut pending), NoticeAction::Wait);
        window.painted = true;
        window.card_mode = true;
        assert_eq!(window.consume(&mut pending), NoticeAction::Wait);
        window.card_mode = false;
        assert_eq!(
            window.consume(&mut pending),
            NoticeAction::Show(current_version())
        );
        assert_eq!(window.consume(&mut pending), NoticeAction::Wait);
        pending = Some("obsolete".into());
        assert_eq!(window.consume(&mut pending), NoticeAction::Delete);
        assert_eq!(pending, None);
    }

    fn sample_available(version: &str) -> UpdateAvailable {
        UpdateAvailable {
            version: version.into(),
            tag: format!("v{version}"),
            channel: UpdateChannel::Release,
            release_url: format!("https://example.com/releases/tag/v{version}"),
            asset: Some(UpdateAsset {
                name: format!("pikatok-{version}-windows-x64.zip"),
                download_url: format!("https://example.com/download/v{version}.zip"),
                size: 1000,
                sha256: "a".repeat(64),
            }),
        }
    }

    fn fixed_time() -> Timestamp {
        Timestamp::from_millisecond(1_765_326_600_000).unwrap()
    }

    type CheckFn = Box<
        dyn Fn(
                UpdateChannel,
                &str,
                &str,
                &str,
                bool,
            ) -> Result<UpdateCheckOutcome, UpdateCheckError>
            + Send
            + Sync,
    >;
    type DownloadFn = Box<
        dyn Fn(
                &UpdateAvailable,
                &Path,
                &mut dyn FnMut(Progress),
                &AtomicBool,
            ) -> Result<PathBuf, DownloadError>
            + Send
            + Sync,
    >;
    type InstallFn = Box<dyn Fn(&Path, &Path, &Path) -> Result<u64, StepFailure> + Send + Sync>;
    type HandoffFn = Box<dyn Fn(u64, &str, &str) -> Result<(), StepFailure> + Send + Sync>;
    type RollbackFn = Box<dyn Fn(u64) -> Result<(), String> + Send + Sync>;

    type PeriodicCheckFn =
        Box<dyn Fn(UpdateChannel, &str, &str, &str) -> PeriodicCheckResult + Send + Sync>;

    struct FakeOps {
        check_calls: Arc<AtomicUsize>,
        rollback_calls: Arc<AtomicUsize>,
        check_fn: CheckFn,
        periodic_check_fn: Option<PeriodicCheckFn>,
        download_fn: DownloadFn,
        install_fn: InstallFn,
        handoff_fn: HandoffFn,
        rollback_fn: RollbackFn,
    }

    impl FakeOps {
        fn new() -> Self {
            Self {
                check_calls: Arc::new(AtomicUsize::new(0)),
                rollback_calls: Arc::new(AtomicUsize::new(0)),
                check_fn: Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::UpToDate)),
                periodic_check_fn: None,
                download_fn: Box::new(|_, staging_dir, progress, _| {
                    let dir = staging_dir.join("extracted");
                    fs::create_dir_all(&dir).unwrap();
                    progress(Progress {
                        downloaded: 500,
                        total: 1000,
                    });
                    progress(Progress {
                        downloaded: 1000,
                        total: 1000,
                    });
                    Ok(dir)
                }),
                install_fn: Box::new(|_, _, _| Ok(42)),
                handoff_fn: Box::new(|_, _, _| Ok(())),
                rollback_fn: Box::new(|_| Ok(())),
            }
        }
    }

    impl UpdateOps for FakeOps {
        type Receipt = u64;

        fn check(
            &self,
            channel: UpdateChannel,
            current_version: &str,
            os: &str,
            arch: &str,
            simulate: bool,
        ) -> Result<UpdateCheckOutcome, UpdateCheckError> {
            self.check_calls.fetch_add(1, Ordering::SeqCst);
            (self.check_fn)(channel, current_version, os, arch, simulate)
        }

        fn check_periodic(
            &self,
            channel: UpdateChannel,
            current_version: &str,
            os: &str,
            arch: &str,
        ) -> PeriodicCheckResult {
            if let Some(check) = &self.periodic_check_fn {
                self.check_calls.fetch_add(1, Ordering::SeqCst);
                check(channel, current_version, os, arch)
            } else {
                PeriodicCheckResult {
                    real: self.check(channel, current_version, os, arch, false),
                    simulated: None,
                }
            }
        }

        fn download(
            &self,
            update: &UpdateAvailable,
            staging_dir: &Path,
            progress: &mut dyn FnMut(Progress),
            cancel: &AtomicBool,
        ) -> Result<PathBuf, DownloadError> {
            (self.download_fn)(update, staging_dir, progress, cancel)
        }

        fn install(
            &self,
            package_dir: &Path,
            install_dir: &Path,
            backup_dir: &Path,
        ) -> Result<Self::Receipt, StepFailure> {
            (self.install_fn)(package_dir, install_dir, backup_dir)
        }

        fn handoff(
            &self,
            receipt: &Self::Receipt,
            old_version: &str,
            new_version: &str,
            _restore: Option<RestartPresentation>,
        ) -> Result<(), StepFailure> {
            (self.handoff_fn)(*receipt, old_version, new_version)
        }

        fn rollback(&self, receipt: &Self::Receipt) -> Result<(), String> {
            self.rollback_calls.fetch_add(1, Ordering::SeqCst);
            (self.rollback_fn)(*receipt)
        }

        fn now(&self) -> Timestamp {
            fixed_time()
        }
    }

    fn test_config(temp: &TempDir) -> UpdateServiceConfig {
        UpdateServiceConfig {
            settings_file: SettingsFile::new(temp.path().join("settings.toml")),
            install_dir: temp.path().join("install"),
            temp_dir: temp.path().join("temp"),
            current_version: "0.1.0".into(),
            os: "windows".into(),
            arch: "x86_64".into(),
            settings: UpdateSettings {
                automatic: false,
                channel: Some(UpdateChannel::Release),
                ..UpdateSettings::default()
            },
            simulate_update: false,
            allow_self_update: true,
            handoff: None,
            logger: None,
        }
    }

    fn attach_recorder(handle: &UpdateHandle) -> Receiver<UpdateState> {
        let (tx, rx) = unbounded();
        handle.on_change(Box::new(move |state| {
            let _ = tx.send(state);
        }));
        rx
    }

    fn collect_until(
        rx: &Receiver<UpdateState>,
        predicate: impl Fn(&UpdateState) -> bool,
    ) -> Vec<UpdateState> {
        let mut states = Vec::new();
        let timeout = Duration::from_secs(3);
        loop {
            let state = rx.recv_timeout(timeout).expect("等待状态变化超时");
            let done = predicate(&state);
            states.push(state);
            if done {
                return states;
            }
        }
    }

    #[test]
    fn changing_interval_reschedules_periodic_checks() {
        for (initial, changed, wait_before_change, no_check_after_change) in
            [(10, 5, 250, 0), (5, 10, 30, 220)]
        {
            let temp = TempDir::new();
            let mut config = test_config(&temp);
            config.settings.check_minutes = initial;
            let mut next = config.settings.clone();
            next.check_minutes = changed;
            let (tx, checks) = unbounded();
            let mut ops = FakeOps::new();
            ops.check_fn = Box::new(move |_, _, _, _, _| {
                tx.send(()).unwrap();
                Ok(UpdateCheckOutcome::UpToDate)
            });
            let handle =
                spawn_with_interval(config, ops, Duration::from_millis(initial * 40)).unwrap();
            handle.trigger_auto_check().unwrap();
            checks.recv_timeout(Duration::from_secs(1)).unwrap();
            thread::sleep(Duration::from_millis(wait_before_change));
            handle.apply_settings(next, false).unwrap();
            if no_check_after_change > 0 {
                assert!(
                    checks
                        .recv_timeout(Duration::from_millis(no_check_after_change))
                        .is_err()
                );
            }
            checks.recv_timeout(Duration::from_millis(500)).unwrap();
            handle.stop().unwrap();
        }
    }

    #[test]
    fn changed_interval_uses_last_check_start() {
        let start = Instant::now();
        let now = start + Duration::from_secs(600);
        assert!(rescheduled_deadline(start, Duration::from_secs(300)) <= now);
        assert_eq!(
            rescheduled_deadline(start, Duration::from_secs(1800)),
            start + Duration::from_secs(1800)
        );
        assert!(rescheduled_deadline(start, Duration::from_secs(1800)) > now);
    }

    #[test]
    fn checks_use_initial_and_updated_simulation_setting() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.settings.automatic = true;
        config.simulate_update = true;
        let settings = config.settings.clone();
        let mut ops = FakeOps::new();
        ops.check_fn = Box::new(|_, current, _, _, simulate| {
            if simulate {
                Ok(UpdateCheckOutcome::Available(sample_available(current)))
            } else {
                Ok(UpdateCheckOutcome::UpToDate)
            }
        });

        let handle = spawn_with_ops(config, ops).unwrap();
        let rx = attach_recorder(&handle);
        handle.trigger_auto_check().unwrap();
        let states = collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert_eq!(
            states.last(),
            Some(&UpdateState::Available(sample_available("0.1.0")))
        );

        handle.apply_settings(settings, false).unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        let states = collect_until(&rx, |s| matches!(s, UpdateState::UpToDate { .. }));
        assert!(matches!(
            states.last(),
            Some(UpdateState::UpToDate {
                no_release: false,
                ..
            })
        ));
    }

    #[test]
    fn startup_and_periodic_check_even_without_automatic_install() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.settings.automatic = false;
        let (tx, checks) = unbounded();
        let first = AtomicBool::new(true);
        let mut ops = FakeOps::new();
        ops.check_fn = Box::new(move |channel, _, _, _, simulate| {
            tx.send((channel, simulate)).unwrap();
            if first.swap(false, Ordering::SeqCst) {
                Err(UpdateCheckError::Network)
            } else {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            }
        });
        let handle = spawn_with_interval(config, ops, Duration::from_millis(80)).unwrap();
        let states = attach_recorder(&handle);
        handle.trigger_auto_check().unwrap();
        assert_eq!(
            checks.recv_timeout(Duration::from_secs(3)).unwrap(),
            (UpdateChannel::Release, false)
        );
        assert_eq!(
            collect_until(&states, |state| *state == UpdateState::Idle),
            vec![UpdateState::Checking, UpdateState::Idle]
        );
        assert_eq!(
            checks.recv_timeout(Duration::from_secs(3)).unwrap(),
            (UpdateChannel::Release, false)
        );
        assert_eq!(
            collect_until(&states, |state| matches!(state, UpdateState::Available(_))),
            vec![UpdateState::Available(sample_available("0.2.0"))]
        );
        handle.stop().unwrap();
    }

    #[test]
    fn automatic_idle_threshold_depends_on_presentation() {
        for (presentation, seconds) in [
            (RestartPresentation::Hidden, 120),
            (
                RestartPresentation::Minimized {
                    page: RestartPage::Settings,
                },
                600,
            ),
            (
                RestartPresentation::Unfocused {
                    page: RestartPage::Pricing,
                },
                600,
            ),
        ] {
            let mut state = AutoUpdateSnapshot {
                presentation,
                geometry: WindowSettings::default(),
                idle_for: Duration::from_secs(seconds - 1),
                blocked: None,
            };
            assert_eq!(state.block_reason(), Some(AutoUpdateBlock::IdleTooShort));
            assert!(!state.eligible());
            state.idle_for += Duration::from_secs(1);
            assert_eq!(state.block_reason(), None);
            assert!(state.eligible());
            state.blocked = Some(AutoUpdateBlock::AccountForm);
            assert_eq!(state.block_reason(), Some(AutoUpdateBlock::AccountForm));
            assert!(!state.eligible());
        }
    }

    #[test]
    fn silent_install_revalidates_after_download_and_retries_only_after_abandonment() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        let update_dir = config.temp_dir.clone();
        config.settings.automatic = true;
        let available = sample_available("0.2.0");
        let check_result = available.clone();
        let (downloaded, downloads) = unbounded();
        let (installed, installs) = unbounded();
        let gate_count = Arc::new(AtomicUsize::new(0));
        let gates = Arc::clone(&gate_count);
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(move |_, _, _, _, _| Ok(UpdateCheckOutcome::Available(check_result.clone())));
        ops.download_fn = Box::new(move |_, staging, _, _| {
            let extract = staging.join("fixture");
            fs::create_dir_all(&extract).unwrap();
            downloaded.send(()).unwrap();
            Ok(extract)
        });
        ops.install_fn = Box::new(move |_, _, _| {
            installed.send(()).unwrap();
            Err(StepFailure {
                message: "模拟安装失败".into(),
                rollback: RollbackStatus::NotMoved,
            })
        });
        let handle = spawn_with_ops(config, ops).unwrap();
        let states = attach_recorder(&handle);
        let control = handle.control();
        control.set_auto_gate(move |_| {
            let call = gates.fetch_add(1, Ordering::SeqCst);
            // 首轮下载结束时回到前台；第二轮满足闲置，实际安装失败。
            if call == 1 {
                AutoUpdateGateOutcome::Blocked(AutoUpdateBlock::Foreground)
            } else {
                AutoUpdateGateOutcome::Ready(AutoUpdateSnapshot {
                    presentation: RestartPresentation::Hidden,
                    geometry: WindowSettings::default(),
                    idle_for: Duration::from_secs(120),
                    blocked: None,
                })
            }
        });
        handle.trigger_auto_check().unwrap();
        collect_until(&states, |state| matches!(state, UpdateState::Available(_)));
        for round in 0..2 {
            control.try_automatic();
            downloads.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(
                states.recv_timeout(Duration::from_secs(3)).unwrap(),
                UpdateState::Available(available.clone())
            );
            if round == 0 {
                assert!(installs.try_recv().is_err());
                assert!(!update_dir.exists(), "回到前台后应清理空更新根目录");
            }
        }
        installs.recv_timeout(Duration::from_secs(3)).unwrap();
        // 入队和 Stop 均在同一信道，确保第三次尝试已被消费。
        control.tx.send(Command::TryAutomatic).unwrap();
        handle.stop().unwrap();
        // 不因同一版本后台重试，也没有公布安装或下载的瞬时状态。
        assert_eq!(gate_count.load(Ordering::SeqCst), 4);
        assert!(downloads.is_empty());
        assert!(states.is_empty());
    }

    #[test]
    fn abandoned_install_cleanup_preserves_leftover_payloads() {
        let temp = TempDir::new();
        let root = temp.path().join(".pikatok-update");
        let staging = root.join("staging");
        let previous_backup = root.join("backup-previous");
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&previous_backup).unwrap();
        let backup_file = previous_backup.join("receipt.bin");
        let staged_file = staging.join("retained.bin");
        fs::write(&backup_file, b"old backup").unwrap();
        fs::write(&staged_file, b"existing data").unwrap();

        remove_empty_update_dirs(&root);
        assert_eq!(fs::read(&staged_file).unwrap(), b"existing data");
        fs::remove_file(staged_file).unwrap();
        remove_empty_update_dirs(&root);
        assert!(!staging.exists());
        assert_eq!(fs::read(backup_file).unwrap(), b"old backup");
    }

    #[test]
    fn periodic_failure_keeps_available_and_success_replaces_or_clears_it() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.settings.automatic = true;
        let old = sample_available("0.2.0");
        let new = sample_available("0.3.0");
        let (started, checks) = unbounded();
        let (respond, outcomes) = unbounded();
        let mut ops = FakeOps::new();
        ops.check_fn = Box::new(move |_, _, _, _, _| {
            started.send(()).unwrap();
            outcomes.recv_timeout(Duration::from_secs(3)).unwrap()
        });
        let handle = spawn_with_interval(config, ops, Duration::from_millis(40)).unwrap();
        let rx = attach_recorder(&handle);
        handle.check_now(UpdateChannel::Release).unwrap();
        let next = || checks.recv_timeout(Duration::from_secs(3)).unwrap();
        next();
        respond
            .send(Ok(UpdateCheckOutcome::Available(old.clone())))
            .unwrap();
        collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));

        next();
        assert_eq!(handle.state(), UpdateState::Available(old.clone()));
        respond.send(Err(UpdateCheckError::Network)).unwrap();
        next();
        assert_eq!(handle.state(), UpdateState::Available(old.clone()));
        assert_eq!(handle.available(), Some(old));
        assert!(rx.try_recv().is_err());
        respond
            .send(Ok(UpdateCheckOutcome::Available(new.clone())))
            .unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            UpdateState::Available(new.clone())
        );
        assert_eq!(handle.available(), Some(new));

        next();
        // 本轮成功后不再周期查询。
        handle
            .apply_settings(
                UpdateSettings {
                    automatic: false,
                    channel: Some(UpdateChannel::Release),
                    ..UpdateSettings::default()
                },
                false,
            )
            .unwrap();
        respond.send(Ok(UpdateCheckOutcome::UpToDate)).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            UpdateState::UpToDate { .. }
        ));
        assert!(handle.available().is_none());
        handle.stop().unwrap();
    }

    #[test]
    fn manual_click_promotes_blocked_periodic_check_without_another_request() {
        let temp = TempDir::new();
        let config = test_config(&temp);
        let mut settings = config.settings.clone();
        let (started, checks) = unbounded();
        let (resume, gate) = unbounded();
        let mut ops = FakeOps::new();
        let count = ops.check_calls.clone();
        ops.check_fn = Box::new(move |_, _, _, _, _| {
            started.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(UpdateCheckError::Network)
        });
        let handle = spawn_with_interval(config, ops, Duration::from_millis(20)).unwrap();
        let rx = attach_recorder(&handle);
        settings.automatic = true;
        handle.apply_settings(settings.clone(), false).unwrap();
        checks.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(handle.state(), UpdateState::Idle);
        handle.check_now(settings.channel_for("0.1.0")).unwrap();
        // 正在进行的请求尚未返回，设置页已经收到了手动检查状态。
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            UpdateState::Checking
        );
        settings.automatic = false;
        handle.apply_settings(settings, false).unwrap();
        resume.send(()).unwrap();
        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            UpdateState::Failed {
                stage: UpdateStage::Check,
                ..
            }
        ));
        handle.stop().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn promotion_uses_simulated_result_from_the_same_http_response() {
        struct GatedHttp {
            entered: Sender<()>,
            proceed: Receiver<()>,
        }

        impl HttpClient for GatedHttp {
            fn send(&self, _: &HttpRequest, _: Duration) -> Result<HttpResponse, QuotaError> {
                self.entered.send(()).unwrap();
                self.proceed.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(HttpResponse {
                    status: 200,
                    location: None,
                    body: br#"[{"tag_name":"v0.1.0","published_at":"2025-12-12T10:00:00Z"}]"#
                        .to_vec(),
                })
            }
        }

        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.os = "linux".into(); // 发行页模式不要求 Windows 安装包资产。
        let mut settings = config.settings.clone();
        let (entered, requests) = unbounded();
        let (respond, proceed) = unbounded();
        let http = GatedHttp { entered, proceed };
        let mut ops = FakeOps::new();
        let count = Arc::clone(&ops.check_calls);
        ops.periodic_check_fn = Some(Box::new(move |channel, version, os, arch| {
            check_periodic(&http, channel, version, os, arch)
        }));
        let handle = spawn_with_interval(config, ops, Duration::from_millis(20)).unwrap();
        let states = attach_recorder(&handle);
        settings.automatic = true;
        handle.apply_settings(settings.clone(), true).unwrap();
        requests.recv_timeout(Duration::from_secs(2)).unwrap();
        handle.check_now(settings.channel_for("0.1.0")).unwrap();
        assert_eq!(
            states.recv_timeout(Duration::from_secs(2)).unwrap(),
            UpdateState::Checking
        );
        settings.automatic = false;
        handle.apply_settings(settings, true).unwrap();
        respond.send(()).unwrap();
        assert!(matches!(
            states.recv_timeout(Duration::from_secs(2)).unwrap(),
            UpdateState::Available(available) if available.version == "0.1.0"
        ));
        assert!(requests.is_empty(), "提升为模拟手动检查不追加 HTTP 请求");
        handle.stop().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn update_click_starts_download_before_periodic_reply_and_keeps_clicked_version() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.settings.automatic = true;
        let mut settings = config.settings.clone();
        let (entered, checking) = unbounded();
        let (finish, gate) = unbounded();
        let (began, download) = unbounded();
        let (cancel, pause) = unbounded();
        let first = AtomicBool::new(true);
        let mut ops = FakeOps::new();
        ops.check_fn = Box::new(move |_, _, _, _, _| {
            if first.swap(false, Ordering::Relaxed) {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            } else {
                entered.send(()).unwrap();
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
                Ok(UpdateCheckOutcome::UpToDate)
            }
        });
        ops.download_fn = Box::new(move |version, _, _, _| {
            began.send(version.version.clone()).unwrap();
            pause.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(DownloadError::Cancelled)
        });
        let handle = spawn_with_interval(config, ops, Duration::from_millis(20)).unwrap();
        let rx = attach_recorder(&handle);
        handle.trigger_auto_check().unwrap();
        collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        checking.recv_timeout(Duration::from_secs(3)).unwrap();
        handle.start_update().unwrap();
        assert_eq!(
            download.recv_timeout(Duration::from_secs(2)).unwrap(),
            "0.2.0"
        );
        finish.send(()).unwrap();
        cancel.send(()).unwrap();
        collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        // 下一次周期探测开始，证明前一次迟到结果已经处理过，而非碰巧尚未到达。
        checking.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            handle.state(),
            UpdateState::Available(sample_available("0.2.0"))
        );
        assert_eq!(handle.available(), Some(sample_available("0.2.0")));
        settings.automatic = false;
        handle.apply_settings(settings, false).unwrap();
        finish.send(()).unwrap();
        handle.stop().unwrap();
    }

    #[test]
    fn disabling_simulation_invalidates_a_queued_install_with_or_without_manual_recheck() {
        for recheck in [false, true] {
            let temp = TempDir::new();
            let mut config = test_config(&temp);
            config.simulate_update = true;
            let settings = config.settings.clone();
            let (checked, check_modes) = unbounded();
            let (offered, offer) = unbounded();
            let (continue_worker, paused_worker) = unbounded();
            let downloads = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&downloads);
            let mut ops = FakeOps::new();
            ops.check_fn = Box::new(move |_, _, _, _, simulate| {
                checked.send(simulate).unwrap();
                if simulate {
                    Ok(UpdateCheckOutcome::Available(sample_available("0.1.0")))
                } else {
                    Ok(UpdateCheckOutcome::UpToDate)
                }
            });
            ops.download_fn = Box::new(move |_, _, _, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                Err(DownloadError::Cancelled)
            });
            let handle = spawn_with_ops(config, ops).unwrap();
            handle.on_change(Box::new(move |state| {
                if matches!(state, UpdateState::Available(_)) {
                    offered.send(()).unwrap();
                    paused_worker.recv_timeout(Duration::from_secs(3)).unwrap();
                }
            }));
            handle.trigger_auto_check().unwrap();
            offer.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(check_modes.recv_timeout(Duration::from_secs(2)).unwrap());

            // 界面已经看到模拟版本，但后台在等待：精确控制三个命令的消费顺序。
            handle.apply_settings(settings.clone(), false).unwrap();
            if recheck {
                handle.check_now(settings.channel_for("0.1.0")).unwrap();
            }
            handle.start_update().unwrap();
            continue_worker.send(()).unwrap();
            let control = handle.control();
            handle.stop().unwrap();

            assert_eq!(downloads.load(Ordering::SeqCst), 0);
            assert_eq!(control.available(), None);
            if recheck {
                assert!(matches!(control.state(), UpdateState::UpToDate { .. }));
                assert!(!check_modes.try_recv().unwrap());
            } else {
                assert_eq!(control.state(), UpdateState::Idle);
            }
            assert!(check_modes.is_empty());
        }
    }

    #[test]
    fn manual_completion_resets_period_without_catch_up() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.settings.automatic = true;
        let interval = Duration::from_millis(40);
        let (started, checks) = unbounded();
        let (respond, wait) = unbounded();
        let mut ops = FakeOps::new();
        ops.check_fn = Box::new(move |_, _, _, _, _| {
            started.send(Instant::now()).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(UpdateCheckOutcome::UpToDate)
        });
        let handle = spawn_with_interval(config, ops, interval).unwrap();
        // 排队手动检查，与启动检查在同一个工作线程先后执行。
        handle.trigger_auto_check().unwrap();
        handle
            .control
            .tx
            .send(Command::Check(CheckKind::Manual(UpdateChannel::Release)))
            .unwrap();
        checks.recv_timeout(Duration::from_secs(3)).unwrap();
        respond.send(()).unwrap();
        checks.recv_timeout(Duration::from_secs(3)).unwrap();
        thread::sleep(interval * 3);
        let release = Instant::now();
        respond.send(()).unwrap();
        let periodic = checks.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(periodic >= release + interval);
        handle
            .apply_settings(
                UpdateSettings {
                    automatic: false,
                    channel: Some(UpdateChannel::Release),
                    ..UpdateSettings::default()
                },
                false,
            )
            .unwrap();
        respond.send(()).unwrap();
        handle.stop().unwrap();
    }

    #[test]
    fn deadline_during_download_is_skipped_not_replayed_on_cancel() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.settings.automatic = true;
        let interval = Duration::from_millis(80);
        let (started, checks) = unbounded();
        let (entered, downloading) = unbounded();
        let (release, wait) = unbounded();
        let (proceed, gate) = unbounded();
        let first = AtomicBool::new(true);
        let mut ops = FakeOps::new();
        ops.check_fn = Box::new(move |_, _, _, _, _| {
            started.send(Instant::now()).unwrap();
            if first.swap(false, Ordering::Relaxed) {
                gate.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
        });
        ops.download_fn = Box::new(move |_, _, _, _| {
            entered.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
            Err(DownloadError::Cancelled)
        });
        let handle = spawn_with_interval(config, ops, interval).unwrap();
        handle.trigger_auto_check().unwrap();
        // 预排下载，消除测试线程与下一次短周期之间的调度竞态。
        handle
            .control
            .tx
            .send(Command::StartUpdate(
                UpdateCandidate {
                    update: sample_available("0.2.0"),
                    settings_generation: 0,
                },
                None,
            ))
            .unwrap();
        proceed.send(()).unwrap();
        checks.recv_timeout(Duration::from_secs(3)).unwrap();
        downloading.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            checks.recv_timeout(interval * 2),
            Err(RecvTimeoutError::Timeout)
        );
        let cancelled = Instant::now();
        release.send(()).unwrap();
        let next = checks.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(next > cancelled);
        handle.stop().unwrap();
    }

    #[test]
    fn missed_busy_deadlines_preserve_phase_even_after_sleep() {
        let t = Instant::now();
        let period = Duration::from_secs(300);
        let due = t + period;
        for (finish, next) in [(299, 300), (300, 600), (360, 600), (100_000, 100_200)] {
            assert_eq!(
                skip_busy_deadlines(due, t + Duration::from_secs(finish), period),
                t + Duration::from_secs(next)
            );
        }
    }

    #[test]
    fn channel_change_during_promoted_check_starts_new_channel_and_discards_old_result() {
        let temp = TempDir::new();
        let config = test_config(&temp);
        let mut settings = config.settings.clone();
        let (started, checks) = unbounded();
        let (respond_release, release_outcomes) = unbounded();
        let (respond_nightly, nightly_outcomes) = unbounded();
        let mut ops = FakeOps::new();
        let count = Arc::clone(&ops.check_calls);
        ops.check_fn = Box::new(move |channel, _, _, _, _| {
            started.send(channel).unwrap();
            match channel {
                UpdateChannel::Release => release_outcomes
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap(),
                UpdateChannel::Nightly => nightly_outcomes
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap(),
            }
        });
        let handle = spawn_with_interval(config, ops, Duration::from_millis(20)).unwrap();
        let rx = attach_recorder(&handle);
        settings.automatic = true;
        handle.apply_settings(settings.clone(), false).unwrap();
        let next = || checks.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(next(), UpdateChannel::Release);
        handle.check_now(UpdateChannel::Release).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            UpdateState::Checking
        );
        handle.check_now(UpdateChannel::Release).unwrap();

        // 与设置页相同：应用通道设置后立即请求新通道；不能等待旧请求。
        settings.channel = Some(UpdateChannel::Nightly);
        settings.automatic = false;
        handle.apply_settings(settings, false).unwrap();
        handle.check_now(UpdateChannel::Nightly).unwrap();
        assert_eq!(next(), UpdateChannel::Nightly);
        let mut available = sample_available("0.3.0");
        available.channel = UpdateChannel::Nightly;
        respond_nightly
            .send(Ok(UpdateCheckOutcome::Available(available.clone())))
            .unwrap();
        collect_until(&rx, |s| *s == UpdateState::Available(available.clone()));

        respond_release
            .send(Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))))
            .unwrap();
        // 第三个请求证明：旧通道响应已被处理，周期检查也不会因自动安装关闭而中断。
        assert_eq!(next(), UpdateChannel::Nightly);
        assert_eq!(handle.available(), Some(available.clone()));
        assert!(rx.is_empty());
        respond_nightly
            .send(Ok(UpdateCheckOutcome::Available(available)))
            .unwrap();
        handle.stop().unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn latest_window_geometry_is_on_disk_before_handoff() {
        let temp = TempDir::new();
        let path = temp.path().join("settings.toml");
        fs::write(&path, "[update]\nautomatic = true\n").unwrap();
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        let (installing_tx, installing_rx) = unbounded();
        let (installed_tx, installed_rx) = unbounded();
        ops.install_fn = Box::new(move |_, _, _| {
            installing_tx.send(()).unwrap();
            installed_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(42)
        });
        let initial = WindowSettings {
            x: Some(20),
            y: Some(40),
            width: Some(1200),
            height: Some(800),
            maximized: false,
        };
        let moved = WindowSettings {
            x: Some(-900),
            y: Some(100),
            ..initial.clone()
        };
        let snapped = WindowSettings {
            maximized: true,
            ..moved.clone()
        };
        let expected = snapped.clone();
        ops.handoff_fn = Box::new(move |_, _, _| {
            let (settings, issue) = crate::settings::Settings::load(&path).unwrap();
            assert!(issue.is_none());
            assert_eq!(settings.window, expected);
            assert!(settings.update.automatic);
            Ok(())
        });
        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let rx = attach_recorder(&handle);
        let (ready_tx, ready_rx) = unbounded();
        handle.on_handoff_ready(move || ready_tx.send(()).unwrap());
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&rx, |state| matches!(state, UpdateState::Available(_)));

        handle
            .control()
            .start_update_with_geometry(initial)
            .unwrap();
        installing_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        handle.control().update_window_geometry(moved).unwrap();
        handle.control().update_window_geometry(snapped).unwrap();
        installed_tx.send(()).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(handle.state(), UpdateState::Installing { .. }));
        handle.stop().unwrap();
    }

    #[test]
    fn handoff_captures_final_geometry_after_dragging_is_locked() {
        let temp = TempDir::new();
        let path = temp.path().join("settings.toml");
        let expected = WindowSettings {
            x: Some(-800),
            y: Some(50),
            width: Some(1200),
            height: Some(800),
            ..WindowSettings::default()
        };
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        let final_geometry = expected.clone();
        ops.handoff_fn = Box::new(move |_, _, _| {
            let (settings, issue) = crate::settings::Settings::load(&path).unwrap();
            assert!(issue.is_none());
            assert_eq!(settings.window, final_geometry);
            Ok(())
        });
        let (entered_tx, entered_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        ops.install_fn = Box::new(move |_, _, _| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(42)
        });
        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let states = attach_recorder(&handle);
        let control = handle.control();
        let captured = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&captured);
        control.set_handoff_geometry_source(move || {
            count.fetch_add(1, Ordering::SeqCst);
            Ok(expected.clone())
        });
        let (ready_tx, ready_rx) = unbounded();
        handle.on_handoff_ready(move || ready_tx.send(()).unwrap());
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |state| matches!(state, UpdateState::Available(_)));
        assert!(control.allows_window_drag());
        control
            .start_update_with_geometry(WindowSettings::default())
            .unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!control.allows_window_drag());
        // 即使旧几何消息迟到，冻结后的最终界面快照仍优先。
        control
            .update_window_geometry(WindowSettings::default())
            .unwrap();
        release_tx.send(()).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(captured.load(Ordering::SeqCst), 1);
        assert!(!control.allows_window_drag());
        handle.stop().unwrap();
    }

    #[test]
    fn full_download_stays_installing_while_replacement_is_pending() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        let (entered_tx, entered_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        ops.install_fn = Box::new(move |_, _, _| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(42)
        });
        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let states = attach_recorder(&handle);
        let (ready_tx, ready_rx) = unbounded();
        handle.on_handoff_ready(move || ready_tx.send(()).unwrap());
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |state| matches!(state, UpdateState::Available(_)));
        handle.start_update().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(handle.state(), UpdateState::Installing { .. }));
        release_tx.send(()).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(handle.state(), UpdateState::Installing { .. }));
        handle.stop().unwrap();
    }

    #[test]
    fn old_process_waits_in_installing_and_repeated_update_is_ignored() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        let (entered_tx, entered_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        ops.handoff_fn = Box::new(move |_, _, _| {
            entered_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            Ok(())
        });
        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let states = attach_recorder(&handle);
        let (ready_tx, ready_rx) = unbounded();
        handle.on_handoff_ready(move || ready_tx.send(()).unwrap());

        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |state| matches!(state, UpdateState::Available(_)));
        handle.start_update().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(handle.state(), UpdateState::Installing { .. }));
        assert!(matches!(
            ready_rx.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        ));
        assert!(matches!(
            handle.start_update(),
            Err(UpdateServiceError::Busy)
        ));

        release_tx.send(()).unwrap();
        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        handle.stop().unwrap();
        assert!(entered_rx.is_empty());
        assert!(
            !states
                .try_iter()
                .any(|s| matches!(s, UpdateState::Restarting { .. }))
        );
    }

    #[test]
    fn repeated_update_request_does_not_retry_after_failure() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        let (entered_tx, entered_rx) = unbounded();
        let (release_tx, release_rx) = unbounded();
        ops.download_fn = Box::new(move |_, _, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            Err(DownloadError::ChecksumMismatch)
        });
        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let states = attach_recorder(&handle);
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Available(_)));
        handle.start_update().unwrap();
        assert!(matches!(
            handle.start_update(),
            Err(UpdateServiceError::Busy)
        ));
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        release_tx.send(()).unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Failed { .. }));
        while handle.control.shared.update_queued.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(matches!(handle.state(), UpdateState::Failed { .. }));
        handle.start_update().unwrap();
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        release_tx.send(()).unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Failed { .. }));
        handle.stop().unwrap();
    }

    #[test]
    fn failed_geometry_save_rolls_back_without_starting_handoff() {
        let temp = TempDir::new();
        fs::write(temp.path().join("settings.toml"), "invalid [toml").unwrap();
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        ops.handoff_fn = Box::new(|_, _, _| panic!("设置写盘失败后不能启动交接"));
        let rollback_calls = Arc::clone(&ops.rollback_calls);
        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let rx = attach_recorder(&handle);
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&rx, |state| matches!(state, UpdateState::Available(_)));

        handle.start_update().unwrap();
        let states = collect_until(&rx, |state| matches!(state, UpdateState::Failed { .. }));
        assert!(matches!(
            states.last(),
            Some(UpdateState::Failed { stage: UpdateStage::Handoff, message })
                if message.contains("保存更新窗口几何失败")
        ));
        assert_eq!(rollback_calls.load(Ordering::SeqCst), 1);
        handle.stop().unwrap();
    }

    #[test]
    fn failed_final_geometry_capture_rolls_back_before_launch() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        ops.handoff_fn = Box::new(|_, _, _| panic!("未取得最终几何不能启动交接"));
        let rollback_calls = Arc::clone(&ops.rollback_calls);
        let config = test_config(&temp);
        let package = config.temp_dir.join("staging").join("extracted");
        let expected = package.clone();
        ops.rollback_fn = Box::new(move |_| {
            assert!(expected.exists(), "未完成逆向移动不能清理解压目录");
            Ok(())
        });
        let handle = spawn_with_ops(config, ops).unwrap();
        let rx = attach_recorder(&handle);
        let control = handle.control();
        control.set_handoff_geometry_source(|| Err("synthetic geometry timeout".into()));
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&rx, |state| matches!(state, UpdateState::Available(_)));

        handle.start_update().unwrap();
        let states = collect_until(&rx, |state| matches!(state, UpdateState::Failed { .. }));
        assert!(matches!(
            states.last(),
            Some(UpdateState::Failed { stage: UpdateStage::Handoff, message })
                if message.contains("synthetic geometry timeout")
        ));
        assert_eq!(rollback_calls.load(Ordering::SeqCst), 1);
        assert!(!package.exists());
        assert!(control.allows_window_drag());
        handle.stop().unwrap();
    }

    #[test]
    fn full_foreground_update_sequence_until_new_process_ready() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        let expected_available = sample_available("0.2.0");
        let avail_clone = expected_available.clone();
        ops.check_fn =
            Box::new(move |_, _, _, _, _| Ok(UpdateCheckOutcome::Available(avail_clone.clone())));

        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let rx = attach_recorder(&handle);

        handle.check_now(UpdateChannel::Release).unwrap();
        let check_states = collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert_eq!(
            check_states,
            vec![
                UpdateState::Checking,
                UpdateState::Available(expected_available),
            ]
        );

        let (ready_tx, ready_rx) = unbounded();
        handle.on_handoff_ready(move || ready_tx.send(()).unwrap());
        handle.start_update().unwrap();
        ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        let update_states: Vec<_> = rx.try_iter().collect();
        assert_eq!(
            update_states,
            vec![
                UpdateState::Downloading {
                    version: "0.2.0".into(),
                    progress: Progress {
                        downloaded: 0,
                        total: 1000,
                    },
                },
                UpdateState::Downloading {
                    version: "0.2.0".into(),
                    progress: Progress {
                        downloaded: 500,
                        total: 1000,
                    },
                },
                UpdateState::Downloading {
                    version: "0.2.0".into(),
                    progress: Progress {
                        downloaded: 1000,
                        total: 1000,
                    },
                },
                UpdateState::Installing {
                    version: "0.2.0".into(),
                },
            ]
        );

        // 旧进程等待退出时仍忙，不允许手动或自动检查。
        handle
            .apply_settings(
                UpdateSettings {
                    automatic: true,
                    channel: Some(UpdateChannel::Release),
                    ..UpdateSettings::default()
                },
                false,
            )
            .unwrap();
        handle.trigger_auto_check().unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());

        handle.stop().unwrap();
    }

    #[test]
    fn failures_at_each_stage_report_failed_and_rollback_on_handoff_error() {
        // 1. 手动检查失败 -> Failed(Check)
        {
            let temp = TempDir::new();
            let mut ops = FakeOps::new();
            ops.check_fn = Box::new(|_, _, _, _, _| Err(UpdateCheckError::Status(503)));
            let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
            let rx = attach_recorder(&handle);

            handle.check_now(UpdateChannel::Release).unwrap();
            let states = collect_until(&rx, |s| matches!(s, UpdateState::Failed { .. }));
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Check,
                    message
                }) if message.contains("503")
            ));
            handle.stop().unwrap();
        }

        // 2. 下载失败 -> Failed(Download)，且保留 available 供标题栏 New 标签
        {
            let temp = TempDir::new();
            let mut ops = FakeOps::new();
            ops.check_fn = Box::new(|_, _, _, _, _| {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            });
            ops.download_fn = Box::new(|_, _, progress, _| {
                progress(Progress {
                    downloaded: 1000,
                    total: 1000,
                });
                Err(DownloadError::ChecksumMismatch)
            });
            let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
            let rx = attach_recorder(&handle);

            handle.check_now(UpdateChannel::Release).unwrap();
            collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
            handle.start_update().unwrap();
            let states = collect_until(&rx, |s| matches!(s, UpdateState::Failed { .. }));
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Download,
                    message
                }) if message == "更新包校验失败"
            ));
            assert!(
                states
                    .iter()
                    .any(|s| matches!(s, UpdateState::Installing { .. }))
            );
            assert!(
                !states
                    .iter()
                    .any(|s| matches!(s, UpdateState::Restarting { .. }))
            );
            assert!(handle.available().is_some());
            handle.stop().unwrap();
        }

        // 3. 安装失败 -> Failed(Install)
        {
            let temp = TempDir::new();
            let mut ops = FakeOps::new();
            ops.check_fn = Box::new(|_, _, _, _, _| {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            });
            ops.install_fn = Box::new(|_, _, _| {
                Err(StepFailure {
                    message: "无法替换文件".into(),
                    rollback: RollbackStatus::RolledBack,
                })
            });
            let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
            let rx = attach_recorder(&handle);

            handle.check_now(UpdateChannel::Release).unwrap();
            collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
            handle.start_update().unwrap();
            let states = collect_until(&rx, |s| matches!(s, UpdateState::Failed { .. }));
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Install,
                    message
                }) if message == "无法替换文件"
            ));
            handle.stop().unwrap();
        }

        // 4. 交接失败（未回滚）-> 调用 rollback 并转 Failed(Handoff)
        {
            let temp = TempDir::new();
            let mut ops = FakeOps::new();
            let rollback_calls = Arc::clone(&ops.rollback_calls);
            ops.check_fn = Box::new(|_, _, _, _, _| {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            });
            ops.handoff_fn = Box::new(|_, _, _| {
                Err(StepFailure {
                    message: "写入交接文件失败".into(),
                    rollback: RollbackStatus::NotMoved,
                })
            });
            let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
            let rx = attach_recorder(&handle);
            let (ready_tx, ready_rx) = unbounded();
            handle.on_handoff_ready(move || ready_tx.send(()).unwrap());

            handle.check_now(UpdateChannel::Release).unwrap();
            collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
            handle.start_update().unwrap();
            let states = collect_until(&rx, |s| matches!(s, UpdateState::Failed { .. }));
            assert!(matches!(
                ready_rx.try_recv(),
                Err(crossbeam_channel::TryRecvError::Empty)
            ));
            assert!(
                states
                    .iter()
                    .any(|state| matches!(state, UpdateState::Installing { .. }))
            );
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Handoff,
                    message
                }) if message == "写入交接文件失败"
            ));
            assert!(
                !states
                    .iter()
                    .any(|state| matches!(state, UpdateState::Restarting { .. }))
            );
            assert_eq!(rollback_calls.load(Ordering::SeqCst), 1);
            handle.stop().unwrap();
        }
    }

    #[test]
    fn cancel_during_download_restores_available_without_error_and_blocks_auto_check() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        let check_calls = Arc::clone(&ops.check_calls);
        let (entered_tx, entered_rx): (Sender<()>, Receiver<()>) = unbounded();

        ops.check_fn =
            Box::new(|_, _, _, _, _| Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))));
        ops.download_fn = Box::new(move |_, _, progress, cancel| {
            progress(Progress {
                downloaded: 200,
                total: 1000,
            });
            let _ = entered_tx.send(());
            while !cancel.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(5));
            }
            Err(DownloadError::Cancelled)
        });

        let mut cfg = test_config(&temp);
        cfg.settings.automatic = true;
        let handle = spawn_with_ops(cfg, ops).unwrap();
        let rx = attach_recorder(&handle);

        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert_eq!(check_calls.load(Ordering::SeqCst), 1);

        handle.start_update().unwrap();
        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("等待进入下载阶段超时");

        // 下载期间调用自动检查应被忽略。
        handle.trigger_auto_check().unwrap();
        handle.cancel();

        let states = collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert!(matches!(states.last(), Some(UpdateState::Available(_))));
        assert_eq!(check_calls.load(Ordering::SeqCst), 1);

        handle.stop().unwrap();
    }

    #[test]
    fn linux_mode_rejects_start_update_and_preserves_release_url() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        let mut avail = sample_available("0.2.0");
        avail.asset = None;
        let avail_clone = avail.clone();
        ops.check_fn =
            Box::new(move |_, _, _, _, _| Ok(UpdateCheckOutcome::Available(avail_clone.clone())));

        let mut cfg = test_config(&temp);
        cfg.os = "linux".into();
        cfg.allow_self_update = false;

        let handle = spawn_with_ops(cfg, ops).unwrap();
        let rx = attach_recorder(&handle);

        handle.check_now(UpdateChannel::Release).unwrap();
        let states = collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert_eq!(states.last(), Some(&UpdateState::Available(avail)));

        let err = handle.start_update().unwrap_err();
        assert!(matches!(err, UpdateServiceError::UnsupportedPlatform));

        handle.stop().unwrap();
    }

    #[test]
    fn up_to_date_and_no_release_record_timestamp() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        let outcomes = Arc::new(Mutex::new(VecDeque::from([
            Ok(UpdateCheckOutcome::UpToDate),
            Ok(UpdateCheckOutcome::NoRelease),
        ])));
        let outcomes_clone = Arc::clone(&outcomes);
        ops.check_fn =
            Box::new(move |_, _, _, _, _| outcomes_clone.lock().unwrap().pop_front().unwrap());

        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let rx = attach_recorder(&handle);

        handle.check_now(UpdateChannel::Release).unwrap();
        let states = collect_until(&rx, |s| matches!(s, UpdateState::UpToDate { .. }));
        assert_eq!(
            states.last(),
            Some(&UpdateState::UpToDate {
                checked_at: fixed_time(),
                no_release: false,
            })
        );

        handle.check_now(UpdateChannel::Release).unwrap();
        let states = collect_until(&rx, |s| matches!(s, UpdateState::UpToDate { .. }));
        assert_eq!(
            states.last(),
            Some(&UpdateState::UpToDate {
                checked_at: fixed_time(),
                no_release: true,
            })
        );

        handle.stop().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn parses_update_handoff_argument() {
        assert_eq!(
            parse_handoff_arg([
                "pikatok.exe",
                "--update-handoff",
                r"C:\Temp\backup\handoff.json"
            ]),
            Some(PathBuf::from(r"C:\Temp\backup\handoff.json"))
        );
        assert_eq!(parse_handoff_arg(["pikatok.exe", "--other"]), None);
        assert_eq!(parse_handoff_arg(["pikatok.exe", "--update-handoff"]), None);
    }

    #[test]
    fn resolve_current_version_validates_build_version() {
        assert_eq!(
            resolve_current_version(Some("0.2.0+abcdef12"), "0.1.0"),
            "0.2.0+abcdef12"
        );
        assert_eq!(
            resolve_current_version(Some("  1.23.456+01234567\n"), "0.1.0"),
            "1.23.456+01234567"
        );
        for invalid in [
            None,
            Some(""),
            Some("0.2.0"),
            Some("v0.2.0+abcdef12"),
            Some("0.2.0+ABCDEF12"),
            Some("0.2.0+abcdef1"),
            Some("0.2.0+abcdef123"),
            Some("0.2.0+abcdef1g"),
            Some("0.2+abcdef12"),
            Some("0.2.0.1+abcdef12"),
            Some("+1.2.3+abcdef12"),
        ] {
            assert_eq!(
                resolve_current_version(invalid, "0.1.0"),
                "0.1.0",
                "case: {invalid:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn real_service_handoff_failures_restore_installation_files() {
        use crate::{resources::BUILTIN_DIR, update_check::apply};

        // 依次覆盖真正的目录替换后的启动失败与命名事件就绪超时；
        // 只注入下载文件和启动结果，不启动程序，不接触实际安装目录。
        for timeout in [false, true] {
            let temp = TempDir::new();
            let mut config = test_config(&temp);
            config.temp_dir = update_root_dir(&config.install_dir);
            let builtin = config.install_dir.join(BUILTIN_DIR);
            fs::create_dir_all(&builtin).unwrap();
            fs::write(config.install_dir.join(apply::EXE_NAME), b"old-exe").unwrap();
            fs::write(builtin.join("prices.json"), b"old-prices").unwrap();
            fs::write(builtin.join("old-only"), b"old-resource").unwrap();
            fs::write(config.install_dir.join("unrelated"), b"unchanged").unwrap();

            let package = config.temp_dir.join("staging").join("extract-1-0");
            let mut ops = FakeOps::new();
            ops.check_fn = Box::new(|_, _, _, _, _| {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            });
            ops.download_fn = Box::new(|_, staging_dir, progress, _| {
                let dir = staging_dir.join("extract-1-0");
                fs::create_dir_all(dir.join(BUILTIN_DIR)).unwrap();
                fs::write(dir.join(apply::EXE_NAME), b"new-exe").unwrap();
                fs::write(dir.join(BUILTIN_DIR).join("prices.json"), b"new-prices").unwrap();
                fs::write(dir.join(BUILTIN_DIR).join("new-only"), b"new-resource").unwrap();
                progress(Progress {
                    downloaded: 1000,
                    total: 1000,
                });
                Ok(dir)
            });
            let receipt = Arc::new(Mutex::new(None));
            let installed = Arc::clone(&receipt);
            ops.install_fn = Box::new(move |package, install, backup| {
                *installed.lock().unwrap() =
                    Some(SystemUpdateOps.install(package, install, backup)?);
                Ok(42)
            });
            let replaced = Arc::clone(&receipt);
            let extracted = package.clone();
            ops.handoff_fn = Box::new(move |_, old, new| {
                assert!(extracted.exists(), "收到就绪信号前必须保留解压目录");
                let installed = replaced.lock().unwrap();
                let receipt = installed.as_ref().unwrap();
                apply::handoff_and_launch_with(receipt, old, new, Duration::ZERO, |new_exe, _| {
                    assert_eq!(fs::read(new_exe).unwrap(), b"new-exe");
                    assert_eq!(
                        fs::read(
                            new_exe
                                .parent()
                                .unwrap()
                                .join(BUILTIN_DIR)
                                .join("prices.json")
                        )
                        .unwrap(),
                        b"new-prices"
                    );
                    if timeout {
                        Ok(None)
                    } else {
                        Err(io::Error::other("synthetic launch failure"))
                    }
                })
                .map(|_| ())
                .map_err(|error| StepFailure {
                    rollback: map_rollback_status(error.rollback_status()),
                    message: error.to_string(),
                })
            });
            let rollback_calls = Arc::clone(&ops.rollback_calls);
            ops.rollback_fn = Box::new(move |_| {
                SystemUpdateOps.rollback(receipt.lock().unwrap().as_ref().unwrap())
            });
            let install_dir = config.install_dir.clone();
            let update_root = config.temp_dir.clone();
            let handle = spawn_with_ops(config, ops).unwrap();
            let states = attach_recorder(&handle);
            let (ready_tx, ready_rx) = unbounded();
            handle.on_handoff_ready(move || ready_tx.send(()).unwrap());
            handle.check_now(UpdateChannel::Release).unwrap();
            collect_until(&states, |state| matches!(state, UpdateState::Available(_)));
            handle.start_update().unwrap();
            let states =
                collect_until(&states, |state| matches!(state, UpdateState::Failed { .. }));
            let expected_error = if timeout {
                "等待新进程就绪超时"
            } else {
                "synthetic launch failure"
            };
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed { stage: UpdateStage::Handoff, message })
                    if message.contains(expected_error) && !message.contains("回滚失败")
            ));
            assert!(handle.control().allows_window_drag());
            assert_eq!(
                rollback_calls.load(Ordering::SeqCst),
                0,
                "apply 层已完成回滚"
            );
            assert!(ready_rx.is_empty());
            assert_eq!(
                fs::read(install_dir.join(apply::EXE_NAME)).unwrap(),
                b"old-exe"
            );
            assert_eq!(
                fs::read(builtin.join("prices.json")).unwrap(),
                b"old-prices"
            );
            assert_eq!(fs::read(builtin.join("old-only")).unwrap(), b"old-resource");
            assert!(!builtin.join("new-only").exists());
            assert_eq!(
                fs::read(install_dir.join("unrelated")).unwrap(),
                b"unchanged"
            );
            assert!(!package.exists(), "全部回滚完成后才清理解压目录");
            assert!(
                fs::read_dir(update_root).unwrap().all(|entry| {
                    !entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("backup-")
                }),
                "成功回滚后清理备份"
            );
            handle.stop().unwrap();
        }
    }

    #[test]
    fn rollback_failure_preserves_backup_and_package_dir() {
        // 1. 安装阶段回滚失败：保留 backup_dir 与 package_dir 且错误消息附路径。
        {
            let temp = TempDir::new();
            let mut ops = FakeOps::new();
            let captured_package = Arc::new(Mutex::new(PathBuf::new()));
            let captured_backup = Arc::new(Mutex::new(PathBuf::new()));
            let pkg_clone = Arc::clone(&captured_package);
            let bak_clone = Arc::clone(&captured_backup);
            ops.check_fn = Box::new(|_, _, _, _, _| {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            });
            ops.install_fn = Box::new(move |package_dir, _, backup_dir| {
                *pkg_clone.lock().unwrap() = package_dir.to_path_buf();
                *bak_clone.lock().unwrap() = backup_dir.to_path_buf();
                fs::write(backup_dir.join("pikatok.exe"), b"old").unwrap();
                Err(StepFailure {
                    message: "替换失败；回滚失败：被占用".into(),
                    rollback: RollbackStatus::RollbackFailed,
                })
            });

            let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
            let rx = attach_recorder(&handle);
            handle.check_now(UpdateChannel::Release).unwrap();
            collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
            handle.start_update().unwrap();
            let states = collect_until(&rx, |s| matches!(s, UpdateState::Failed { .. }));

            let pkg_dir = captured_package.lock().unwrap().clone();
            let bak_dir = captured_backup.lock().unwrap().clone();
            assert!(pkg_dir.exists(), "逆向移动未完成时必须保留暂存目录");
            assert!(bak_dir.exists(), "回滚失败时应保留备份目录");
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Install,
                    message
                }) if message.contains(&bak_dir.display().to_string())
                    && message.contains(&pkg_dir.display().to_string())
            ));
            handle.stop().unwrap();
        }

        // 2. 交接阶段调用 ops.rollback 失败：保留 backup_dir 与 package_dir 且错误消息附路径。
        {
            let temp = TempDir::new();
            let mut ops = FakeOps::new();
            let captured_package = Arc::new(Mutex::new(PathBuf::new()));
            let captured_backup = Arc::new(Mutex::new(PathBuf::new()));
            let pkg_clone = Arc::clone(&captured_package);
            let bak_clone = Arc::clone(&captured_backup);
            ops.check_fn = Box::new(|_, _, _, _, _| {
                Ok(UpdateCheckOutcome::Available(sample_available("0.2.0")))
            });
            ops.install_fn = Box::new(move |package_dir, _, backup_dir| {
                *pkg_clone.lock().unwrap() = package_dir.to_path_buf();
                *bak_clone.lock().unwrap() = backup_dir.to_path_buf();
                fs::write(backup_dir.join("pikatok.exe"), b"old").unwrap();
                Ok(7)
            });
            ops.handoff_fn = Box::new(|_, _, _| {
                Err(StepFailure {
                    message: "写入交接文件失败".into(),
                    rollback: RollbackStatus::NotMoved,
                })
            });
            ops.rollback_fn = Box::new(|_| Err("移回失败".into()));

            let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
            let rx = attach_recorder(&handle);
            handle.check_now(UpdateChannel::Release).unwrap();
            collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
            handle.start_update().unwrap();
            let states = collect_until(&rx, |s| matches!(s, UpdateState::Failed { .. }));

            let pkg_dir = captured_package.lock().unwrap().clone();
            let bak_dir = captured_backup.lock().unwrap().clone();
            assert!(pkg_dir.exists(), "逆向移动未完成时必须保留暂存目录");
            assert!(bak_dir.exists(), "回滚失败时应保留备份目录");
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Handoff,
                    message
                }) if message.contains("移回失败")
                    && message.contains(&bak_dir.display().to_string())
                    && message.contains(&pkg_dir.display().to_string())
            ));
            handle.stop().unwrap();
        }
    }

    #[test]
    fn disabling_simulation_clears_available_unless_updating() {
        let temp = TempDir::new();
        let available = sample_available("0.2.0");
        let disable_simulation = |state| {
            let mut config = test_config(&temp);
            config.simulate_update = true;
            let settings = config.settings.clone();
            let handle = spawn_with_ops(config, FakeOps::new()).unwrap();
            let control = handle.control();
            control.shared.set_available(Some(available.clone()));
            control.shared.set_state(state);

            handle.apply_settings(settings, false).unwrap();
            handle.stop().unwrap();
            control.available()
        };

        assert_eq!(
            disable_simulation(UpdateState::Available(available.clone())),
            None
        );
        assert_eq!(
            disable_simulation(UpdateState::Restarting {
                version: available.version.clone(),
            }),
            Some(available.clone())
        );
    }

    #[test]
    fn channel_change_clears_available_and_start_update_rejects_mismatch() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        ops.check_fn = Box::new(|channel, _, _, _, _| {
            let mut avail = sample_available("0.2.0");
            avail.channel = channel;
            Ok(UpdateCheckOutcome::Available(avail))
        });

        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let rx = attach_recorder(&handle);

        // 在 Release 通道检查到新版本。
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert!(handle.available().is_some());

        // 切换通道到 Nightly 后，清空上一通道的 available 并同步状态为 Idle。
        handle
            .apply_settings(
                UpdateSettings {
                    automatic: false,
                    channel: Some(UpdateChannel::Nightly),
                    ..UpdateSettings::default()
                },
                false,
            )
            .unwrap();
        collect_until(&rx, |s| matches!(s, UpdateState::Idle));
        assert!(handle.available().is_none());
        assert!(matches!(
            handle.start_update(),
            Err(UpdateServiceError::NoUpdateAvailable)
        ));

        // 当前设置为 Nightly，但手动检查返回 Release 通道版本时，start_update 拒绝。
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert!(matches!(
            handle.start_update(),
            Err(UpdateServiceError::ChannelMismatch)
        ));

        handle.stop().unwrap();
    }

    fn read_today_log(data_dir: &Path) -> String {
        let path = data_dir
            .join("logs")
            .join(format!("{}.log", jiff::Zoned::now().date()));
        fs::read_to_string(path).unwrap_or_default()
    }

    #[test]
    fn auto_failure_is_recorded_retained_cleared_and_not_set_on_abandonment() {
        let temp = TempDir::new();
        let mut config = test_config(&temp);
        config.settings.automatic = true;
        let v1 = sample_available("0.2.0");
        let v2 = sample_available("0.3.0");
        let (respond, outcomes) = unbounded();
        let (downloaded, downloads) = unbounded();
        let gate_phase = Arc::new(AtomicUsize::new(0));
        let gate_phase_clone = Arc::clone(&gate_phase);
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(move |_, _, _, _, _| outcomes.recv_timeout(Duration::from_secs(3)).unwrap());
        ops.download_fn = Box::new(move |_, staging, _, _| {
            let dir = staging.join("pkg");
            fs::create_dir_all(&dir).unwrap();
            downloaded.send(()).unwrap();
            Ok(dir)
        });
        ops.install_fn = Box::new(|_, _, _| {
            Err(StepFailure {
                message: "写入安装目录失败".into(),
                rollback: RollbackStatus::RolledBack,
            })
        });

        let handle = spawn_with_ops(config, ops).unwrap();
        let states = attach_recorder(&handle);
        let control = handle.control();
        let observed_failures = Arc::new(Mutex::new(Vec::new()));
        let observed_clone = Arc::clone(&observed_failures);
        let control_for_listener = control.clone();
        control.on_change(Box::new(move |_| {
            observed_clone
                .lock()
                .unwrap()
                .push(control_for_listener.auto_failure());
        }));
        control.set_auto_gate(move |_| {
            let step = gate_phase_clone.fetch_add(1, Ordering::SeqCst);
            if step == 1 {
                // 第一次下载完成后的二次校验被前台打断 -> 放弃，不算失败。
                AutoUpdateGateOutcome::Blocked(AutoUpdateBlock::Foreground)
            } else {
                AutoUpdateGateOutcome::Ready(AutoUpdateSnapshot {
                    presentation: RestartPresentation::Hidden,
                    geometry: WindowSettings::default(),
                    idle_for: Duration::from_secs(120),
                    blocked: None,
                })
            }
        });

        // 1. 检查发现 v1
        respond
            .send(Ok(UpdateCheckOutcome::Available(v1.clone())))
            .unwrap();
        handle.trigger_auto_check().unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Available(_)));
        assert_eq!(control.auto_failure(), None);

        // 2. 自动安装放弃：不算失败，不写入 auto_failure
        control.try_automatic();
        downloads.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            states.recv_timeout(Duration::from_secs(3)).unwrap(),
            UpdateState::Available(v1.clone())
        );
        assert_eq!(control.auto_failure(), None);

        // 3. 自动安装失败：回到 Available，先写 auto_failure 再通知
        observed_failures.lock().unwrap().clear();
        control.try_automatic();
        downloads.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            states.recv_timeout(Duration::from_secs(3)).unwrap(),
            UpdateState::Available(v1.clone())
        );
        let expected = Some(AutoUpdateFailure {
            version: "0.2.0".into(),
            message: "写入安装目录失败".into(),
        });
        assert_eq!(control.auto_failure(), expected);
        assert_eq!(observed_failures.lock().unwrap().last(), Some(&expected));

        // 4. 再次检查仍返回同一版本 -> 保留失败记录
        respond
            .send(Ok(UpdateCheckOutcome::Available(v1.clone())))
            .unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Available(_)));
        assert_eq!(control.auto_failure(), expected);

        // 5. 发现其他版本 -> 清除失败记录
        respond
            .send(Ok(UpdateCheckOutcome::Available(v2.clone())))
            .unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(
            &states,
            |s| matches!(s, UpdateState::Available(a) if a.version == "0.3.0"),
        );
        assert_eq!(control.auto_failure(), None);

        // 6. 再次触发 v2 自动更新失败，再验证 UpToDate 清除
        control.try_automatic();
        downloads.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            states.recv_timeout(Duration::from_secs(3)).unwrap(),
            UpdateState::Available(v2.clone())
        );
        assert!(control.auto_failure().is_some());
        respond.send(Ok(UpdateCheckOutcome::UpToDate)).unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |s| {
            matches!(
                s,
                UpdateState::UpToDate {
                    no_release: false,
                    ..
                }
            )
        });
        assert_eq!(control.auto_failure(), None);

        // 7. 发现新版本 v3 -> 自动失败 -> NoRelease 清除
        let v3 = sample_available("0.4.0");
        respond
            .send(Ok(UpdateCheckOutcome::Available(v3.clone())))
            .unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(
            &states,
            |s| matches!(s, UpdateState::Available(a) if a.version == "0.4.0"),
        );
        control.try_automatic();
        downloads.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            states.recv_timeout(Duration::from_secs(3)).unwrap(),
            UpdateState::Available(v3.clone())
        );
        assert!(control.auto_failure().is_some());
        respond.send(Ok(UpdateCheckOutcome::NoRelease)).unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |s| {
            matches!(
                s,
                UpdateState::UpToDate {
                    no_release: true,
                    ..
                }
            )
        });
        assert_eq!(control.auto_failure(), None);

        // 8. 发现新版本 v4 -> 自动失败 -> 手动更新开始即清除
        let v4 = sample_available("0.5.0");
        respond
            .send(Ok(UpdateCheckOutcome::Available(v4.clone())))
            .unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(
            &states,
            |s| matches!(s, UpdateState::Available(a) if a.version == "0.5.0"),
        );
        control.try_automatic();
        downloads.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            states.recv_timeout(Duration::from_secs(3)).unwrap(),
            UpdateState::Available(v4)
        );
        assert!(control.auto_failure().is_some());
        handle.start_update().unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Failed { .. }));
        assert_eq!(control.auto_failure(), None);

        handle.stop().unwrap();
    }

    #[test]
    fn update_log_deduplicates_block_reasons_and_records_lifecycle() {
        let temp = TempDir::new();
        let logger = Arc::new(Logger::init(temp.path()).unwrap());
        let mut config = test_config(&temp);
        config.settings.automatic = true;
        config.logger = Some(Arc::clone(&logger));
        let v1 = sample_available("0.2.0");
        let (respond, outcomes) = unbounded();
        let (gate_called, gate_calls) = unbounded();
        let gate_state = Arc::new(Mutex::new(AutoUpdateGateOutcome::Blocked(
            AutoUpdateBlock::Foreground,
        )));
        let gate_state_clone = Arc::clone(&gate_state);
        let mut ops = FakeOps::new();
        ops.check_fn =
            Box::new(move |_, _, _, _, _| outcomes.recv_timeout(Duration::from_secs(3)).unwrap());
        ops.install_fn = Box::new(|_, _, _| {
            Err(StepFailure {
                message: "模拟替换失败\n第二行详情".into(),
                rollback: RollbackStatus::RolledBack,
            })
        });

        let handle = spawn_with_ops(config, ops).unwrap();
        let states = attach_recorder(&handle);
        let control = handle.control();
        control.set_auto_gate(move |_| {
            let outcome = gate_state_clone.lock().unwrap().clone();
            gate_called.send(()).unwrap();
            outcome
        });

        respond
            .send(Ok(UpdateCheckOutcome::Available(v1.clone())))
            .unwrap();
        handle.trigger_auto_check().unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Available(_)));

        // 门闩在工作线程中调用，改门闩状态或触发下一次检查前先接收此前的每次调用。
        // 相同原因连续触发多次只记一条。
        for _ in 0..3 {
            control.tx.send(Command::TryAutomatic).unwrap();
        }
        for _ in 0..3 {
            gate_calls.recv_timeout(Duration::from_secs(3)).unwrap();
        }
        // 切换原因后记一条新原因。
        *gate_state.lock().unwrap() = AutoUpdateGateOutcome::Ready(AutoUpdateSnapshot {
            presentation: RestartPresentation::Hidden,
            geometry: WindowSettings::default(),
            idle_for: Duration::from_secs(120),
            blocked: Some(AutoUpdateBlock::AccountForm),
        });
        control.tx.send(Command::TryAutomatic).unwrap();
        control.tx.send(Command::TryAutomatic).unwrap();
        for _ in 0..2 {
            gate_calls.recv_timeout(Duration::from_secs(3)).unwrap();
        }

        // 变为最新后重置“上次原因”，再次发现新版本时同一原因可再次记录。
        respond.send(Ok(UpdateCheckOutcome::UpToDate)).unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::UpToDate { .. }));
        respond
            .send(Ok(UpdateCheckOutcome::Available(v1.clone())))
            .unwrap();
        handle.check_now(UpdateChannel::Release).unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Available(_)));
        control.tx.send(Command::TryAutomatic).unwrap();
        gate_calls.recv_timeout(Duration::from_secs(3)).unwrap();

        // 放行并触发安装失败，核对开始、下载完成、开始安装、失败阶段与已恢复旧版本。
        *gate_state.lock().unwrap() = AutoUpdateGateOutcome::Ready(AutoUpdateSnapshot {
            presentation: RestartPresentation::Hidden,
            geometry: WindowSettings::default(),
            idle_for: Duration::from_secs(120),
            blocked: None,
        });
        control.tx.send(Command::TryAutomatic).unwrap();
        collect_until(&states, |s| matches!(s, UpdateState::Available(_)));
        // 同版本再次尝试应记录“本次运行已失败过”。
        control.tx.send(Command::TryAutomatic).unwrap();
        handle.stop().unwrap();

        let log = read_today_log(temp.path());
        assert_eq!(
            log.matches("自动安装被阻止（0.2.0）：主窗口在前台").count(),
            1,
            "{log}"
        );
        assert_eq!(
            log.matches("自动安装被阻止（0.2.0）：账户表单").count(),
            2,
            "{log}"
        );
        assert!(log.contains("启动检查：发现新版本 0.2.0"), "{log}");
        assert!(log.contains("手动检查：已是最新"), "{log}");
        assert!(log.contains("自动更新开始：0.2.0"), "{log}");
        assert!(log.contains("自动更新下载完成：0.2.0"), "{log}");
        assert!(log.contains("自动更新开始安装：0.2.0"), "{log}");
        assert!(
            log.contains("自动更新失败（安装阶段，已恢复旧版本）：模拟替换失败 第二行详情"),
            "{log}"
        );
        assert!(
            log.contains("自动安装被阻止（0.2.0）：本次运行已失败过"),
            "{log}"
        );
    }
}
