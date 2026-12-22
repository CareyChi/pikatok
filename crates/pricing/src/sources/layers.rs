use std::collections::{BTreeSet, HashMap, HashSet};

use model::{PriceFrom, ServiceTier};

use crate::{PriceError, PriceGroup, PriceModel, PriceTable, PriceTier, overrides::check_matches};

pub(super) fn first_date() -> PriceFrom {
    PriceFrom::from_date(jiff::civil::date(2025, 1, 1)).expect("固定 UTC 起点")
}

fn effective(model: &PriceModel, service: ServiceTier, day: PriceFrom) -> Option<&PriceGroup> {
    model
        .groups
        .iter()
        .filter(|g| g.service_tier == service && g.from <= day)
        .max_by_key(|g| g.from)
}

fn boundaries(group: &PriceGroup) -> impl Iterator<Item = (Option<u64>, Option<u64>)> + '_ {
    group.tiers.iter().map(|t| (t.prompt_max, t.output_max))
}

fn compatible_schedules(a: &PriceGroup, b: &PriceGroup) -> bool {
    match (a.schedule.as_deref(), b.schedule.as_deref()) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same_billing_windows(b),
        _ => false,
    }
}

fn supplement(group: &mut PriceGroup, fallback: &PriceGroup) -> bool {
    // 时段语义不同时，保守保留缺字段，不能用较低优先级的高峰价填作全天价。
    if !compatible_schedules(group, fallback) || !boundaries(group).eq(boundaries(fallback)) {
        return false;
    }
    let mut supplied = false;
    for (tier, lower) in group.tiers.iter_mut().zip(&fallback.tiers) {
        let PriceTier {
            cache_read,
            cache_write_5m,
            cache_write_1h,
            ..
        } = tier;
        // 分时价格只能从同一时段口径同时补齐两套单价；不得推断空闲价。
        if let Some(off) = &mut tier.off_peak {
            let Some(other) = &lower.off_peak else {
                continue;
            };
            for (peak, low, p, l) in [
                (
                    cache_read,
                    &mut off.cache_read,
                    lower.cache_read,
                    other.cache_read,
                ),
                (
                    cache_write_5m,
                    &mut off.cache_write_5m,
                    lower.cache_write_5m,
                    other.cache_write_5m,
                ),
                (
                    cache_write_1h,
                    &mut off.cache_write_1h,
                    lower.cache_write_1h,
                    other.cache_write_1h,
                ),
            ] {
                if peak.is_none() && p.is_some() && l.is_some() {
                    supplied = true;
                    *peak = p;
                    // 凑齐高峰单价不能覆盖高优先层已明确给出的空闲单价。
                    *low = low.or(l);
                }
            }
        } else {
            for (target, source) in [
                (cache_read, lower.cache_read),
                (cache_write_5m, lower.cache_write_5m),
                (cache_write_1h, lower.cache_write_1h),
            ] {
                if target.is_none() && source.is_some() {
                    *target = source;
                    supplied = true;
                }
            }
        }
    }
    supplied
}

#[derive(Clone, Copy)]
enum Boundaries<'a> {
    All,
    Observed {
        at: PriceFrom,
        dated_or_bundled: &'a HashSet<*const PriceModel>,
    },
    Declared {
        sources: &'a HashSet<*const PriceModel>,
        dated_or_bundled: &'a HashSet<*const PriceModel>,
    },
}

fn groups(layers: &[&PriceModel], bounds: Boundaries<'_>) -> Vec<PriceGroup> {
    let currency = layers[0].currency;
    let basis = layers[0].basis;
    let eligible: Vec<_> = layers
        .iter()
        .copied()
        .filter(|m| m.currency == currency && m.basis == basis)
        .collect();
    let keys: BTreeSet<_> = eligible
        .iter()
        .copied()
        .filter(|m| {
            !matches!(bounds, Boundaries::Declared { sources, .. }
                if !sources.contains(&std::ptr::from_ref(*m)))
        })
        .flat_map(|m| {
            m.groups.iter().map(|g| {
                let at = match bounds {
                    Boundaries::Observed { at, .. } => at,
                    _ => g.from,
                };
                (g.service_tier.as_str(), at)
            })
        })
        .collect();
    let mut result: Vec<PriceGroup> = Vec::new();
    for (name, day) in keys {
        let service: ServiceTier = name.parse().expect("已验证服务层级");
        let mut candidates = eligible
            .iter()
            .copied()
            .filter_map(|m| effective(m, service, day).map(|g| (m, g)));
        let Some((winner, first)) = candidates.next() else {
            continue;
        };
        let origin = std::ptr::from_ref(winner);
        // 不让低优先来源的时间戳成为另一来源报价的生效承诺。
        if let Boundaries::Declared { sources, .. } = bounds
            && (!sources.contains(&origin) || first.from != day)
        {
            continue;
        }
        if let Boundaries::Observed {
            dated_or_bundled, ..
        } = bounds
            && dated_or_bundled.contains(&origin)
        {
            continue;
        }
        let mut group = first.clone();
        group.from = day;
        for (lower, next) in candidates {
            // 无生效时间的补充价只在“现在”的快照使用，不能回填到来源公告的历史时刻。
            if let Boundaries::Declared {
                dated_or_bundled, ..
            } = bounds
                && !dated_or_bundled.contains(&std::ptr::from_ref(lower))
            {
                continue;
            }
            supplement(&mut group, next);
        }
        if result
            .last()
            .is_none_or(|old| old.service_tier != group.service_tier || !same_quote(old, &group))
        {
            result.push(group);
        }
    }
    result.sort_by_key(|g| (g.from, g.service_tier.as_str()));
    result
}

