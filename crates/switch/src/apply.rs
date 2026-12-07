//! 一次切换：读取与外部修改检测，确认后生成并写入。

use std::path::Path;

use jiff::Timestamp;
use model::{Profile, SwitchLogEntry};

use crate::{
    ConfigFile, SwitchError, Target, content, detect_external_change, read_config, write_config,
};

/// 已读取配置文件、尚未写入的切换。
#[derive(Debug)]
pub struct PendingSwitch {
    target: Target,
    file: ConfigFile,
    previous_keys: Vec<String>,
    external_change: Option<SwitchLogEntry>,
}

/// 读取 `config_path` 并与该目标的上一条切换记录 `latest` 比对。
pub fn prepare_switch(
    target: Target,
    config_path: &Path,
    latest: Option<&SwitchLogEntry>,
    now: Timestamp,
) -> Result<PendingSwitch, SwitchError> {
    let file = read_config(config_path)?;
    let external_change = detect_external_change(latest, &file, now);
    Ok(PendingSwitch {
        target,
        file,
        previous_keys: latest.map_or_else(Vec::new, |entry| entry.written_keys.clone()),
        external_change,
    })
}

impl PendingSwitch {
    /// 文件在上次切换后被外部修改时，应追加到 `switch_log` 的记录。
    ///
    /// 调用方落库该记录并提示用户；用户选择继续后再调用 [`Self::apply`]。
    pub fn external_change(&self) -> Option<&SwitchLogEntry> {
        self.external_change.as_ref()
    }

    /// 写入 `profile`，返回应追加到 `switch_log` 的记录。
    ///
    /// `profile.base_url` 为空表示官方登录，此时不使用 `secret`；否则 `secret` 是
    /// `profile.secret_ref` 指向的密钥。读取之后文件又被改动时返回
    /// [`SwitchError::ChangedSinceRead`]。出错时原文件保持不变。
    pub fn apply(
        &self,
        profile: &Profile,
        secret: Option<&str>,
        data_dir: &Path,
        now: Timestamp,
    ) -> Result<SwitchLogEntry, SwitchError> {
        if profile.target != self.target.as_str() {
            return Err(SwitchError::TargetMismatch {
                profile: profile.target.clone(),
                target: self.target.as_str(),
            });
        }
        let generated = content::generate(
            self.target,
            self.file.path(),
            self.file.content(),
            profile,
            secret,
            &self.previous_keys,
        )?;
        let hash_after = write_config(
            &self.file,
            generated.content.as_bytes(),
            data_dir,
            self.target,
            now,
        )?;
        Ok(SwitchLogEntry {
            target: profile.target.clone(),
            profile_id: Some(profile.id),
            ts: now,
            hash_before: self.file.digest(),
            hash_after,
            written_keys: generated.written_keys,
        })
    }
}

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
