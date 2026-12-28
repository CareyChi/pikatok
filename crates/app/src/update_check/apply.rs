//! 更新包的替换、备份、回滚与新进程交接（C09c）。

#![cfg(windows)]

use std::{
    fs,
    io::{self, Read},
    os::windows::{
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Component, Path, PathBuf},
    process::{Child, Command},
    ptr::null_mut,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_PARAMETER, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CreateEventW, EVENT_MODIFY_STATE, OpenEventW, OpenProcess, PROCESS_SYNCHRONIZE, SetEvent,
        WaitForSingleObject,
    },
};

use crate::{
    resources::BUILTIN_DIR,
    update_service::{HandoffCardStage, RestartPresentation, UPDATE_DIR_NAME},
};

/// 安装目录中可执行文件名。
pub const EXE_NAME: &str = "pikatok.exe";

/// 交接文件名。
pub const HANDOFF_FILE_NAME: &str = "handoff.json";

/// 启动新进程时传递交接文件路径的命令行参数名。
pub const HANDOFF_ARG: &str = "--update-handoff";

/// 就绪命名事件的固定前缀。
pub const READY_EVENT_PREFIX: &str = r"Local\pikatok-update-ready-";

/// 等待新进程发出就绪信号的默认超时（ui.md §4.9）。
pub const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// 等待旧进程退出的默认超时。
pub const OLD_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// 安装替换完成后的凭据，用于交接后清理备份目录或启动失败时回滚。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReceipt {
    /// 备份目录路径，供新进程在旧进程退出后清理。
    pub backup_dir: PathBuf,
    install_dir: PathBuf,
    package_dir: PathBuf,
    moves: Vec<MoveRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MoveRecord {
    from: PathBuf,
    to: PathBuf,
}

/// 写入 `handoff.json` 交给新进程的交接信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handoff {
    pub old_version: String,
    pub new_version: String,
    pub old_pid: u32,
    pub backup_dir: PathBuf,
    pub ready_event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<RestartPresentation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_stage: Option<HandoffCardStage>,
}

impl Handoff {
    /// 旧版交接文件没有阶段字段，旧进程此前已进入重启态。
    pub fn initial_card_stage(&self) -> HandoffCardStage {
        self.card_stage.unwrap_or(HandoffCardStage::Restarting)
    }
}

/// 安装或交接失败时的结构化回滚状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackStatus {
    /// 失败发生在移动任何文件之前（或本阶段未执行回滚）。
    NotMoved,
    /// 已执行回滚并全部恢复原位。
    RolledBack,
    /// 回滚失败，备份目录中可能仍留有旧文件。
    RollbackFailed,
}

/// 更新包替换、回滚与新进程交接的错误类型。
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("无效的目录路径（{step}）：{}：{reason}", path.display())]
    InvalidDir {
        step: &'static str,
        path: PathBuf,
        reason: String,
    },
    #[error("目录不能相同或互相嵌套：{} 与 {}", first.display(), second.display())]
    NestedDirs { first: PathBuf, second: PathBuf },
    #[error("{step}失败（{}）：{source}", path.display())]
    Io {
        step: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
        rollback: RollbackStatus,
    },
    #[error("{step}失败（{}）：{source}；回滚失败：{rollback}", path.display())]
    RollbackFailed {
        step: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
        rollback: String,
    },
    #[error("交接文件无效（{}）：{reason}", path.display())]
    InvalidHandoff { path: PathBuf, reason: String },
    #[error("等待新进程就绪超时（{} 秒）", timeout.as_secs())]
    ReadyTimeout { timeout: Duration },
    #[error("等待新进程就绪超时（{} 秒）；回滚失败：{rollback}", timeout.as_secs())]
    ReadyTimeoutRollbackFailed { timeout: Duration, rollback: String },
    #[error("等待旧进程（PID {pid}）退出超时")]
    OldProcessTimeout { pid: u32 },
}

impl InstallError {
    /// 返回本次失败对应的结构化回滚状态。
    pub fn rollback_status(&self) -> RollbackStatus {
        match self {
            Self::InvalidDir { .. }
            | Self::NestedDirs { .. }
            | Self::InvalidHandoff { .. }
            | Self::OldProcessTimeout { .. } => RollbackStatus::NotMoved,
            Self::Io { rollback, .. } => *rollback,
            Self::ReadyTimeout { .. } => RollbackStatus::RolledBack,
            Self::RollbackFailed { .. } | Self::ReadyTimeoutRollbackFailed { .. } => {
                RollbackStatus::RollbackFailed
            }
        }
    }
}

/// 把 `install_dir` 中的旧 `pikatok.exe` 与 `data/builtin/` 移入 `backup_dir`，
/// 再把 `package_dir` 中的同名项移入 `install_dir`；其余内容一律不动。
///
/// 任一步失败时按相反顺序全部回滚；回滚本身失败时错误同时包含两个原因。
pub fn install(
    package_dir: &Path,
    install_dir: &Path,
    backup_dir: &Path,
) -> Result<InstallReceipt, InstallError> {
    install_with(package_dir, install_dir, backup_dir, |from, to| {
        fs::rename(from, to)
    })
}