fn same_quote(a: &PriceGroup, b: &PriceGroup) -> bool {
    a.tiers == b.tiers && compatible_schedules(a, b)
}

// 同一个精确生效时刻的历史报价可能已在该秒补齐缓存。公告没有给出的字段不是
// 新的单价声明；只在其他实付单价、计档和时段都一致时保留这份已经观察到的补价。
fn same_or_supplemented(active: &PriceGroup, primary: &PriceGroup) -> bool {
    let mut augmented = primary.clone();
    supplement(&mut augmented, active);
    same_quote(active, &augmented)
}

// 观察只补缓存字段时，以账内当期报价为底稿，不让旧的随包/公告输入输出价重新生效。
// 已从无日期来源填入的缓存价可随下一次明确报价变化；公告自身已给的字段始终优先。
fn refresh_caches(
    current: &PriceGroup,
    dated: &PriceGroup,
    observation: &PriceGroup,
) -> PriceGroup {
    let mut next = current.clone();
    if !compatible_schedules(current, observation)
        || !boundaries(current).eq(boundaries(observation))
        || !compatible_schedules(dated, observation)
        || !boundaries(dated).eq(boundaries(observation))
    {
        return next;
    }
    let update = |slot: &mut Option<i64>, protected: Option<i64>, quote: Option<i64>| {
        if protected.is_none()
            && let Some(value) = quote
        {
            *slot = Some(value);
        }
    };
    for ((t, d), o) in next
        .tiers
        .iter_mut()
        .zip(&dated.tiers)
        .zip(&observation.tiers)
    {
        update(&mut t.cache_read, d.cache_read, o.cache_read);
        update(&mut t.cache_write_5m, d.cache_write_5m, o.cache_write_5m);
        update(&mut t.cache_write_1h, d.cache_write_1h, o.cache_write_1h);
        if let (Some(t), Some(d), Some(o)) = (&mut t.off_peak, &d.off_peak, &o.off_peak) {
            update(&mut t.cache_read, d.cache_read, o.cache_read);
            update(&mut t.cache_write_5m, d.cache_write_5m, o.cache_write_5m);
            update(&mut t.cache_write_1h, d.cache_write_1h, o.cache_write_1h);
        }
    }
    next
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
        // 只有最终获胜者原本具备的裸名，且显式规则仍然有效，才能做归一匹配。
        let present: HashSet<_> = model.matches.iter().map(String::as_str).collect();
        model
            .normalized_matches
            .retain(|rule| present.contains(rule.as_str()));
        if !first_party(&model) {
            model.normalized_matches.clear();
        }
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
    // 租户覆盖／私有插件优先命中时保持显式匹配。可信来源可以继承另一可信来源的规则。
    if !model.normalized_matches.is_empty() {
        let mut eligible: BTreeSet<_> = model
            .normalized_matches
            .iter()
            .map(|v| v.to_lowercase())
            .collect();
        model.normalized_matches.extend(
            other
                .normalized_matches
                .iter()
                .filter(|v| eligible.insert(v.to_lowercase()))
                .cloned(),
        );
    }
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
    merged(layers, Boundaries::All)
}

fn merged(layers: &[&PriceTable], bounds: Boundaries<'_>) -> Result<PriceTable, PriceError> {
    unique_models(
        buckets(layers)
            .into_iter()
            .map(|bucket| {
                let mut picked = bucket[0].clone();
                for lower in &bucket[1..] {
                    with_matches(&mut picked, lower);
                }
                picked.groups = groups(&bucket, bounds);
                picked
            })
            .filter(|m| !m.groups.is_empty())
            .collect(),
    )
}

