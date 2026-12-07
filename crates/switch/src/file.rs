//! 配置文件的读取、摘要、备份与原子替换。

use std::{
    ffi::OsString,
    fmt,
    fs::{self, File, OpenOptions, Permissions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use jiff::Timestamp;
use model::SwitchLogEntry;
use sha2::{Digest, Sha256};

use crate::{SwitchError, Target};

const BACKUPS_PER_TARGET: usize = 20;

/// 一次读取到的配置文件。写入时以它为基准，期间被他人改动则拒绝写入。
#[derive(Clone, PartialEq, Eq)]
pub struct ConfigFile {
    path: PathBuf,
    /// 实际读写的文件：`path` 为符号链接时是链接指向的文件。
    resolved: PathBuf,
    content: Option<Vec<u8>>,
}

// 内容含密钥，不进入调试输出。
impl fmt::Debug for ConfigFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConfigFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl ConfigFile {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// 文件内容；文件不存在时为 `None`。
    pub fn content(&self) -> Option<&[u8]> {
        self.content.as_deref()
    }

    /// 内容的 SHA-256 十六进制摘要；文件不存在时为空串。
    pub fn digest(&self) -> String {
        self.content.as_deref().map_or_else(String::new, digest)
    }
}

fn digest(content: &[u8]) -> String {
    Sha256::digest(content)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> SwitchError {
    let path = path.to_owned();
    move |source| SwitchError::Io { path, source }
}

/// 读取配置文件。文件不存在不是错误，指向不存在文件的符号链接是错误。
pub fn read_config(path: &Path) -> Result<ConfigFile, SwitchError> {
    let is_symlink = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata.is_symlink(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(io_error(path)(error)),
    };
    let resolved = if is_symlink {
        fs::canonicalize(path).map_err(io_error(path))?
    } else {
        path.to_owned()
    };
    let content = match fs::read(&resolved) {
        Ok(content) => Some(content),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !is_symlink => None,
        Err(error) => return Err(io_error(path)(error)),
    };
    Ok(ConfigFile {
        path: path.to_owned(),
        resolved,
        content,
    })
}

/// 比对当前文件与上次切换后记录的摘要。
///
/// 不一致时返回应追加到 `switch_log` 的“外部修改”记录；没有上次记录或摘要一致时返回
/// `None`。该记录沿用上次的 `written_keys`，使下次切换仍能删除这些键。
pub fn detect_external_change(
    latest: Option<&SwitchLogEntry>,
    file: &ConfigFile,
    now: Timestamp,
) -> Option<SwitchLogEntry> {
    let latest = latest?;
    let current = file.digest();
    (latest.hash_after != current).then(|| SwitchLogEntry {
        target: latest.target.clone(),
        profile_id: None,
        ts: now,
        hash_before: latest.hash_after.clone(),
        hash_after: current,
        written_keys: latest.written_keys.clone(),
    })
}

/// 原文件不存在时新建配置文件的权限。内容含密钥，Unix 上只允许属主读写。
#[cfg(unix)]
fn new_file_permissions() -> Option<Permissions> {
    use std::os::unix::fs::PermissionsExt;

    Some(Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn new_file_permissions() -> Option<Permissions> {
    None
}

/// 以 `content` 替换配置文件，返回写入后的摘要。
///
/// 原文件存在时先备份到 `<data_dir>/backups/<目标>/<时间>.bak`，每个目标保留最近
/// 20 份；随后写临时文件、刷盘、原子替换。任一步失败时原文件保持不变。
pub fn write_config(
    file: &ConfigFile,
    content: &[u8],
    data_dir: &Path,
    target: Target,
    now: Timestamp,
) -> Result<String, SwitchError> {
    if read_config(&file.path)? != *file {
        return Err(SwitchError::ChangedSinceRead(file.path.clone()));
    }
    let permissions = match &file.content {
        Some(_) => Some(
            fs::metadata(&file.resolved)
                .map_err(io_error(&file.path))?
                .permissions(),
        ),
        None => new_file_permissions(),
    };
    if permissions.as_ref().is_some_and(Permissions::readonly) {
        return Err(SwitchError::ReadOnly(file.path.clone()));
    }
    if let Some(original) = &file.content {
        let directory = data_dir.join("backups").join(target.as_str());
        back_up(original, permissions.as_ref(), &directory, now).map_err(io_error(&directory))?;
    }
    if let Some(parent) = file.resolved.parent() {
        fs::create_dir_all(parent).map_err(io_error(parent))?;
    }
    replace_file(&file.resolved, permissions.as_ref(), now, |output| {
        output.write_all(content)
    })
    .map_err(io_error(&file.path))?;
    Ok(digest(content))
}

fn back_up(
    content: &[u8],
    permissions: Option<&Permissions>,
    directory: &Path,
    now: Timestamp,
) -> io::Result<()> {
    fs::create_dir_all(directory)?;
    let name = OsString::from(format!("{}.bak", now.strftime("%Y%m%dT%H%M%S%.9fZ")));
    write_new(&directory.join(&name), permissions, |output| {
        output.write_all(content)
    })?;

    let mut older = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let other = entry.file_name();
        if other != name && other.to_str().is_some_and(is_backup_name) {
            older.push(entry.path());
        }
    }
    older.sort_unstable();
    // 本次备份始终保留，即使时钟回拨使它的名字排在前面。
    let excess = older.len().saturating_sub(BACKUPS_PER_TARGET - 1);
    for path in older.into_iter().take(excess) {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// 是否为 `back_up` 生成的文件名，轮转只删除这类文件。
fn is_backup_name(name: &str) -> bool {
    const SHAPE: &[u8] = b"00000000T000000.000000000Z.bak";
    name.len() == SHAPE.len()
        && name.bytes().zip(SHAPE).all(|(byte, &expected)| {
            if expected == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == expected
            }
        })
}

/// 在同一目录写临时文件并刷盘，再原子替换 `path`。
fn replace_file(
    path: &Path,
    permissions: Option<&Permissions>,
    now: Timestamp,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(
        ".pikatok-{}-{}.tmp",
        std::process::id(),
        now.as_nanosecond()
    ));
    let temporary = PathBuf::from(name);
    write_new(&temporary, permissions, write)?;
    fs::rename(&temporary, path).inspect_err(|_| {
        // 清理失败不掩盖替换失败的原因。
        let _ = fs::remove_file(&temporary);
    })
}

/// 新建文件、写入并刷盘；先设权限再写内容。失败时删除未写完的文件。
fn write_new(
    path: &Path,
    permissions: Option<&Permissions>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = permissions
        .map_or(Ok(()), |permissions| {
            file.set_permissions(permissions.clone())
        })
        .and_then(|()| write(&mut file))
        .and_then(|()| file.sync_all());
    drop(file);
    result.inspect_err(|_| {
        // 清理失败不掩盖写入失败的原因。
        let _ = fs::remove_file(path);
    })
}

#[cfg(test)]
#[path = "file_tests.rs"]
pub(crate) mod tests;
