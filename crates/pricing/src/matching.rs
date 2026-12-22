use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
};

use jiff::civil::Date;
use regex::Regex;

use crate::{PriceModel, PriceTable};

type MatchIndex = (usize, usize);

// 三种格式显式分开，不将版本号、非法月日或部分日期当作发布日期。
static DATE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-([0-9]{8}|[0-9]{4}-[0-9]{2}-[0-9]{2}|[0-9]{4})\z").unwrap());

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RuleDate {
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
    value
        .strip_suffix("-free")
        .or_else(|| value.strip_suffix("-tiered"))
        .unwrap_or(value)
}

fn normalized(lowercase: &str) -> (String, RuleDate) {
    let name = lowercase.rsplit('/').next().unwrap_or_default();
    let mut key = name.replace(['.', '_', ' '], "-");
    let unlabeled = without_label(&key);
    let (base, date) = date_suffix(unlabeled).unwrap_or((unlabeled, RuleDate::Undated));
    let end = without_label(base).len();
    key.truncate(end);
    (key, date)
}

/// 自营报价声明裸名，转售报价只声明服务商限定名。
pub(crate) fn trusted_normalized_rules(rules: &[String]) -> Vec<String> {
    if rules.iter().any(|rule| !rule.contains('/')) {
        rules
            .iter()
            .filter(|rule| !rule.ends_with('*'))
            .cloned()
            .collect()
    } else {
        Vec::new()
    }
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
    table: Arc<PriceTable>,
    exact: HashMap<String, MatchIndex>,
    prefixes: Vec<(String, MatchIndex)>,
    normalized: HashMap<String, MatchIndex>,
}

impl PriceMatcher {
    /// 从已经过加载校验的价格表构建索引。
    pub fn new(table: Arc<PriceTable>) -> Self {
        #[cfg(test)]
        CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
        let mut exact = HashMap::new();
        let mut prefixes = Vec::new();
        let mut fallback: HashMap<String, (MatchIndex, RuleDate)> = HashMap::new();
        for (model_index, model) in table.models.iter().enumerate() {
            let eligible: HashSet<_> = model
                .normalized_matches
                .iter()
                .map(|rule| rule.to_lowercase())
                .collect();
            for (rule_index, rule) in model.matches.iter().enumerate() {
                let key = rule.to_lowercase();
                let index = (model_index, rule_index);
                if let Some(prefix) = key.strip_suffix('*') {
                    prefixes.push((prefix.to_owned(), index));
                } else {
                    if eligible.contains(&key) {
                        let (form, date) = normalized(&key);
                        if !form.is_empty() {
                            fallback
                                .entry(form)
                                .and_modify(|best| {
                                    if date > best.1 {
                                        *best = (index, date);
                                    }
                                })
                                .or_insert((index, date));
                        }
                    }
                    exact.entry(key).or_insert(index);
                }
            }
        }
        prefixes.sort_by_key(|(prefix, _)| Reverse(prefix.len()));
        Self {
            table,
            exact,
            prefixes,
            normalized: fallback.into_iter().map(|(k, (v, _))| (k, v)).collect(),
        }
    }

    /// 先尝试 provider/model 和 model 的原规则，均未命中时才比较规范名。
    pub fn find(&self, provider: Option<&str>, model: &str) -> Option<(&PriceModel, &str)> {
        if let Some(provider) = provider.filter(|value| !value.is_empty()) {
            let qualified = format!("{provider}/{model}").to_lowercase();
            if let Some(found) = self.find_form(&qualified) {
                return Some(found);
            }
        }
        let model = model.to_lowercase();
        self.find_form(&model).or_else(|| {
            self.normalized
                .get(&normalized(&model).0)
                .copied()
                .map(|index| self.entry(index))
        })
    }

    /// 日志模型名的展示名称：命中条目的 `name`，匹配不到时为原名（pricing.md §8.2）。
    pub fn display_name<'a>(&'a self, provider: Option<&str>, model: &'a str) -> &'a str {
        self.find(provider, model)
            .map_or(model, |(found, _)| &found.name)
    }

    fn find_form(&self, value: &str) -> Option<(&PriceModel, &str)> {
        self.exact
            .get(value)
            .copied()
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
        (model, &model.matches[rule_index])
    }
}