/// 旧缓存没有分时价，且可能把首次观察的现价误设在占位起点。
/// 确有随包历史证据才修正；不接触用户覆盖或没有对应随包模型的记录。
pub(super) fn upgrade_legacy(
    history: &PriceTable,
    baseline: &PriceTable,
) -> Result<PriceTable, PriceError> {
    let bundled: HashSet<_> = baseline.models.iter().map(std::ptr::from_ref).collect();
    let mut models = Vec::new();
    for bucket in buckets(&[history, baseline]) {
        let Some(old) = bucket
            .iter()
            .copied()
            .find(|m| !bundled.contains(&std::ptr::from_ref(*m)))
        else {
            continue;
        };
        let Some(base) = bucket
            .iter()
            .copied()
            .find(|m| bundled.contains(&std::ptr::from_ref(*m)))
            .filter(|b| old.currency == b.currency && old.basis == b.basis)
        else {
            models.push(old.clone());
            continue;
        };
        let mut next = old.clone();
        with_matches(&mut next, base);
        next.groups.retain(|g| {
            let earliest = base
                .groups
                .iter()
                .filter(|b| b.service_tier == g.service_tier)
                .map(|b| b.from)
                .min();
            // 只有原来以固定未知日起算的段才视为推测，不删除有明确日期的旧报价。
            if g.from == first_date() && earliest.is_some_and(|d| d > first_date()) {
                return false;
            }
            // 原已发布格式只存一种价，不能用它压过同一生效期的已核实时段价。
            !(g.schedule.is_none()
                && effective(base, g.service_tier, g.from).is_some_and(|b| b.schedule.is_some()))
        });
        for g in &base.groups {
            if !next
                .groups
                .iter()
                .any(|x| x.from == g.from && x.service_tier == g.service_tier)
            {
                next.groups.push(g.clone());
            }
        }
        next.groups
            .sort_by_key(|g| (g.from, g.service_tier.as_str()));
        models.push(next);
    }
    unique_models(models)
}

/// v1 来源中无峰谷信息的当前报价不能覆盖随包分时价。只移去受影响层级；
/// 其余成功结果仍可离线使用，下次 200 时重新解析而不按旧 hash 跳过。
pub(super) fn remove_obsolete_quotes(table: &mut PriceTable, baseline: &PriceTable) -> bool {
    let mut index = Index::default();
    for (i, m) in baseline.models.iter().enumerate() {
        index.insert(m, i);
    }
    let mut changed = false;
    for m in &mut table.models {
        if let Some(i) = index.locate(m) {
            let base = &baseline.models[i];
            let before = m.groups.len();
            m.groups.retain(|g| {
                g.schedule.is_some()
                    || !base
                        .groups
                        .iter()
                        .any(|b| b.service_tier == g.service_tier && b.schedule.is_some())
            });
            changed |= before != m.groups.len();
        }
    }
    table.models.retain(|m| !m.groups.is_empty());
    changed
}

/// 当前有效来源优先级顺序为高至低。旧有效表、随包未来计划各自保留。只有
/// 完全没有已知价格历史的模型才从首日起算；新增层级或改价从观察时刻起算。
pub fn reconcile_history(
    previous: &PriceTable,
    baseline: &PriceTable,
    ordered: &[&PriceTable],
    as_of: PriceFrom,
) -> Result<PriceTable, PriceError> {
    reconcile_declared(previous, baseline, ordered, &[], as_of)
}

