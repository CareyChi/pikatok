//! 软件更新后台服务：串联检查、下载、安装、交接与启动交接处理（C09d；ui.md §4.1、§4.9）。

use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crossbeam_channel::{Sender, unbounded};
use jiff::Timestamp;
use quota::UreqClient;

use crate::{
    bridge::SettingsFile,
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

fn resolve_current_version(build_version: Option<&str>, pkg_version: &str) -> String {
    match build_version.map(str::trim) {
        Some(value) if is_valid_build_version(value) => value.to_owned(),
        _ => pkg_version.to_owned(),
    }
}

fn is_valid_build_version(value: &str) -> bool {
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

/// 新进程由更新交接启动时记录的信息，供更新卡片（U36）读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupHandoff {
    pub old_version: String,
    pub new_version: String,
}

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
        }
    }
}

type ChangeListener = Box<dyn Fn(UpdateState) + Send>;
type HandoffReadyListener = Box<dyn FnOnce() + Send>;

struct Shared {
    state: RwLock<UpdateState>,
    available: RwLock<Option<UpdateAvailable>>,
    channel: RwLock<UpdateChannel>,
    listeners: Mutex<Vec<ChangeListener>>,
    handoff_ready: Mutex<Option<HandoffReadyListener>>,
    cancel: AtomicBool,
    allow_self_update: bool,
    handoff: Option<StartupHandoff>,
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
            .map(|guard| guard.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone())
    }

    fn set_available(&self, value: Option<UpdateAvailable>) {
        match self.available.write() {
            Ok(mut guard) => *guard = value,
            Err(poisoned) => *poisoned.into_inner() = value,
        }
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

    fn set_state(&self, next: UpdateState) {
        let notify = {
            let mut guard = match self.state.write() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if *guard == next {
                return;
            }
            *guard = next;
            guard.clone()
        };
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

enum Command {
    AutoCheck,
    ManualCheck(UpdateChannel),
    ApplySettings(UpdateSettings, bool),
    StartUpdate(Option<WindowSettings>),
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
        if self.shared.state().is_busy() {
            return Ok(());
        }
        self.tx
            .send(Command::ManualCheck(channel))
            .map_err(|_| UpdateServiceError::Closed)
    }

    /// 启动后界面空闲时触发一次自动检查（自动检查或模拟更新开启且空闲时实际请求）。
    pub fn trigger_auto_check(&self) -> Result<(), UpdateServiceError> {
        if self.shared.state().is_busy() {
            return Ok(());
        }
        self.tx
            .send(Command::AutoCheck)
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

    fn queue_update(&self, geometry: Option<WindowSettings>) -> Result<(), UpdateServiceError> {
        if !self.shared.allow_self_update {
            return Err(UpdateServiceError::UnsupportedPlatform);
        }
        if self.shared.state().is_busy() {
            return Err(UpdateServiceError::Busy);
        }
        let Some(available) = self.shared.available() else {
            return Err(UpdateServiceError::NoUpdateAvailable);
        };
        if available.channel != self.shared.channel() {
            return Err(UpdateServiceError::ChannelMismatch);
        }
        self.shared.cancel.store(false, Ordering::SeqCst);
        self.tx
            .send(Command::StartUpdate(geometry))
            .map_err(|_| UpdateServiceError::Closed)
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
    /// 回滚失败，须保留备份目录。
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

/// 供状态机调用的外部操作抽象，便于测试注入假实现。
trait UpdateOps: Send + 'static {
    type Receipt: Send + 'static;

    fn check(
        &self,
        channel: UpdateChannel,
        current_version: &str,
        os: &str,
        arch: &str,
        simulate: bool,
    ) -> Result<UpdateCheckOutcome, UpdateCheckError>;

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
    ) -> Result<(), StepFailure> {
        match update_check::apply::handoff_and_launch(receipt, old_version, new_version) {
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
    let (tx, rx) = unbounded();
    let shared = Arc::new(Shared {
        state: RwLock::new(UpdateState::Idle),
        available: RwLock::new(None),
        channel: RwLock::new(config.settings.channel),
        listeners: Mutex::new(Vec::new()),
        handoff_ready: Mutex::new(None),
        cancel: AtomicBool::new(false),
        allow_self_update: config.allow_self_update,
        handoff: config.handoff.clone(),
    });
    let worker_shared = Arc::clone(&shared);
    let thread = thread::Builder::new()
        .name("pikatok-update-service".into())
        .spawn(move || {
            let mut settings = config.settings.clone();
            let mut simulate_update = config.simulate_update;
            let mut pending = VecDeque::new();
            while let Some(command) = pending.pop_front().or_else(|| rx.recv().ok()) {
                match command {
                    Command::Stop => break,
                    Command::ApplySettings(next, simulate) => {
                        let channel_changed = next.channel != settings.channel;
                        let simulation_disabled = simulate_update && !simulate;
                        settings = next;
                        simulate_update = simulate;
                        worker_shared.set_channel(settings.channel);
                        if (channel_changed || simulation_disabled)
                            && !worker_shared.state().is_updating()
                        {
                            worker_shared.set_available(None);
                            if !worker_shared.state().is_busy() {
                                worker_shared.set_state(UpdateState::Idle);
                            }
                        }
                    }
                    Command::AutoCheck => {
                        if !(settings.automatic || simulate_update)
                            || worker_shared.state().is_busy()
                        {
                            continue;
                        }
                        run_check(
                            &worker_shared,
                            &ops,
                            &config,
                            settings.channel,
                            false,
                            simulate_update,
                        );
                    }
                    Command::ManualCheck(channel) => {
                        if worker_shared.state().is_busy() {
                            continue;
                        }
                        run_check(
                            &worker_shared,
                            &ops,
                            &config,
                            channel,
                            true,
                            simulate_update,
                        );
                    }
                    Command::StartUpdate(mut geometry) => {
                        if !config.allow_self_update || worker_shared.state().is_busy() {
                            continue;
                        }
                        run_update(&worker_shared, &ops, &config, settings.channel, || {
                            // 下载与安装在此线程执行，交接前取走期间收到的最新几何。
                            for command in rx.try_iter() {
                                match command {
                                    Command::WindowGeometry(next) => geometry = Some(next),
                                    other => pending.push_back(other),
                                }
                            }
                            geometry
                        });
                    }
                    Command::WindowGeometry(_) => {}
                }
            }
        })
        .map_err(UpdateServiceError::Spawn)?;

    Ok(UpdateHandle {
        control: UpdateControl { tx, shared },
        thread,
    })
}

fn run_check<O: UpdateOps>(
    shared: &Shared,
    ops: &O,
    config: &UpdateServiceConfig,
    channel: UpdateChannel,
    manual: bool,
    simulate_update: bool,
) {
    shared.set_state(UpdateState::Checking);
    match ops.check(
        channel,
        &config.current_version,
        &config.os,
        &config.arch,
        simulate_update,
    ) {
        Ok(UpdateCheckOutcome::Available(available)) => {
            shared.set_available(Some(available.clone()));
            shared.set_state(UpdateState::Available(available));
        }
        Ok(UpdateCheckOutcome::UpToDate) => {
            shared.set_available(None);
            shared.set_state(UpdateState::UpToDate {
                checked_at: ops.now(),
                no_release: false,
            });
        }
        Ok(UpdateCheckOutcome::NoRelease) => {
            shared.set_available(None);
            shared.set_state(UpdateState::UpToDate {
                checked_at: ops.now(),
                no_release: true,
            });
        }
        Err(error) => {
            if manual {
                shared.set_state(UpdateState::Failed {
                    stage: UpdateStage::Check,
                    message: error.to_string(),
                });
            } else {
                // ui.md §4.9：自动检查失败不提示。
                shared.set_state(UpdateState::Idle);
            }
        }
    }
}

fn run_update<O: UpdateOps>(
    shared: &Shared,
    ops: &O,
    config: &UpdateServiceConfig,
    current_channel: UpdateChannel,
    latest_geometry: impl FnOnce() -> Option<WindowSettings>,
) {
    let Some(available) = shared.available() else {
        return;
    };
    if available.channel != current_channel {
        shared.set_state(UpdateState::Failed {
            stage: UpdateStage::Check,
            message: UpdateServiceError::ChannelMismatch.to_string(),
        });
        return;
    }
    let version = available.version.clone();
    let total = available.asset.as_ref().map_or(0, |asset| asset.size);

    shared.set_state(UpdateState::Downloading {
        version: version.clone(),
        progress: Progress {
            downloaded: 0,
            total,
        },
    });

    let staging_dir = config.temp_dir.join("staging");
    let mut on_progress = |progress: Progress| {
        shared.set_state(UpdateState::Downloading {
            version: version.clone(),
            progress,
        });
    };

    let package_dir = match ops.download(&available, &staging_dir, &mut on_progress, &shared.cancel)
    {
        Ok(dir) => dir,
        Err(DownloadError::Cancelled) => {
            // ui.md §4.9：用户取消不提示，恢复到可用状态保留 New 标签。
            shared.set_state(UpdateState::Available(available));
            return;
        }
        Err(error) => {
            shared.set_state(UpdateState::Failed {
                stage: UpdateStage::Download,
                message: error.to_string(),
            });
            return;
        }
    };

    if shared.cancel.load(Ordering::SeqCst) {
        let _ = fs::remove_dir_all(&package_dir);
        shared.set_state(UpdateState::Available(available));
        return;
    }

    shared.set_state(UpdateState::Installing {
        version: version.clone(),
    });

    let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup_dir = config
        .temp_dir
        .join(format!("backup-{}-{seq}", std::process::id()));
    if let Err(error) = fs::create_dir_all(&backup_dir) {
        let _ = fs::remove_dir_all(&package_dir);
        shared.set_state(UpdateState::Failed {
            stage: UpdateStage::Install,
            message: format!("创建备份目录失败：{error}"),
        });
        return;
    }

    let receipt = match ops.install(&package_dir, &config.install_dir, &backup_dir) {
        Ok(receipt) => receipt,
        Err(failure) => {
            let _ = fs::remove_dir_all(&package_dir);
            let message = match failure.rollback {
                RollbackStatus::NotMoved | RollbackStatus::RolledBack => {
                    let _ = fs::remove_dir_all(&backup_dir);
                    failure.message
                }
                #[cfg(any(windows, test))]
                RollbackStatus::RollbackFailed => {
                    format!(
                        "{}；备份已保留在：{}",
                        failure.message,
                        backup_dir.display()
                    )
                }
            };
            shared.set_state(UpdateState::Failed {
                stage: UpdateStage::Install,
                message,
            });
            return;
        }
    };

    shared.set_state(UpdateState::Restarting {
        version: version.clone(),
    });
    // 等待重启标题完成 140 ms 淡出与 180 ms 淡入，再保存几何并启动新进程。
    thread::sleep(Duration::from_millis(320));
    let _ = fs::remove_dir_all(&package_dir);
    let handoff = config
        .settings_file
        .save_handoff_geometry(latest_geometry())
        .map_err(|error| StepFailure {
            message: format!("保存更新窗口几何失败：{error}"),
            rollback: RollbackStatus::NotMoved,
        })
        .and_then(|()| ops.handoff(&receipt, &config.current_version, &version));
    match handoff {
        Ok(()) => {
            let listener = shared.handoff_ready.lock().unwrap().take();
            if let Some(listener) = listener {
                listener();
            }
        }
        Err(failure) => {
            config.settings_file.clear_handoff_geometry();
            let message = match failure.rollback {
                RollbackStatus::RolledBack => {
                    let _ = fs::remove_dir_all(&backup_dir);
                    failure.message
                }
                #[cfg(any(windows, test))]
                RollbackStatus::RollbackFailed => {
                    format!(
                        "{}；备份已保留在：{}",
                        failure.message,
                        backup_dir.display()
                    )
                }
                RollbackStatus::NotMoved => match ops.rollback(&receipt) {
                    Ok(()) => {
                        let _ = fs::remove_dir_all(&backup_dir);
                        failure.message
                    }
                    Err(rollback_err) => {
                        format!(
                            "{}；回滚失败：{rollback_err}；备份已保留在：{}",
                            failure.message,
                            backup_dir.display()
                        )
                    }
                },
            };
            shared.set_state(UpdateState::Failed {
                stage: UpdateStage::Handoff,
                message,
            });
        }
    }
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

    struct FakeOps {
        check_calls: Arc<AtomicUsize>,
        rollback_calls: Arc<AtomicUsize>,
        check_fn: CheckFn,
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
                channel: UpdateChannel::Release,
            },
            simulate_update: false,
            allow_self_update: true,
            handoff: None,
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
    fn auto_check_respects_setting_and_hides_errors() {
        let temp = TempDir::new();
        let mut ops = FakeOps::new();
        let check_calls = Arc::clone(&ops.check_calls);
        let outcomes = Arc::new(Mutex::new(VecDeque::from([
            Err(UpdateCheckError::Network),
            Ok(UpdateCheckOutcome::Available(sample_available("0.2.0"))),
        ])));
        let outcomes_clone = Arc::clone(&outcomes);
        ops.check_fn = Box::new(move |channel, _, _, _, _| {
            assert_eq!(channel, UpdateChannel::Nightly);
            outcomes_clone.lock().unwrap().pop_front().unwrap()
        });

        let handle = spawn_with_ops(test_config(&temp), ops).unwrap();
        let rx = attach_recorder(&handle);

        // 自动检查和模拟更新均关闭时，触发不执行检查。
        handle.trigger_auto_check().unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(80)).is_err());
        assert_eq!(check_calls.load(Ordering::SeqCst), 0);
        assert_eq!(handle.state(), UpdateState::Idle);

        // 开启自动检查并切换通道后，首次失败回到 Idle（不提示错误）。
        handle
            .apply_settings(
                UpdateSettings {
                    automatic: true,
                    channel: UpdateChannel::Nightly,
                },
                false,
            )
            .unwrap();
        handle.trigger_auto_check().unwrap();
        let states = collect_until(&rx, |s| matches!(s, UpdateState::Idle));
        assert_eq!(states, vec![UpdateState::Checking, UpdateState::Idle]);
        assert_eq!(check_calls.load(Ordering::SeqCst), 1);

        // 仅开启模拟更新时，启动检查仍成功进入 Available。
        handle
            .apply_settings(
                UpdateSettings {
                    automatic: false,
                    channel: UpdateChannel::Nightly,
                },
                true,
            )
            .unwrap();
        handle.trigger_auto_check().unwrap();
        let states = collect_until(&rx, |s| matches!(s, UpdateState::Available(_)));
        assert!(matches!(
            states.as_slice(),
            [UpdateState::Checking, UpdateState::Available(avail)] if avail.version == "0.2.0"
        ));
        assert_eq!(check_calls.load(Ordering::SeqCst), 2);

        handle.stop().unwrap();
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
        collect_until(&rx, |state| matches!(state, UpdateState::Restarting { .. }));
        handle.stop().unwrap();
    }

    #[test]
    fn restart_stage_precedes_ready_and_repeated_update_is_ignored() {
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
        collect_until(&states, |state| {
            matches!(state, UpdateState::Restarting { .. })
        });
        entered_rx.recv_timeout(Duration::from_secs(3)).unwrap();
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
    fn full_update_sequence_check_download_install_restart() {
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

        handle.start_update().unwrap();
        let update_states = collect_until(&rx, |s| matches!(s, UpdateState::Restarting { .. }));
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
                UpdateState::Restarting {
                    version: "0.2.0".into(),
                },
            ]
        );

        // Restarting 状态下自动检查与手动检查均被忽略。
        handle
            .apply_settings(
                UpdateSettings {
                    automatic: true,
                    channel: UpdateChannel::Release,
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
            ops.download_fn = Box::new(|_, _, _, _| Err(DownloadError::ChecksumMismatch));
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
                    .any(|state| matches!(state, UpdateState::Restarting { .. }))
            );
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Handoff,
                    message
                }) if message == "写入交接文件失败"
            ));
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

    #[test]
    fn rollback_failure_preserves_backup_and_cleans_package_dir() {
        // 1. 安装阶段回滚失败：保留 backup_dir 且错误消息附路径，清理 package_dir。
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
            assert!(!pkg_dir.exists(), "暂存目录应被清理");
            assert!(bak_dir.exists(), "回滚失败时应保留备份目录");
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Install,
                    message
                }) if message.contains(&bak_dir.display().to_string())
            ));
            handle.stop().unwrap();
        }

        // 2. 交接阶段调用 ops.rollback 失败：保留 backup_dir 且错误消息附路径，清理 package_dir。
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
            assert!(!pkg_dir.exists(), "暂存目录应被清理");
            assert!(bak_dir.exists(), "回滚失败时应保留备份目录");
            assert!(matches!(
                states.last(),
                Some(UpdateState::Failed {
                    stage: UpdateStage::Handoff,
                    message
                }) if message.contains("移回失败") && message.contains(&bak_dir.display().to_string())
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
                    channel: UpdateChannel::Nightly,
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
}
