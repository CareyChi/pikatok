use std::{collections::BTreeMap, sync::Arc};

use jiff::tz::TimeZone;
use model::{Explanation, Granularity, Priced, Pricer, PricingStatus, UsageRecord};

use crate::calc::{calculate_cost, select_group, select_tier};
use crate::{Basis, CalcError, PriceMatcher, PriceModel, PriceTable, PriceTier, calculate};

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

fn reason(error: &CalcError, record: &UsageRecord, basis_tokens: Option<u64>) -> String {
    match error {
        CalcError::UnpricedModel => format!("unpriced_model：模型 {} 无匹配价格", record.model),
        CalcError::NoEffectivePrice => format!(
            "unpriced_variant：模型 {} 的服务层级 {} 在 {} 无生效价格",
            record.model,
            record.service_tier.as_str(),
            record.ts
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
        .find(record.provider.as_deref(), &record.model)
        .map(|(model, _)| model);
    price_matched(record, matched)
}

fn price_matched(record: &UsageRecord, model: Option<&PriceModel>) -> Priced {
    let mut priced = Priced {
        status: PricingStatus::UnpricedModel,
        price_model: None,
        price_from: None,
        tier: None,
        cost: None,
    };
    let result = (|| {
        let model = model.ok_or(CalcError::UnpricedModel)?;
        priced.price_model = Some(model.id.clone());
        let group = select_group(record, model)?;
        priced.price_from = Some(group.from);
        let (index, tier) = select_tier(record, model.basis, group)?;
        priced.tier = u8::try_from(index).ok();
        calculate_cost(record, model.currency, tier, None)
    })();
    priced.status = match result {
        Ok(cost) if priced.tier.is_some() => {
            priced.cost = Some(cost);
            PricingStatus::Priced
        }
        Ok(_) => PricingStatus::UnpricedComponent,
        Err(error) => error
            .pricing_status()
            .unwrap_or(PricingStatus::UnpricedComponent),
    };
    priced
}

/// 返回计价明细及未计价原因。
pub fn explain(record: &UsageRecord, matcher: &PriceMatcher) -> Explanation {
    evaluate(record, matcher)
}

/// 将价格表注入写线程；更换价格表时重新构造。
pub fn make_pricer(table: Arc<PriceTable>) -> Pricer {
    let matcher = PriceMatcher::new(table);
    Arc::new(move |record| price(record, &matcher))
}

/// 优先匹配请求所属插件的价格表，仅在没有匹配模型时查询全局价格表。
pub fn make_pricer_with_plugin_prices(
    table: Arc<PriceTable>,
    plugin_prices: BTreeMap<String, Arc<PriceTable>>,
) -> Pricer {
    let matcher = PriceMatcher::new(table);
    let plugin_matchers: BTreeMap<_, _> = plugin_prices
        .into_iter()
        .map(|(id, table)| (id, PriceMatcher::new(table)))
        .collect();
    Arc::new(move |record| {
        let provider = record.provider.as_deref();
        let model = &record.model;
        let matched = plugin_matchers
            .get(&record.plugin_id)
            .and_then(|matcher| matcher.find(provider, model))
            .or_else(|| matcher.find(provider, model))
            .map(|(model, _)| model);
        price_matched(record, matched)
    })
}

fn evaluate(record: &UsageRecord, matcher: &PriceMatcher) -> Explanation {
    let result = calculate(record, matcher);
    let matched = matcher.find(record.provider.as_deref(), &record.model);
    let group = matched.and_then(|(model, _)| {
        let date = record.ts.to_zoned(TimeZone::UTC).date();
        model
            .groups
            .iter()
            .filter(|g| g.service_tier == record.service_tier && g.from <= date)
            .max_by_key(|g| g.from)
    });
    let basis_tokens = matched.and_then(|(model, _)| basis(record, model.basis));
    let selected = group.and_then(|g| match record.granularity {
        Granularity::Aggregate => match g.tiers.as_slice() {
            [tier] if tier.prompt_max.is_none() && tier.output_max.is_none() => Some((0, tier)),
            _ => None,
        },
        Granularity::Request => basis_tokens.and_then(|prompt| {
            g.tiers.iter().enumerate().find(|(_, tier)| {
                tier.prompt_max.is_none_or(|max| prompt <= max)
                    && tier
                        .output_max
                        .is_none_or(|max| record.tokens.output <= max)
            })
        }),
    });
    let mut priced = Priced {
        status: PricingStatus::UnpricedModel,
        price_model: matched.map(|(model, _)| model.id.clone()),
        price_from: group.map(|g| g.from),
        tier: selected.and_then(|(index, _)| u8::try_from(index).ok()),
        cost: None,
    };
    let mut lines = Vec::new();
    let message = match result {
        Ok(calculated) if priced.tier.is_some() => {
            priced.status = PricingStatus::Priced;
            priced.cost = Some(calculated.cost);
            lines = calculated.lines;
            format!(
                "priced；逐项四舍六入五成双，合计 {} 纳元",
                calculated.cost.nano
            )
        }
        Ok(_) => {
            priced.status = PricingStatus::UnpricedComponent;
            "unpriced_component：档位序号超出可表示范围".to_owned()
        }
        Err(error) => {
            priced.status = error
                .pricing_status()
                .unwrap_or(PricingStatus::UnpricedComponent);
            reason(&error, record, basis_tokens)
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
        parts.push(message);
        Some(parts.join("；"))
    };
    Explanation {
        priced,
        basis_tokens,
        tier_rule,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use model::{ServiceTier, TokenCounts};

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