fn install_with<F>(
    package_dir: &Path,
    install_dir: &Path,
    backup_dir: &Path,
    mut move_path: F,
) -> Result<InstallReceipt, InstallError>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    validate_directories(package_dir, install_dir, backup_dir)?;

    let install_exe = install_dir.join(EXE_NAME);
    let backup_exe = backup_dir.join(EXE_NAME);
    let package_exe = package_dir.join(EXE_NAME);

    let install_builtin = install_dir.join(BUILTIN_DIR);
    let backup_builtin = backup_dir.join(BUILTIN_DIR);
    let package_builtin = package_dir.join(BUILTIN_DIR);

    let mut completed = Vec::with_capacity(4);

    // 1. 备份旧的可执行文件。
    perform_move(
        "备份旧程序文件",
        &install_exe,
        &backup_exe,
        &mut completed,
        &mut move_path,
    )?;

    // 2. 备份旧的内置数据目录。
    if let Some(parent) = backup_builtin.parent()
        && let Err(source) = fs::create_dir_all(parent)
    {
        return Err(fail_and_rollback(
            "创建备份内置数据父目录",
            parent,
            source,
            &completed,
            &mut move_path,
        ));
    }
    perform_move(
        "备份旧内置数据目录",
        &install_builtin,
        &backup_builtin,
        &mut completed,
        &mut move_path,
    )?;

    // 3. 移入新的可执行文件。
    perform_move(
        "放入新程序文件",
        &package_exe,
        &install_exe,
        &mut completed,
        &mut move_path,
    )?;

    // 4. 移入新的内置数据目录。
    if let Some(parent) = install_builtin.parent()
        && let Err(source) = fs::create_dir_all(parent)
    {
        return Err(fail_and_rollback(
            "创建安装内置数据父目录",
            parent,
            source,
            &completed,
            &mut move_path,
        ));
    }
    perform_move(
        "放入新内置数据目录",
        &package_builtin,
        &install_builtin,
        &mut completed,
        &mut move_path,
    )?;

    Ok(InstallReceipt {
        backup_dir: backup_dir.to_path_buf(),
        install_dir: install_dir.to_path_buf(),
        package_dir: package_dir.to_path_buf(),
        moves: completed,
    })
}

/// 整体回滚已完成的替换（用于新进程启动失败或就绪超时）。
pub fn rollback(receipt: &InstallReceipt) -> Result<(), InstallError> {
    rollback_moves(&receipt.moves, &mut |from, to| fs::rename(from, to))
}

fn perform_move<F>(
    step: &'static str,
    from: &Path,
    to: &Path,
    completed: &mut Vec<MoveRecord>,
    move_path: &mut F,
) -> Result<(), InstallError>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    match move_path(from, to) {
        Ok(()) => {
            completed.push(MoveRecord {
                from: from.to_path_buf(),
                to: to.to_path_buf(),
            });
            Ok(())
        }
        Err(source) => Err(fail_and_rollback(step, from, source, completed, move_path)),
    }
}

fn fail_and_rollback<F>(
    step: &'static str,
    path: &Path,
    source: io::Error,
    completed: &[MoveRecord],
    move_path: &mut F,
) -> InstallError
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    if completed.is_empty() {
        return InstallError::Io {
            step,
            path: path.to_path_buf(),
            source,
            rollback: RollbackStatus::NotMoved,
        };
    }
    match rollback_moves(completed, move_path) {
        Ok(()) => InstallError::Io {
            step,
            path: path.to_path_buf(),
            source,
            rollback: RollbackStatus::RolledBack,
        },
        Err(rollback_err) => InstallError::RollbackFailed {
            step,
            path: path.to_path_buf(),
            source,
            rollback: rollback_err.to_string(),
        },
    }
}

