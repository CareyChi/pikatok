use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use jiff::civil::Date;
use model::{Currency, ServiceTier};
use regex::{Regex, RegexBuilder};
use serde_json::value::RawValue;

use super::{MAX_ROWS, SourceError, SourceFields, SourceFormat, SourceSpec, SourceUnit, tables};
use crate::{Basis, PriceGroup, PriceModel, PriceTable, PriceTier, UnitPrices};

pub(super) enum Row<'a> {
    /// 仅保留本行被清单引用的字段；价格数字始终借用原始十进制字面量。
    Json {
        fields: HashMap<&'a str, Cow<'a, str>>,
        keys: Vec<String>,
    },
    Map(HashMap<String, String>),
}

impl Row<'_> {
    fn get<'a>(&'a self, selector: &'a str) -> Option<Cow<'a, str>> {
        if let Some(literal) = selector.strip_prefix('=') {
            return Some(Cow::Borrowed(literal));
        }
        match self {
            Self::Map(fields) => fields
                .get(selector)
                .or_else(|| fields.get(&tables::normalize(selector)))
                .map(|s| Cow::Borrowed(s.as_str())),
            Self::Json { fields, .. } => fields.get(selector).map(|s| Cow::Borrowed(s.as_ref())),
        }
    }

    fn matches(&self, selector: &str, pattern: &Regex) -> bool {
        if let Some(exceptions) = json_key_filter(selector) {
            return matches!(self, Self::Json { keys, .. } if keys.iter().any(|key| {
                (exceptions.is_empty() || !exceptions.split(',').any(|except| except == key.as_str()))
                    && pattern.is_match(key)
            }));
        }
        self.get(selector)
            .is_some_and(|value| pattern.is_match(&value))
    }
}

/// 只作用于 JSON 行的直接键名，包括值为 null 的键；例外是精确键名而非正则。
fn json_key_filter(selector: &str) -> Option<&str> {
    if selector == "@keys" {
        Some("")
    } else {
        selector.strip_prefix("@keys_except:")
    }
}

pub(super) fn field_selectors(spec: &SourceSpec) -> impl Iterator<Item = &String> {
    std::iter::once(&spec.fields)
        .chain(spec.series.iter().map(|s| &s.fields))
        .flat_map(|fields| {
            [
                &fields.model,
                &fields.name,
                &fields.provider,
                &fields.input,
                &fields.output,
                &fields.cache_read,
                &fields.cache_write_5m,
                &fields.cache_write_1h,
                &fields.off_peak_input,
                &fields.off_peak_output,
                &fields.off_peak_cache_read,
                &fields.off_peak_cache_write_5m,
                &fields.off_peak_cache_write_1h,
                &fields.service_tier,
                &fields.prompt_max,
                &fields.output_max,
            ]
            .into_iter()
            .flatten()
        })
        .chain(spec.effective_from.iter())
}

pub(super) fn filter_selectors(spec: &SourceSpec) -> impl Iterator<Item = &String> {
    spec.filters.keys().chain(spec.exclude.keys()).chain(
        spec.series
            .iter()
            .flat_map(|s| s.filters.keys().chain(s.exclude.keys())),
    )
}

fn pointer_parts(pointer: &str) -> Option<Vec<String>> {
    if pointer.is_empty() {
        return Some(Vec::new());
    }
    Some(
        pointer
            .strip_prefix('/')?
            .split('/')
            .map(|p| p.replace("~1", "/").replace("~0", "~"))
            .collect(),
    )
}

