use std::{collections::BTreeMap, sync::Arc};

use model::{Explanation, Priced, Pricer, PricingStatus, UsageRecord};

use crate::calc::{calculate_cost, selection};
use crate::{Basis, CalcError, PriceMatcher, PriceModel, PriceTable, PriceTier, PricingPolicy};

fn basis(record: &UsageRecord, basis: Basis) -> Option<u64> {
    record
        .tier_basis(match basis {
            Basis::PromptTotal => "prompt_total",
            Basis::InputOnly => "input_only",
        })
        .ok()
}

fn tier_text(index: usize, tier: &PriceTier) -> String {
    let prompt = tier
        .prompt_max
        .map_or_else(|| "无上限".to_owned(), |v| format!("≤ {v}"));
    let output = tier
        .output_max
        .map_or_else(|| "无上限".to_owned(), |v| format!("≤ {v}"));
    format!(
        "第 {} 档（计档量 {prompt}，输出 {output}；前序档位不满足）",
        index + 1
    )
}

fn reason(
    error: &CalcError,
    record: &UsageRecord,
    basis_tokens: Option<u64>,
    matched: Option<&PriceModel>,
) -> String {
    match error {
        CalcError::UnpricedModel => format!("unpriced_model：模型 {} 无匹配价格", record.model),
        CalcError::NoEffectivePrice => format!(
            "no_effective_price：模型 {} 早于价格生效日期（最早 {}）",
            record.model,
            matched
                .and_then(|m| m.groups.iter().map(|g| g.from).min())
                .map(|from| from.display_in(&jiff::tz::TimeZone::system()))
                .unwrap_or_default()
        ),
        CalcError::UnpricedVariant => format!(
            "unpriced_variant：模型 {} 缺少服务层级 {}",
            record.model,
            record.service_tier.as_str()
        ),
        CalcError::UnpricedComponent { field } => format!("unpriced_component：缺少 {field} 单价"),
        CalcError::TierUnmatched => format!(
            "tier_unmatched：计档量 {}、输出 {} 无匹配档位",
            basis_tokens.map_or_else(|| "未知".to_owned(), |v| v.to_string()),
            record.tokens.output
        ),
        CalcError::TierUnknown => format!("tier_unknown：模型 {} 的汇总记录无法定档", record.model),
        CalcError::Basis(_) => "unpriced_component：计档量超出可表示范围".to_owned(),
        CalcError::AmountOverflow => "unpriced_component：金额超出可表示范围".to_owned(),
    }
}

/// 对记录计价，未计价时保留已确定的模型、价格生效期和档位。
pub fn price(record: &UsageRecord, matcher: &PriceMatcher) -> Priced {
    let matched = matcher
        .resolve(&record.plugin_id, &record.model, record.ts)
        .map(|m| m.model);
    price_matched(record, matched, &PricingPolicy::default())
}

fn price_matched(
    record: &UsageRecord,
    model: Option<&PriceModel>,
    policy: &PricingPolicy,
) -> Priced {
    let selected = selection(record, model, policy);
    let tier = selected.index.and_then(|i| u8::try_from(i).ok());
    let cost = selected.prices.and_then(|rates| {
        calculate_cost(record, model.expect("已选定模型").currency, &rates, None)
    });
    let (cost, status) = match cost {
        Ok(cost) if tier.is_some() => (Some(cost), PricingStatus::Priced),
        Ok(_) => (None, PricingStatus::UnpricedComponent),
        Err(error) => (
            None,
            error
                .pricing_status()
                .unwrap_or(PricingStatus::UnpricedComponent),
        ),
    };
    Priced {
        status,
        price_model: model.map(|m| m.id.clone()),
        price_from: selected.group.map(|g| g.from),
        tier,
        cost,
    }
}

/// 返回计价明细及未计价原因。
pub fn explain(record: &UsageRecord, matcher: &PriceMatcher) -> Explanation {
    explain_with_policy(record, matcher, &PricingPolicy::default())
}

/// 将价格表注入写线程；更换价格表时重新构造。
pub fn make_pricer(table: Arc<PriceTable>) -> Pricer {
    let matcher = PriceMatcher::new(table);
    Arc::new(move |record| price(record, &matcher))
}

