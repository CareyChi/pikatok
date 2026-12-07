//! 用户价格覆盖文件的读写、与内置表的合并，以及换价后的重算规划。

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    fs, io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use model::{Currency, WriteRequest};
use serde::Serialize;

use crate::{
    Basis, Location, PriceError, PriceMatcher, PriceModel, PriceTable, model_digest,
    parse_price_table,
};

/// 用户覆盖文件名，位于应用数据目录根下。
pub const OVERRIDES_FILE: &str = "pricing-overrides.toml";

/// 请求表中去重后的（服务商，原始模型名，当前命中的价格模型 id）组合。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequestCombo {
    pub provider: Option<String>,
    pub model: String,
    pub price_model: Option<String>,
}

/// 换价后的重算计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepricePlan {
    /// 需要经写线程重算的（服务商，原始模型名）组合，已去重并排序。
    pub groups: Vec<(Option<String>, String)>,
    /// 生效价格表的全部模型摘要，随最后一批写入 `pricing_state`。
    pub digests: BTreeMap<String, String>,
    /// 生效价格表的摘要集合是否与已存储的 `pricing_state` 不同。
    pub state_changed: bool,
}

impl RepricePlan {
    /// 既无待重算组合，也无 `pricing_state` 变更时返回 `true`。
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty() && !self.state_changed
    }

    /// 按每批最多 `batch_size` 个组合拆分为 `WriteRequest::Reprice`，最后一批携带新摘要。
    pub fn to_requests(&self, batch_size: usize) -> Vec<WriteRequest> {
        if self.is_empty() {
            return Vec::new();
        }
        if self.groups.is_empty() {
            return vec![WriteRequest::Reprice {
                groups: Vec::new(),
                digests: Some(self.digests.clone()),
            }];
        }
        let step = batch_size.max(1);
        let chunks: Vec<_> = self.groups.chunks(step).collect();
        let last = chunks.len() - 1;
        chunks
            .into_iter()
            .enumerate()
            .map(|(index, chunk)| WriteRequest::Reprice {
                groups: chunk.to_vec(),
                digests: (index == last).then(|| self.digests.clone()),
            })
            .collect()
    }
}

/// 解析用户覆盖 TOML 文本，校验规则与内置价格表一致。
pub fn parse_overrides(text: &str) -> Result<PriceTable, PriceError> {
    parse_price_table(text)
}

/// 读取用户覆盖文件；文件不存在时返回 `Ok(None)`，解析失败保留错误位置。
pub fn load_overrides(path: impl AsRef<Path>) -> Result<Option<PriceTable>, PriceError> {
    let path = path.as_ref();
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(PriceError::Io {
                path: path.display().to_string(),
                source,
            });
        }
    };
    parse_overrides(&text).map(Some)
}

#[derive(Serialize)]
struct SerializedTable<'a> {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    model: Vec<SerializedModel<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    price: Vec<SerializedPrice<'a>>,
}

#[derive(Serialize)]
struct SerializedModel<'a> {
    id: &'a str,
    provider: &'a str,
    currency: &'static str,
    basis: &'static str,
    #[serde(rename = "match")]
    matches: &'a [String],
    source_url: &'a str,
    checked: String,
}

#[derive(Serialize)]
struct SerializedPrice<'a> {
    model: &'a str,
    from: String,
    service_tier: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_max: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_max: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_5m: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_1h: Option<String>,
}

fn format_unit_price(
    model_id: &str,
    field: &'static str,
    value: Option<i64>,
) -> Result<Option<String>, PriceError> {
    value
        .map(|micro| {
            if micro < 0 {
                return Err(PriceError::InvalidValue {
                    id: model_id.to_owned(),
                    field,
                    value: micro.to_string(),
                    location: Location { line: 1, column: 1 },
                });
            }
            let whole = micro / 1_000_000;
            let frac = micro % 1_000_000;
            if frac == 0 {
                Ok(whole.to_string())
            } else {
                let padded = format!("{frac:06}");
                let trimmed = padded.trim_end_matches('0');
                Ok(format!("{whole}.{trimmed}"))
            }
        })
        .transpose()
}

fn serialize_table(table: &PriceTable) -> Result<String, PriceError> {
    let mut models = Vec::with_capacity(table.models.len());
    let mut prices = Vec::new();
    for model in &table.models {
        models.push(SerializedModel {
            id: &model.id,
            provider: &model.provider,
            currency: match model.currency {
                Currency::Usd => "USD",
                Currency::Cny => "CNY",
            },
            basis: match model.basis {
                Basis::PromptTotal => "prompt_total",
                Basis::InputOnly => "input_only",
            },
            matches: &model.matches,
            source_url: &model.source_url,
            checked: model.checked.to_string(),
        });
        for group in &model.groups {
            for tier in &group.tiers {
                prices.push(SerializedPrice {
                    model: &model.id,
                    from: group.from.to_string(),
                    service_tier: group.service_tier.as_str(),
                    prompt_max: tier.prompt_max,
                    output_max: tier.output_max,
                    input: format_unit_price(&model.id, "input", tier.input)?,
                    output: format_unit_price(&model.id, "output", tier.output)?,
                    cache_read: format_unit_price(&model.id, "cache_read", tier.cache_read)?,
                    cache_write_5m: format_unit_price(
                        &model.id,
                        "cache_write_5m",
                        tier.cache_write_5m,
                    )?,
                    cache_write_1h: format_unit_price(
                        &model.id,
                        "cache_write_1h",
                        tier.cache_write_1h,
                    )?,
                });
            }
        }
    }
    let raw = SerializedTable {
        model: models,
        price: prices,
    };
    let text = toml::to_string_pretty(&raw).map_err(|source| PriceError::Serialize { source })?;
    parse_overrides(&text)?;
    Ok(text)
}

