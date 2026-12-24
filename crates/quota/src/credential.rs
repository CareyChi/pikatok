use std::{
    collections::BTreeMap,
    fmt,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};

use jiff::Timestamp;
use model::QuotaErrorKind;
use plugin::{
    Credential, CredentialFormat, CredentialSource, DeltaState, Environment, OperatingSystem,
    ResolvedRoot, RootError, Scope, Value, eval_expr, expand_template, safe_join,
};
use serde_json::{Value as Json, value::RawValue};

const MAX_CREDENTIAL_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("凭据缺失")]
    Missing,
    #[error("凭据已过期")]
    Expired,
    #[error("凭据来源无效或超出访问声明")]
    InvalidSource,
    #[error("无法读取凭据")]
    Read,
    #[error("凭据内容无效")]
    InvalidContent,
}

impl From<CredentialError> for QuotaErrorKind {
    fn from(error: CredentialError) -> Self {
        match error {
            CredentialError::Expired => Self::CredentialExpired,
            _ => Self::CredentialMissing,
        }
    }
}

/// 一次查询中从凭据提取的字段。
pub struct CredentialValues(BTreeMap<String, String>);

impl CredentialValues {
    pub fn get(&self, field: &str) -> Option<&str> {
        self.0.get(field).map(String::as_str)
    }
}

impl fmt::Debug for CredentialValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CredentialValues { .. }")
    }
}

/// 本地只读访问接口。仅当文件或条目不存在时返回 `Ok(None)`。
pub trait CredentialReader {
    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, CredentialError>;
    fn read_keychain(
        &self,
        service: &str,
        account: Option<&str>,
    ) -> Result<Option<Vec<u8>>, CredentialError>;
}

pub struct SystemCredentialReader;

impl CredentialReader for SystemCredentialReader {
    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, CredentialError> {
        let Some(metadata) = present(fs::metadata(path))? else {
            return Ok(None);
        };
        if !metadata.is_file() {
            return Err(CredentialError::InvalidSource);
        }
        let Some(file) = present(File::open(path))? else {
            return Ok(None);
        };
        let mut content = Vec::new();
        file.take(MAX_CREDENTIAL_BYTES as u64 + 1)
            .read_to_end(&mut content)
            .map_err(|_| CredentialError::Read)?;
        Ok(Some(content))
    }

