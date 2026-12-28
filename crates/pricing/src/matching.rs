use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
};

use jiff::civil::Date;
use regex::Regex;

use crate::{PriceModel, PriceTable};

type MatchIndex = (usize, usize);

fn exact_priority(model: &PriceModel, listed: bool) -> u8 {
    if model.user_override && !model.default_match && listed {
        3
    } else if model.default_match {
        2
    } else {
        u8::from(listed)
    }
}

pub(crate) fn normalized_priority(model: &PriceModel) -> u8 {
    if model.user_override && !model.default_match {
        2
    } else {
        u8::from(model.default_match)
    }
}

#[derive(Clone, Copy)]
struct ExactRule {
    index: MatchIndex,
    allow_namespace: bool,
}

// 三种格式显式分开，不将版本号、非法月日或部分日期当作发布日期。
static DATE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-([0-9]{8}|[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9]{4})\z").unwrap());

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RuleDate {
    MonthDay(i8, i8),
    Full(Date),
    Undated,
}

fn date_suffix(value: &str) -> Option<(&str, RuleDate)> {
    let found = DATE_SUFFIX.find(value)?;
    let raw = &value[found.start() + 1..];
    let date = match raw.len() {
        4 => {
            let month = raw[..2].parse().ok()?;
            let day = raw[2..].parse().ok()?;
            Date::new(2000, month, day).ok()?; // 无年份：仅验证月日，允许 02-29。
            RuleDate::MonthDay(month, day)
        }
        8 | 10 => {
            let year = raw[..4].parse().ok()?;
            let (month, day) = if raw.len() == 8 {
                (&raw[4..6], &raw[6..])
            } else {
                (&raw[5..7], &raw[8..])
            };
            RuleDate::Full(Date::new(year, month.parse().ok()?, day.parse().ok()?).ok()?)
        }
        _ => unreachable!(),
    };
    Some((&value[..found.start()], date))
}

fn without_label(value: &str) -> &str {
    crate::model_name::WORDS
        .labels
        .iter()
        .find_map(|label| value.strip_suffix(label)?.strip_suffix('-'))
        .unwrap_or(value)
}

pub(crate) fn normalized(lowercase: &str) -> (String, RuleDate) {
    let name = lowercase.rsplit('/').next().unwrap_or_default();
    let mut key = name.replace(['.', '_', ' '], "-");
    let unlabeled = without_label(&key);
    let (base, date) = date_suffix(unlabeled).unwrap_or((unlabeled, RuleDate::Undated));
    let end = without_label(base).len();
    key.truncate(end);
    (key, date)
}

/// 各定价层合并同一模型 ID 的键。
pub fn global_key(name: &str) -> String {
    name.rsplit('/')
        .next()
        .unwrap()
        .to_lowercase()
        .replace(['.', '_', ' '], "-")
}

fn request_key(name: &str) -> String {
    let (form, date) = normalized(name);
    format!("{form}:{date:?}")
}

pub(crate) fn fallback_rank(key: &str, normalized: &str, date: RuleDate) -> (bool, RuleDate) {
    let bare = global_key(key);
    (
        date_suffix(&bare).map_or(bare.as_str(), |(s, _)| s) == normalized,
        date,
    )
}

pub(crate) fn trusted_normalized_rules(rules: &[String]) -> Vec<String> {
    rules
        .iter()
        .filter(|r| !r.ends_with('*'))
        .cloned()
        .collect()
}

