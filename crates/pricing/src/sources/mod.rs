//! 匿名公开定价来源、价格层级合并与上次成功缓存。

mod cache;
mod extract;
mod layers;
mod tables;

pub use cache::{CachedSource, Observe, SourceCache, SourceValidators, read_bounded};
pub use extract::{extract, parse_unit_price};
pub use layers::{merge_price_layers, reconcile_declared, reconcile_history};

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 单来源解压后的字节限额；用户清单可以进一步缩小。
pub const SOURCE_MAX_BYTES: usize = 12 * 1024 * 1024;
pub const CACHE_FILE: &str = "pricing-sources.json";
const MAX_ROWS: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceFormat {
    Json,
    Table,
    Regex,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SourceUnit {
    PerToken,
    #[default]
    PerMillion,
}

/// JSON Pointer、列名、捕获组名或 `=literal`；空项表示来源不提供。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SourceFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_peak_input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_peak_output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_peak_cache_read: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_peak_cache_write_5m: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub off_peak_cache_write_1h: Option<String>,
    pub model: Option<String>,
    pub name: Option<String>,
    pub provider: Option<String>,
    pub input: Option<String>,
    pub output: Option<String>,
    pub cache_read: Option<String>,
    pub cache_write_5m: Option<String>,
    pub cache_write_1h: Option<String>,
    pub service_tier: Option<String>,
    pub prompt_max: Option<String>,
    pub output_max: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SourceSeries {
    pub fields: SourceFields,
    pub filters: BTreeMap<String, String>,
    pub exclude: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceRewrite {
    pub pattern: String,
    pub replacement: String,
}

/// 第三方提供方到命名空间的映射，不认识的上游不得作为原厂价。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceProvider {
    pub provider: String,
    pub first_party: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<crate::Schedule>,
    pub id: String,
    pub url: String,
    pub provider: String,
    pub first_party: bool,
    pub format: SourceFormat,
    #[serde(default)]
    pub rows: String,
    /// 报价行的生效时刻选择器；未声明时才按观察时刻建立变价历史。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_from: Option<String>,
    pub fields: SourceFields,
    #[serde(default)]
    pub unit: SourceUnit,
    #[serde(default)]
    pub basis: Option<String>,
    #[serde(default)]
    pub required_headers: Vec<String>,
    #[serde(default)]
    pub required_models: Vec<String>,
    #[serde(default)]
    pub filters: BTreeMap<String, String>,
    #[serde(default)]
    pub exclude: BTreeMap<String, String>,
    #[serde(default)]
    pub series: Vec<SourceSeries>,
    #[serde(default)]
    pub transpose: bool,
    #[serde(default)]
    pub payload: Option<String>,
    #[serde(default)]
    pub fill: Vec<String>,
    #[serde(default)]
    pub model_rewrites: Vec<SourceRewrite>,
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    #[serde(
        default,
        deserialize_with = "read_providers",
        serialize_with = "write_providers"
    )]
    #[schemars(with = "BTreeMap<String, SourceProvider>")]
    pub provider_map: Vec<(String, SourceProvider)>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub redirect_hosts: Vec<String>,
}

fn public_dns(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().any(|b| b.is_ascii_alphabetic()))
        && !host.to_ascii_lowercase().ends_with(".localhost")
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// 固定匿名 HTTPS URL 的 ASCII DNS 主机。重定向也使用此规则和来源的主机白名单。
pub fn public_https_host(url: &str) -> Option<&str> {
    if url.len() > 2048
        || url
            .bytes()
            .any(|b| b <= 32 || b >= 127 || b == b'\\' || b == b'#')
    {
        return None;
    }
    let host = url.strip_prefix("https://")?.split(['/', '?']).next()?;
    if !public_dns(host) {
        return None;
    }
    if let Some((_, query)) = url.split_once('?') {
        for field in query.split('&') {
            let (key, value) = field.split_once('=')?;
            if key.is_empty()
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                || !value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                || [
                    "token",
                    "key",
                    "password",
                    "auth",
                    "signature",
                    "session",
                    "secret",
                    "credential",
                ]
                .iter()
                .any(|s| key.to_ascii_lowercase().contains(s))
            {
                return None;
            }
        }
    }
    Some(host)
}

impl SourceSpec {
    pub fn hosts(&self) -> Option<Vec<String>> {
        let initial = public_https_host(&self.url)?;
        if self.redirect_hosts.len() > 8 || self.redirect_hosts.iter().any(|host| !public_dns(host))
        {
            return None;
        }
        let mut hosts = vec![initial.to_ascii_lowercase()];
        hosts.extend(
            self.redirect_hosts
                .iter()
                .map(|host| host.to_ascii_lowercase()),
        );
        hosts.sort_unstable();
        hosts.dedup();
        Some(hosts)
    }

    pub fn byte_limit(&self) -> usize {
        self.max_bytes
            .unwrap_or(SOURCE_MAX_BYTES)
            .min(SOURCE_MAX_BYTES)
    }

    /// 请求地址和解析规则均一样才共用；显示 ID 不参与。
    pub fn key(&self) -> String {
        let mut spec = self.clone();
        spec.id.clear();
        let blob = serde_json::to_vec(&spec).expect("来源结构只含可序列化字段");
        format!("{:x}", Sha256::digest(blob))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("定价响应超过大小上限 {0} 字节")]
    TooLarge(usize),
    #[error("定价响应不是 UTF-8")]
    Encoding,
    #[error("定价规则无效：{0}")]
    Rule(&'static str),
    #[error("定价数据不符合已声明结构：{0}")]
    Structure(&'static str),
    #[error("定价来源未出现配置要求的表头或模型")]
    MissingRequired,
    #[error("定价来源没有有效报价")]
    Empty,
    #[error("本地价格缓存无效")]
    Cache,
    #[error("读写价格来源失败：{0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Price(#[from] crate::PriceError),
}

fn read_providers<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<(String, SourceProvider)>, D::Error> {
    struct Providers;
    impl<'de> serde::de::Visitor<'de> for Providers {
        type Value = Vec<(String, SourceProvider)>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("按优先级排列的提供方映射")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut entries = Vec::new();
            while let Some(pair) = map.next_entry()? {
                entries.push(pair);
            }
            Ok(entries)
        }
    }
    d.deserialize_map(Providers)
}

fn write_providers<S: serde::Serializer>(
    entries: &[(String, SourceProvider)],
    s: S,
) -> Result<S::Ok, S::Error> {
    s.collect_map(entries.iter().map(|(k, v)| (k, v)))
}

pub fn has_price(m: &crate::PriceModel) -> bool {
    m.groups.iter().flat_map(|g| &g.tiers).any(|t| {
        [
            t.input,
            t.output,
            t.cache_read,
            t.cache_write_5m,
            t.cache_write_1h,
        ]
        .into_iter()
        .flatten()
        .any(|v| v != 0)
            || t.off_peak.as_ref().is_some_and(|o| {
                [
                    o.input,
                    o.output,
                    o.cache_read,
                    o.cache_write_5m,
                    o.cache_write_1h,
                ]
                .into_iter()
                .flatten()
                .any(|v| v != 0)
            })
    })
}