    #[cfg(target_os = "macos")]
    fn read_keychain(
        &self,
        service: &str,
        account: Option<&str>,
    ) -> Result<Option<Vec<u8>>, CredentialError> {
        use keyring::{
            credential::CredentialApi,
            macos::{MacCredential, MacKeychainDomain},
        };

        if service.is_empty() || account == Some("") {
            return Err(CredentialError::InvalidSource);
        }
        // 钥匙串以空账户匹配该服务下的条目，仅在清单省略账户时使用。
        let entry = MacCredential {
            domain: MacKeychainDomain::User,
            service: service.to_owned(),
            account: account.unwrap_or_default().to_owned(),
        };
        match entry.get_secret() {
            Ok(content) => Ok(Some(content)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(CredentialError::Read),
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn read_keychain(&self, _: &str, _: Option<&str>) -> Result<Option<Vec<u8>>, CredentialError> {
        Err(CredentialError::InvalidSource)
    }
}

/// 从已启用插件的清单和已解析根目录读取一次凭据。
pub fn read_credential(
    credential: &Credential,
    roots: &[ResolvedRoot],
    env: &Environment,
    reader: &dyn CredentialReader,
    now: Timestamp,
) -> Result<CredentialValues, CredentialError> {
    for source in &credential.from {
        if let Some(content) = read_source(source, roots, env, reader)? {
            return extract(credential, &content, now);
        }
    }
    Err(CredentialError::Missing)
}

fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn present<T>(value: io::Result<T>) -> Result<Option<T>, CredentialError> {
    match value {
        Ok(value) => Ok(Some(value)),
        Err(error) if is_absent(&error) => Ok(None),
        Err(_) => Err(CredentialError::Read),
    }
}

fn read_under(
    root: &Path,
    relative: &Path,
    reader: &dyn CredentialReader,
) -> Result<Option<Vec<u8>>, CredentialError> {
    match safe_join(root, relative) {
        Ok(path) => reader.read_file(&path),
        Err(RootError::Io { source, .. }) if is_absent(&source) => Ok(None),
        Err(RootError::EscapesRoot(_)) => Err(CredentialError::InvalidSource),
        Err(_) => Err(CredentialError::Read),
    }
}

fn read_source(
    source: &CredentialSource,
    roots: &[ResolvedRoot],
    env: &Environment,
    reader: &dyn CredentialReader,
) -> Result<Option<Vec<u8>>, CredentialError> {
    if !matches!(
        (&source.os, &env.platform),
        (None, _)
            | (Some(OperatingSystem::Windows), OperatingSystem::Windows)
            | (Some(OperatingSystem::Linux), OperatingSystem::Linux)
            | (Some(OperatingSystem::Macos), OperatingSystem::Macos)
    ) {
        return Ok(None);
    }
    match (&source.root_file, &source.path, &source.keychain_service) {
        (Some(relative), None, None) => {
            for root in roots {
                if let (Some(id), Some(excluded)) = (&root.id, &source.exclude_roots)
                    && excluded.contains(id)
                {
                    continue;
                }
                if let Some(content) = read_under(&root.path, Path::new(relative), reader)? {
                    return Ok(Some(content));
                }
            }
            Ok(None)
        }
        (None, Some(template), None) => {
            let Some(path) =
                expand_template(template, env).map_err(|_| CredentialError::InvalidSource)?
            else {
                return Ok(None);
            };
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(CredentialError::InvalidSource);
            };
            let Some(metadata) = present(fs::symlink_metadata(&path))? else {
                return Ok(None);
            };
            // path 只声明这一个文件，不能把同目录下的其他文件作为链接目标。
            if metadata.is_symlink() {
                return Err(CredentialError::InvalidSource);
            }
            read_under(parent, Path::new(name), reader)
        }
        (None, None, Some(service)) => {
            if !matches!(env.platform, OperatingSystem::Macos) {
                return Ok(None);
            }
            if service.is_empty() || source.keychain_account.as_deref() == Some("") {
                return Err(CredentialError::InvalidSource);
            }
            reader.read_keychain(service, source.keychain_account.as_deref())
        }
        _ => Err(CredentialError::InvalidSource),
    }
}

fn extract(
    credential: &Credential,
    content: &[u8],
    now: Timestamp,
) -> Result<CredentialValues, CredentialError> {
    if content.len() > MAX_CREDENTIAL_BYTES {
        return Err(CredentialError::InvalidContent);
    }
    let record = match credential.format {
        CredentialFormat::Json => {
            serde_json::from_slice(content).map_err(|_| CredentialError::InvalidContent)?
        }
        CredentialFormat::Text => {
            let text = std::str::from_utf8(content)
                .map_err(|_| CredentialError::InvalidContent)?
                .trim();
            if text.starts_with(['{', '[']) && serde_json::from_str::<&RawValue>(text).is_ok() {
                return Err(CredentialError::InvalidContent);
            }
            Json::String(text.to_owned())
        }
    };
    let mut fields = BTreeMap::new();
    for (field, pointer) in &credential.fields {
        let valid = match credential.format {
            CredentialFormat::Json => {
                pointer.starts_with('/')
                    && !pointer
                        .split('/')
                        .any(|part| part.to_ascii_lowercase().contains("refresh"))
                    && pointer.match_indices('~').all(|(index, _)| {
                        matches!(pointer.as_bytes().get(index + 1), Some(b'0' | b'1'))
                    })
            }
            CredentialFormat::Text => pointer.is_empty(),
        };
        if !valid {
            return Err(CredentialError::InvalidSource);
        }
        let value = match record.pointer(pointer) {
            Some(Json::String(value)) => value.clone(),
            Some(Json::Number(value)) => value.to_string(),
            _ => return Err(CredentialError::Missing),
        };
        fields.insert(field.clone(), value);
    }
    if let Some(expr) = &credential.expires_at {
        let scope = Scope {
            record: &record,
            ..Scope::default()
        };
        let expiry = eval_expr(expr, &scope, &mut DeltaState::default())
            .map_err(|_| CredentialError::InvalidContent)?;
        let Some(Value::Time(expiry)) = expiry else {
            return Err(CredentialError::InvalidContent);
        };
        if expiry <= now {
            return Err(CredentialError::Expired);
        }
    }
    Ok(CredentialValues(fields))
}