#[cfg(test)]
thread_local! {
    pub(crate) static CONSTRUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// 已加载价格表的匹配索引；价格表更新时需重新构建。
///
/// 精确规则使用哈希表，前缀规则按长度降序扫描。前缀规则数 P 由价格表中
/// 声明的规则数决定，加载器没有固定数量上限；一次匹配最多扫描 2P 条。
/// 预期耗时随规则数与待比较字符串长度增长，尚无实测耗时。
pub struct PriceMatcher {
    maps: HashMap<String, Vec<CompiledMap>>,
    links: HashMap<String, Option<usize>>,
    parsed: crate::model_name::Index,
    table: Arc<PriceTable>,
    exact: HashMap<String, ExactRule>,
    prefixes: Vec<(String, MatchIndex)>,
    separated: HashMap<String, Option<MatchIndex>>,
    dated: HashMap<String, MatchIndex>,
    normalized: HashMap<String, MatchIndex>,
}

impl PriceMatcher {
    /// 从已经过加载校验的价格表构建索引。
    pub fn new(table: Arc<PriceTable>) -> Self {
        #[cfg(test)]
        CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
        // 默认用户条目与下层同等级、同名时优先。独立保留原名精确索引：
        // 带路径或标点的逐字规则仍优先于折叠后的近似拼写。
        let mut user_names = HashMap::<String, u8>::new();
        for model in table
            .models
            .iter()
            .filter(|m| normalized_priority(m) > 0 && !m.normalized_matches.is_empty())
        {
            for name in model
                .normalized_matches
                .iter()
                .chain(std::iter::once(&model.id))
            {
                let priority = normalized_priority(model);
                user_names
                    .entry(global_key(name))
                    .and_modify(|old| *old = (*old).max(priority))
                    .or_insert(priority);
            }
        }
        let mut exact = HashMap::<String, ExactRule>::new();
        let mut prefixes = Vec::new();
        let mut separated: HashMap<String, Option<MatchIndex>> = HashMap::new();
        let mut dated = HashMap::<String, (MatchIndex, bool)>::new();
        let mut fallback: HashMap<String, (MatchIndex, (bool, RuleDate))> = HashMap::new();
        for (model_index, model) in table.models.iter().enumerate() {
            let eligible: HashSet<_> = model
                .normalized_matches
                .iter()
                .map(|rule| rule.to_lowercase())
                .collect();
            for (rule_index, rule) in model
                .matches
                .iter()
                .chain(std::iter::once(&model.id))
                .enumerate()
            {
                let key = rule.to_lowercase();
                let index = (model_index, rule_index);
                if let Some(prefix) = key.strip_suffix('*') {
                    prefixes.push((prefix.to_owned(), index));
                } else {
                    let allow_namespace = eligible.contains(&key)
                        || (rule_index == model.matches.len() && !eligible.is_empty());
                    if allow_namespace
                        && user_names
                            .get(&global_key(&key))
                            .is_none_or(|rank| normalized_priority(model) >= *rank)
                    {
                        let tail = key.rsplit('/').next().unwrap();
                        separated
                            .entry(tail.replace(['.', '_', ' '], "-"))
                            .and_modify(|slot| {
                                if slot.is_some_and(|(i, _)| i != model_index) {
                                    *slot = None;
                                }
                            })
                            .or_insert(Some(index));
                        let (form, date) = normalized(&key);
                        if !form.is_empty() {
                            let rank = fallback_rank(&key, &form, date);
                            dated
                                .entry(request_key(&key))
                                .and_modify(|(best, plain)| {
                                    let prefer = (rank.0, normalized_priority(model));
                                    let old = (*plain, normalized_priority(&table.models[best.0]));
                                    if prefer > old || (prefer == old && rank.0) {
                                        (*best, *plain) = (index, rank.0);
                                    }
                                })
                                .or_insert((index, rank.0));
                            fallback
                                .entry(form)
                                .and_modify(|best| {
                                    if (rank, normalized_priority(model))
                                        > (best.1, normalized_priority(&table.models[best.0.0]))
                                    {
                                        *best = (index, rank);
                                    }
                                })
                                .or_insert((index, rank));
                        }
                    }
                    let rule = ExactRule {
                        index,
                        allow_namespace,
                    };
                    exact
                        .entry(key)
                        .and_modify(|previous| {
                            let old = &table.models[previous.index.0];
                            let prefer = exact_priority(model, rule_index < model.matches.len());
                            let prior = exact_priority(old, previous.index.1 < old.matches.len());
                            let replace = prefer > prior
                                || (prefer == prior && rule_index < model.matches.len());
                            if replace {
                                *previous = rule;
                            }
                        })
                        .or_insert(rule);
                }
            }
        }
        prefixes.sort_by_key(|(prefix, (model, _))| {
            (
                Reverse(prefix.len()),
                Reverse(exact_priority(&table.models[*model], true)),
            )
        });
        Self {
            maps: HashMap::new(),
            links: HashMap::new(),
            parsed: crate::model_name::Index::build(&table, &user_names),
            table,
            exact,
            prefixes,
            separated,
            dated: dated.into_iter().map(|(k, (v, _))| (k, v)).collect(),
            normalized: fallback.into_iter().map(|(k, (v, _))| (k, v)).collect(),
        }
    }

    /// 所有请求按模型名查价，提供方仅供时段策略使用。
    pub fn find(&self, _provider: Option<&str>, model: &str) -> Option<(&PriceModel, &str)> {
        self.resolve("", model, jiff::Timestamp::MIN)
            .map(|m| (m.model, m.rule))
    }

    pub fn with_links(mut self, data: &crate::OverrideData) -> Result<Self, crate::PriceError> {
        data.validate()?;
        let ids: HashMap<_, _> = self
            .table
            .models
            .iter()
            .enumerate()
            .map(|(i, m)| (m.id.to_lowercase(), i))
            .collect();
        self.links = data
            .links
            .iter()
            .map(|l| {
                (
                    l.model.to_lowercase(),
                    ids.get(&l.target.to_lowercase()).copied(),
                )
            })
            .collect();
        Ok(self)
    }

    pub fn missing_target(&self, name: &str) -> bool {
        matches!(self.links.get(&name.to_lowercase()), Some(None))
    }

    fn linked(&self, key: &str, estimated: bool) -> Option<ModelMatch<'_>> {
        let model = &self.table.models[(*self.links.get(key)?)?];
        Some(ModelMatch {
            model,
            rule: &model.id,
            kind: MatchKind::Linked,
            estimated,
        })
    }

    pub fn add_maps(&mut self, plugin: &str, maps: &[ModelMap]) -> Result<(), String> {
        self.maps
            .insert(plugin.to_owned(), ModelMap::compile(maps)?);
        Ok(())
    }

    pub fn boundaries(&self, plugin: &str, key: &str) -> Vec<jiff::Timestamp> {
        let mut times = vec![jiff::Timestamp::MIN];
        if let Some(maps) = self.maps.get(plugin) {
            times.extend(
                maps.iter()
                    .filter(|m| m.regex.is_match(key))
                    .filter_map(|m| m.from),
            );
        }
        times.sort();
        times.dedup();
        times
    }

    pub fn resolve(
        &self,
        plugin_id: &str,
        model: &str,
        at: jiff::Timestamp,
    ) -> Option<ModelMatch<'_>> {
        let key = model.to_lowercase();
        let tail = key.rsplit('/').next()?;
        if !tail.split(['-', '_', '.', ' ']).any(|word| {
            word.chars().any(char::is_alphabetic)
                && !crate::model_name::WORDS
                    .labels
                    .iter()
                    .any(|label| label == word)
        }) {
            return None;
        }
        if let Some(hit) = self.linked(&key, false) {
            return Some(hit);
        }
        let hit = if self.find_form(&key).is_none()
            && key.len() <= 256
            && let Some(map) = self.maps.get(plugin_id).and_then(|maps| {
                maps.iter()
                    .filter(|m| m.from.is_none_or(|t| t <= at) && m.regex.is_match(model))
                    .max_by_key(|m| (m.named, m.from))
            }) {
            let mut target = String::new();
            map.regex.captures(model)?.expand(&map.model, &mut target);
            let mut hit = self.lookup(&target.to_lowercase(), true)?;
            hit.kind = MatchKind::Mapped;
            hit
        } else {
            self.lookup(&key, true)?
        };
        Some(
            self.linked(&hit.model.id.to_lowercase(), hit.estimated)
                .unwrap_or(hit),
        )
    }

    fn lookup(&self, key: &str, effort: bool) -> Option<ModelMatch<'_>> {
        if let Some((model, rule)) = self.find_form(key) {
            return Some(ModelMatch {
                model,
                rule,
                kind: MatchKind::Exact,
                estimated: false,
            });
        }
        if key.len() > 256 {
            return None;
        }
        let tail = key.rsplit('/').next()?;
        // 仅多了命名空间时，采用裸名明确命中的可信 ID / 别名。先折叠分隔符
        // 会把另一条目的近似拼写也引进来，甚至让已知别名变成歧义。不要扩展通配规则。
        if tail != key
            && let Some(rule) = self.exact.get(tail).filter(|rule| rule.allow_namespace)
        {
            let (model, rule) = self.entry(rule.index);
            return Some(ModelMatch {
                model,
                rule,
                kind: MatchKind::Normalized,
                estimated: false,
            });
        }
        let separated = tail.replace(['.', '_', ' '], "-");
        let form = normalized(key).0;
        let index = if let Some(index) = self.separated.get(&separated) {
            Some((*index)?)
        } else if let Some(index) = self.parsed.variant(key) {
            let model = &self.table.models[index?];
            return Some(ModelMatch {
                model,
                rule: &model.id,
                kind: MatchKind::Parsed,
                estimated: false,
            });
        } else {
            // 去掉浮动标签或日期后仍有独立报价的标签时，不能越过它回到基础型号。
            let untagged = without_label(&separated);
            let named = if untagged != separated {
                self.separated.get(untagged)
            } else {
                None
            };
            let named = named.or_else(|| {
                let (base, _) = date_suffix(untagged)?;
                (without_label(base) != base)
                    .then(|| self.separated.get(base))
                    .flatten()
            });
            if let Some(found) = named {
                Some((*found)?)
            } else {
                self.dated
                    .get(&request_key(key))
                    .or_else(|| self.normalized.get(&form))
                    .copied()
            }
        };
        if let Some(idx) = index {
            let (model, rule) = self.entry(idx);
            return Some(ModelMatch {
                model,
                rule,
                kind: MatchKind::Normalized,
                estimated: false,
            });
        }
        if effort
            && let Some((base, last)) = form.rsplit_once('-')
            && crate::model_name::WORDS.effort.iter().any(|w| w == last)
            && !self.parsed.tier(base, last)
        {
            let original = key
                .rsplit_once(['-', '.', '_', ' '])
                .filter(|(_, suffix)| *suffix == last)
                .map_or(base, |(name, _)| name);
            if let Some(mut hit) = self.lookup(original, false)
                && !hit.estimated
            {
                hit.kind = MatchKind::Parsed;
                return Some(hit);
            }
        }
        let (i, estimated) = self.parsed.lookup(tail, &self.table)?;
        let model = &self.table.models[i];
        Some(ModelMatch {
            model,
            rule: &model.id,
            kind: if estimated {
                MatchKind::Estimated
            } else {
                MatchKind::Parsed
            },
            estimated,
        })
    }

    fn find_form(&self, value: &str) -> Option<(&PriceModel, &str)> {
        self.exact
            .get(value)
            .map(|rule| rule.index)
            .or_else(|| {
                self.prefixes
                    .iter()
                    .find(|(prefix, _)| value.starts_with(prefix))
                    .map(|(_, found)| *found)
            })
            .map(|index| self.entry(index))
    }

    fn entry(&self, (model_index, rule_index): MatchIndex) -> (&PriceModel, &str) {
        let model = &self.table.models[model_index];
        (model, model.matches.get(rule_index).unwrap_or(&model.id))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    Linked,
    Exact,
    Mapped,
    Normalized,
    Parsed,
    Estimated,
}

