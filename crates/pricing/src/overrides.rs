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
    Basis, PriceError, PriceMatcher, PriceModel, PriceTable, model_digest, parse_price_table,
    parse_price_table_with_source,
};

/// 用户覆盖文件名，位于应用数据目录根下。
pub const OVERRIDES_FILE: &str = "pricing-overrides.json";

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

/// 解析用户覆盖 JSON 文本；允许省略 `source_url` 与默认模式的 `match`。
pub fn parse_overrides(text: &str) -> Result<PriceTable, PriceError> {
    OverrideData::parse(text).map(|data| data.prices)
}

/// 读取用户覆盖文件；文件不存在时返回 `Ok(None)`，解析失败保留错误位置。
pub fn load_overrides(path: impl AsRef<Path>) -> Result<Option<PriceTable>, PriceError> {
    OverrideData::load(path).map(|data| data.map(|d| d.prices))
}

pub(crate) fn load_table_optional(
    path: impl AsRef<Path>,
) -> Result<Option<PriceTable>, PriceError> {
    read_optional(path.as_ref())?
        .map(|s| parse_price_table(&s))
        .transpose()
}

fn read_optional(path: &Path) -> Result<Option<String>, PriceError> {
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
    Ok(Some(text))
}

#[derive(Serialize)]
struct SerializedSchedule<'a> {
    id: &'a str,
    utc_offset_minutes: i16,
    peak: &'a [crate::PeakWindow],
    #[serde(skip_serializing_if = "Option::is_none")]
    holidays: Option<&'a str>,
    #[serde(skip_serializing_if = "str::is_empty")]
    source_url: &'a str,
    checked: &'a str,
}

#[derive(Serialize)]
struct SerializedTable<'a> {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    schedules: Vec<SerializedSchedule<'a>>,
    models: Vec<SerializedModel<'a>>,
}

#[derive(Serialize)]
struct SerializedModel<'a> {
    id: &'a str,
    name: &'a str,
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    matches: Option<&'a [String]>,
    provider: &'a str,
    currency: &'static str,
    basis: &'static str,
    #[serde(skip_serializing_if = "str::is_empty")]
    source_url: &'a str,
    checked: String,
    prices: Vec<SerializedPrice>,
}

