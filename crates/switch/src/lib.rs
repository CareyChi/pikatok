//! 提供命令行客户端配置切换。

mod apply;
mod claude;
mod codex;
mod content;
mod file;
mod target;

pub use apply::{PendingSwitch, prepare_switch};
pub use file::{ConfigFile, detect_external_change, read_config, write_config};
pub use target::Target;

use std::path::PathBuf;

use thiserror::Error;

/// 配置切换错误。出错时原配置文件保持不变。
#[derive(Debug, Error)]
pub enum SwitchError {
    #[error("未知的切换目标 {0:?}")]
    UnknownTarget(String),
    #[error("读写 {path:?} 失败: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("配置文件 {0:?} 为只读")]
    ReadOnly(PathBuf),
    #[error("配置文件 {0:?} 在读取后被修改")]
    ChangedSinceRead(PathBuf),
    #[error("配置文件 {path:?} 解析失败: {detail}")]
    Parse { path: PathBuf, detail: String },
    #[error("配置属于 {profile:?}，不能写入 {target:?}")]
    TargetMismatch {
        profile: String,
        target: &'static str,
    },
    #[error("自定义接口配置缺少密钥")]
    MissingSecret,
    #[error("配置的 {0} 无效")]
    InvalidProfile(String),
}