fn rollback_moves<F>(completed: &[MoveRecord], move_path: &mut F) -> Result<(), InstallError>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let mut errors = Vec::new();
    for record in completed.iter().rev() {
        if let Err(err) = move_path(&record.to, &record.from) {
            errors.push(format!(
                "从 {} 移回 {} 失败：{err}",
                record.to.display(),
                record.from.display()
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(InstallError::Io {
            step: "回滚替换",
            path: completed
                .last()
                .map_or_else(PathBuf::new, |item| item.to.clone()),
            source: io::Error::other(errors.join("；")),
            rollback: RollbackStatus::RollbackFailed,
        })
    }
}

fn validate_directories(
    package_dir: &Path,
    install_dir: &Path,
    backup_dir: &Path,
) -> Result<(), InstallError> {
    let package = canonical_existing_dir("校验更新包目录", package_dir)?;
    let install = canonical_existing_dir("校验安装目录", install_dir)?;
    let backup = canonical_existing_dir("校验备份目录", backup_dir)?;
    let update_root = install.join(UPDATE_DIR_NAME);

    if package == install || install.starts_with(&package) {
        return Err(InstallError::NestedDirs {
            first: package_dir.to_path_buf(),
            second: install_dir.to_path_buf(),
        });
    }
    if package.starts_with(&install)
        && (!package.starts_with(&update_root) || package == update_root)
    {
        return Err(InstallError::NestedDirs {
            first: package_dir.to_path_buf(),
            second: install_dir.to_path_buf(),
        });
    }

    if backup == install || install.starts_with(&backup) {
        return Err(InstallError::NestedDirs {
            first: install_dir.to_path_buf(),
            second: backup_dir.to_path_buf(),
        });
    }
    if backup.starts_with(&install) && (!backup.starts_with(&update_root) || backup == update_root)
    {
        return Err(InstallError::NestedDirs {
            first: install_dir.to_path_buf(),
            second: backup_dir.to_path_buf(),
        });
    }

    if package.starts_with(&backup) || backup.starts_with(&package) {
        return Err(InstallError::NestedDirs {
            first: package_dir.to_path_buf(),
            second: backup_dir.to_path_buf(),
        });
    }
    Ok(())
}

fn canonical_existing_dir(step: &'static str, path: &Path) -> Result<PathBuf, InstallError> {
    let meta = fs::metadata(path).map_err(|source| InstallError::InvalidDir {
        step,
        path: path.to_path_buf(),
        reason: source.to_string(),
    })?;
    if !meta.is_dir() {
        return Err(InstallError::InvalidDir {
            step,
            path: path.to_path_buf(),
            reason: "目标不是目录".into(),
        });
    }
    fs::canonicalize(path).map_err(|source| InstallError::InvalidDir {
        step,
        path: path.to_path_buf(),
        reason: source.to_string(),
    })
}

/// 将交接信息写入 `path`（JSON 格式）。
pub fn write_handoff(
    path: &Path,
    handoff: &Handoff,
    install_dir: &Path,
) -> Result<(), InstallError> {
    validate_handoff(path, handoff, install_dir)?;
    let bytes = serde_json::to_vec_pretty(handoff).map_err(|err| InstallError::InvalidHandoff {
        path: path.to_path_buf(),
        reason: err.to_string(),
    })?;
    fs::write(path, bytes).map_err(|source| InstallError::Io {
        step: "写入交接文件",
        path: path.to_path_buf(),
        source,
        rollback: RollbackStatus::NotMoved,
    })
}

/// 读取并校验交接文件。
pub fn read_handoff(path: &Path, install_dir: &Path) -> Result<Handoff, InstallError> {
    let invalid_path = || InstallError::InvalidHandoff {
        path: path.to_path_buf(),
        reason: "交接文件位置无效".into(),
    };
    let parent = path.parent().ok_or_else(invalid_path)?;
    if path.file_name().and_then(|n| n.to_str()) != Some(HANDOFF_FILE_NAME) {
        return Err(invalid_path());
    }
    validate_backup_dir(path, parent, install_dir)?;
    verify_plain_dir(&install_dir.join(UPDATE_DIR_NAME))
        .and_then(|()| verify_plain_dir(parent))
        .and_then(|()| verify_plain_file(path))
        .map_err(|source| InstallError::Io {
            step: "校验交接路径",
            path: path.to_path_buf(),
            source,
            rollback: RollbackStatus::NotMoved,
        })?;
    let bytes = fs::read(path).map_err(|source| InstallError::Io {
        step: "读取交接文件",
        path: path.to_path_buf(),
        source,
        rollback: RollbackStatus::NotMoved,
    })?;
    let handoff: Handoff =
        serde_json::from_slice(&bytes).map_err(|err| InstallError::InvalidHandoff {
            path: path.to_path_buf(),
            reason: err.to_string(),
        })?;
    validate_handoff(path, &handoff, install_dir)?;
    Ok(handoff)
}

fn validate_handoff(
    path: &Path,
    handoff: &Handoff,
    install_dir: &Path,
) -> Result<(), InstallError> {
    if handoff.old_version.trim().is_empty() {
        return Err(InstallError::InvalidHandoff {
            path: path.to_path_buf(),
            reason: "缺少旧版本号".into(),
        });
    }
    if handoff.new_version.trim().is_empty() {
        return Err(InstallError::InvalidHandoff {
            path: path.to_path_buf(),
            reason: "缺少新版本号".into(),
        });
    }
    if handoff.old_pid == 0 {
        return Err(InstallError::InvalidHandoff {
            path: path.to_path_buf(),
            reason: "旧进程 ID 无效".into(),
        });
    }
    validate_backup_dir(path, &handoff.backup_dir, install_dir)?;
    if !path
        .parent()
        .is_some_and(|parent| same_install_dir(parent, &handoff.backup_dir))
    {
        return Err(InstallError::InvalidHandoff {
            path: path.to_path_buf(),
            reason: "交接文件与备份目录不一致".into(),
        });
    }
    let Some(event_suffix) = handoff.ready_event.strip_prefix(READY_EVENT_PREFIX) else {
        return Err(InstallError::InvalidHandoff {
            path: path.to_path_buf(),
            reason: format!("就绪事件名称必须以 {READY_EVENT_PREFIX} 开头"),
        });
    };
    if event_suffix.trim().is_empty() {
        return Err(InstallError::InvalidHandoff {
            path: path.to_path_buf(),
            reason: "就绪事件名称缺少后缀".into(),
        });
    }
    Ok(())
}

/// 校验备份目录路径：绝对路径、无 `..`/`.` 分量、位于 `<install_dir>/.pikatok-update/backup-<数字>-<数字>`。
fn validate_backup_dir(
    error_path: &Path,
    backup_dir: &Path,
    install_dir: &Path,
) -> Result<(), InstallError> {
    if !backup_dir.is_absolute() {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: "备份目录必须是绝对路径".into(),
        });
    }
    if backup_dir
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: "备份目录包含非法路径分量".into(),
        });
    }
    let Some(backup_name) = backup_dir.file_name().and_then(|name| name.to_str()) else {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: "备份目录名称无效".into(),
        });
    };
    if !is_valid_backup_dir_name(backup_name) {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: format!("备份目录名称格式无效：{backup_name}"),
        });
    }
    let Some(update_dir) = backup_dir.parent() else {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: "备份目录缺少父目录".into(),
        });
    };
    if update_dir.file_name().and_then(|name| name.to_str()) != Some(UPDATE_DIR_NAME) {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: format!("备份目录必须位于 {UPDATE_DIR_NAME} 下"),
        });
    }
    let Some(actual_install_dir) = update_dir.parent() else {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: "备份目录缺少安装目录上级".into(),
        });
    };
    if !same_install_dir(actual_install_dir, install_dir) {
        return Err(InstallError::InvalidHandoff {
            path: error_path.to_path_buf(),
            reason: "备份目录不在当前安装目录下".into(),
        });
    }
    Ok(())
}

fn is_valid_backup_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("backup-") else {
        return false;
    };
    let Some((pid_part, seq_part)) = rest.split_once('-') else {
        return false;
    };
    !pid_part.is_empty()
        && pid_part.bytes().all(|b| b.is_ascii_digit())
        && !seq_part.is_empty()
        && seq_part.bytes().all(|b| b.is_ascii_digit())
}

fn same_install_dir(actual: &Path, expected: &Path) -> bool {
    if !expected.is_absolute()
        || expected
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return false;
    }
    if let (Ok(canon_actual), Ok(canon_expected)) =
        (fs::canonicalize(actual), fs::canonicalize(expected))
    {
        return canon_actual == canon_expected;
    }
    normalize_windows_path(actual) == normalize_windows_path(expected)
}

fn normalize_windows_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    stripped
        .trim_end_matches(['\\', '/'])
        .replace('/', "\\")
        .to_ascii_lowercase()
}

/// 写入交接文件、启动安装目录中的新 `pikatok.exe` 并等待其发出就绪信号（最长 30 秒）。
///
/// 启动失败或超时时结束新进程并回滚替换；就绪后返回，由调用方让旧进程退出。
pub fn handoff_and_launch(
    receipt: &InstallReceipt,
    old_version: &str,
    new_version: &str,
) -> Result<Handoff, InstallError> {
    handoff_and_launch_presenting(receipt, old_version, new_version, None)
}

