//! 按目标生成切换后的配置内容。

use std::{collections::BTreeMap, path::Path};

use model::Profile;
use serde_json::{Map, Value};

use crate::{SwitchError, Target, claude, codex};

/// 自定义接口配置要写入的值；官方登录没有这些值。
pub(crate) struct Custom<'a> {
    pub name: &'a str,
    pub base_url: &'a str,
    pub secret: &'a str,
    /// 键取自 [`Target::model_keys`]。
    pub models: BTreeMap<&'a str, &'a str>,
    pub extra: &'a Map<String, Value>,
}

/// 生成结果。内容含密钥，不实现 `Debug`。
pub(crate) struct Generated {
    pub content: String,
    pub written_keys: Vec<String>,
}

/// 在现有内容上删除受管理的键并写入 `profile` 的键。
///
/// `previous_keys` 是该目标上一条切换记录的 `written_keys`。
pub(crate) fn generate(
    target: Target,
    path: &Path,
    existing: Option<&[u8]>,
    profile: &Profile,
    secret: Option<&str>,
    previous_keys: &[String],
) -> Result<Generated, SwitchError> {
    let custom = custom(target, profile, secret)?;
    let mut generated = match target {
        Target::ClaudeCode => claude::generate(path, existing, custom.as_ref(), previous_keys)?,
        Target::Codex => codex::generate(path, existing, custom.as_ref(), previous_keys)?,
    };
    // 原文件使用 CRLF 换行时保持一致。
    if existing.is_some_and(|content| content.windows(2).any(|pair| pair == b"\r\n")) {
        generated.content = generated
            .content
            .replace("\r\n", "\n")
            .replace('\n', "\r\n");
    }
    Ok(generated)
}

/// `base_url` 为空表示官方登录，返回 `None`。
fn custom<'a>(
    target: Target,
    profile: &'a Profile,
    secret: Option<&'a str>,
) -> Result<Option<Custom<'a>>, SwitchError> {
    let Some(base_url) = profile.base_url.as_deref().filter(|url| !url.is_empty()) else {
        return Ok(None);
    };
    // 缺密钥时客户端可能把官方登录凭据发给自定义接口，不写入。
    let secret = secret
        .filter(|secret| !secret.is_empty())
        .ok_or(SwitchError::MissingSecret)?;
    let models = object(&profile.models, "models")?
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .filter(|_| target.model_keys().contains(&key.as_str()))
                .map(|model| (key.as_str(), model))
                .ok_or_else(|| SwitchError::InvalidProfile(format!("models.{key}")))
        })
        .collect::<Result<_, _>>()?;
    Ok(Some(Custom {
        name: &profile.name,
        base_url,
        secret,
        models,
        extra: object(&profile.extra, "extra")?,
    }))
}

fn object<'a>(value: &'a Value, field: &str) -> Result<&'a Map<String, Value>, SwitchError> {
    value
        .as_object()
        .ok_or_else(|| SwitchError::InvalidProfile(field.to_owned()))
}

/// `detail` 不得包含文件内容，文件中有密钥。
pub(crate) fn parse_error(path: &Path, detail: impl Into<String>) -> SwitchError {
    SwitchError::Parse {
        path: path.to_owned(),
        detail: detail.into(),
    }
}