/// serde 逐项提供指向有上限响应正文的切片，不构造整张对象表或数组。
/// 回调在读取下一项前完成，因此未引用的兄弟节点不会进入堆上的中间集合。
fn children<'de>(
    node: &'de RawValue,
    mut visit: impl FnMut(&str, &'de RawValue) -> Result<(), SourceError>,
) -> Result<(), SourceError> {
    use serde::de::{MapAccess, SeqAccess, Visitor};
    struct Children<F>(F);
    impl<'de, F: FnMut(&str, &'de RawValue) -> Result<(), &'static str>> Visitor<'de> for Children<F> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("JSON object or array")
        }
        fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<Self::Value, A::Error> {
            while let Some(key) = map.next_key::<String>()? {
                (self.0)(&key, map.next_value()?).map_err(serde::de::Error::custom)?;
            }
            Ok(())
        }
        fn visit_seq<A: SeqAccess<'de>>(mut self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut idx = 0_usize;
            while let Some(value) = seq.next_element()? {
                (self.0)(&idx.to_string(), value).map_err(serde::de::Error::custom)?;
                idx += 1;
            }
            Ok(())
        }
    }
    let mut de = serde_json::Deserializer::from_str(node.get());
    // serde_json 要求 visitor 正常返回时读完整个容器，用 side channel 保存业务错误，
    // 令嵌套 visitor 就地中止而不把上限/缺少结构等原因覆盖为 JSON 语法错误。
    let mut failure = None;
    let visitor = Children(|k: &str, v: &'de RawValue| {
        let result = visit(k, v);
        if let Err(e) = result {
            failure = Some(e);
            return Err("aborted");
        }
        Ok(())
    });
    use serde::de::Deserializer;
    let parsed = match node.get().as_bytes().first() {
        Some(b'{') => de.deserialize_map(visitor),
        Some(b'[') => de.deserialize_seq(visitor),
        _ => return Ok(()),
    };
    if let Some(e) = failure {
        return Err(e);
    }
    parsed.map_err(|_| SourceError::Structure("JSON 子节点"))
}

fn json_scalar(node: &RawValue) -> Option<Cow<'_, str>> {
    let text = node.get();
    match text.as_bytes().first()? {
        b'"' => serde_json::from_str::<String>(text).ok().map(Cow::Owned),
        b'-' | b'0'..=b'9' | b't' | b'f' | b'{' | b'[' => Some(Cow::Borrowed(text)),
        _ => None,
    }
}

/// 共享 JSON Pointer 前缀，每个被选中的容器只枚举一遍，兼容同时引用对象和其成员。
#[derive(Default)]
struct Projection<'p> {
    selector: Option<&'p str>,
    branches: HashMap<String, Self>,
}