/// 校验并将覆盖表原子写入目标路径。
pub fn save_overrides(path: impl AsRef<Path>, table: &PriceTable) -> Result<(), PriceError> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    let path = path.as_ref();
    let text = serialize_table(table)?;
    let io_err = |source| PriceError::Io {
        path: path.display().to_string(),
        source,
    };
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(OVERRIDES_FILE);
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    let write_result = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(source) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(source));
    }
    Ok(())
}

/// 按模型 `id` 将用户覆盖合并到内置价格表：同 `id` 整体替换，新 `id` 追加。
///
/// 合并后重新检查所有模型的 `id` 唯一性与 `match` 冲突。
pub fn merge_overrides(
    builtin: &PriceTable,
    overrides: &PriceTable,
) -> Result<PriceTable, PriceError> {
    let default_loc = Location { line: 1, column: 1 };
    let mut override_map: HashMap<&str, &PriceModel> =
        HashMap::with_capacity(overrides.models.len());
    for model in &overrides.models {
        if override_map.insert(model.id.as_str(), model).is_some() {
            return Err(PriceError::DuplicateId {
                id: model.id.clone(),
                location: default_loc,
            });
        }
    }

    let mut merged = Vec::with_capacity(builtin.models.len() + overrides.models.len());
    let mut seen_ids = HashSet::with_capacity(builtin.models.len() + overrides.models.len());
    let mut used_overrides = HashSet::with_capacity(overrides.models.len());

    for model in &builtin.models {
        if !seen_ids.insert(model.id.as_str()) {
            return Err(PriceError::DuplicateId {
                id: model.id.clone(),
                location: default_loc,
            });
        }
        if let Some(&replacement) = override_map.get(model.id.as_str()) {
            used_overrides.insert(model.id.as_str());
            merged.push(replacement.clone());
        } else {
            merged.push(model.clone());
        }
    }

    for model in &overrides.models {
        if !used_overrides.contains(model.id.as_str()) {
            seen_ids.insert(model.id.as_str());
            merged.push(model.clone());
        }
    }

    check_matches(&merged)?;
    Ok(PriceTable { models: merged })
}

/// 检查每个模型的 `match` 规则非空、格式合法，且不同模型之间不冲突（不区分大小写）。
pub(crate) fn check_matches(models: &[PriceModel]) -> Result<(), PriceError> {
    let default_loc = Location { line: 1, column: 1 };
    let mut patterns: HashMap<String, String> = HashMap::new();
    for model in models {
        if model.matches.is_empty() {
            return Err(PriceError::InvalidValue {
                id: model.id.clone(),
                field: "match",
                value: "[]".into(),
                location: default_loc,
            });
        }
        for pattern in &model.matches {
            if pattern.is_empty()
                || pattern
                    .find('*')
                    .is_some_and(|index| index == 0 || index != pattern.len() - 1)
            {
                return Err(PriceError::InvalidMatch {
                    id: model.id.clone(),
                    pattern: pattern.clone(),
                    location: default_loc,
                });
            }
            let key = pattern.to_lowercase();
            if let Some(other_id) = patterns.get(&key) {
                if other_id != &model.id {
                    return Err(PriceError::MatchConflict {
                        id: model.id.clone(),
                        other_id: other_id.clone(),
                        pattern: pattern.clone(),
                        location: default_loc,
                    });
                }
            } else {
                patterns.insert(key, model.id.clone());
            }
        }
    }
    Ok(())
}

fn hex_encode(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// 计算价格表中每个模型的条目摘要（`model_id` → 64 位小写十六进制 SHA-256）。
pub fn table_digests(table: &PriceTable) -> BTreeMap<String, String> {
    table
        .models
        .iter()
        .map(|model| (model.id.clone(), hex_encode(&model_digest(model))))
        .collect()
}

/// 根据新价格表、已存储的 `pricing_state` 摘要及请求表中的 `(provider, model, price_model)` 组合，
/// 规划需要重算的 `(provider, model)` 组合与新的 `pricing_state` 摘要。
pub fn plan_reprice(
    table: &PriceTable,
    stored_digests: &BTreeMap<String, String>,
    combos: &[RequestCombo],
) -> RepricePlan {
    let digests = table_digests(table);
    let matcher = PriceMatcher::new(Arc::new(table.clone()));
    let mut groups = BTreeSet::new();

    for combo in combos {
        let matched = matcher
            .find(combo.provider.as_deref(), &combo.model)
            .map(|(model, _)| model.id.as_str());
        let match_changed = combo.price_model.as_deref() != matched;
        let digest_changed = matched.is_some_and(|id| digests.get(id) != stored_digests.get(id));
        if match_changed || digest_changed {
            groups.insert((combo.provider.clone(), combo.model.clone()));
        }
    }

    let state_changed = digests != *stored_digests;
    RepricePlan {
        groups: groups.into_iter().collect(),
        digests,
        state_changed,
    }
}
