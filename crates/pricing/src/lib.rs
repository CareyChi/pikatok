//! 价格表的解析、校验与摘要。

mod builtin;
mod calc;
mod matching;
mod overrides;
mod pricer;
mod update;
pub use builtin::builtin_price_table;
pub use calc::{CalcError, CalculatedPrice, calculate};
pub use matching::PriceMatcher;
pub use overrides::{
    OVERRIDES_FILE, RepricePlan, RequestCombo, load_overrides, merge_overrides, parse_overrides,
    plan_reprice, save_overrides, table_digests,
};
pub use pricer::{explain, make_pricer, price};
pub use update::{
    BuiltinLayer, ModelChange, PendingUpdate, UPDATE_FILE, UPDATE_MAX_BYTES, load_builtin_layer,
    save_update,
};

use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    ops::Range,
    path::Path,
};

use jiff::civil::Date;
use model::{Currency, Decimal, ServiceTier};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    pub line: usize,
    pub column: usize,
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.column)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PriceError {
    #[error("读取价格表 {path} 失败：{source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("价格表 TOML 解析失败：{source}")]
    Toml { source: toml::de::Error },
    #[error("模型 {id:?} 在 {location} 的 id 重复")]
    DuplicateId { id: String, location: Location },
    #[error("模型 {id:?} 在 {location} 的匹配规则 {pattern:?} 无效")]
    InvalidMatch {
        id: String,
        pattern: String,
        location: Location,
    },
    #[error("模型 {id:?} 在 {location} 的匹配规则 {pattern:?} 与模型 {other_id:?} 冲突")]
    MatchConflict {
        id: String,
        other_id: String,
        pattern: String,
        location: Location,
    },
    #[error("模型 {id:?} 在 {location} 的 {field} 值 {value:?} 无效")]
    InvalidValue {
        id: String,
        field: &'static str,
        value: String,
        location: Location,
    },
    #[error("模型 {id:?} 在 {location} 缺少字段 {field}")]
    MissingField {
        id: String,
        field: &'static str,
        location: Location,
    },
    #[error("价格行在 {location} 引用不存在的模型 {id:?}")]
    UnknownModel { id: String, location: Location },
    #[error("模型 {id:?} 在 {location} 的档位 ({prompt_max:?}, {output_max:?}) 重复")]
    DuplicateTier {
        id: String,
        prompt_max: Option<u64>,
        output_max: Option<u64>,
        location: Location,
    },
    #[error("模型 {id:?} 在 {location} 的 prompt_max {prompt_max:?} 缺少无 output_max 的档位")]
    MissingOutputUnbounded {
        id: String,
        prompt_max: Option<u64>,
        location: Location,
    },
    #[error("价格表更新内容 {size} 字节超过上限 {limit} 字节")]
    UpdateTooLarge { size: usize, limit: usize },
    #[error("价格表更新内容不是 UTF-8：{source}")]
    NotUtf8 { source: std::str::Utf8Error },
    #[error("价格表序列化失败：{source}")]
    Serialize { source: toml::ser::Error },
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
    pub provider: String,
    pub currency: Currency,
    pub basis: Basis,
    pub matches: Vec<String>,
    pub source_url: String,
    pub checked: Date,
    pub groups: Vec<PriceGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceGroup {
    pub from: Date,
    pub service_tier: ServiceTier,
    pub tiers: Vec<PriceTier>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceTier {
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
struct RawTable {
    #[serde(default)]
    model: Vec<toml::Spanned<RawModel>>,
    #[serde(default)]
    price: Vec<toml::Spanned<RawPrice>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModel {
    id: String,
    provider: String,
    currency: String,
    basis: String,
    #[serde(rename = "match")]
    matches: Vec<String>,
    source_url: Option<String>,
    checked: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPrice {
    model: String,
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

fn standard() -> String {
    "standard".into()
}

fn location(text: &str, span: Range<usize>) -> Location {
    let prefix = &text[..span.start];
    Location {
        line: prefix.bytes().filter(|&byte| byte == b'\n').count() + 1,
        column: prefix
            .rsplit('\n')
            .next()
            .map_or(1, |s| s.chars().count() + 1),
    }
}

fn invalid(id: &str, field: &'static str, value: &str, location: Location) -> PriceError {
    PriceError::InvalidValue {
        id: id.into(),
        field,
        value: value.into(),
        location,
    }
}

fn date(
    id: &str,
    field: &'static str,
    value: &str,
    location: Location,
) -> Result<Date, PriceError> {
    value
        .parse()
        .map_err(|_| invalid(id, field, value, location))
}

fn limit(
    id: &str,
    field: &'static str,
    value: Option<i64>,
    location: Location,
) -> Result<Option<u64>, PriceError> {
    value
        .map(|n| {
            u64::try_from(n)
                .ok()
                .filter(|&v| v > 0)
                .ok_or_else(|| invalid(id, field, &n.to_string(), location))
        })
        .transpose()
}

fn unit_price(
    id: &str,
    field: &'static str,
    value: Option<String>,
    location: Location,
) -> Result<Option<i64>, PriceError> {
    value
        .map(|s| {
            let fail = || invalid(id, field, &s, location);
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

/// 解析完整价格表；位置以输入文本的行列表示。
pub fn parse_price_table(text: &str) -> Result<PriceTable, PriceError> {
    parse_price_file(text, &mut ModelValidation::default())
}

#[derive(Default)]
struct ModelValidation {
    ids: HashSet<String>,
    patterns: HashMap<String, String>,
}

fn parse_price_file(
    text: &str,
    validation: &mut ModelValidation,
) -> Result<PriceTable, PriceError> {
    let raw: RawTable = toml::from_str(text).map_err(|source| PriceError::Toml { source })?;
    let mut models = Vec::new();
    let mut ids = HashMap::new();
    for item in raw.model {
        let loc = location(text, item.span());
        let raw = item.into_inner();
        if !validation.ids.insert(raw.id.clone()) {
            return Err(PriceError::DuplicateId {
                id: raw.id,
                location: loc,
            });
        }
        if raw.matches.is_empty() {
            return Err(invalid(&raw.id, "match", "[]", loc));
        }
        for pattern in &raw.matches {
            if pattern.is_empty()
                || pattern
                    .find('*')
                    .is_some_and(|index| index == 0 || index != pattern.len() - 1)
            {
                return Err(PriceError::InvalidMatch {
                    id: raw.id,
                    pattern: pattern.clone(),
                    location: loc,
                });
            }
            let key = pattern.to_lowercase();
            if let Some(other_id) = validation.patterns.get(&key) {
                if other_id != &raw.id {
                    return Err(PriceError::MatchConflict {
                        id: raw.id,
                        other_id: other_id.clone(),
                        pattern: pattern.clone(),
                        location: loc,
                    });
                }
            } else {
                validation.patterns.insert(key, raw.id.clone());
            }
        }
        let currency = match raw.currency.as_str() {
            "USD" => Currency::Usd,
            "CNY" => Currency::Cny,
            _ => return Err(invalid(&raw.id, "currency", &raw.currency, loc)),
        };
        let basis = match raw.basis.as_str() {
            "prompt_total" => Basis::PromptTotal,
            "input_only" => Basis::InputOnly,
            _ => return Err(invalid(&raw.id, "basis", &raw.basis, loc)),
        };
        let source_url = raw.source_url.ok_or_else(|| PriceError::MissingField {
            id: raw.id.clone(),
            field: "source_url",
            location: loc,
        })?;
        let checked = raw.checked.ok_or_else(|| PriceError::MissingField {
            id: raw.id.clone(),
            field: "checked",
            location: loc,
        })?;
        if source_url.is_empty() {
            return Err(invalid(&raw.id, "source_url", &source_url, loc));
        }
        let checked = date(&raw.id, "checked", &checked, loc)?;
        ids.insert(raw.id.clone(), models.len());
        models.push(PriceModel {
            id: raw.id,
            provider: raw.provider,
            currency,
            basis,
            matches: raw.matches,
            source_url,
            checked,
            groups: Vec::new(),
        });
    }
    let mut group_locations: Vec<Vec<Location>> = vec![Vec::new(); models.len()];
    for item in raw.price {
        let loc = location(text, item.span());
        let raw = item.into_inner();
        let Some(&index) = ids.get(&raw.model) else {
            return Err(PriceError::UnknownModel {
                id: raw.model,
                location: loc,
            });
        };
        let from = date(&raw.model, "from", &raw.from, loc)?;
        let service_tier = raw
            .service_tier
            .parse()
            .map_err(|_| invalid(&raw.model, "service_tier", &raw.service_tier, loc))?;
        let tier = PriceTier {
            prompt_max: limit(&raw.model, "prompt_max", raw.prompt_max, loc)?,
            output_max: limit(&raw.model, "output_max", raw.output_max, loc)?,
            input: unit_price(&raw.model, "input", raw.input, loc)?,
            output: unit_price(&raw.model, "output", raw.output, loc)?,
            cache_read: unit_price(&raw.model, "cache_read", raw.cache_read, loc)?,
            cache_write_5m: unit_price(&raw.model, "cache_write_5m", raw.cache_write_5m, loc)?,
            cache_write_1h: unit_price(&raw.model, "cache_write_1h", raw.cache_write_1h, loc)?,
        };
        let groups = &mut models[index].groups;
        let group_index = match groups
            .iter()
            .position(|group| group.from == from && group.service_tier == service_tier)
        {
            Some(i) => i,
            None => {
                groups.push(PriceGroup {
                    from,
                    service_tier,
                    tiers: Vec::new(),
                });
                group_locations[index].push(loc);
                groups.len() - 1
            }
        };
        let group = &mut groups[group_index];
        if group.tiers.iter().any(|existing| {
            existing.prompt_max == tier.prompt_max && existing.output_max == tier.output_max
        }) {
            return Err(PriceError::DuplicateTier {
                id: raw.model,
                prompt_max: tier.prompt_max,
                output_max: tier.output_max,
                location: loc,
            });
        }
        group.tiers.push(tier);
    }
    for (index, model) in models.iter_mut().enumerate() {
        for (group_index, group) in model.groups.iter_mut().enumerate() {
            for tier in &group.tiers {
                if !group
                    .tiers
                    .iter()
                    .any(|other| other.prompt_max == tier.prompt_max && other.output_max.is_none())
                {
                    return Err(PriceError::MissingOutputUnbounded {
                        id: model.id.clone(),
                        prompt_max: tier.prompt_max,
                        location: group_locations[index][group_index],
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
        model.groups.sort_by(|a, b| {
            (a.from, a.service_tier.as_str()).cmp(&(b.from, b.service_tier.as_str()))
        });
    }
    Ok(PriceTable { models })
}

/// 加载编译进程序的价格表。
pub fn load_builtin() -> Result<PriceTable, PriceError> {
    builtin_price_table()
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

/// 对一个模型及其所有价格行计算稳定的 SHA-256 摘要。
pub fn model_digest(model: &PriceModel) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"pikatok-price-model-v1");
    for value in [
        &model.id,
        &model.provider,
        &model.source_url,
        &model.checked.to_string(),
    ] {
        hash_string(&mut hash, value);
    }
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
    let mut matches = model.matches.clone();
    matches.sort();
    hash.update((matches.len() as u64).to_be_bytes());
    for value in matches {
        hash_string(&mut hash, &value);
    }
    let mut groups: Vec<_> = model.groups.iter().collect();
    groups
        .sort_by(|a, b| (a.from, a.service_tier.as_str()).cmp(&(b.from, b.service_tier.as_str())));
    hash.update((groups.len() as u64).to_be_bytes());
    for group in groups {
        hash_string(&mut hash, &group.from.to_string());
        hash_string(&mut hash, group.service_tier.as_str());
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
        }
    }
    hash.finalize().into()
}
