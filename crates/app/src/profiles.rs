//! 配置的应用侧（dev-ui.md U13、dev-core.md §8.1）：保存、删除、排序与切换。

use std::{
    io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    thread,
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::Timestamp;
use model::{Profile, WriteRequest};
use plugin::Environment;
use serde_json::{Map, Value};
use store::{ChangeSignal, StoreError, open_read_only, query_latest_switch, query_profiles};
use switch::{PendingSwitch, SwitchError, Target, prepare_switch};

use crate::secrets::{Secret, SecretError, SecretStore};

#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Secret(#[from] SecretError),
    #[error(transparent)]
    Switch(#[from] SwitchError),
    #[error("写线程已关闭")]
    WriterClosed,
    #[error("配置 {0} 不存在")]
    NotFound(i64),
}

/// 添加或编辑配置时提交的内容。
#[derive(Debug, Clone)]
pub struct ProfileForm {
    /// 0 表示新建。
    pub id: i64,
    pub target: Target,
    pub name: String,
    /// `None` 表示官方登录，此时不保存密钥、模型与额外项。
    pub base_url: Option<String>,
    /// 新密钥；`None` 沿用已保存的值。
    pub secret: Option<Secret>,
    pub models: Map<String, Value>,
    pub extra: Map<String, Value>,
    pub multiplier_ppm: u32,
}

/// 配置列表与各目标当前生效的配置。
#[derive(Debug, Clone, Default)]
pub struct ProfileList {
    /// 按 `sort`、`id` 排列。
    pub profiles: Vec<Profile>,
    /// 各目标最近一条切换记录指向的配置，与 [`Target::ALL`] 一一对应。
    pub current: [Option<i64>; Target::ALL.len()],
}

/// 发起切换的结果。
pub enum SwitchStep {
    Done,
    /// 配置文件在上次切换后被外部修改，记录已落库。用户选择继续时交给
    /// [`Profiles::resume_switch`]。
    ExternalChange(Box<PendingSwitch>),
}

/// 把写线程的变更信号分成两路：原样转给后续的全部信号，以及配置与切换记录的写入确认。
/// 写线程退出后两路随之关闭。
pub fn split_profile_signals(
    signals: Receiver<ChangeSignal>,
) -> io::Result<(Receiver<ChangeSignal>, Receiver<()>)> {
    let (forward, forwarded) = unbounded();
    let (confirmed, confirmations) = unbounded();
    thread::Builder::new()
        .name("pikatok-profile-signals".into())
        .spawn(move || {
            for signal in signals {
                // 任一接收方关闭后，另一路仍须继续转发。
                if matches!(
                    signal,
                    ChangeSignal::ProfileChanged { .. } | ChangeSignal::SwitchLogged { .. }
                ) {
                    let _ = confirmed.send(());
                }
                let _ = forward.send(signal);
            }
        })?;
    Ok((forwarded, confirmations))
}

/// `profiles` 与 `switch_log` 的唯一写入入口：逐条提交并等写线程确认。
///
/// 持有写请求发送端，须在 `WriterHandle::join` 之前丢弃。方法会读写文件与系统凭据管理器，
/// 不在界面线程调用。
pub struct Profiles {
    data_dir: PathBuf,
    db_path: PathBuf,
    writer: Sender<WriteRequest>,
    confirmations: Receiver<()>,
    secrets: Box<dyn SecretStore>,
    env: Environment,
}

impl Profiles {
    /// `confirmations` 来自 [`split_profile_signals`]。
    pub fn new(
        data_dir: PathBuf,
        db_path: PathBuf,
        writer: Sender<WriteRequest>,
        confirmations: Receiver<()>,
        secrets: Box<dyn SecretStore>,
        env: Environment,
    ) -> Self {
        Self {
            data_dir,
            db_path,
            writer,
            confirmations,
            secrets,
            env,
        }
    }

    pub fn list(&self) -> Result<ProfileList, ProfileError> {
        let connection = open_read_only(&self.db_path)?;
        let mut current = [None; Target::ALL.len()];
        for (slot, target) in current.iter_mut().zip(Target::ALL) {
            *slot = query_latest_switch(&connection, target.as_str())?
                .and_then(|entry| entry.profile_id);
        }
        Ok(ProfileList {
            profiles: query_profiles(&connection)?,
            current,
        })
    }

    /// 先把新密钥写入新条目，配置提交后再删旧条目。返回旧条目的删除错误（配置已保存）。
    pub fn save(&mut self, form: ProfileForm) -> Result<Option<SecretError>, ProfileError> {
        let profiles = query_profiles(&open_read_only(&self.db_path)?)?;
        // 写线程不接受更新不存在的配置。
        let existing = match form.id {
            0 => None,
            id => Some(
                profiles
                    .iter()
                    .find(|profile| profile.id == id && profile.target == form.target.as_str())
                    .ok_or(ProfileError::NotFound(id))?,
            ),
        };
        let sort = existing.map_or_else(
            || {
                profiles
                    .iter()
                    .filter(|profile| profile.target == form.target.as_str())
                    .map(|profile| profile.sort + 1)
                    .max()
                    .unwrap_or(0)
            },
            |profile| profile.sort,
        );
        let old_ref = existing.and_then(|profile| profile.secret_ref.clone());

        let mut written = None;
        let secret_ref = match (&form.base_url, &form.secret) {
            (None, _) => None,
            (Some(_), None) => old_ref.clone(),
            (Some(_), Some(secret)) => {
                let name = entry_name(form.target);
                self.secrets.set(&name, secret)?;
                written = Some(name.clone());
                Some(name)
            }
        };
        let custom = form.base_url.is_some();
        let request = WriteRequest::ProfileSave(Profile {
            id: form.id,
            target: form.target.as_str().to_owned(),
            name: form.name,
            base_url: form.base_url,
            secret_ref: secret_ref.clone(),
            models: Value::Object(if custom { form.models } else { Map::new() }),
            extra: Value::Object(if custom { form.extra } else { Map::new() }),
            multiplier_ppm: form.multiplier_ppm,
            sort,
        });
        if let Err(error) = self.commit(request) {
            // 撤销本次已写入的条目；返回提交错误，撤销失败另行输出。
            if let Some(name) = written
                && let Err(discard) = self.secrets.delete(&name)
            {
                eprintln!("撤销密钥条目失败：{discard}");
            }
            return Err(error);
        }

        Ok(old_ref
            .filter(|old| secret_ref.as_ref() != Some(old))
            .and_then(|old| self.secrets.delete(&old).err()))
    }

    /// 先删密钥再删配置：任一步失败配置仍在列表中，可再次删除。配置已不存在时什么都不做。
    pub fn delete(&mut self, id: i64) -> Result<(), ProfileError> {
        let profiles = query_profiles(&open_read_only(&self.db_path)?)?;
        let Some(profile) = profiles.into_iter().find(|profile| profile.id == id) else {
            return Ok(());
        };
        if let Some(name) = &profile.secret_ref {
            self.secrets.delete(name)?;
        }
        self.commit(WriteRequest::ProfileDelete { id })
    }

    /// 在同一目标内上移或下移一位，并重写该目标的 `sort`；已在端点时什么都不做。
    pub fn move_profile(&mut self, id: i64, up: bool) -> Result<(), ProfileError> {
        let mut profiles = query_profiles(&open_read_only(&self.db_path)?)?;
        let target = profiles
            .iter()
            .find(|profile| profile.id == id)
            .ok_or(ProfileError::NotFound(id))?
            .target
            .clone();
        profiles.retain(|profile| profile.target == target);
        let from = profiles
            .iter()
            .position(|profile| profile.id == id)
            .ok_or(ProfileError::NotFound(id))?;
        let to = if up {
            from.checked_sub(1)
        } else {
            Some(from + 1)
        };
        let Some(to) = to.filter(|&to| to < profiles.len()) else {
            return Ok(());
        };
        profiles.swap(from, to);
        for (sort, mut profile) in (0..).zip(profiles) {
            if profile.sort != sort {
                profile.sort = sort;
                self.commit(WriteRequest::ProfileSave(profile))?;
            }
        }
        Ok(())
    }

    /// 读取配置文件并比对上次切换；没有外部修改时直接写入。
    pub fn begin_switch(&mut self, id: i64) -> Result<SwitchStep, ProfileError> {
        let connection = open_read_only(&self.db_path)?;
        let target: Target = query_profiles(&connection)?
            .iter()
            .find(|profile| profile.id == id)
            .ok_or(ProfileError::NotFound(id))?
            .target
            .parse()?;
        let latest = query_latest_switch(&connection, target.as_str())?;
        let pending = prepare_switch(
            target,
            &self.config_path(target),
            latest.as_ref(),
            Timestamp::now(),
        )?;
        if let Some(record) = pending.external_change() {
            self.commit(WriteRequest::SwitchLog(record.clone()))?;
            return Ok(SwitchStep::ExternalChange(Box::new(pending)));
        }
        self.resume_switch(id, &pending)?;
        Ok(SwitchStep::Done)
    }

    /// 取密钥、写入配置文件并记录本次切换。
    pub fn resume_switch(&mut self, id: i64, pending: &PendingSwitch) -> Result<(), ProfileError> {
        let profile = query_profiles(&open_read_only(&self.db_path)?)?
            .into_iter()
            .find(|profile| profile.id == id)
            .ok_or(ProfileError::NotFound(id))?;
        let secret = match (&profile.base_url, &profile.secret_ref) {
            (Some(_), Some(name)) => self.secrets.get(name)?,
            _ => None,
        };
        let entry = pending.apply(
            &profile,
            secret.as_ref().map(Secret::expose),
            &self.data_dir,
            Timestamp::now(),
        )?;
        self.commit(WriteRequest::SwitchLog(entry))
    }

    /// 切换时写入的配置文件位置。
    pub fn config_path(&self, target: Target) -> PathBuf {
        target.config_path(
            |name| self.env.variables.get(name).map(Into::into),
            &self.env.home,
        )
    }

    fn commit(&self, request: WriteRequest) -> Result<(), ProfileError> {
        self.writer
            .send(request)
            .map_err(|_| ProfileError::WriterClosed)?;
        self.confirmations
            .recv()
            .map_err(|_| ProfileError::WriterClosed)
    }
}

/// 每次使用新的条目名，使编辑配置时旧密钥在提交前保持不变（data-model.md `profiles`）。
fn entry_name(target: Target) -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    format!(
        "profile/{}/{:x}-{:x}",
        target.as_str(),
        Timestamp::now().as_nanosecond(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}
