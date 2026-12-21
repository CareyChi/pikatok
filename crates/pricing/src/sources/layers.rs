use std::collections::{BTreeSet, HashMap, HashSet};

use jiff::civil::Date;
use model::ServiceTier;

use crate::{PriceError, PriceGroup, PriceModel, PriceTable, PriceTier, overrides::check_matches};

const FIRST_DATE: Date = jiff::civil::date(2025, 1, 1);

fn effective(model: &PriceModel, service: ServiceTier, day: Date) -> Option<&PriceGroup> {
    model
        .groups
        .iter()
        .filter(|g| g.service_tier == service && g.from <= day)
        .max_by_key(|g| g.from)
}

fn boundaries(group: &PriceGroup) -> impl Iterator<Item = (Option<u64>, Option<u64>)> + '_ {
    group.tiers.iter().map(|t| (t.prompt_max, t.output_max))
}

fn supplement(group: &mut PriceGroup, fallback: &PriceGroup) {
    if !boundaries(group).eq(boundaries(fallback)) {
        return;
    }
    for (tier, lower) in group.tiers.iter_mut().zip(&fallback.tiers) {
        let PriceTier {
            cache_read,
            cache_write_5m,
            cache_write_1h,
            ..
        } = tier;
        *cache_read = cache_read.or(lower.cache_read);
        *cache_write_5m = cache_write_5m.or(lower.cache_write_5m);
        *cache_write_1h = cache_write_1h.or(lower.cache_write_1h);
    }
}

fn groups(layers: &[&PriceModel], only: Option<Date>) -> Vec<PriceGroup> {
    let currency = layers[0].currency;
    let basis = layers[0].basis;
    let eligible: Vec<_> = layers
        .iter()
        .copied()
        .filter(|m| m.currency == currency && m.basis == basis)
        .collect();
    let keys: BTreeSet<_> = eligible
        .iter()
        .flat_map(|m| {
            m.groups
                .iter()
                .map(|g| (g.service_tier.as_str(), only.unwrap_or(g.from)))
        })
        .collect();
    let mut result: Vec<PriceGroup> = Vec::new();
    for (name, day) in keys {
        let service: ServiceTier = name.parse().expect("已验证服务层级");
        let mut candidates = eligible.iter().filter_map(|m| effective(m, service, day));
        let Some(first) = candidates.next() else {
            continue;
        };
        let mut group = first.clone();
        group.from = day;
        for next in candidates {
            supplement(&mut group, next);
        }
        if result
            .last()
            .is_none_or(|old| old.service_tier != group.service_tier || old.tiers != group.tiers)
        {
            result.push(group);
        }
    }
    result.sort_by_key(|g| (g.from, g.service_tier.as_str()));
    result
}

fn first_party(model: &PriceModel) -> bool {
    model.matches.iter().any(|s| !s.contains('/'))
}

#[derive(Default)]
struct Index {
    ids: HashMap<(String, String, bool), usize>,
    forms: HashMap<(String, String, bool), usize>,
}

impl Index {
    fn locate(&self, m: &PriceModel) -> Option<usize> {
        let provider = m.provider.to_ascii_lowercase();
        let origin = first_party(m);
        self.ids
            .get(&(provider.clone(), m.id.to_lowercase(), origin))
            .copied()
            .or_else(|| {
                m.matches
                    .iter()
                    .filter(|rule| !rule.ends_with('*'))
                    .find_map(|rule| {
                        self.forms
                            .get(&(provider.clone(), rule.to_lowercase(), origin))
                            .copied()
                    })
            })
    }

    fn insert(&mut self, m: &PriceModel, i: usize) {
        let provider = m.provider.to_ascii_lowercase();
        let origin = first_party(m);
        self.ids
            .entry((provider.clone(), m.id.to_lowercase(), origin))
            .or_insert(i);
        for rule in &m.matches {
            if !rule.ends_with('*') {
                self.forms
                    .entry((provider.clone(), rule.to_lowercase(), origin))
                    .or_insert(i);
            }
        }
    }
}

/// 插入新来源时不夺取先出现模型的精确匹配；网关保留自己的限定名。
fn unique_models(models: Vec<PriceModel>) -> Result<PriceTable, PriceError> {
    let mut ids = BTreeSet::new();
    let mut claimed = BTreeSet::new();
    let mut result = Vec::new();
    for mut model in models {
        model.matches.retain(|m| claimed.insert(m.to_lowercase()));
        if model.matches.is_empty() {
            continue;
        }
        if ids.contains(&model.id) {
            model.id = format!("{}/{}", model.provider, model.id);
        }
        if !ids.insert(model.id.clone()) {
            return Err(PriceError::DuplicateId { id: model.id });
        }
        result.push(model);
    }
    check_matches(&result)?;
    Ok(PriceTable { models: result })
}