pub fn handoff_and_launch_presenting(
    receipt: &InstallReceipt,
    old_version: &str,
    new_version: &str,
    restore: Option<RestartPresentation>,
) -> Result<Handoff, InstallError> {
    handoff_and_launch_with_presentation(
        receipt,
        old_version,
        new_version,
        READY_TIMEOUT,
        restore,
        |new_exe, handoff_path| {
            let child = Command::new(new_exe)
                .arg(HANDOFF_ARG)
                .arg(handoff_path)
                .spawn()?;
            Ok(Some(child))
        },
    )
}

/// 可注入启动函数与超时时长的交接流程，便于单元测试替代真实进程启动。
pub fn handoff_and_launch_with<F>(
    receipt: &InstallReceipt,
    old_version: &str,
    new_version: &str,
    timeout: Duration,
    launch: F,
) -> Result<Handoff, InstallError>
where
    F: FnOnce(&Path, &Path) -> io::Result<Option<Child>>,
{
    handoff_and_launch_with_presentation(receipt, old_version, new_version, timeout, None, launch)
}

fn handoff_and_launch_with_presentation<F>(
    receipt: &InstallReceipt,
    old_version: &str,
    new_version: &str,
    timeout: Duration,
    restore: Option<RestartPresentation>,
    launch: F,
) -> Result<Handoff, InstallError>
where
    F: FnOnce(&Path, &Path) -> io::Result<Option<Child>>,
{
    let old_pid = std::process::id();
    let ready_event = next_ready_event_name(old_pid);
    let event = create_named_event(&ready_event).map_err(|source| InstallError::Io {
        step: "创建就绪命名事件",
        path: PathBuf::from(&ready_event),
        source,
        rollback: RollbackStatus::NotMoved,
    })?;

    let handoff_path = receipt.backup_dir.join(HANDOFF_FILE_NAME);
    let handoff = Handoff {
        old_version: old_version.to_owned(),
        new_version: new_version.to_owned(),
        old_pid,
        backup_dir: receipt.backup_dir.clone(),
        ready_event,
        restore,
        card_stage: Some(if restore.is_some() {
            HandoffCardStage::Restarting
        } else {
            HandoffCardStage::Installing
        }),
    };
    write_handoff(&handoff_path, &handoff, &receipt.install_dir)?;

    let new_exe = receipt.install_dir.join(EXE_NAME);
    let mut child = match launch(&new_exe, &handoff_path) {
        Ok(child) => child,
        Err(source) => {
            return Err(rollback_after_launch_error(
                "启动新进程",
                &new_exe,
                source,
                receipt,
            ));
        }
    };

    match wait_for_handle(&event, timeout) {
        Ok(true) => Ok(handoff),
        Ok(false) => {
            terminate_child(&mut child);
            match rollback(receipt) {
                Ok(()) => Err(InstallError::ReadyTimeout { timeout }),
                Err(rollback_err) => Err(InstallError::ReadyTimeoutRollbackFailed {
                    timeout,
                    rollback: rollback_err.to_string(),
                }),
            }
        }
        Err(source) => {
            terminate_child(&mut child);
            Err(rollback_after_launch_error(
                "等待新进程就绪信号",
                &new_exe,
                source,
                receipt,
            ))
        }
    }
}

fn terminate_child(child: &mut Option<Child>) {
    if let Some(process) = child.as_mut() {
        let _ = process.kill();
        let _ = process.wait();
    }
}

fn rollback_after_launch_error(
    step: &'static str,
    path: &Path,
    source: io::Error,
    receipt: &InstallReceipt,
) -> InstallError {
    match rollback(receipt) {
        Ok(()) => InstallError::Io {
            step,
            path: path.to_path_buf(),
            source,
            rollback: RollbackStatus::RolledBack,
        },
        Err(rollback_err) => InstallError::RollbackFailed {
            step,
            path: path.to_path_buf(),
            source,
            rollback: rollback_err.to_string(),
        },
    }
}

/// 新进程侧：首帧呈现后打开交接信息中的同名事件并置位，通知旧进程可以退出。
pub fn signal_ready(handoff: &Handoff) -> Result<(), InstallError> {
    let name = wide(&handoff.ready_event);
    // SAFETY: name 以 NUL 结尾，仅请求置位事件所需的最小权限。
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if handle.is_null() {
        return Err(InstallError::Io {
            step: "打开就绪命名事件",
            path: PathBuf::from(&handoff.ready_event),
            source: io::Error::last_os_error(),
            rollback: RollbackStatus::NotMoved,
        });
    }
    // SAFETY: OpenEventW 返回的有效句柄交给 OwnedHandle 关闭。
    let event = unsafe { OwnedHandle::from_raw_handle(handle) };
    // SAFETY: event 持有有效事件句柄。
    check(unsafe { SetEvent(event.as_raw_handle()) }).map_err(|source| InstallError::Io {
        step: "触发就绪命名事件",
        path: PathBuf::from(&handoff.ready_event),
        source,
        rollback: RollbackStatus::NotMoved,
    })
}

/// 新进程侧：校验备份目录并等待旧进程退出。
pub fn wait_for_old_exit(handoff: &Handoff, install_dir: &Path) -> Result<(), InstallError> {
    wait_for_old_exit_with_timeout(handoff, install_dir, OLD_EXIT_TIMEOUT)
}

fn wait_for_old_exit_with_timeout(
    handoff: &Handoff,
    install_dir: &Path,
    timeout: Duration,
) -> Result<(), InstallError> {
    validate_backup_dir(&handoff.backup_dir, &handoff.backup_dir, install_dir)?;
    wait_for_process_exit(handoff.old_pid, timeout)
}

/// 交接成功且旧进程退出后清理整个更新根；普通启动同样可收尾。
pub fn cleanup_backup(handoff: &Handoff, install_dir: &Path) -> Result<(), InstallError> {
    let handoff_path = handoff.backup_dir.join(HANDOFF_FILE_NAME);
    validate_handoff(&handoff_path, handoff, install_dir)?;
    cleanup_stale_update(install_dir)
}

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
// 发行包由同一个构建的价格表和插件清单组成；不会信任更新根内可改写的元数据。
include!(concat!(env!("OUT_DIR"), "/update_inventory.rs"));

