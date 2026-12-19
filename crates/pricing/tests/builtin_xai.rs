use std::{path::Path, sync::Arc};

use model::{Granularity, PricingStatus, ServiceTier, TokenCounts, UsageRecord};
use pricing::{builtin_price_table, make_pricer};

const PRICES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/data/prices.json");

fn xai_record(
    model: &str,
    provider: Option<&str>,
    service_tier: ServiceTier,
    input: u64,
    cache_read: u64,
    output: u64,
) -> UsageRecord {
    UsageRecord {
        plugin_id: "test".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: "2026-12-08T00:00:00Z".parse().unwrap(),
        model: model.into(),
        provider: provider.map(Into::into),
        service_tier,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input,
            output,
            cache_read,
            cache_write_5m: 0,
            cache_write_1h: 0,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

#[test]
fn xai_prompt_threshold_199999_vs_200000() {
    let pricer = make_pricer(Arc::new(builtin_price_table(Path::new(PRICES)).unwrap()));

    let low = pricer(&xai_record(
        "grok-4.7",
        None,
        ServiceTier::Standard,
        199_999,
        0,
        1_000_000,
    ));
    assert_eq!(low.status, PricingStatus::Priced);
    assert_eq!(low.tier, Some(0));
    // 199_999 * 2.00 / 1M = 399_998_000 nanoUSD; 1M * 6.00 / 1M = 6_000_000_000 nanoUSD
    assert_eq!(low.cost.map(|m| m.nano), Some(6_399_998_000));

    let high = pricer(&xai_record(
        "grok-4.7",
        None,
        ServiceTier::Standard,
        199_000,
        1_000,
        1_000_000,
    ));
    assert_eq!(high.status, PricingStatus::Priced);
    assert_eq!(high.tier, Some(1));
    // 199_000 * 4.00 / 1M + 1_000 * 1.00 / 1M + 1M * 12.00 / 1M = 12.797 USD
    assert_eq!(high.cost.map(|m| m.nano), Some(12_797_000_000));
}

#[test]
fn xai_priority_tier_is_double_standard() {
    let pricer = make_pricer(Arc::new(builtin_price_table(Path::new(PRICES)).unwrap()));

    let prio = pricer(&xai_record(
        "grok-4.5",
        None,
        ServiceTier::Priority,
        100_000,
        50_000,
        200_000,
    ));
    assert_eq!(prio.status, PricingStatus::Priced);
    assert_eq!(prio.tier, Some(0));
    // 100k * 4.00/1M + 50k * 0.60/1M + 200k * 12.00/1M = 2.83 USD
    assert_eq!(prio.cost.map(|m| m.nano), Some(2_830_000_000));
}

#[test]
fn xai_matches_provider_prefix_and_alias() {
    let pricer = make_pricer(Arc::new(builtin_price_table(Path::new(PRICES)).unwrap()));

    let aliased = pricer(&xai_record(
        "grok-4.7-latest",
        Some("xai"),
        ServiceTier::Standard,
        1_000_000,
        0,
        0,
    ));
    assert_eq!(aliased.status, PricingStatus::Priced);
    assert_eq!(aliased.cost.map(|m| m.nano), Some(4_000_000_000));

    let prefixed = pricer(&xai_record(
        "grok-4.20-0309-reasoning",
        Some("xai"),
        ServiceTier::Standard,
        100_000,
        0,
        0,
    ));
    assert_eq!(prefixed.status, PricingStatus::Priced);
    assert_eq!(prefixed.cost.map(|m| m.nano), Some(125_000_000));
}
