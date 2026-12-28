use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};

use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use super::{SourceError, SourceSpec, extract};
use crate::{PriceTable, overrides::serialize_table, parse_price_table};

const CACHE_MAX_BYTES: usize = 96 * 1024 * 1024;
const CACHE_VERSION: u32 = 2;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SourceValidators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl SourceValidators {
    fn cleaned(&self) -> Self {
        fn safe(s: &Option<String>) -> Option<String> {
            s.as_ref()
                .filter(|s| {
                    !s.is_empty() && s.len() <= 1024 && s.bytes().all(|b| (32..127).contains(&b))
                })
                .cloned()
        }
        Self {
            etag: safe(&self.etag),
            last_modified: safe(&self.last_modified),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedSource {
    pub table: PriceTable,
    pub checked_at: Timestamp,
    pub validators: SourceValidators,
    pub hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceCache {
    pub sources: BTreeMap<String, CachedSource>,
    pub history: PriceTable,
}

impl Default for SourceCache {
    fn default() -> Self {
        Self {
            sources: BTreeMap::new(),
            history: PriceTable { models: Vec::new() },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observe {
    Parsed,
    Unchanged,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireCache {
    version: u32,
    sources: BTreeMap<String, WireSource>,
    history: Box<RawValue>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireSource {
    checked_at: String,
    validators: SourceValidators,
    hash: String,
    table: Box<RawValue>,
}

/// 只读取限额加一字节来判定超限；网络读入使用解压后的流。
pub fn read_bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>, SourceError> {
    let capacity = limit.min(65_536);
    let count = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::with_capacity(capacity);
    reader.take(count).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(SourceError::TooLarge(limit));
    }
    Ok(bytes)
}

impl SourceCache {
    pub fn load(path: impl AsRef<Path>) -> Result<Self, SourceError> {
        Self::load_inner(path.as_ref(), None)
    }

    /// 在首次离线加载和在线刷新前按随包历史修正 v1 缓存；磁盘只在原子刷新写入时更新。
    pub fn load_with_baseline(
        path: impl AsRef<Path>,
        baseline: &PriceTable,
    ) -> Result<Self, SourceError> {
        Self::load_inner(path.as_ref(), Some(baseline))
    }

    fn load_inner(path: &Path, baseline: Option<&PriceTable>) -> Result<Self, SourceError> {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        let buffer = read_bounded(file, CACHE_MAX_BYTES)?;
        let data: WireCache = serde_json::from_slice(&buffer).map_err(|_| SourceError::Cache)?;
        if data.version != CACHE_VERSION && data.version != 1 {
            return Err(SourceError::Cache);
        }
        let sources = data
            .sources
            .into_iter()
            .map(|(key, value)| {
                let valid_hash =
                    |v: &str| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit());
                if !valid_hash(&key) || !valid_hash(&value.hash) {
                    return Err(SourceError::Cache);
                }
                Ok((
                    key,
                    CachedSource {
                        validators: value.validators.cleaned(),
                        checked_at: value.checked_at.parse().map_err(|_| SourceError::Cache)?,
                        table: parse_price_table(value.table.get())?,
                        hash: value.hash,
                    },
                ))
            })
            .collect::<Result<_, SourceError>>()?;
        let mut cache = Self {
            sources,
            history: parse_price_table(data.history.get())?,
        };
        if data.version == 1
            && let Some(baseline) = baseline
        {
            cache.history = super::layers::upgrade_legacy(&cache.history, baseline)?;
            for source in cache.sources.values_mut() {
                if super::layers::remove_obsolete_quotes(&mut source.table, baseline) {
                    source.validators = SourceValidators::default();
                    source.hash = "0".repeat(64);
                }
            }
        }
        Ok(cache)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), SourceError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let encode = |table: &PriceTable| {
            RawValue::from_string(serialize_table(table, true)?).map_err(|_| SourceError::Cache)
        };
        let sources = self
            .sources
            .iter()
            .map(|(key, value)| {
                Ok((
                    key.clone(),
                    WireSource {
                        checked_at: value.checked_at.to_string(),
                        validators: value.validators.cleaned(),
                        hash: value.hash.clone(),
                        table: encode(&value.table)?,
                    },
                ))
            })
            .collect::<Result<_, SourceError>>()?;
        let history = encode(&self.history)?;
        let data = WireCache {
            version: CACHE_VERSION,
            sources,
            history,
        };
        let body = serde_json::to_vec(&data).map_err(|_| SourceError::Cache)?;
        if body.len() > CACHE_MAX_BYTES {
            return Err(SourceError::TooLarge(CACHE_MAX_BYTES));
        }
        let path = path.as_ref();
        if let Some(dir) = path.parent().filter(|v| !v.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".pricing-sources.{}.{n}.tmp", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let result = (|| {
            file.write_all(&body)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.map_err(SourceError::from)
    }

    /// 304 必须有可验证的上次成功响应。
    pub fn not_modified(
        &mut self,
        spec: &SourceSpec,
        validators: &SourceValidators,
        checked_at: Timestamp,
    ) -> Result<Observe, SourceError> {
        let entry = self
            .sources
            .get_mut(&spec.key())
            .ok_or(SourceError::Structure("没有可复用的上次成功响应"))?;
        let updated = validators.cleaned();
        if updated.etag.is_some() {
            entry.validators.etag = updated.etag;
        }
        if updated.last_modified.is_some() {
            entry.validators.last_modified = updated.last_modified;
        }
        Self::update_check(entry, checked_at);
        Ok(Observe::Unchanged)
    }

    fn update_check(entry: &mut CachedSource, checked_at: Timestamp) {
        entry.checked_at = checked_at;
        let day = checked_at.to_zoned(TimeZone::UTC).date();
        for model in &mut entry.table.models {
            model.checked = day;
        }
    }

    /// 先校验并解析，再替换成功记录；错误不动上次结果或条件请求验证器。
    pub fn observe(
        &mut self,
        spec: &SourceSpec,
        body: &[u8],
        validators: &SourceValidators,
        checked_at: Timestamp,
    ) -> Result<Observe, SourceError> {
        if body.len() > spec.byte_limit() {
            return Err(SourceError::TooLarge(spec.byte_limit()));
        }
        let key = spec.key();
        let hash = format!("{:x}", Sha256::digest(body));
        if let Some(entry) = self
            .sources
            .get_mut(&key)
            .filter(|entry| entry.hash == hash)
        {
            entry.validators = validators.cleaned();
            Self::update_check(entry, checked_at);
            return Ok(Observe::Unchanged);
        }
        let day = checked_at.to_zoned(TimeZone::UTC).date();
        let table = extract(spec, body, day)?;
        self.sources.insert(
            key,
            CachedSource {
                table,
                checked_at,
                validators: validators.cleaned(),
                hash,
            },
        );
        Ok(Observe::Parsed)
    }
}
