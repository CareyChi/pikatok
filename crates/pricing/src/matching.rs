use std::{cmp::Reverse, collections::HashMap, sync::Arc};

use crate::{PriceModel, PriceTable};

type MatchIndex = (usize, usize);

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
}

impl PriceMatcher {
    /// 从已经过加载校验的价格表构建索引。
    pub fn new(table: Arc<PriceTable>) -> Self {
        #[cfg(test)]
        CONSTRUCTIONS.with(|count| count.set(count.get() + 1));
        let mut exact = HashMap::new();
        let mut prefixes = Vec::new();
        for (model_index, model) in table.models.iter().enumerate() {
            for (rule_index, rule) in model.matches.iter().enumerate() {
                let key = rule.to_lowercase();
                if let Some(prefix) = key.strip_suffix('*') {
                    prefixes.push((prefix.to_owned(), (model_index, rule_index)));
                } else {
                    exact.entry(key).or_insert((model_index, rule_index));
                }
            }
        }
        prefixes.sort_by_key(|(prefix, _)| Reverse(prefix.len()));
        Self {
            table,
            exact,
            prefixes,
        }
    }

    /// 按 provider/model、model 的顺序匹配，返回模型和原始规则。
    pub fn find(&self, provider: Option<&str>, model: &str) -> Option<(&PriceModel, &str)> {
        if let Some(provider) = provider.filter(|value| !value.is_empty()) {
            let qualified = format!("{provider}/{model}").to_lowercase();
            if let Some(found) = self.find_form(&qualified) {
                return Some(found);
            }
        }
        self.find_form(&model.to_lowercase())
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
            .map(|(model_index, rule_index)| {
                let model = &self.table.models[model_index];
                (model, model.matches[rule_index].as_str())
            })
    }
}