fn plain_metadata(path: &Path) -> io::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "更新路径存在重解析点",
        ));
    }
    Ok(metadata)
}

fn verify_plain_dir(path: &Path) -> io::Result<()> {
    if plain_metadata(path)?.is_dir() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "更新路径不是目录",
        ))
    }
}

fn verify_plain_file(path: &Path) -> io::Result<()> {
    if plain_metadata(path)?.is_file() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "更新路径不是普通文件",
        ))
    }
}

pub(crate) fn verify_update_paths(root: &Path) -> io::Result<()> {
    for path in [root.to_path_buf(), root.join("staging")] {
        match verify_plain_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn validate_update_tree(path: &Path) -> io::Result<()> {
    // 提取器所生成的包只有少数目录；限制异常遗留树的遍历开销。
    const MAX_DEPTH: usize = 32;
    const MAX_ENTRIES: usize = 16384;
    fn visit(path: &Path, depth: usize, count: &mut usize) -> io::Result<()> {
        if depth > MAX_DEPTH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "更新目录层级过深",
            ));
        }
        verify_plain_dir(path)?;
        for entry in fs::read_dir(path)? {
            *count += 1;
            if *count > MAX_ENTRIES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "更新目录条目过多",
                ));
            }
            let child = entry?.path();
            let metadata = plain_metadata(&child)?;
            if metadata.is_dir() {
                visit(&child, depth + 1, count)?;
            }
        }
        Ok(())
    }
    visit(path, 0, &mut 0)
}

fn verify_inventory(
    install_dir: &Path,
    running_exe: &Path,
    inventory: &[(&str, &[u8])],
) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "安装文件不完整");
    let install = fs::canonicalize(install_dir)?;
    let exe = install.join(EXE_NAME);
    let exe_meta = plain_metadata(&exe)?;
    if !exe_meta.is_file() || exe_meta.len() == 0 || fs::canonicalize(running_exe)? != exe {
        return Err(invalid());
    }
    let data = install.join("data");
    verify_plain_dir(&data)?;
    let builtin = install.join(BUILTIN_DIR);
    verify_plain_dir(&builtin)?;

    // 每个相对路径来自当前已运行程序的构建产物。依次验证目录以拒绝中间重解析点；
    // 读取的字节数由编译进来的清单限制，既能发现截断也能发现同长损坏。
    let mut buffer = [0u8; 8192];
    for &(relative, expected) in inventory {
        let mut path = builtin.clone();
        let mut components = Path::new(relative).components().peekable();
        while let Some(Component::Normal(name)) = components.next() {
            path.push(name);
            if components.peek().is_some() {
                verify_plain_dir(&path)?;
            } else {
                if fs::canonicalize(&path)? != path {
                    return Err(invalid());
                }
                let meta = plain_metadata(&path)?;
                if !meta.is_file() || meta.len() != expected.len() as u64 {
                    return Err(invalid());
                }
                let mut file = fs::File::open(&path)?;
                for chunk in expected.chunks(buffer.len()) {
                    file.read_exact(&mut buffer[..chunk.len()])?;
                    if buffer[..chunk.len()] != *chunk {
                        return Err(invalid());
                    }
                }
                if file.read(&mut buffer[..1])? != 0 {
                    return Err(invalid());
                }
            }
        }
    }
    Ok(())
}

fn inventory_error(path: &Path, source: io::Error) -> InstallError {
    InstallError::Io {
        step: "校验当前安装完整性",
        path: path.to_path_buf(),
        source,
        rollback: RollbackStatus::NotMoved,
    }
}

/// 交接时在告诉旧进程退出之前校验，而不是先退出再发现资源不完整。
pub fn verify_current_install(install_dir: &Path) -> Result<(), InstallError> {
    let exe = std::env::current_exe().map_err(|e| inventory_error(install_dir, e))?;
    verify_inventory(install_dir, &exe, UPDATE_INVENTORY)
        .map_err(|e| inventory_error(install_dir, e))
}

pub fn cleanup_stale_update(install_dir: &Path) -> Result<(), InstallError> {
    cleanup_with(install_dir, || {
        let exe = std::env::current_exe()?;
        verify_inventory(install_dir, &exe, UPDATE_INVENTORY)
    })
}

fn cleanup_with(
    install_dir: &Path,
    verify: impl Fn() -> io::Result<()>,
) -> Result<(), InstallError> {
    let path = install_dir.join(UPDATE_DIR_NAME);
    let cleanup = || -> io::Result<()> {
        match verify_plain_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        let install = fs::canonicalize(install_dir)?;
        if fs::canonicalize(&path)? != install.join(UPDATE_DIR_NAME) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "更新目录越界"));
        }
        verify()?;
        validate_update_tree(&path)?;
        fs::remove_dir_all(&path)
    };
    for attempt in 0..=5 {
        match cleanup() {
            Ok(()) => return Ok(()),
            // 短暂的旧进程占用有上限；其它错误直接报告并留存备份。
            Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) && attempt < 5 => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(source) => {
                return Err(InstallError::Io {
                    step: "清理更新目录",
                    path,
                    source,
                    rollback: RollbackStatus::NotMoved,
                });
            }
        }
    }
    unreachable!()
}

fn wait_for_process_exit(pid: u32, timeout: Duration) -> Result<(), InstallError> {
    // SAFETY: 仅请求 PROCESS_SYNCHRONIZE 权限等待进程退出。
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        // 旧进程在打开句柄前已经退出时，Windows 返回 ERROR_INVALID_PARAMETER。
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(());
        }
        return Err(InstallError::Io {
            step: "打开旧进程句柄",
            path: PathBuf::from(format!("pid:{pid}")),
            source: error,
            rollback: RollbackStatus::NotMoved,
        });
    }
    // SAFETY: OpenProcess 返回的有效句柄交给 OwnedHandle 关闭。
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    match wait_for_handle(&process, timeout) {
        Ok(true) => Ok(()),
        Ok(false) => Err(InstallError::OldProcessTimeout { pid }),
        Err(source) => Err(InstallError::Io {
            step: "等待旧进程退出",
            path: PathBuf::from(format!("pid:{pid}")),
            source,
            rollback: RollbackStatus::NotMoved,
        }),
    }
}