/// 各插件按 ID 顺序向全局表补价。
pub fn make_pricer_with_plugin_prices(
    table: Arc<PriceTable>,
    plugin_prices: BTreeMap<String, Arc<PriceTable>>,
) -> Pricer {
    make_pricer_with_policy(table, plugin_prices, PricingPolicy::default())
}
pub fn make_pricer_with_policy(
    table: Arc<PriceTable>,
    plugin_prices: BTreeMap<String, Arc<PriceTable>>,
    policy: PricingPolicy,
) -> Pricer {
    let table = if plugin_prices.is_empty() {
        table
    } else {
        let mut embedded: Vec<_> = plugin_prices
            .into_values()
            .map(Arc::unwrap_or_clone)
            .collect();
        for prices in &mut embedded {
            prices.models.retain(crate::sources::has_price);
        }
        let mut layers = vec![table.as_ref()];
        layers.extend(&embedded);
        Arc::new(crate::sources::merge_price_layers(&layers).expect("已校验的价格表"))
    };
    make_pricer_with_matcher(Arc::new(PriceMatcher::new(table)), policy)
}
pub fn make_pricer_with_matcher(matcher: Arc<PriceMatcher>, policy: PricingPolicy) -> Pricer {
    Arc::new(move |record| {
        let matched = matcher
            .resolve(&record.plugin_id, &record.model, record.ts)
            .map(|m| m.model);
        price_matched(record, matched, &policy)
    })
}

pub fn explain_with_policy(
    record: &UsageRecord,
    matcher: &PriceMatcher,
    policy: &PricingPolicy,
) -> Explanation {
    let matched = matcher
        .resolve(&record.plugin_id, &record.model, record.ts)
        .map(|m| (m.model, m.rule));
    let model = matched.map(|(m, _)| m);
    let basis_tokens = model.and_then(|m| basis(record, m.basis));
    let pick = selection(record, model, policy);
    let group = pick.group;
    let selected = pick.index.zip(pick.tier);
    let mut priced = Priced {
        status: PricingStatus::UnpricedModel,
        price_model: model.map(|m| m.id.clone()),
        price_from: group.map(|g| g.from),
        tier: pick.index.and_then(|i| u8::try_from(i).ok()),
        cost: None,
    };
    let mut lines = Vec::new();
    let mut computed = Vec::new();
    let result = pick.prices.and_then(|rates| {
        calculate_cost(
            record,
            model.expect("已选定模型").currency,
            &rates,
            Some(&mut computed),
        )
    });
    let message = match result {
        Ok(cost) if priced.tier.is_some() => {
            priced.status = PricingStatus::Priced;
            let nano = cost.nano;
            priced.cost = Some(cost);
            lines = computed;
            format!("priced；逐项四舍六入五成双，合计 {nano} 纳元")
        }
        Ok(_) => {
            priced.status = PricingStatus::UnpricedComponent;
            "unpriced_component：档位序号超出可表示范围".to_owned()
        }
        Err(error) => {
            priced.status = error
                .pricing_status()
                .unwrap_or(PricingStatus::UnpricedComponent);
            reason(&error, record, basis_tokens, model)
        }
    };
    let tier_rule = {
        let mut parts = Vec::new();
        if let Some((model, rule)) = matched {
            parts.push(format!("模型 {}，匹配规则 {}", model.id, rule));
        }
        if let Some(group) = group {
            parts.push(format!("生效期 {}", group.from));
        }
        parts.push(format!("服务层级 {}", record.service_tier.as_str()));
        if let Some(value) = basis_tokens {
            parts.push(format!("计档量 {value}"));
        }
        if let Some((index, tier)) = selected {
            parts.push(tier_text(index, tier));
        }
        if let Some(period) = pick.period {
            parts.push(format!(
                "计价时段 {}",
                if period == "peak" { "高峰" } else { "空闲" }
            ));
        }
        parts.push(message);
        Some(parts.join("；"))
    };
    Explanation {
        period: pick.period,
        priced,
        basis_tokens,
        tier_rule,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use model::{Granularity, ServiceTier, TokenCounts};

    use super::*;
    use crate::matching::CONSTRUCTIONS;

    #[test]
    fn pricer_constructs_matcher_only_once() {
        let before = CONSTRUCTIONS.with(|count| count.get());
        let pricer = make_pricer(Arc::new(PriceTable { models: vec![] }));
        assert_eq!(CONSTRUCTIONS.with(|count| count.get()), before + 1);
        let record = UsageRecord {
            plugin_id: "fixture".into(),
            stream_id: "usage".into(),
            dedup: [0; 32],
            dedup_parts: vec![],
            ts: "2026-01-01T00:00:00Z".parse().unwrap(),
            model: "missing".into(),
            provider: None,
            service_tier: ServiceTier::Standard,
            session: None,
            session_title: None,
            effort: None,
            cwd: None,
            subagent: false,
            granularity: Granularity::Request,
            tokens: TokenCounts {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_write_5m: 0,
                cache_write_1h: 0,
                reasoning: 0,
            },
            reported_cost: None,
            duration_ms: None,
            first_token_ms: None,
        };
        for _ in 0..3 {
            assert_eq!(pricer(&record).status, PricingStatus::UnpricedModel);
        }
        assert_eq!(CONSTRUCTIONS.with(|count| count.get()), before + 1);
    }
}
