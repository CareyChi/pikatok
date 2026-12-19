mod common;

use std::sync::Arc;

use common::vendor_table;
use model::{Currency, Granularity, ServiceTier, TokenCounts, UsageRecord};
use pricing::{PriceMatcher, calculate, parse_price_table};

#[test]
fn models_have_cny_prices_and_provenance() {
    for (provider, ids) in [
        ("tencent", &["hy3", "hy4", "hy4-preview", "hy4-flash"][..]),
        ("stepfun", &["step-5"][..]),
    ] {
        let table = vendor_table(provider);
        for &id in ids {
            let model = table.models.iter().find(|m| m.id == id).expect(id);
            assert_eq!(model.currency, Currency::Cny, "{id}");
            assert!(!model.source_url.is_empty(), "{id} 缺少来源链接");
            assert_eq!(model.checked.to_string(), "2026-12-19", "{id}");
        }
    }
}

#[test]
fn free_aliases_match_case_insensitively_without_matching_other_suffixes() {
    let table = parse_price_table(include_str!("../data/prices.json")).unwrap();
    let matcher = PriceMatcher::new(Arc::new(table));
    for (name, id) in [
        ("hy4-free", "hy4"),
        ("tencent/hy4-free", "hy4"),
        ("HY4-FREE", "hy4"),
        ("hy4-flash-free", "hy4-flash"),
        ("tencent/hy4-flash-free", "hy4-flash"),
        ("Hy4-Flash-Free", "hy4-flash"),
    ] {
        assert_eq!(matcher.find(None, name).expect(name).0.id, id);
    }
    assert!(matcher.find(None, "hy4-other").is_none());
}

#[test]
fn hy4_flash_charges_for_input_cache_read_and_output() {
    let matcher = PriceMatcher::new(Arc::new(vendor_table("tencent")));
    let usage = UsageRecord {
        plugin_id: "example".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: "2026-12-19T00:00:00Z".parse().unwrap(),
        model: "hy4-flash".into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: 1_000_000,
            output: 1_000_000,
            cache_read: 1_000_000,
            cache_write_5m: 0,
            cache_write_1h: 0,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    };
    assert_eq!(
        calculate(&usage, &matcher).unwrap().cost.nano,
        2_520_000_000
    );
}