impl<'p> Projection<'p> {
    fn compile(spec: &'p SourceSpec) -> Result<Self, SourceError> {
        let mut root = Self::default();
        let mut add = |selector: &'p str| -> Result<(), SourceError> {
            if selector.starts_with('=') || matches!(selector, "@key" | "@parent") {
                return Ok(());
            }
            let parts = pointer_parts(selector).ok_or(SourceError::Rule("JSON 字段指针"))?;
            if parts.len() > 64 {
                return Err(SourceError::Rule("JSON 字段指针过深"));
            }
            let mut at = &mut root;
            for part in parts {
                at = at.branches.entry(part).or_default();
            }
            at.selector = Some(selector);
            Ok(())
        };
        for selector in field_selectors(spec) {
            add(selector)?;
        }
        for selector in filter_selectors(spec) {
            if json_key_filter(selector).is_none() {
                add(selector)?;
            }
        }
        Ok(root)
    }

    fn read<'a>(
        &self,
        node: &'a RawValue,
        fields: &mut HashMap<&'a str, Cow<'a, str>>,
        mut keys: Option<&mut Vec<String>>,
    ) -> Result<(), SourceError>
    where
        'p: 'a,
    {
        if let Some(selector) = self.selector
            && let Some(value) = json_scalar(node)
        {
            fields.insert(selector, value);
        }
        if !self.branches.is_empty() || keys.is_some() {
            children(node, |name, raw| {
                if let Some(keys) = keys.as_deref_mut() {
                    keys.push(name.to_owned());
                }
                if let Some(plan) = self.branches.get(name) {
                    plan.read(raw, fields, None)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }
}

fn walk_rows(
    node: &RawValue,
    parts: &[String],
    key: Option<&str>,
    parent: Option<&str>,
    visit: &mut impl FnMut(&RawValue, Option<&str>, Option<&str>) -> Result<(), SourceError>,
) -> Result<(), SourceError> {
    let Some((part, rest)) = parts.split_first() else {
        return visit(node, key, parent);
    };
    children(node, |name, child| {
        if part == "*" {
            walk_rows(child, rest, Some(name), key, visit)?;
        } else if name == part {
            walk_rows(child, rest, key, parent, visit)?;
        }
        Ok(())
    })
}

pub(super) fn compile(pattern: &str) -> Result<Regex, SourceError> {
    if pattern.len() > 8_192 {
        return Err(SourceError::Rule("正则过长"));
    }
    RegexBuilder::new(pattern)
        .size_limit(512 * 1024)
        .build()
        .map_err(|_| SourceError::Rule("正则无效"))
}

impl SourceSpec {
    /// 纯本地校验；不访问站点。
    pub fn validate(&self) -> Result<(), SourceError> {
        if !identifier(&self.id)
            || !identifier(&self.provider)
            || self.hosts().is_none()
            || self
                .max_bytes
                .is_some_and(|v| v == 0 || v > super::SOURCE_MAX_BYTES)
            || !matches!(
                self.basis.as_deref(),
                None | Some("prompt_total" | "input_only")
            )
            || self.series.len() > 32
            || self.fields.model.is_none()
            || self.fields.input.is_none() && self.series.is_empty()
            || self.fields.output.is_none() && self.series.is_empty()
        {
            return Err(SourceError::Rule("基本字段"));
        }
        if let Some(schedule) = &self.schedule {
            schedule.validate().map_err(SourceError::Rule)?;
        }
        let has_off = |f: &SourceFields| {
            [
                &f.off_peak_input,
                &f.off_peak_output,
                &f.off_peak_cache_read,
                &f.off_peak_cache_write_5m,
                &f.off_peak_cache_write_1h,
            ]
            .iter()
            .any(|v| v.is_some())
        };
        if self.schedule.is_some()
            != (has_off(&self.fields) || self.series.iter().any(|s| has_off(&s.fields)))
        {
            return Err(SourceError::Rule("空闲价与时段表必须同时声明"));
        }
        for pattern in self
            .filters
            .values()
            .chain(self.exclude.values())
            .chain(
                self.series
                    .iter()
                    .flat_map(|s| s.filters.values().chain(s.exclude.values())),
            )
            .chain(self.model_rewrites.iter().map(|r| &r.pattern))
        {
            compile(pattern)?;
        }
        if self.format != SourceFormat::Json
            && filter_selectors(self).any(|selector| json_key_filter(selector).is_some())
        {
            return Err(SourceError::Rule("键名筛选只能用于 JSON 行"));
        }
        match self.format {
            SourceFormat::Json => {
                if pointer_parts(&self.rows).is_none_or(|parts| parts.len() > 12) {
                    return Err(SourceError::Rule("JSON 行指针"));
                }
            }
            SourceFormat::Table if !self.rows.is_empty() => {
                compile(&self.rows)?;
            }
            SourceFormat::Regex => {
                if self.rows.is_empty()
                    || compile(&self.rows)?
                        .capture_names()
                        .flatten()
                        .next()
                        .is_none()
                {
                    return Err(SourceError::Rule("必须声明命名捕获组"));
                }
            }
            SourceFormat::Table => (),
        }
        if let Some(pattern) = &self.payload
            && !compile(pattern)?
                .capture_names()
                .flatten()
                .any(|name| name == "payload")
        {
            return Err(SourceError::Rule("内嵌内容必须声明 payload 捕获组"));
        }
        Ok(())
    }
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 180
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._:+/~".contains(&b))
        && value.bytes().any(|b| b.is_ascii_alphanumeric())
}

fn decimal_text(value: &str) -> Option<&str> {
    let s = value
        .trim()
        .trim_start_matches(r"\$")
        .trim_start_matches('$')
        .trim();
    let n = s
        .bytes()
        .take_while(|b| b.is_ascii_digit() || b".eE+-".contains(b))
        .count();
    let (number, suffix) = s.split_at(n);
    let suffix = suffix.trim().to_ascii_lowercase();
    (!number.is_empty()
        && matches!(
            suffix.as_str(),
            "" | "/mtok"
                | "/ mtok"
                | "usd"
                | "/ million tokens"
                | "per million tokens"
                | "/ 1m tokens"
                | "/million tokens"
                | "/1m"
                | "/ 1m"
                | "per 1m tokens"
        ))
    .then_some(number)
}

/// 按十进制文本精确转换为「每百万 token 微美元」。不能无损表示时拒绝。
pub fn parse_unit_price(value: &str, unit: SourceUnit) -> Result<i64, SourceError> {
    let invalid = || SourceError::Structure("单价不是可精确表示的非负十进制");
    let cleaned;
    let value = if value.contains(',') {
        // 千位逗号只允许出现在整数部分且每组恰为 3 位。
        let raw = value
            .trim()
            .trim_start_matches(r"\$")
            .trim_start_matches('$')
            .trim();
        let int_len = raw
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b',')
            .count();
        let (int, suffix) = raw.split_at(int_len);
        let mut groups = int.split(',');
        if groups.next().is_none_or(|s| s.is_empty() || s.len() > 3)
            || groups.any(|s| s.len() != 3)
            || suffix.contains(',')
        {
            return Err(invalid());
        }
        cleaned = raw.replace(',', "");
        cleaned.as_str()
    } else {
        value
    };
    let text = decimal_text(value).ok_or_else(invalid)?;
    let text = text.strip_prefix('+').unwrap_or(text);
    if text.starts_with('-') {
        return Err(invalid());
    }
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().map_err(|_| invalid())?),
        None => (text, 0),
    };
    let mut coefficient: i128 = 0;
    let (mut fraction, mut total, mut seen_dot) = (0i32, 0u16, false);
    for b in mantissa.bytes() {
        if b == b'.' && !seen_dot {
            seen_dot = true;
        } else if b.is_ascii_digit() {
            total = total.checked_add(1).ok_or_else(invalid)?;
            coefficient = coefficient
                .checked_mul(10)
                .and_then(|n| n.checked_add(i128::from(b - b'0')))
                .ok_or_else(invalid)?;
            fraction += i32::from(seen_dot);
        } else {
            return Err(invalid());
        }
    }
    if total == 0 {
        return Err(invalid());
    }
    if coefficient == 0 {
        return Ok(0);
    }
    let base = match unit {
        SourceUnit::PerMillion => 6,
        SourceUnit::PerToken => 12i32,
    };
    let scale = exponent
        .checked_add(base)
        .and_then(|n| n.checked_sub(fraction))
        .ok_or_else(invalid)?;
    let factor = 10_i128
        .checked_pow(scale.unsigned_abs())
        .ok_or_else(invalid)?;
    let exact = if scale >= 0 {
        coefficient.checked_mul(factor).ok_or_else(invalid)?
    } else {
        if coefficient % factor != 0 {
            return Err(invalid());
        }
        coefficient / factor
    };
    exact.try_into().map_err(|_| invalid())
}