#[derive(Debug, Clone, Copy)]
pub struct ModelMatch<'a> {
    pub model: &'a PriceModel,
    pub kind: MatchKind,
    pub(crate) rule: &'a str,
    estimated: bool,
}
impl ModelMatch<'_> {
    pub fn is_estimated(&self) -> bool {
        self.estimated
    }
}
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelMap {
    pub name: Option<String>,
    pub pattern: Option<String>,
    pub model: String,
    pub from: Option<String>,
}

struct CompiledMap {
    regex: Regex,
    named: bool,
    model: String,
    from: Option<jiff::Timestamp>,
}

impl ModelMap {
    pub fn validate(maps: &[Self]) -> Result<(), String> {
        Self::compile(maps).map(drop)
    }
    fn compile(maps: &[Self]) -> Result<Vec<CompiledMap>, String> {
        let mut seen = HashSet::new();
        let refs = Regex::new(r"\$(?:\{([a-zA-Z0-9_]+)\}|([a-zA-Z0-9_]+))").unwrap();
        maps.iter()
            .map(|m| {
                let pattern = match (&m.name, &m.pattern) {
                    (Some(n), None) if !n.trim().is_empty() => format!(r"\A{}\z", regex::escape(n)),
                    (None, Some(p)) if !p.trim().is_empty() => p.clone(),
                    _ => return Err("name / pattern".into()),
                };
                let from = m
                    .from
                    .as_deref()
                    .map(str::parse::<crate::PriceFrom>)
                    .transpose()
                    .map_err(|e| e.to_string())?
                    .map(|t| t.timestamp());
                if !seen.insert((m.name.is_some(), pattern.to_lowercase(), from)) {
                    return Err("duplicate model_map".into());
                }
                let regex = regex::RegexBuilder::new(&pattern)
                    .case_insensitive(true)
                    .size_limit(1 << 20)
                    .build()
                    .map_err(|e| e.to_string())?;
                if m.model.trim().is_empty() {
                    return Err("model".into());
                }
                for c in refs.captures_iter(&m.model) {
                    let id = c.get(1).or_else(|| c.get(2)).unwrap().as_str();
                    if !id.parse::<usize>().is_ok_and(|i| i < regex.captures_len())
                        && !regex.capture_names().flatten().any(|n| n == id)
                    {
                        return Err(format!("model: {id}"));
                    }
                }
                Ok(CompiledMap {
                    regex,
                    named: m.name.is_some(),
                    model: m.model.clone(),
                    from,
                })
            })
            .collect()
    }
}
