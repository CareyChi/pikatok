//! 价格表的解析、校验与摘要。

mod builtin;
mod calc;
mod matching;
mod overrides;
mod pricer;
mod schedule;
pub use model::PriceFrom;
pub use schedule::{PeakWindow, PluginSchedule, PricingPolicy, Schedule, UnitPrices};
pub mod sources;
mod update;
pub use builtin::builtin_price_table;
pub use calc::{CalcError, CalculatedPrice, calculate};
mod model_name;
pub use matching::{MatchKind, ModelMap, ModelMatch, PriceMatcher, global_key as model_id_key};
pub use overrides::{ModelLink, OverrideData};
pub use overrides::{
    OVERRIDES_FILE, RepricePlan, RequestCombo, billing_table_digests, load_overrides,
    merge_overrides, parse_overrides, plan_reprice, save_overrides, table_digests,
};
pub use pricer::{
    explain, explain_with_policy, make_pricer, make_pricer_with_matcher,
    make_pricer_with_plugin_prices, make_pricer_with_policy, price,
};
pub use update::{
    BuiltinLayer, ModelChange, PendingUpdate, UPDATE_FILE, UPDATE_MAX_BYTES, load_builtin_layer,
    save_update,
};

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use jiff::civil::Date;
use model::{Currency, Decimal, ServiceTier};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum PriceError {
    #[error("pricing override file changed externally")]
    OverrideChanged,
    #[error("读取价格表 {path} 失败：{source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    /// 语法与类型错误，位置（行列）由 `source` 给出。
    #[error("价格表 JSON 解析失败：{source}")]
    Json { source: serde_json::Error },
    #[error("模型 {id:?} 的 id 重复")]
    DuplicateId { id: String },
    #[error("模型 {id:?} 的匹配规则 {pattern:?} 无效")]
    InvalidMatch { id: String, pattern: String },
    #[error("模型 {id:?} 的匹配规则 {pattern:?} 与模型 {other_id:?} 冲突")]
    MatchConflict {
        id: String,
        other_id: String,
        pattern: String,
    },
    #[error("模型 {id:?} 的 {field} 值 {value:?} 无效")]
    InvalidValue {
        id: String,
        field: &'static str,
        value: String,
    },
    #[error("模型 {id:?} 缺少字段 {field}")]
    MissingField { id: String, field: &'static str },
    #[error("模型 {id:?} 的档位 ({prompt_max:?}, {output_max:?}) 重复")]
    DuplicateTier {
        id: String,
        prompt_max: Option<u64>,
        output_max: Option<u64>,
    },
    #[error("模型 {id:?} 的 prompt_max {prompt_max:?} 缺少无 output_max 的档位")]
    MissingOutputUnbounded { id: String, prompt_max: Option<u64> },
    #[error("价格表更新内容 {size} 字节超过上限 {limit} 字节")]
    UpdateTooLarge { size: usize, limit: usize },
    #[error("价格表更新内容不是 UTF-8：{source}")]
    NotUtf8 { source: std::str::Utf8Error },
    #[error("价格表序列化失败：{source}")]
    Serialize { source: serde_json::Error },
    #[error("内置价格表 {file} 加载失败：{source}")]
    BuiltinFile { file: String, source: Box<Self> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    PromptTotal,
    InputOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceTable {
    pub models: Vec<PriceModel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceModel {
    pub id: String,
    /// 界面显示名称；不参与匹配、计价与条目摘要。
    pub name: String,
    pub provider: String,
    pub currency: Currency,
    pub basis: Basis,
    /// 用户覆盖省略了 `match`；合并后的有效名称不写回覆盖文件。
    pub default_match: bool,
    /// 此生效条目来自用户覆盖（运行时属性，不写入价格 JSON）。
    pub user_override: bool,
    /// 可被用户显式规则覆盖的内嵌插件补充别名（运行时属性）。
    pub supplemental_matches: Vec<String>,
    pub matches: Vec<String>,
    /// 允许归一匹配的非通配规则。
    pub normalized_matches: Vec<String>,
    pub source_url: String,
    pub checked: Date,
    pub groups: Vec<PriceGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceGroup {
    pub schedule: Option<Arc<Schedule>>,
    pub from: PriceFrom,
    pub service_tier: ServiceTier,
    pub tiers: Vec<PriceTier>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceTier {
    pub off_peak: Option<UnitPrices>,
    pub prompt_max: Option<u64>,
    pub output_max: Option<u64>,
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write_5m: Option<i64>,
    pub cache_write_1h: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSchedule {
    id: String,
    utc_offset_minutes: i16,
    peak: Vec<PeakWindow>,
    #[serde(default)]
    holidays: Option<String>,
    #[serde(default)]
    source_url: Option<String>,
    checked: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTable {
    #[serde(default)]
    schedules: Vec<RawSchedule>,
    models: Vec<RawModel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModel {
    id: String,
    name: String,
    #[serde(rename = "match", default, deserialize_with = "present_matches")]
    matches: Option<Vec<String>>,
    provider: String,
    currency: String,
    basis: String,
    source_url: Option<String>,
    checked: Option<String>,
    prices: Vec<RawPrice>,
}

// 缺省与显式 null 不同：只有缺省表示默认。
fn present_matches<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(input).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrice {
    schedule: Option<String>,
    off_peak: Option<RawUnits>,
    from: String,
    #[serde(default = "standard")]
    service_tier: String,
    prompt_max: Option<i64>,
    output_max: Option<i64>,
    input: Option<String>,
    output: Option<String>,
    cache_read: Option<String>,
    cache_write_5m: Option<String>,
    cache_write_1h: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUnits {
    input: Option<String>,
    output: Option<String>,
    cache_read: Option<String>,
    cache_write_5m: Option<String>,
    cache_write_1h: Option<String>,
}
impl RawUnits {
    fn parse(self, id: &str) -> Result<UnitPrices, PriceError> {
        Ok(UnitPrices {
            input: unit_price(id, "off_peak.input", self.input)?,
            output: unit_price(id, "off_peak.output", self.output)?,
            cache_read: unit_price(id, "off_peak.cache_read", self.cache_read)?,
            cache_write_5m: unit_price(id, "off_peak.cache_write_5m", self.cache_write_5m)?,
            cache_write_1h: unit_price(id, "off_peak.cache_write_1h", self.cache_write_1h)?,
        })
    }
}

fn standard() -> String {
    "standard".into()
}

fn invalid(id: &str, field: &'static str, value: &str) -> PriceError {
    PriceError::InvalidValue {
        id: id.into(),
        field,
        value: value.into(),
    }
}

fn date(id: &str, field: &'static str, value: &str) -> Result<Date, PriceError> {
    value.parse().map_err(|_| invalid(id, field, value))
}

fn limit(id: &str, field: &'static str, value: Option<i64>) -> Result<Option<u64>, PriceError> {
    value
        .map(|n| {
            u64::try_from(n)
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| invalid(id, field, &n.to_string()))
        })
        .transpose()
}

fn unit_price(
    id: &str,
    field: &'static str,
    value: Option<String>,
) -> Result<Option<i64>, PriceError> {
    value
        .map(|s| {
            let fail = || invalid(id, field, &s);
            if s.starts_with('-')
                || s.split_once('.')
                    .is_some_and(|(_, fraction)| fraction.len() > 6)
            {
                return Err(fail());
            }
            let decimal: Decimal = s.parse().map_err(|_| fail())?;
            let scale = Decimal::from_integer(1_000_000).map_err(|_| fail())?;
            let scaled = decimal
                .checked_mul(scale)
                .and_then(Decimal::to_integer)
                .map_err(|_| fail())?;
            i64::try_from(scaled).map_err(|_| fail())
        })
        .transpose()
}

/// 把一个模型的价格行按（生效时刻、服务层级）分组并校验档位。
fn price_groups(
    id: &str,
    prices: Vec<RawPrice>,
    schedules: &HashMap<String, Arc<Schedule>>,
) -> Result<Vec<PriceGroup>, PriceError> {
    let mut groups: Vec<PriceGroup> = Vec::new();
    for raw in prices {
        let from = raw
            .from
            .parse()
            .map_err(|_| invalid(id, "from", &raw.from))?;
        let service_tier = raw
            .service_tier
            .parse()
            .map_err(|_| invalid(id, "service_tier", &raw.service_tier))?;
        if raw.schedule.is_some() != raw.off_peak.is_some() {
            return Err(invalid(id, "schedule", "schedule 与 off_peak 必须同时出现"));
        }
        let schedule = raw
            .schedule
            .as_deref()
            .map(|key| {
                schedules
                    .get(key)
                    .cloned()
                    .ok_or_else(|| invalid(id, "schedule", key))
            })
            .transpose()?;
        let tier = PriceTier {
            off_peak: raw.off_peak.map(|p| p.parse(id)).transpose()?,
            prompt_max: limit(id, "prompt_max", raw.prompt_max)?,
            output_max: limit(id, "output_max", raw.output_max)?,
            input: unit_price(id, "input", raw.input)?,
            output: unit_price(id, "output", raw.output)?,
            cache_read: unit_price(id, "cache_read", raw.cache_read)?,
            cache_write_5m: unit_price(id, "cache_write_5m", raw.cache_write_5m)?,
            cache_write_1h: unit_price(id, "cache_write_1h", raw.cache_write_1h)?,
        };
        if tier.off_peak.as_ref().is_some_and(|off| !off.covers(&tier)) {
            return Err(invalid(id, "off_peak", "缺少与高峰对应的空闲单价"));
        }
        let group_index = match groups
            .iter()
            .position(|group| group.from == from && group.service_tier == service_tier)
        {
            Some(i) => i,
            None => {
                groups.push(PriceGroup {
                    schedule: schedule.clone(),
                    from,
                    service_tier,
                    tiers: Vec::new(),
                });
                groups.len() - 1
            }
        };
        let group = &mut groups[group_index];
        if group.schedule != schedule {
            return Err(invalid(id, "schedule", "同一生效时刻和层级的时段表不一致"));
        }
        if group.tiers.iter().any(|existing| {
            existing.prompt_max == tier.prompt_max && existing.output_max == tier.output_max
        }) {
            return Err(PriceError::DuplicateTier {
                id: id.into(),
                prompt_max: tier.prompt_max,
                output_max: tier.output_max,
            });
        }
        group.tiers.push(tier);
    }
    for group in &mut groups {
        for tier in &group.tiers {
            if !group
                .tiers
                .iter()
                .any(|other| other.prompt_max == tier.prompt_max && other.output_max.is_none())
            {
                return Err(PriceError::MissingOutputUnbounded {
                    id: id.into(),
                    prompt_max: tier.prompt_max,
                });
            }
        }
        group.tiers.sort_by_key(|tier| {
            (
                tier.prompt_max.unwrap_or(u64::MAX),
                tier.output_max.unwrap_or(u64::MAX),
            )
        });
    }
    groups
        .sort_by(|a, b| (a.from, a.service_tier.as_str()).cmp(&(b.from, b.service_tier.as_str())));
    Ok(groups)
}

/// 解析并校验完整价格表（pricing.md §8.2、§8.3）。
pub fn parse_price_table(text: &str) -> Result<PriceTable, PriceError> {
    parse_price_table_with_source(text, true)
}

pub(crate) fn parse_price_table_with_source(
    text: &str,
    require_source_url: bool,
) -> Result<PriceTable, PriceError> {
    parse_table(text, require_source_url, !require_source_url)
}

/// 用户安装的插件仍须提供显式匹配规则，不参与归一；来源网址保持可选。
pub fn parse_private_plugin_prices(text: &str) -> Result<PriceTable, PriceError> {
    parse_table(text, false, false)
}

fn parse_table(
    text: &str,
    require_source_url: bool,
    allow_default_match: bool,
) -> Result<PriceTable, PriceError> {
    let raw: RawTable = serde_json::from_str(text).map_err(|source| PriceError::Json { source })?;
    let mut schedules = HashMap::new();
    for raw_s in raw.schedules {
        let s = Schedule {
            id: raw_s.id,
            utc_offset_minutes: raw_s.utc_offset_minutes,
            peak: raw_s.peak,
            holidays: raw_s.holidays,
            source_url: raw_s.source_url.unwrap_or_default(),
            checked: raw_s.checked,
        };
        s.validate_with_source(require_source_url)
            .map_err(|e| invalid(&s.id, "schedule", e))?;
        let id = s.id.clone();
        if schedules.insert(id.clone(), Arc::new(s)).is_some() {
            return Err(invalid(&id, "schedule", "时段表 id 重复"));
        }
    }
    let mut models = Vec::with_capacity(raw.models.len());
    let mut ids = HashSet::new();
    let mut patterns: HashMap<String, String> = HashMap::new();
    for raw in raw.models {
        if !ids.insert(raw.id.clone()) {
            return Err(PriceError::DuplicateId { id: raw.id });
        }
        if raw.name.is_empty() {
            return Err(invalid(&raw.id, "name", &raw.name));
        }
        let default_match = raw.matches.is_none();
        let matches = match raw.matches {
            Some(rules) if rules.is_empty() => return Err(invalid(&raw.id, "match", "[]")),
            Some(rules) => rules,
            None if allow_default_match => Vec::new(),
            None => {
                return Err(PriceError::MissingField {
                    id: raw.id,
                    field: "match",
                });
            }
        };
        for pattern in &matches {
            if pattern.is_empty()
                || pattern
                    .find('*')
                    .is_some_and(|index| index == 0 || index != pattern.len() - 1)
            {
                return Err(PriceError::InvalidMatch {
                    id: raw.id,
                    pattern: pattern.clone(),
                });
            }
            let key = pattern.to_lowercase();
            if let Some(other_id) = patterns.get(&key) {
                if other_id != &raw.id {
                    return Err(PriceError::MatchConflict {
                        id: raw.id,
                        other_id: other_id.clone(),
                        pattern: pattern.clone(),
                    });
                }
            } else {
                patterns.insert(key, raw.id.clone());
            }
        }
        let currency = match raw.currency.as_str() {
            "USD" => Currency::Usd,
            "CNY" => Currency::Cny,
            _ => return Err(invalid(&raw.id, "currency", &raw.currency)),
        };
        let basis = match raw.basis.as_str() {
            "prompt_total" => Basis::PromptTotal,
            "input_only" => Basis::InputOnly,
            _ => return Err(invalid(&raw.id, "basis", &raw.basis)),
        };
        let source_url = if require_source_url {
            let url = raw.source_url.ok_or_else(|| PriceError::MissingField {
                id: raw.id.clone(),
                field: "source_url",
            })?;
            if url.is_empty() {
                return Err(invalid(&raw.id, "source_url", &url));
            }
            url
        } else {
            raw.source_url.unwrap_or_default()
        };
        let checked = raw.checked.ok_or_else(|| PriceError::MissingField {
            id: raw.id.clone(),
            field: "checked",
        })?;
        let checked = date(&raw.id, "checked", &checked)?;
        let groups = price_groups(&raw.id, raw.prices, &schedules)?;
        let normalized_matches = if require_source_url {
            crate::matching::trusted_normalized_rules(&matches)
        } else {
            Vec::new()
        };
        models.push(PriceModel {
            id: raw.id,
            name: raw.name,
            provider: raw.provider,
            currency,
            basis,
            default_match,
            user_override: false,
            supplemental_matches: Vec::new(),
            matches,
            normalized_matches,
            source_url,
            checked,
            groups,
        });
    }
    Ok(PriceTable { models })
}

/// 加载用户覆盖文件，失败时保留解析错误的位置。
pub fn load_override(path: impl AsRef<Path>) -> Result<PriceTable, PriceError> {
    let path = path.as_ref();
    let text = fs::read_to_string(path).map_err(|source| PriceError::Io {
        path: path.display().to_string(),
        source,
    })?;
    parse_price_table(&text)
}

fn hash_string(hash: &mut Sha256, value: &str) {
    hash.update((value.len() as u64).to_be_bytes());
    hash.update(value.as_bytes());
}

fn hash_optional(hash: &mut Sha256, value: Option<u64>) {
    match value {
        Some(value) => {
            hash.update([1]);
            hash.update(value.to_be_bytes());
        }
        None => hash.update([0]),
    }
}

/// 编索引时保留规则摘要；展示与 HTTP 元数据永远不参与。
pub fn model_digest(model: &PriceModel) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"pikatok-price-model-v2");
    hash_string(&mut hash, &model.id);
    let mut matches: Vec<_> = model
        .matches
        .iter()
        .map(|rule| rule.to_lowercase())
        .collect();
    matches.sort_unstable();
    matches.dedup();
    hash.update((matches.len() as u64).to_be_bytes());
    for value in matches {
        hash_string(&mut hash, &value);
    }
    if model.default_match {
        hash.update(b"default-match-v1");
        let mut names: Vec<_> = model
            .normalized_matches
            .iter()
            .map(|s| s.to_lowercase())
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            hash_string(&mut hash, &name);
        }
    }
    hash.update(billing_model_digest(model));
    hash.finalize().into()
}

/// 请求已重新匹配时，只比较实际影响计价的语义。
pub fn billing_model_digest(model: &PriceModel) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"pikatok-price-billing-v1");
    hash_string(
        &mut hash,
        match model.currency {
            Currency::Usd => "USD",
            Currency::Cny => "CNY",
        },
    );
    hash_string(
        &mut hash,
        match model.basis {
            Basis::PromptTotal => "prompt_total",
            Basis::InputOnly => "input_only",
        },
    );
    let mut groups: Vec<_> = model.groups.iter().collect();
    groups
        .sort_by(|a, b| (a.from, a.service_tier.as_str()).cmp(&(b.from, b.service_tier.as_str())));
    hash.update((groups.len() as u64).to_be_bytes());
    for group in groups {
        hash_string(&mut hash, &group.from.to_string());
        hash_string(&mut hash, group.service_tier.as_str());
        if let Some(schedule) = &group.schedule {
            hash.update(b"schedule-v1");
            schedule.billing_hash(&mut hash);
        }
        let mut tiers: Vec<_> = group.tiers.iter().collect();
        tiers.sort_by_key(|tier| {
            (
                tier.prompt_max.unwrap_or(u64::MAX),
                tier.output_max.unwrap_or(u64::MAX),
            )
        });
        hash.update((tiers.len() as u64).to_be_bytes());
        for tier in tiers {
            for value in [
                tier.prompt_max,
                tier.output_max,
                tier.input.map(|v| v as u64),
                tier.output.map(|v| v as u64),
                tier.cache_read.map(|v| v as u64),
                tier.cache_write_5m.map(|v| v as u64),
                tier.cache_write_1h.map(|v| v as u64),
            ] {
                hash_optional(&mut hash, value);
            }
            if let Some(off) = &tier.off_peak {
                hash.update(b"off-peak-v1");
                for value in off.present() {
                    hash_optional(&mut hash, value.map(|v| v as u64));
                }
            }
        }
    }
    hash.finalize().into()
}