fn bound(value: Option<Cow<'_, str>>) -> Result<Option<u64>, SourceError> {
    let Some(v) = value else {
        return Ok(None);
    };
    let v = v
        .trim()
        .trim_start_matches('≤')
        .trim()
        .trim_start_matches("<=")
        .trim();
    if matches!(
        v.to_ascii_lowercase().as_str(),
        "" | "*" | "unbounded" | "none" | "-"
    ) {
        return Ok(None);
    }
    let (digits, multiplier) = v
        .strip_suffix(['K', 'k'])
        .map_or((v, 1), |v| (v.trim(), 1000));
    let n = digits
        .replace(',', "")
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(multiplier))
        .filter(|n| (1..=i64::MAX.unsigned_abs()).contains(n))
        .ok_or(SourceError::Structure("档位边界不是可保存的正整数"))?;
    Ok(Some(n))
}

fn price(
    row: &Row<'_>,
    selector: Option<&str>,
    unit: SourceUnit,
) -> Result<Option<i64>, SourceError> {
    row.get(selector.unwrap_or("=none"))
        .filter(|v| {
            !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "" | "-" | "—" | "–" | "n/a" | "none" | "null" | "not supported"
            )
        })
        .map(|v| parse_unit_price(&v, unit))
        .transpose()
}