fn buckets<'a>(layers: &[&'a PriceTable]) -> Vec<Vec<&'a PriceModel>> {
    let mut index = Index::default();
    let mut out: Vec<Vec<&PriceModel>> = Vec::new();
    for layer in layers {
        for m in &layer.models {
            let i = index.locate(m).unwrap_or_else(|| {
                out.push(Vec::new());
                out.len() - 1
            });
            index.insert(m, i);
            out[i].push(m);
        }
    }
    out
}

fn with_matches(model: &mut PriceModel, other: &PriceModel) {
    let mut seen: BTreeSet<_> = model.matches.iter().map(|v| v.to_lowercase()).collect();
    model.matches.extend(
        other
            .matches
            .iter()
            .filter(|v| seen.insert(v.to_lowercase()))
            .cloned(),
    );
}

/// 将高至低各层叠加，保持每层自身的日期边界。插件嵌入层只应传给该插件的计价器。
pub fn merge_price_layers(layers: &[&PriceTable]) -> Result<PriceTable, PriceError> {
    merged(layers, None)
}

fn merged(layers: &[&PriceTable], only: Option<Date>) -> Result<PriceTable, PriceError> {
    unique_models(
        buckets(layers)
            .into_iter()
            .map(|bucket| {
                let mut picked = bucket[0].clone();
                for lower in &bucket[1..] {
                    with_matches(&mut picked, lower);
                }
                picked.groups = groups(&bucket, only);
                picked
            })
            .filter(|m| !m.groups.is_empty())
            .collect(),
    )
}

/// 当前有效来源优先级顺序为高至低。旧有效表、随包未来计划各自保留。只有
/// 完全没有已知价格历史的模型才从首日起算；新增层级或改价从 UTC 观察日起算。
pub fn reconcile_history(
    previous: &PriceTable,
    baseline: &PriceTable,
    ordered: &[&PriceTable],
    as_of: Date,
) -> Result<PriceTable, PriceError> {
    let current = merged(ordered, Some(as_of))?;
    let [existing, bundled, live] = [previous, baseline, &current].map(|table| {
        table
            .models
            .iter()
            .map(std::ptr::from_ref)
            .collect::<HashSet<_>>()
    });
    let mut output = Vec::new();
    for bucket in buckets(&[previous, baseline, &current]) {
        let identify = |set: &HashSet<*const PriceModel>| {
            bucket
                .iter()
                .copied()
                .find(|m| set.contains(&std::ptr::from_ref(*m)))
        };
        let old = identify(&existing);
        let base = identify(&bundled);
        let observed = identify(&live);
        let known_history = old.into_iter().chain(base).any(|m| !m.groups.is_empty());
        let mut model = old.or(base).or(observed).expect("价格分组非空").clone();
        if old.is_none() && base.is_none() {
            model.groups.clear();
        }
        if let Some(base) = base
            && base.currency == model.currency
            && base.basis == model.basis
        {
            for g in &base.groups {
                if !model
                    .groups
                    .iter()
                    .any(|old| old.from == g.from && old.service_tier == g.service_tier)
                {
                    model.groups.push(g.clone());
                }
            }
        }
        if let Some(observed) = observed {
            // 组无法携带币种或计档口径。不可把不同口径的历史单价改名后沿用。
            if model.currency != observed.currency || model.basis != observed.basis {
                output.push(model);
                continue;
            }
            with_matches(&mut model, observed);
            model.checked = observed.checked;
            model.source_url.clone_from(&observed.source_url);
            for observed in &observed.groups {
                let service = observed.service_tier;
                if effective(&model, service, as_of).is_some_and(|g| g.tiers == observed.tiers) {
                    continue;
                }
                let from = if known_history { as_of } else { FIRST_DATE };
                let mut group = observed.clone();
                group.from = from;
                if let Some(same_day) = model
                    .groups
                    .iter_mut()
                    .find(|g| g.from == from && g.service_tier == service)
                {
                    *same_day = group;
                } else {
                    model.groups.push(group);
                }
            }
        }
        model
            .groups
            .sort_by_key(|g| (g.from, g.service_tier.as_str()));
        output.push(model);
    }
    unique_models(output)
}