/// 带生效时刻的来源既可声明已有历史，也可预告未来价格；两者均不使用抓取时刻。
pub fn reconcile_declared(
    previous: &PriceTable,
    baseline: &PriceTable,
    ordered: &[&PriceTable],
    declared: &[&PriceTable],
    as_of: PriceFrom,
) -> Result<PriceTable, PriceError> {
    let ids: HashSet<_> = declared
        .iter()
        .flat_map(|t| t.models.iter().map(std::ptr::from_ref))
        .collect();
    let historic = ids
        .iter()
        .copied()
        .chain(baseline.models.iter().map(std::ptr::from_ref))
        .collect();
    let current = merged(
        ordered,
        Boundaries::Observed {
            at: as_of,
            dated_or_bundled: &historic,
        },
    )?;
    let dated = if declared.is_empty() {
        PriceTable { models: Vec::new() }
    } else {
        merged(
            ordered,
            Boundaries::Declared {
                sources: &ids,
                dated_or_bundled: &historic,
            },
        )?
    };
    let source_buckets = buckets(ordered);
    let mut source_index = Index::default();
    for (i, sources) in source_buckets.iter().enumerate() {
        for source in sources {
            source_index.insert(source, i);
        }
    }
    let [existing, bundled, live, explicit] = [previous, baseline, &current, &dated].map(|table| {
        table
            .models
            .iter()
            .map(std::ptr::from_ref)
            .collect::<HashSet<_>>()
    });
    let mut output = Vec::new();
    for bucket in buckets(&[previous, baseline, &current, &dated]) {
        let identify = |set: &HashSet<*const PriceModel>| {
            bucket
                .iter()
                .copied()
                .find(|m| set.contains(&std::ptr::from_ref(*m)))
        };
        let old = identify(&existing);
        let base = identify(&bundled);
        let observed = identify(&live);
        let dated = identify(&explicit);
        let known_history = old
            .into_iter()
            .chain(base)
            .chain(dated)
            .any(|m| !m.groups.is_empty());
        let mut model = old
            .or(base)
            .or(observed)
            .or(dated)
            .expect("价格分组非空")
            .clone();
        if old.is_none() && base.is_none() {
            model.groups.clear();
        }
        if let Some(base) = base {
            with_matches(&mut model, base);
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
        if let Some(dated) =
            dated.filter(|d| d.currency == model.currency && d.basis == model.basis)
        {
            with_matches(&mut model, dated);
            model.checked = dated.checked;
            model.source_url.clone_from(&dated.source_url);
            for group in &dated.groups {
                let unchanged =
                    effective(&model, group.service_tier, group.from).is_some_and(|g| {
                        same_quote(g, group)
                            || (g.from == group.from && same_or_supplemented(g, group))
                    });
                if !unchanged {
                    insert_quote(&mut model, group.clone());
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
                if effective(&model, service, as_of).is_some_and(|g| same_quote(g, observed)) {
                    continue;
                }
                let from = if known_history { as_of } else { first_date() };
                let mut group = observed.clone();
                group.from = from;
                insert_quote(&mut model, group);
            }
        }
        if let Some(i) = source_index.locate(&model) {
            supplement_history(
                &mut model,
                &source_buckets[i],
                base,
                dated,
                &historic,
                as_of,
            );
        }
        model
            .groups
            .sort_by_key(|g| (g.from, g.service_tier.as_str()));
        output.push(model);
    }
    unique_models(output)
}

fn supplement_history(
    model: &mut PriceModel,
    layers: &[&PriceModel],
    bundled: Option<&PriceModel>,
    declared: Option<&PriceModel>,
    historic: &HashSet<*const PriceModel>,
    as_of: PriceFrom,
) {
    if layers[0].currency != model.currency || layers[0].basis != model.basis {
        return;
    }
    let services: BTreeSet<_> = model
        .groups
        .iter()
        .map(|g| g.service_tier.as_str())
        .collect();
    for name in services {
        let service = name.parse().expect("已验证服务层级");
        let Some(active) = effective(model, service, as_of) else {
            continue;
        };
        let mut candidates = layers
            .iter()
            .copied()
            .filter(|m| m.currency == model.currency && m.basis == model.basis)
            .filter_map(|m| effective(m, service, as_of).map(|g| (m, g)));
        let Some((winner, _)) = candidates.next() else {
            continue;
        };
        if !historic.contains(&std::ptr::from_ref(winner)) {
            // 无日期来源胜出的整组已由普通观察路径处理。
            continue;
        }

        // 先解析账内实际生效的整组，再判断低优先层的档位与时段兼容性。较旧公告
        // 仍可能在来源排序上领先，但它的旧档位不能阻挡新随包报价获得补价。
        let authority = bundled
            .into_iter()
            .chain(declared)
            .filter(|m| m.currency == model.currency && m.basis == model.basis)
            .filter_map(|m| effective(m, service, as_of))
            .max_by_key(|g| g.from)
            .filter(|g| same_or_supplemented(active, g))
            .unwrap_or(active);
        let mut proposal = authority.clone();
        let mut supplied = false;
        for (source, quote) in candidates {
            if !historic.contains(&std::ptr::from_ref(source)) {
                supplied |= supplement(&mut proposal, quote);
            }
        }
        if supplied {
            let mut next = refresh_caches(active, authority, &proposal);
            if !same_quote(active, &next) {
                next.from = as_of;
                insert_quote(model, next);
            }
        }
    }
}

fn insert_quote(model: &mut PriceModel, group: PriceGroup) {
    if let Some(existing) = model
        .groups
        .iter_mut()
        .find(|g| g.from == group.from && g.service_tier == group.service_tier)
    {
        *existing = group;
    } else {
        model.groups.push(group);
    }
}