type Filters = Vec<(String, Regex)>;
fn filter_rules(rules: &BTreeMap<String, String>) -> Result<Filters, SourceError> {
    rules
        .iter()
        .map(|(selector, pattern)| Ok((selector.to_owned(), compile(pattern)?)))
        .collect()
}
fn included(row: &Row<'_>, required: &Filters, excluded: &Filters) -> bool {
    let fits = |(selector, re): &(String, Regex)| row.matches(selector, re);
    required.iter().all(fits) && !excluded.iter().any(fits)
}

fn effective<'a>(
    base: &'a SourceFields,
    overrides: &'a SourceFields,
) -> impl Fn(fn(&SourceFields) -> &Option<String>) -> Option<&'a str> {
    move |field| {
        field(overrides)
            .as_deref()
            .or_else(|| field(base).as_deref())
    }
}

fn quote_models(body: &str, spec: &SourceSpec, checked: Date) -> Result<PriceTable, SourceError> {
    let schedule = spec.schedule.clone().map(Arc::new);
    let default = SourceFields::default();
    let required = filter_rules(&spec.filters)?;
    let excluded = filter_rules(&spec.exclude)?;
    let rewrites: Vec<_> = spec
        .model_rewrites
        .iter()
        .map(|r| Ok((compile(&r.pattern)?, r.replacement.as_str())))
        .collect::<Result<_, SourceError>>()?;
    let all_series = spec
        .series
        .iter()
        .map(|s| {
            Ok((
                &s.fields,
                filter_rules(&s.filters)?,
                filter_rules(&s.exclude)?,
            ))
        })
        .collect::<Result<Vec<_>, SourceError>>()?;
    let singleton = [(&default, Vec::new(), Vec::new())];
    let series = if all_series.is_empty() {
        &singleton[..]
    } else {
        &all_series
    };
    let basis = if spec.basis.as_deref() == Some("input_only") {
        Basis::InputOnly
    } else {
        Basis::PromptTotal
    };
    // 聚合平台可以同时代售其他系列。映射值中 @ 后列出原厂系列前缀。
    let mut models: BTreeMap<(bool, usize, String), (PriceModel, BTreeSet<String>)> =
        BTreeMap::new();
    let mut seen = BTreeSet::new();
    for_each_row(body, spec, |row| {
        if !included(&row, &required, &excluded) {
            return Ok(());
        }
        for (fields, filters, exclude) in series {
            if !included(&row, filters, exclude) {
                continue;
            }
            let field = effective(&spec.fields, fields);
            let Some(model) = field(|f| &f.model).and_then(|v| row.get(v)) else {
                continue;
            };
            let mut model = model.trim().to_ascii_lowercase();
            for (pattern, replacement) in &rewrites {
                model = pattern.replace_all(&model, *replacement).into_owned();
            }
            if !identifier(&model) {
                continue;
            }
            let (provider, first_party, rank) = if let Some(selector) = field(|f| &f.provider) {
                let Some(raw) = row.get(selector) else {
                    continue;
                };
                let Some((rank, (_, mapped))) = spec
                    .provider_map
                    .iter()
                    .enumerate()
                    .find(|(_, (key, _))| key.eq_ignore_ascii_case(&raw))
                else {
                    continue;
                };
                let (provider, own) = mapped.provider.split_once('@').map_or(
                    (mapped.provider.as_str(), true),
                    |(provider, prefixes)| {
                        (
                            provider,
                            prefixes.split('|').any(|p| {
                                model
                                    .rsplit('/')
                                    .next()
                                    .unwrap()
                                    .strip_prefix(p)
                                    .is_some_and(|rest| {
                                        rest.is_empty()
                                            || rest.starts_with(['-', '_', '.', ' '])
                                            || rest.as_bytes()[0].is_ascii_digit()
                                    })
                            }),
                        )
                    },
                );
                (provider, mapped.first_party && own, rank)
            } else {
                (spec.provider.as_str(), spec.first_party, 0)
            };
            if !identifier(provider) || provider.contains('/') {
                return Err(SourceError::Rule("提供方命名空间"));
            }
            let bare = model.rsplit('/').next().unwrap();
            let alias = spec.aliases.get(bare).map_or(bare, String::as_str);
            if !identifier(alias) {
                return Err(SourceError::Rule("模型别名"));
            }
            let id = if first_party {
                alias.to_lowercase()
            } else if let Some((namespace, _)) = model.rsplit_once('/') {
                format!("{provider}/{namespace}/{alias}")
            } else {
                format!("{provider}/{alias}")
            };
            let input = price(&row, field(|f| &f.input), spec.unit)?;
            let output = price(&row, field(|f| &f.output), spec.unit)?;
            if input.is_none() && output.is_none() {
                continue;
            }
            if input.is_none() || output.is_none() {
                return Err(SourceError::Structure("缺少输入或输出价"));
            }
            let service_tier = match field(|f| &f.service_tier) {
                None => ServiceTier::Standard,
                Some(selector) => row
                    .get(selector)
                    .ok_or(SourceError::Structure("缺少已声明的服务层级"))?
                    .parse()
                    .map_err(|_| SourceError::Structure("服务层级无效"))?,
            };
            let from = match &spec.effective_from {
                Some(selector) => row
                    .get(selector)
                    .ok_or(SourceError::Structure("缺少已声明的生效时刻"))?
                    .trim()
                    .parse()
                    .map_err(|_| SourceError::Structure("生效时刻无效"))?,
                None => super::layers::first_date(),
            };
            let off_specs = [
                field(|f| &f.off_peak_input),
                field(|f| &f.off_peak_output),
                field(|f| &f.off_peak_cache_read),
                field(|f| &f.off_peak_cache_write_5m),
                field(|f| &f.off_peak_cache_write_1h),
            ];
            let off_peak = if off_specs.iter().any(Option::is_some) {
                Some(UnitPrices {
                    input: price(&row, off_specs[0], spec.unit)?,
                    output: price(&row, off_specs[1], spec.unit)?,
                    cache_read: price(&row, off_specs[2], spec.unit)?,
                    cache_write_5m: price(&row, off_specs[3], spec.unit)?,
                    cache_write_1h: price(&row, off_specs[4], spec.unit)?,
                })
            } else {
                None
            };
            let active_schedule = off_peak.is_some().then(|| schedule.clone()).flatten();
            let tier = PriceTier {
                off_peak,
                input,
                output,
                cache_read: price(&row, field(|f| &f.cache_read), spec.unit)?,
                cache_write_5m: price(&row, field(|f| &f.cache_write_5m), spec.unit)?,
                cache_write_1h: price(&row, field(|f| &f.cache_write_1h), spec.unit)?,
                prompt_max: bound(field(|f| &f.prompt_max).and_then(|v| row.get(v)))?,
                output_max: bound(field(|f| &f.output_max).and_then(|v| row.get(v)))?,
            };
            if tier.off_peak.as_ref().is_some_and(|off| !off.covers(&tier)) {
                return Err(SourceError::Structure("缺少与高峰对应的空闲单价"));
            }
            if field(|f| &f.prompt_max).is_some_and(|v| row.get(v).is_none())
                || field(|f| &f.output_max).is_some_and(|v| row.get(v).is_none())
            {
                return Err(SourceError::Structure("缺少已声明的档位边界"));
            }
            let mut matches = if first_party {
                vec![
                    format!("{provider}/{bare}"),
                    format!("{provider}/{alias}"),
                    bare.to_owned(),
                    alias.to_owned(),
                ]
            } else {
                vec![format!("{provider}/{model}"), id.clone()]
            };
            matches.sort_unstable();
            matches.dedup();
            let name = field(|f| &f.name)
                .and_then(|v| row.get(v))
                .filter(|s| {
                    !s.trim().is_empty() && s.len() <= 180 && !s.chars().any(char::is_control)
                })
                .map_or_else(|| alias.to_owned(), Cow::into_owned);
            let (entry, match_ids) = models
                .entry((!first_party, rank, model.clone()))
                .or_insert_with(|| {
                    (
                        PriceModel {
                            id,
                            name,
                            provider: provider.to_owned(),
                            currency: Currency::Usd,
                            basis,
                            matches: Vec::new(),
                            default_match: false,
                            user_override: false,
                            supplemental_matches: Vec::new(),
                            normalized_matches: Vec::new(),
                            source_url: spec.url.clone(),
                            checked,
                            groups: Vec::new(),
                        },
                        BTreeSet::new(),
                    )
                });
            if entry.provider != provider {
                return Err(SourceError::Structure("同一模型存在多个自营提供方"));
            }
            match_ids.extend(matches);
            let index = entry
                .groups
                .iter()
                .position(|g| g.service_tier == service_tier && g.from == from);
            let group = match index {
                Some(index) => &mut entry.groups[index],
                None => {
                    entry.groups.push(PriceGroup {
                        schedule: active_schedule.clone(),
                        from,
                        service_tier,
                        tiers: Vec::new(),
                    });
                    entry.groups.last_mut().expect("已添加档位组")
                }
            };
            if group.schedule != active_schedule {
                return Err(SourceError::Structure("同一层级的时段表不一致"));
            }
            if let Some(old) = group
                .tiers
                .iter()
                .find(|t| (t.prompt_max, t.output_max) == (tier.prompt_max, tier.output_max))
            {
                if *old != tier {
                    return Err(SourceError::Structure("同层级档位价格冲突"));
                }
            } else {
                if group.tiers.len() >= 256 {
                    return Err(SourceError::Structure("档位过多"));
                }
                group.tiers.push(tier);
            }
            seen.insert(bare.to_owned());
            seen.insert(alias.to_owned());
            seen.insert(model.clone());
        }
        Ok(())
    })?;
    if !spec
        .required_models
        .iter()
        .all(|name| seen.contains(&name.to_ascii_lowercase()))
    {
        return Err(SourceError::MissingRequired);
    }
    if models.is_empty() {
        return Err(SourceError::Empty);
    }
    let mut chosen = BTreeSet::new();
    let mut table = PriceTable {
        models: models
            .into_iter()
            .filter(|((resale, _, _), (m, _))| {
                (!*resale || super::has_price(m))
                    && chosen.insert(crate::matching::global_key(&m.id))
            })
            .map(|(_, entry)| entry)
            .map(|(mut model, ids)| {
                model.matches = ids.into_iter().collect();
                model.normalized_matches =
                    crate::matching::trusted_normalized_rules(&model.matches);
                model
            })
            .collect(),
    };
    if table.models.is_empty() {
        return Err(SourceError::Empty);
    }
    let mut aliases = BTreeSet::new();
    for model in &mut table.models {
        for alias in &model.matches {
            if !aliases.insert(alias.to_ascii_lowercase()) {
                return Err(SourceError::Structure("模型之间存在重复匹配别名"));
            }
        }
        for group in &mut model.groups {
            if group.tiers.len() > 256
                || group.tiers.iter().any(|tier| {
                    !group
                        .tiers
                        .iter()
                        .any(|t| t.prompt_max == tier.prompt_max && t.output_max.is_none())
                })
            {
                return Err(SourceError::Structure("输出档位缺少无上限价格或档位过多"));
            }
            group.tiers.sort_by_key(|t| {
                (
                    t.prompt_max.unwrap_or(u64::MAX),
                    t.output_max.unwrap_or(u64::MAX),
                )
            });
        }
        model
            .groups
            .sort_by_key(|g| (g.from, g.service_tier.as_str()));
    }
    Ok(table)
}