#[derive(Serialize)]
struct SerializedPrice {
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    off_peak: Option<BTreeMap<&'static str, String>>,
    from: String,
    service_tier: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_max: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_max: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_5m: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_write_1h: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_read: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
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

pub(crate) fn serialize_table(
    table: &PriceTable,
    require_source_url: bool,
) -> Result<String, PriceError> {
    let mut schedules: BTreeMap<String, crate::Schedule> = BTreeMap::new();
    let mut models = Vec::with_capacity(table.models.len());
    for model in &table.models {
        let mut prices = Vec::new();
        for group in &model.groups {
            for tier in &group.tiers {
                let schedule = group.schedule.as_ref().map(|s| {
                    // 独立来源可能复用 id；合并后的导出必须仍引用各自的时段定义。
                    let mut id = s.id.clone();
                    let mut n = 2;
                    loop {
                        if let Some(old) = schedules.get(&id) {
                            let mut candidate = (**s).clone();
                            candidate.id.clone_from(&id);
                            if *old == candidate {
                                break;
                            }
                            id = format!("{}-{n}", s.id);
                            n += 1;
                            continue;
                        }
                        let mut candidate = (**s).clone();
                        candidate.id.clone_from(&id);
                        schedules.insert(id.clone(), candidate);
                        break;
                    }
                    id
                });
                let off_peak = tier
                    .off_peak
                    .as_ref()
                    .map(|off| {
                        let mut row = BTreeMap::new();
                        for (k, v) in [
                            "input",
                            "output",
                            "cache_read",
                            "cache_write_5m",
                            "cache_write_1h",
                        ]
                        .into_iter()
                        .zip(off.present())
                        {
                            if let Some(v) = format_unit_price(&model.id, k, v)? {
                                row.insert(k, v);
                            }
                        }
                        Ok::<_, PriceError>(row)
                    })
                    .transpose()?;
                prices.push(SerializedPrice {
                    schedule,
                    off_peak,
                    from: group.from.to_string(),
                    service_tier: group.service_tier.as_str(),
                    prompt_max: tier.prompt_max,
                    output_max: tier.output_max,
                    input: format_unit_price(&model.id, "input", tier.input)?,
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
                    cache_read: format_unit_price(&model.id, "cache_read", tier.cache_read)?,
                    output: format_unit_price(&model.id, "output", tier.output)?,
                });
            }
        }
        models.push(SerializedModel {
            id: &model.id,
            name: &model.name,
            matches: (require_source_url || !model.default_match).then_some(&model.matches),
            provider: &model.provider,
            currency: match model.currency {
                Currency::Usd => "USD",
                Currency::Cny => "CNY",
            },
            basis: match model.basis {
                Basis::PromptTotal => "prompt_total",
                Basis::InputOnly => "input_only",
            },
            source_url: &model.source_url,
            checked: model.checked.to_string(),
            prices,
        });
    }
    let schedule_values: Vec<crate::Schedule> = schedules.into_values().collect();
    let serialized_schedules: Vec<SerializedSchedule<'_>> = schedule_values
        .iter()
        .map(|s| SerializedSchedule {
            id: &s.id,
            utc_offset_minutes: s.utc_offset_minutes,
            peak: &s.peak,
            holidays: s.holidays.as_deref(),
            source_url: &s.source_url,
            checked: &s.checked,
        })
        .collect();
    let mut text = serde_json::to_string_pretty(&SerializedTable {
        models,
        schedules: serialized_schedules,
    })
    .map_err(|source| PriceError::Serialize { source })?;
    text.push('\n');
    parse_price_table_with_source(&text, require_source_url)?;
    Ok(text)
}

/// 校验并将覆盖表原子写入目标路径。
pub fn save_overrides(path: impl AsRef<Path>, table: &PriceTable) -> Result<(), PriceError> {
    let path = path.as_ref();
    let text = if path.file_name().is_some_and(|n| n == OVERRIDES_FILE)
        && let Some(mut data) = OverrideData::load(path)?
    {
        data.prices = table.clone();
        for model in &table.models {
            data.unlink(&model.id);
        }
        data.serialize()?
    } else {
        serialize_table(table, false)?
    };
    write_atomic(path, &text, None)
}

fn write_atomic(path: &Path, text: &str, expected: Option<Option<&str>>) -> Result<(), PriceError> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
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
    let write_result = (|| {
        let mut file = fs::File::create(&tmp).map_err(io_err)?;
        io::Write::write_all(&mut file, text.as_bytes()).map_err(io_err)?;
        file.sync_all().map_err(io_err)?;
        drop(file);
        if let Some(previous) = expected
            && read_optional(path)?.as_deref() != previous
        {
            return Err(PriceError::OverrideChanged);
        }
        fs::rename(&tmp, path).map_err(io_err)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

/// 按模型 `id` 将用户覆盖合并到内置价格表：同 `id` 整体替换，新 `id` 追加。
///
/// 合并后重新检查所有模型的 `id` 唯一性与 `match` 冲突。
pub fn merge_overrides(
    builtin: &PriceTable,
    overrides: &PriceTable,
) -> Result<PriceTable, PriceError> {
    let mut override_map: HashMap<String, &PriceModel> =
        HashMap::with_capacity(overrides.models.len());
    for model in &overrides.models {
        if override_map
            .insert(crate::matching::global_key(&model.id), model)
            .is_some()
        {
            return Err(PriceError::DuplicateId {
                id: model.id.clone(),
            });
        }
    }

    let user_rules: HashSet<_> = overrides
        .models
        .iter()
        .filter(|m| !m.default_match)
        .flat_map(|m| m.matches.iter().map(|rule| rule.to_lowercase()))
        .collect();
    let mut merged = Vec::with_capacity(builtin.models.len() + overrides.models.len());
    let mut seen_ids = HashSet::with_capacity(builtin.models.len() + overrides.models.len());
    let mut used_overrides = HashSet::with_capacity(overrides.models.len());

    for model in &builtin.models {
        if !seen_ids.insert(model.id.as_str()) {
            return Err(PriceError::DuplicateId {
                id: model.id.clone(),
            });
        }
        if let Some(&replacement) = override_map.get(&crate::matching::global_key(&model.id)) {
            used_overrides.insert(replacement.id.as_str());
            let mut replacement = replacement.clone();
            replacement.user_override = true;
            replacement.supplemental_matches.clear();
            if replacement.default_match {
                replacement.matches.clone_from(&model.matches);
                // 忽略路径或分隔符才同 ID 时，原日志名自身仍能逐字命中；
                // 不把它加进下层的可信规则，尤其不扩大私有插件的资格。
                if replacement.id != model.id
                    && !replacement
                        .matches
                        .iter()
                        .any(|rule| rule.eq_ignore_ascii_case(&replacement.id))
                {
                    replacement.matches.push(replacement.id.clone());
                }
                replacement
                    .normalized_matches
                    .clone_from(&model.normalized_matches);
            } else {
                // 显式覆盖仅继承仍然保留的下层可信规则的归一资格。
                replacement.normalized_matches.clear();
                let remaining: HashSet<_> = replacement
                    .matches
                    .iter()
                    .map(|rule| rule.to_lowercase())
                    .collect();
                replacement.normalized_matches.extend(
                    model
                        .normalized_matches
                        .iter()
                        .filter(|rule| remaining.contains(&rule.to_lowercase()))
                        .cloned(),
                );
            }
            replacement.id.clone_from(&model.id);
            merged.push(replacement);
        } else {
            let mut model = model.clone();
            let shadowed: HashSet<_> = model
                .supplemental_matches
                .iter()
                .map(|rule| rule.to_lowercase())
                .filter(|rule| user_rules.contains(rule))
                .collect();
            if !shadowed.is_empty() {
                model
                    .matches
                    .retain(|rule| !shadowed.contains(&rule.to_lowercase()));
                model
                    .normalized_matches
                    .retain(|rule| !shadowed.contains(&rule.to_lowercase()));
                model
                    .supplemental_matches
                    .retain(|rule| !shadowed.contains(&rule.to_lowercase()));
            }
            // 只有被用户规则覆盖的插件报价不再参与匹配；原始下层未被改写。
            if shadowed.is_empty() || !model.matches.is_empty() {
                merged.push(model);
            }
        }
    }

    for model in &overrides.models {
        if !used_overrides.contains(model.id.as_str()) {
            seen_ids.insert(model.id.as_str());
            let mut model = model.clone();
            model.user_override = true;
            model.supplemental_matches.clear();
            if model.default_match {
                model.matches = vec![model.id.clone()];
                model.normalized_matches.clone_from(&model.matches);
            } else {
                model.normalized_matches.clear();
            }
            merged.push(model);
        }
    }

    // 两条显式规则（或两个默认条目的同名规则）仍报错；显式与默认
    // 的重叠交给匹配器按来源择优。
    validate_matches(&merged, true)?;
    Ok(PriceTable { models: merged })
}

/// 检查每个模型的 `match` 规则非空、格式合法，且不同模型之间不冲突（不区分大小写）。
pub(crate) fn check_matches(models: &[PriceModel]) -> Result<(), PriceError> {
    validate_matches(models, false)
}

fn validate_matches<'a>(
    models: impl IntoIterator<Item = &'a PriceModel>,
    layered: bool,
) -> Result<(), PriceError> {
    let mut patterns = HashMap::<(bool, String), String>::new();
    for model in models {
        if model.matches.is_empty() {
            return Err(PriceError::InvalidValue {
                id: model.id.clone(),
                field: "match",
                value: "[]".into(),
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
                });
            }
            let key = pattern.to_lowercase();
            // 默认规则来自下层或自身 ID，不是第二条显式声明；两层同名由匹配器择优。
            let key = (layered && model.default_match, key);
            if let Some(other_id) = patterns.get(&key) {
                if other_id != &model.id {
                    return Err(PriceError::MatchConflict {
                        id: model.id.clone(),
                        other_id: other_id.clone(),
                        pattern: pattern.clone(),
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

/// 模型匹配已重算后，单价、档位、币种与日期的稳定摘要。
pub fn billing_table_digests(table: &PriceTable) -> BTreeMap<String, String> {
    table
        .models
        .iter()
        .map(|model| {
            (
                model.id.clone(),
                hex_encode(&crate::billing_model_digest(model)),
            )
        })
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

#[cfg(test)]
mod scheduled_roundtrip {
    use super::*;

    #[test]
    fn colliding_schedule_ids_remain_distinct_when_exported() {
        fn input(id: &str, start: &str) -> PriceModel {
            let value = serde_json::json!({
                "schedules":[{"id":"weekly","utc_offset_minutes":60,
                    "peak":[{"days":[2],"start":start,"end":"12:00"}],
                    "source_url":"https://example.com","checked":"2026-01-01"}],
                "models":[{"id":id,"name":id,"provider":"example","currency":"USD",
                    "match":[id],"basis":"prompt_total","source_url":"https://example.com",
                    "checked":"2026-01-01","prices":[{"from":"2026-01-01","schedule":"weekly",
                        "input":"2","output":"4","off_peak":{"input":"1","output":"2"}}]}]
            });
            parse_price_table(&value.to_string())
                .unwrap()
                .models
                .remove(0)
        }
        let table = PriceTable {
            models: vec![input("alpha", "01:00"), input("beta", "06:00")],
        };
        let result = parse_price_table(&serialize_table(&table, true).unwrap()).unwrap();
        for (old, new) in table.models.iter().zip(result.models) {
            assert_eq!(
                crate::billing_model_digest(old),
                crate::billing_model_digest(&new)
            );
            assert_eq!(old.groups[0].tiers, new.groups[0].tiers);
        }
    }

    #[test]
    fn override_without_source_url_roundtrips_but_strict_parse_rejects_it() {
        let dir =
            std::env::temp_dir().join(format!("pikatok-override-no-source-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(OVERRIDES_FILE);

        let table = PriceTable {
            models: vec![PriceModel {
                id: "custom-no-source".into(),
                name: "custom-no-source".into(),
                provider: "example".into(),
                currency: Currency::Usd,
                basis: Basis::PromptTotal,
                matches: vec!["custom-no-source".into()],
                default_match: false,
                user_override: false,
                supplemental_matches: Vec::new(),
                normalized_matches: Vec::new(),
                source_url: String::new(),
                checked: jiff::civil::date(2026, 12, 28),
                groups: vec![crate::PriceGroup {
                    schedule: None,
                    from: jiff::civil::date(2026, 12, 1).try_into().unwrap(),
                    service_tier: model::ServiceTier::Standard,
                    tiers: vec![crate::PriceTier {
                        off_peak: None,
                        prompt_max: None,
                        output_max: None,
                        input: Some(1_000_000),
                        output: Some(2_000_000),
                        cache_read: None,
                        cache_write_5m: None,
                        cache_write_1h: None,
                    }],
                }],
            }],
        };

        save_overrides(&path, &table).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"source_url\""));

        let reloaded = load_overrides(&path).unwrap().unwrap();
        assert_eq!(reloaded.models.len(), 1);
        assert!(reloaded.models[0].source_url.is_empty());

        let err = parse_price_table(&text).unwrap_err();
        assert!(matches!(
            err,
            PriceError::MissingField {
                ref id,
                field: "source_url",
            } if id == "custom-no-source"
        ));

        let strict_err = serialize_table(&table, true).unwrap_err();
        assert!(matches!(
            strict_err,
            PriceError::MissingField {
                ref id,
                field: "source_url",
            } if id == "custom-no-source"
        ));
        assert!(serialize_table(&table, false).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scheduled_override_without_source_url_roundtrips_and_prices() {
        let dir = std::env::temp_dir().join(format!(
            "pikatok-override-schedule-no-source-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(OVERRIDES_FILE);

        let schedule = Arc::new(crate::Schedule {
            id: "user".into(),
            utc_offset_minutes: 480,
            peak: vec![crate::PeakWindow {
                days: vec![1, 2, 3, 4, 5],
                start: "09:00".into(),
                end: "18:00".into(),
            }],
            holidays: None,
            source_url: String::new(),
            checked: "2026-12-28".into(),
        });
        let table = PriceTable {
            models: vec![PriceModel {
                id: "custom-scheduled".into(),
                name: "custom-scheduled".into(),
                provider: "example".into(),
                currency: Currency::Usd,
                basis: Basis::PromptTotal,
                matches: vec!["custom-scheduled".into()],
                default_match: false,
                user_override: false,
                supplemental_matches: Vec::new(),
                normalized_matches: Vec::new(),
                source_url: String::new(),
                checked: jiff::civil::date(2026, 12, 28),
                groups: vec![crate::PriceGroup {
                    schedule: Some(schedule),
                    from: jiff::civil::date(2026, 12, 1).try_into().unwrap(),
                    service_tier: model::ServiceTier::Standard,
                    tiers: vec![crate::PriceTier {
                        off_peak: Some(crate::UnitPrices {
                            input: Some(500_000),
                            output: Some(1_000_000),
                            cache_read: None,
                            cache_write_5m: None,
                            cache_write_1h: None,
                        }),
                        prompt_max: None,
                        output_max: None,
                        input: Some(1_000_000),
                        output: Some(2_000_000),
                        cache_read: None,
                        cache_write_5m: None,
                        cache_write_1h: None,
                    }],
                }],
            }],
        };

        save_overrides(&path, &table).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\"source_url\""));

        let reloaded = load_overrides(&path).unwrap().unwrap();
        assert_eq!(reloaded, table);

        // 严格解析仍拒绝缺少 source_url 的时段表
        let err = parse_price_table(&text).unwrap_err();
        assert!(matches!(
            err,
            PriceError::InvalidValue {
                ref id,
                field: "schedule",
                ..
            } if id == "user"
        ));

        // 合并后可正常参与峰谷计价（周一 10:00 UTC+8 为高峰，周一 20:00 UTC+8 为空闲）
        let merged = merge_overrides(&PriceTable { models: vec![] }, &reloaded).unwrap();
        let pricer = crate::make_pricer(Arc::new(merged));
        let mut record = model::UsageRecord {
            plugin_id: "example".into(),
            stream_id: "s1".into(),
            dedup: [0; 32],
            dedup_parts: Vec::new(),
            ts: "2026-12-28T02:00:00Z".parse().unwrap(),
            model: "custom-scheduled".into(),
            effort: None,
            provider: Some("example".into()),
            service_tier: model::ServiceTier::Standard,
            session: None,
            session_title: None,
            cwd: None,
            subagent: false,
            granularity: model::Granularity::Request,
            tokens: model::TokenCounts {
                input: 1_000_000,
                cache_read: 0,
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: 0,
                reasoning: 0,
            },
            reported_cost: None,
            duration_ms: None,
            first_token_ms: None,
        };
        let peak_res = pricer(&record);
        assert_eq!(peak_res.cost.map(|m| m.nano), Some(1_000_000_000));
        record.ts = "2026-12-28T12:00:00Z".parse().unwrap();
        let off_peak_res = pricer(&record);
        assert_eq!(off_peak_res.cost.map(|m| m.nano), Some(500_000_000));

        let _ = fs::remove_dir_all(&dir);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelLink {
    pub model: String,
    pub target: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OverrideData {
    pub prices: PriceTable,
    pub links: Vec<ModelLink>,
}

impl OverrideData {
    /// 提交临时文件前核对磁盘版本。
    pub fn save_checked(&self, path: &Path, expected: Option<&str>) -> Result<String, PriceError> {
        let text = self.serialize()?;
        if read_optional(path)?.as_deref() != expected {
            return Err(PriceError::OverrideChanged);
        }
        write_atomic(path, &text, Some(expected))?;
        Ok(text)
    }

    pub fn read_snapshot(path: &Path) -> Result<Option<String>, PriceError> {
        read_optional(path)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Option<Self>, PriceError> {
        read_optional(path.as_ref())?
            .map(|s| Self::parse(&s))
            .transpose()
    }

    pub fn parse(text: &str) -> Result<Self, PriceError> {
        let mut fields: std::collections::BTreeMap<String, Box<serde_json::value::RawValue>> =
            serde_json::from_str(text).map_err(|source| PriceError::Json { source })?;
        let links = fields
            .remove("links")
            .map(|v| serde_json::from_str(v.get()))
            .transpose()
            .map_err(|source| PriceError::Json { source })?
            .unwrap_or_default();
        let prices = parse_price_table_with_source(
            &serde_json::to_string(&fields).map_err(|source| PriceError::Serialize { source })?,
            false,
        )?;
        let data = Self { prices, links };
        data.validate()?;
        Ok(data)
    }

    pub fn serialize(&self) -> Result<String, PriceError> {
        self.validate()?;
        let mut text = serialize_table(&self.prices, false)?;
        if !self.links.is_empty() {
            let links = serde_json::to_string_pretty(&self.links)
                .map_err(|source| PriceError::Serialize { source })?;
            text.insert_str(1, &format!("\n  \"links\": {links},"));
        }
        Ok(text)
    }

    pub fn validate(&self) -> Result<(), PriceError> {
        let mut names = HashSet::new();
        for link in &self.links {
            let key = link.model.to_lowercase();
            if key.trim().is_empty()
                || link.target.trim().is_empty()
                || !names.insert(key.clone())
                || self
                    .prices
                    .models
                    .iter()
                    .any(|m| m.id.to_lowercase() == key)
                || self.links.iter().any(|l| l.target.to_lowercase() == key)
            {
                return Err(PriceError::InvalidValue {
                    id: link.model.clone(),
                    field: "links",
                    value: link.target.clone(),
                });
            }
        }
        Ok(())
    }

    pub fn unlink(&mut self, name: &str) {
        let key = name.to_lowercase();
        self.links.retain(|l| l.model.to_lowercase() != key);
    }

    pub fn set_link(&mut self, link: ModelLink) -> Result<(), PriceError> {
        let mut next = self.clone();
        next.unlink(&link.model);
        let key = link.model.to_lowercase();
        next.prices.models.retain(|m| m.id.to_lowercase() != key);
        next.links.push(link);
        next.validate()?;
        *self = next;
        Ok(())
    }

    pub fn set_price(&mut self, price: PriceModel) {
        self.unlink(&price.id);
        let key = crate::model_id_key(&price.id);
        self.prices
            .models
            .retain(|m| crate::model_id_key(&m.id) != key);
        self.prices.models.push(price);
    }
}