fn next_ready_event_name(pid: u32) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{READY_EVENT_PREFIX}{pid}-{seq}")
}

fn create_named_event(name: &str) -> io::Result<OwnedHandle> {
    let wide_name = wide(name);
    // SAFETY: 名称以 NUL 结尾，使用默认安全属性创建手动重置、初始未触发事件。
    let handle = unsafe { CreateEventW(null_mut(), 1, 0, wide_name.as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 成功返回的事件句柄交给 OwnedHandle 关闭。
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn wait_for_handle(handle: &OwnedHandle, timeout: Duration) -> io::Result<bool> {
    let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: handle 在等待期间有效。
    match unsafe { WaitForSingleObject(handle.as_raw_handle(), timeout_ms) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        status => Err(io::Error::other(format!(
            "等待内核对象返回未知状态：{status}"
        ))),
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn check(status: i32) -> io::Result<()> {
    if status == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;
    use crate::logging::tests::TempDir;

    struct Fixture {
        _root: TempDir,
        package_dir: PathBuf,
        install_dir: PathBuf,
        backup_dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = TempDir::new();
            let install_dir = root.path().join("install");
            let update_dir = install_dir.join(UPDATE_DIR_NAME);
            let package_dir = update_dir.join("staging").join("extract-1234-0");
            let backup_dir = update_dir.join("backup-1234-0");

            fs::create_dir_all(package_dir.join(BUILTIN_DIR).join("plugins/example")).unwrap();
            fs::write(package_dir.join(EXE_NAME), b"new-exe").unwrap();
            fs::write(
                package_dir.join(BUILTIN_DIR).join("prices.json"),
                b"new-prices",
            )
            .unwrap();
            fs::write(
                package_dir
                    .join(BUILTIN_DIR)
                    .join("plugins/example/plugin.toml"),
                b"new-plugin",
            )
            .unwrap();

            fs::create_dir_all(install_dir.join(BUILTIN_DIR).join("plugins/example")).unwrap();
            fs::create_dir_all(install_dir.join("data/plugins/user-plugin")).unwrap();
            fs::write(install_dir.join(EXE_NAME), b"old-exe").unwrap();
            fs::write(
                install_dir.join(BUILTIN_DIR).join("prices.json"),
                b"old-prices",
            )
            .unwrap();
            fs::write(
                install_dir
                    .join(BUILTIN_DIR)
                    .join("plugins/example/plugin.toml"),
                b"old-plugin",
            )
            .unwrap();
            // 其余内容：笔记文件、设置、数据库、用户插件。
            fs::write(install_dir.join("notes.txt"), b"").unwrap();
            fs::write(install_dir.join("data/settings.toml"), b"user-settings").unwrap();
            fs::write(install_dir.join("data/pikatok.db"), b"user-db").unwrap();
            fs::write(
                install_dir.join("data/plugins/user-plugin/plugin.toml"),
                b"user-plugin",
            )
            .unwrap();

            fs::create_dir_all(&backup_dir).unwrap();

            Self {
                _root: root,
                package_dir,
                install_dir,
                backup_dir,
            }
        }
    }

    #[test]
    fn install_replaces_exe_and_builtin_and_preserves_other_files() {
        let f = Fixture::new();
        let receipt = install(&f.package_dir, &f.install_dir, &f.backup_dir).unwrap();
        assert_eq!(receipt.backup_dir, f.backup_dir);

        // 新文件已到位。
        assert_eq!(fs::read(f.install_dir.join(EXE_NAME)).unwrap(), b"new-exe");
        assert_eq!(
            fs::read(f.install_dir.join(BUILTIN_DIR).join("prices.json")).unwrap(),
            b"new-prices"
        );
        assert_eq!(
            fs::read(
                f.install_dir
                    .join(BUILTIN_DIR)
                    .join("plugins/example/plugin.toml")
            )
            .unwrap(),
            b"new-plugin"
        );

        // 旧文件已进入备份目录。
        assert_eq!(fs::read(f.backup_dir.join(EXE_NAME)).unwrap(), b"old-exe");
        assert_eq!(
            fs::read(f.backup_dir.join(BUILTIN_DIR).join("prices.json")).unwrap(),
            b"old-prices"
        );

        // 其余内容一律不动。
        assert!(f.install_dir.join("notes.txt").is_file());
        assert_eq!(
            fs::read(f.install_dir.join("data/settings.toml")).unwrap(),
            b"user-settings"
        );
        assert_eq!(
            fs::read(f.install_dir.join("data/pikatok.db")).unwrap(),
            b"user-db"
        );
        assert_eq!(
            fs::read(f.install_dir.join("data/plugins/user-plugin/plugin.toml")).unwrap(),
            b"user-plugin"
        );

        // 显式回滚后恢复原状。
        rollback(&receipt).unwrap();
        assert_eq!(fs::read(f.install_dir.join(EXE_NAME)).unwrap(), b"old-exe");
        assert_eq!(
            fs::read(f.install_dir.join(BUILTIN_DIR).join("prices.json")).unwrap(),
            b"old-prices"
        );
        assert_eq!(fs::read(f.package_dir.join(EXE_NAME)).unwrap(), b"new-exe");
    }

    #[test]
    fn install_rolls_back_when_package_missing_builtin_dir() {
        let f = Fixture::new();
        // 删除更新包中的 data/builtin，使第 4 步失败。
        fs::remove_dir_all(f.package_dir.join(BUILTIN_DIR)).unwrap();

        let err = install(&f.package_dir, &f.install_dir, &f.backup_dir).unwrap_err();
        assert!(
            matches!(err, InstallError::Io { step, .. } if step == "放入新内置数据目录"),
            "unexpected error: {err}"
        );
        assert_eq!(err.rollback_status(), RollbackStatus::RolledBack);

        // 已放入的新 exe 已被移走，旧 exe 与旧 builtin 均已恢复。
        assert_eq!(fs::read(f.install_dir.join(EXE_NAME)).unwrap(), b"old-exe");
        assert_eq!(
            fs::read(f.install_dir.join(BUILTIN_DIR).join("prices.json")).unwrap(),
            b"old-prices"
        );
        assert_eq!(fs::read(f.package_dir.join(EXE_NAME)).unwrap(), b"new-exe");
        assert!(!f.backup_dir.join(EXE_NAME).exists());
        assert!(!f.backup_dir.join(BUILTIN_DIR).exists());
    }

    #[test]
    fn install_error_includes_both_causes_when_rollback_also_fails() {
        let f = Fixture::new();
        let mut step_index = 0usize;
        let err = install_with(&f.package_dir, &f.install_dir, &f.backup_dir, |from, to| {
            step_index += 1;
            match step_index {
                // 前 3 步正常执行。
                1..=3 => fs::rename(from, to),
                // 第 4 步模拟放入新内置数据失败。
                4 => Err(io::Error::new(io::ErrorKind::PermissionDenied, "目标只读")),
                // 第 5 步是首次回滚（移走新 exe），模拟回滚也失败。
                5 => Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "回滚被占用",
                )),
                // 其余回滚步骤照常。
                _ => fs::rename(from, to),
            }
        })
        .unwrap_err();

        let message = err.to_string();
        assert!(
            matches!(err, InstallError::RollbackFailed { .. }),
            "unexpected error: {message}"
        );
        assert_eq!(err.rollback_status(), RollbackStatus::RollbackFailed);
        assert!(
            message.contains("目标只读"),
            "missing primary cause: {message}"
        );
        assert!(
            message.contains("回滚被占用"),
            "missing rollback cause: {message}"
        );
    }

    #[test]
    fn install_rejects_nested_or_same_or_missing_directories() {
        let f = Fixture::new();

        // 嵌套：backup_dir 在 install_dir 内部。
        let nested_backup = f.install_dir.join("nested-backup");
        fs::create_dir(&nested_backup).unwrap();
        assert!(matches!(
            install(&f.package_dir, &f.install_dir, &nested_backup),
            Err(InstallError::NestedDirs { .. })
        ));

        // 相同目录。
        assert!(matches!(
            install(&f.package_dir, &f.install_dir, &f.install_dir),
            Err(InstallError::NestedDirs { .. })
        ));

        // 不存在的目录。
        let missing = f._root.path().join("does-not-exist");
        assert!(matches!(
            install(&missing, &f.install_dir, &f.backup_dir),
            Err(InstallError::InvalidDir { .. })
        ));
    }

    #[test]
    fn handoff_file_roundtrip_and_validation() {
        let dir = TempDir::new();
        let install_dir = dir.path().join("install");
        let backup_dir = install_dir.join(UPDATE_DIR_NAME).join("backup-4242-0");
        fs::create_dir_all(&backup_dir).unwrap();
        let path = backup_dir.join(HANDOFF_FILE_NAME);
        let original = Handoff {
            old_version: "0.1.0".into(),
            new_version: "0.2.0".into(),
            old_pid: 4242,
            backup_dir: backup_dir.clone(),
            ready_event: format!("{READY_EVENT_PREFIX}4242-1"),
            restore: None,
            card_stage: None,
        };
        write_handoff(&path, &original, &install_dir).unwrap();
        let loaded = read_handoff(&path, &install_dir).unwrap();
        assert_eq!(loaded, original);
        assert_eq!(loaded.initial_card_stage(), HandoffCardStage::Restarting);
        let legacy_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(legacy_json.get("card_stage").is_none());

        // 模拟旧版 Reader 的字段集：新版新增可选字段须被旧版忽略。
        #[derive(Debug, PartialEq, Eq, Deserialize)]
        struct LegacyHandoff {
            old_version: String,
            new_version: String,
            old_pid: u32,
            backup_dir: PathBuf,
            ready_event: String,
            #[serde(default)]
            restore: Option<RestartPresentation>,
        }
        let modern = Handoff {
            card_stage: Some(HandoffCardStage::Installing),
            ..original.clone()
        };
        write_handoff(&path, &modern, &install_dir).unwrap();
        let loaded = read_handoff(&path, &install_dir).unwrap();
        assert_eq!(loaded.initial_card_stage(), HandoffCardStage::Installing);
        assert_eq!(loaded, modern);
        assert_eq!(
            serde_json::from_slice::<LegacyHandoff>(&fs::read(&path).unwrap()).unwrap(),
            LegacyHandoff {
                old_version: original.old_version.clone(),
                new_version: original.new_version.clone(),
                old_pid: original.old_pid,
                backup_dir: original.backup_dir.clone(),
                ready_event: original.ready_event.clone(),
                restore: original.restore,
            }
        );

        // 非法字段被拒：old_pid 为 0、相对路径、含 `..`、父目录不对、目录名不匹配、安装目录不对、事件前缀不对。
        let other_dir = dir.path().join("other");
        let victim_dir = other_dir.join(UPDATE_DIR_NAME).join("backup-4242-0");
        fs::create_dir_all(&victim_dir).unwrap();
        let invalid_cases = [
            Handoff {
                old_pid: 0,
                ..original.clone()
            },
            Handoff {
                backup_dir: PathBuf::from(r".pikatok-update\backup-4242-0"),
                ..original.clone()
            },
            Handoff {
                backup_dir: install_dir
                    .join(UPDATE_DIR_NAME)
                    .join("..")
                    .join(UPDATE_DIR_NAME)
                    .join("backup-4242-0"),
                ..original.clone()
            },
            Handoff {
                backup_dir: install_dir.join("other").join("backup-4242-0"),
                ..original.clone()
            },
            Handoff {
                backup_dir: install_dir.join(UPDATE_DIR_NAME).join("backup-abc-0"),
                ..original.clone()
            },
            Handoff {
                backup_dir: victim_dir.clone(),
                ..original.clone()
            },
            Handoff {
                ready_event: r"Local\other-event-1".into(),
                ..original.clone()
            },
        ];

        for bad in invalid_cases {
            assert!(matches!(
                write_handoff(&path, &bad, &install_dir),
                Err(InstallError::InvalidHandoff { .. })
            ));
            // 绕过 write_handoff 直接落盘，验证 read_handoff 与 cleanup_backup 同样拒绝且不删目录。
            fs::write(&path, serde_json::to_vec(&bad).unwrap()).unwrap();
            assert!(matches!(
                read_handoff(&path, &install_dir),
                Err(InstallError::InvalidHandoff { .. })
            ));
        }

        // 删除备份前再次校验，越界路径不会被删除。
        let malicious = Handoff {
            old_pid: u32::MAX - 3,
            backup_dir: victim_dir.clone(),
            ..original
        };
        assert!(matches!(
            cleanup_backup(&malicious, &install_dir),
            Err(InstallError::InvalidHandoff { .. })
        ));
        assert!(victim_dir.exists());
    }

    #[test]
    fn handoff_ready_signal_succeeds_and_cleanup_removes_backup() {
        let f = Fixture::new();
        let receipt = install(&f.package_dir, &f.install_dir, &f.backup_dir).unwrap();

        let handoff = handoff_and_launch_with(
            &receipt,
            "0.1.0",
            "0.2.0",
            Duration::from_secs(5),
            |new_exe, handoff_path| {
                assert_eq!(new_exe, f.install_dir.join(EXE_NAME));
                let handoff_path = handoff_path.to_path_buf();
                let install_dir = f.install_dir.clone();
                thread::spawn(move || {
                    let loaded = read_handoff(&handoff_path, &install_dir).unwrap();
                    let event = create_named_event(&loaded.ready_event).unwrap();
                    assert!(!wait_for_handle(&event, Duration::ZERO).unwrap());
                    signal_ready(&loaded).unwrap();
                });
                Ok(None)
            },
        )
        .unwrap();

        assert_eq!(handoff.old_version, "0.1.0");
        assert_eq!(handoff.new_version, "0.2.0");
        assert_eq!(handoff.backup_dir, f.backup_dir);
        assert_eq!(handoff.card_stage, Some(HandoffCardStage::Installing));

        // 模拟旧进程已退出：使用一个不存在的 PID 触发立即清理备份目录。
        let exited = Handoff {
            old_pid: u32::MAX - 3,
            ..handoff
        };
        wait_for_old_exit_with_timeout(&exited, &f.install_dir, Duration::from_secs(1)).unwrap();
        cleanup_fixture(&f.install_dir, NEW_INVENTORY).unwrap();
        assert!(!f.install_dir.join(UPDATE_DIR_NAME).exists());
    }

    const OLD_INVENTORY: &[(&str, &[u8])] = &[
        ("prices.json", b"old-prices"),
        ("plugins/example/plugin.toml", b"old-plugin"),
    ];
    const NEW_INVENTORY: &[(&str, &[u8])] = &[
        ("prices.json", b"new-prices"),
        ("plugins/example/plugin.toml", b"new-plugin"),
    ];

    fn cleanup_fixture(install: &Path, inventory: &[(&str, &[u8])]) -> Result<(), InstallError> {
        cleanup_with(install, || {
            verify_inventory(install, &install.join(EXE_NAME), inventory)
        })
    }

    #[test]
    fn startup_cleans_only_update_root_and_rejects_incomplete_install() {
        let f = Fixture::new();
        let root = f.install_dir.join(UPDATE_DIR_NAME);
        let builtin = f.install_dir.join(BUILTIN_DIR);
        let plugin = builtin.join("plugins/example/plugin.toml");
        let user_file = f.install_dir.join("data").join("user.fixture");
        fs::write(&user_file, b"preserve").unwrap();
        fs::write(&plugin, b"old").unwrap();
        assert!(cleanup_fixture(&f.install_dir, OLD_INVENTORY).is_err());
        assert!(root.exists());
        fs::write(&plugin, b"bad-plugin").unwrap(); // 同长度损坏也须保留备份。
        assert!(cleanup_fixture(&f.install_dir, OLD_INVENTORY).is_err());
        assert!(root.exists());
        fs::remove_file(&plugin).unwrap();
        assert!(cleanup_fixture(&f.install_dir, OLD_INVENTORY).is_err());
        assert!(root.exists());
        fs::write(plugin, b"old-plugin").unwrap();
        fs::write(f.install_dir.join(EXE_NAME), []).unwrap();
        assert!(cleanup_fixture(&f.install_dir, OLD_INVENTORY).is_err());
        assert!(root.exists());
        fs::write(f.install_dir.join(EXE_NAME), b"old-exe").unwrap();
        assert!(
            verify_inventory(&f.install_dir, &f.package_dir.join(EXE_NAME), OLD_INVENTORY).is_err()
        );
        cleanup_fixture(&f.install_dir, OLD_INVENTORY).unwrap();
        assert!(!root.exists());
        assert_eq!(fs::read(user_file).unwrap(), b"preserve");
    }

    #[test]
    fn handoff_timeout_rolls_back_installation() {
        let f = Fixture::new();
        let receipt = install(&f.package_dir, &f.install_dir, &f.backup_dir).unwrap();

        let err = handoff_and_launch_with(
            &receipt,
            "0.1.0",
            "0.2.0",
            Duration::from_millis(80),
            |_new_exe, _handoff_path| Ok(None),
        )
        .unwrap_err();

        assert!(
            matches!(err, InstallError::ReadyTimeout { .. }),
            "unexpected error: {err}"
        );
        assert_eq!(err.rollback_status(), RollbackStatus::RolledBack);
        // 超时后自动回滚到旧版本。
        assert_eq!(fs::read(f.install_dir.join(EXE_NAME)).unwrap(), b"old-exe");
        assert_eq!(
            fs::read(f.install_dir.join(BUILTIN_DIR).join("prices.json")).unwrap(),
            b"old-prices"
        );
    }
}