pub fn extract(spec: &SourceSpec, bytes: &[u8], checked: Date) -> Result<PriceTable, SourceError> {
    spec.validate()?;
    if bytes.len() > spec.byte_limit() {
        return Err(SourceError::TooLarge(spec.byte_limit()));
    }
    let body = std::str::from_utf8(bytes).map_err(|_| SourceError::Encoding)?;
    let decoded;
    let body = if let Some(pattern) = &spec.payload {
        let capture = compile(pattern)?
            .captures(body)
            .and_then(|c| c.name("payload"))
            .ok_or(SourceError::Structure("找不到声明的内嵌内容"))?
            .as_str();
        decoded = if capture.starts_with('"') {
            serde_json::from_str::<String>(capture)
        } else {
            serde_json::from_str::<String>(&format!("\"{capture}\""))
        }
        .map_err(|_| SourceError::Structure("内嵌内容不是 JSON 字符串"))?;
        decoded.as_str()
    } else {
        body
    };
    quote_models(body, spec, checked)
}

fn for_each_row(
    body: &str,
    spec: &SourceSpec,
    mut consume: impl FnMut(Row<'_>) -> Result<(), SourceError>,
) -> Result<(), SourceError> {
    match spec.format {
        SourceFormat::Json => {
            let mut parts = pointer_parts(&spec.rows).ok_or(SourceError::Rule("JSON 行指针"))?;
            if !parts.iter().any(|p| p == "*") {
                parts.push("*".to_owned());
            }
            let plan = Projection::compile(spec)?;
            let inspect_keys =
                filter_selectors(spec).any(|selector| json_key_filter(selector).is_some());
            // RawValue 只借用正文切片；此处同时校验尾部没有多余的 JSON 或垃圾。
            let root: &RawValue =
                serde_json::from_str(body).map_err(|_| SourceError::Structure("JSON 响应"))?;
            let mut count = 0;
            walk_rows(root, &parts, None, None, &mut |row, key, parent| {
                if count == MAX_ROWS {
                    return Err(SourceError::Structure("行数超过上限"));
                }
                count += 1;
                let mut fields = HashMap::new();
                let mut keys = Vec::new();
                let keys_enabled = inspect_keys && row.get().starts_with('{');
                plan.read(row, &mut fields, keys_enabled.then_some(&mut keys))?;
                if let Some(k) = key {
                    fields.insert("@key", Cow::Borrowed(k));
                }
                if let Some(p) = parent {
                    fields.insert("@parent", Cow::Borrowed(p));
                }
                consume(Row::Json { fields, keys })
            })
        }
        SourceFormat::Table => {
            for row in tables::rows(body, spec)? {
                consume(row)?;
            }
            Ok(())
        }
        SourceFormat::Regex => {
            let regex = compile(&spec.rows)?;
            let fields: Vec<_> = regex.capture_names().flatten().collect();
            for (idx, captures) in regex.captures_iter(body).enumerate() {
                if idx == MAX_ROWS {
                    return Err(SourceError::Structure("行数超过上限"));
                }
                consume(Row::Map(
                    fields
                        .iter()
                        .filter_map(|&name| {
                            captures
                                .name(name)
                                .map(|v| (name.to_owned(), v.as_str().to_owned()))
                        })
                        .collect(),
                ))?;
            }
            Ok(())
        }
    }
}
