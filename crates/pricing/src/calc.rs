use model::{
    Currency, ExplainLine, Granularity, ModelError, Money, PriceFrom, PricingStatus, UsageRecord,
};

use crate::{Basis, PriceGroup, PriceMatcher, PriceModel, PriceTier, PricingPolicy, UnitPrices};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CalcError {
    #[error("未匹配到价格模型")]
    UnpricedModel,
    /// 请求早于该模型的所有价格生效日期。
    #[error("请求时刻无该服务层级的生效价格")]
    NoEffectivePrice,
    #[error("价格模型缺少请求的服务层级")]
    UnpricedVariant,
    #[error("档位缺少 {field} 单价")]
    UnpricedComponent { field: &'static str },
    #[error("没有满足条件的档位")]
    TierUnmatched,
    #[error("汇总记录无法定档")]
    TierUnknown,
    #[error("计档量计算失败：{0}")]
    Basis(#[source] ModelError),
    #[error("计价金额溢出")]
    AmountOverflow,
}

impl CalcError {
    /// 算术错误在计价状态中没有对应项。
    pub fn pricing_status(&self) -> Option<PricingStatus> {
        Some(match self {
            Self::UnpricedModel => PricingStatus::UnpricedModel,
            Self::NoEffectivePrice => PricingStatus::NoEffectivePrice,
            Self::UnpricedVariant => PricingStatus::UnpricedVariant,
            Self::UnpricedComponent { .. } => PricingStatus::UnpricedComponent,
            Self::TierUnmatched => PricingStatus::TierUnmatched,
            Self::TierUnknown => PricingStatus::TierUnknown,
            Self::Basis(_) | Self::AmountOverflow => return None,
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct CalculatedPrice {
    pub cost: Money,
    pub price_model: String,
    pub price_from: PriceFrom,
    pub tier: usize,
    pub lines: Vec<ExplainLine>,
}

/// 使用已通过加载校验的价格表匹配模型、选择档位并逐项计价。
pub fn calculate(
    usage: &UsageRecord,
    matcher: &PriceMatcher,
) -> Result<CalculatedPrice, CalcError> {
    let model = matcher
        .resolve(&usage.plugin_id, &usage.model, usage.ts)
        .map(|m| m.model)
        .ok_or(CalcError::UnpricedModel)?;
    let policy = PricingPolicy::default();
    let s = selection(usage, Some(model), &policy);
    let (tier, group) = (s.index, s.group);
    let prices = s.prices?;
    let group = group.expect("价格已选定生效期");
    let mut lines = Vec::with_capacity(5);
    let cost = calculate_cost(usage, model.currency, &prices, Some(&mut lines))?;
    Ok(CalculatedPrice {
        cost,
        price_model: model.id.clone(),
        price_from: group.from,
        tier: tier.expect("价格已经成功选档"),
        lines,
    })
}

pub(crate) struct Selection<'a> {
    pub group: Option<&'a PriceGroup>,
    pub index: Option<usize>,
    pub tier: Option<&'a PriceTier>,
    pub period: Option<&'static str>,
    pub prices: Result<UnitPrices, CalcError>,
}
pub(crate) fn selection<'a>(
    usage: &UsageRecord,
    model: Option<&'a PriceModel>,
    policy: &PricingPolicy,
) -> Selection<'a> {
    let mut result = Selection {
        group: None,
        index: None,
        tier: None,
        period: None,
        prices: Err(CalcError::UnpricedModel),
    };
    result.prices = (|| {
        let model = model.ok_or(CalcError::UnpricedModel)?;
        let group = select_group(usage, model)?;
        result.group = Some(group);
        let (idx, tier) = select_tier(usage, model.basis, group)?;
        result.index = Some(idx);
        result.tier = Some(tier);
        let (prices, period) = policy.effective(usage, model, group, tier);
        result.period = period;
        Ok(prices)
    })();
    result
}

pub(crate) fn select_group<'a>(
    usage: &UsageRecord,
    model: &'a PriceModel,
) -> Result<&'a PriceGroup, CalcError> {
    let at = PriceFrom::from_timestamp(usage.ts);
    if model
        .groups
        .iter()
        .map(|g| g.from)
        .min()
        .is_some_and(|earliest| at < earliest)
    {
        return Err(CalcError::NoEffectivePrice);
    }
    model
        .groups
        .iter()
        .filter(|group| group.service_tier == usage.service_tier && group.from <= at)
        .max_by_key(|group| group.from)
        .ok_or(CalcError::UnpricedVariant)
}

pub(crate) fn select_tier<'a>(
    usage: &UsageRecord,
    basis: Basis,
    group: &'a PriceGroup,
) -> Result<(usize, &'a PriceTier), CalcError> {
    match usage.granularity {
        Granularity::Aggregate => match group.tiers.as_slice() {
            [only] if only.prompt_max.is_none() && only.output_max.is_none() => Ok((0, only)),
            _ => Err(CalcError::TierUnknown),
        },
        Granularity::Request => {
            let basis = match basis {
                Basis::PromptTotal => "prompt_total",
                Basis::InputOnly => "input_only",
            };
            let prompt = usage.tier_basis(basis).map_err(CalcError::Basis)?;
            group
                .tiers
                .iter()
                .enumerate()
                .find(|(_, tier)| {
                    tier.prompt_max.is_none_or(|max| prompt <= max)
                        && tier.output_max.is_none_or(|max| usage.tokens.output <= max)
                })
                .ok_or(CalcError::TierUnmatched)
        }
    }
}

pub(crate) fn calculate_cost(
    usage: &UsageRecord,
    currency: Currency,
    prices: &UnitPrices,
    mut lines: Option<&mut Vec<ExplainLine>>,
) -> Result<Money, CalcError> {
    let tokens = &usage.tokens;
    let mut nano = 0_i64;
    for (field, tokens, unit_price_micro) in [
        ("input", tokens.input, prices.input),
        ("cache_read", tokens.cache_read, prices.cache_read),
        (
            "cache_write_5m",
            tokens.cache_write_5m,
            prices.cache_write_5m,
        ),
        (
            "cache_write_1h",
            tokens.cache_write_1h,
            prices.cache_write_1h,
        ),
        ("output", tokens.output, prices.output),
    ] {
        let amount = match unit_price_micro {
            Some(unit) => component_amount(tokens, unit)?,
            None if tokens == 0 => 0,
            None => return Err(CalcError::UnpricedComponent { field }),
        };
        nano = nano.checked_add(amount).ok_or(CalcError::AmountOverflow)?;
        if let Some(lines) = &mut lines {
            lines.push(ExplainLine {
                field,
                tokens,
                unit_price_micro,
                amount_nano: Some(amount),
            });
        }
    }

    Ok(Money { nano, currency })
}

fn component_amount(tokens: u64, unit_price_micro: i64) -> Result<i64, CalcError> {
    let product = i128::from(tokens) * i128::from(unit_price_micro);
    let whole = product / 1_000;
    let remainder = product % 1_000;
    let round_up = remainder > 500 || (remainder == 500 && whole % 2 == 1);
    i64::try_from(whole + i128::from(round_up)).map_err(|_| CalcError::AmountOverflow)
}
