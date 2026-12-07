//! 自填密钥的存取，只经系统凭据管理器（architecture.md §6.2、§7.1）。

use std::fmt;

use keyring::Entry;

/// 本程序在系统凭据管理器中的服务名；条目名即账户 `secret_refs` 中的值。
const SERVICE: &str = "pikatok";

/// 密钥或可能含密钥的表单值；`Debug` 不显示内容。
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// 系统凭据管理器错误。不保留平台错误原文：部分平台错误附带密钥字节。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SecretError {
    #[error("系统密钥服务不可用")]
    Unavailable,
    #[error("密钥超出系统凭据管理器的长度限制")]
    TooLong,
    #[error("系统凭据管理器中的条目无效")]
    InvalidEntry,
}

pub trait SecretStore: Send + Sync {
    fn set(&self, name: &str, secret: &Secret) -> Result<(), SecretError>;
    /// 仅当条目不存在时返回 `Ok(None)`。
    fn get(&self, name: &str) -> Result<Option<Secret>, SecretError>;
    /// 条目不存在视为已删除。
    fn delete(&self, name: &str) -> Result<(), SecretError>;
}

/// Windows 凭据管理器或 Linux Secret Service。
pub struct SystemSecretStore;

impl SecretStore for SystemSecretStore {
    fn set(&self, name: &str, secret: &Secret) -> Result<(), SecretError> {
        entry(name)?
            .set_password(secret.expose())
            .map_err(|error| classify(&error))
    }

    fn get(&self, name: &str) -> Result<Option<Secret>, SecretError> {
        match entry(name)?.get_password() {
            Ok(value) => Ok(Some(Secret(value))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(classify(&error)),
        }
    }

    fn delete(&self, name: &str) -> Result<(), SecretError> {
        match entry(name)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(classify(&error)),
        }
    }
}

/// 额度引擎查询时按条目名读取。
impl quota::SecretStore for SystemSecretStore {
    fn read(&self, name: &str) -> Result<Option<String>, quota::SecretError> {
        match self.get(name) {
            Ok(secret) => Ok(secret.map(|secret| secret.0)),
            Err(_) => Err(quota::SecretError),
        }
    }
}

fn entry(name: &str) -> Result<Entry, SecretError> {
    Entry::new(SERVICE, name).map_err(|error| classify(&error))
}

fn classify(error: &keyring::Error) -> SecretError {
    match error {
        keyring::Error::PlatformFailure(_) | keyring::Error::NoStorageAccess(_) => {
            SecretError::Unavailable
        }
        keyring::Error::TooLong(..) => SecretError::TooLong,
        _ => SecretError::InvalidEntry,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_errors_do_not_carry_secret_bytes() {
        assert_eq!(
            format!("{:?}", Secret::new("fictional-secret")),
            "Secret(..)"
        );

        let error = classify(&keyring::Error::BadEncoding(b"fictional-secret".to_vec()));
        assert_eq!(error, SecretError::InvalidEntry);
        assert!(!format!("{error} {error:?}").contains("fictional"));
        let missing_service = keyring::Error::NoStorageAccess("fictional".into());
        assert_eq!(classify(&missing_service), SecretError::Unavailable);
    }
}
