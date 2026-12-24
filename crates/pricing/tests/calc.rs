use std::sync::Arc;

use model::{Currency, ExplainLine, Granularity, ModelError, Money, PricingStatus, ServiceTier};
use model::{TokenCounts, UsageRecord};
use pricing::{CalcError, CalculatedPrice, PriceMatcher, calculate, parse_price_table};

const MODEL: &str = r#"
"id": "example",
"name": "Example",
"match": ["example-model"],
"provider": "example-vendor",
"currency": "USD",
"basis": "prompt_total",
"source_url": "https://example.com/prices",
"checked": "2026-01-01"
"#;

fn usage(input: u64, output: u64) -> UsageRecord {
    UsageRecord {
        plugin_id: "example".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: "2026-01-01T00:00:00Z".parse().unwrap(),
        model: "example-model".into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input,
            output,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

fn model_json(model: &str, rows: &str) -> String {
    format!(r#"{{{model}, "prices": [{rows}]}}"#)
}

fn price_models(usage: &UsageRecord, models: &str) -> Result<CalculatedPrice, CalcError> {
    let table = parse_price_table(&format!(r#"{{"models": [{models}]}}"#)).unwrap();
    calculate(usage, &PriceMatcher::new(Arc::new(table)))
}

fn price(usage: &UsageRecord, model: &str, rows: &str) -> Result<CalculatedPrice, CalcError> {
    price_models(usage, &model_json(model, rows))
}

#[test]
fn selects_input_and_output_tiers_in_sorted_order() {
    let rows = r#"
{"from": "2026-01-01", "prompt_max": 128000, "input": "3", "output": "3"},
{"from": "2026-01-01", "prompt_max": 32000, "input": "2", "output": "2"},
{"from": "2026-01-01", "prompt_max": 32000, "output_max": 200, "input": "1", "output": "1"}
"#;
    for (input, output, tier, nano) in [
        (10_000, 500, 1, 21_000_000),
        (32_000, 200, 0, 32_200_000),
        (32_000, 201, 1, 64_402_000),
        (32_001, 200, 2, 96_603_000),
        (128_000, 200, 2, 384_600_000),
    ] {
        let result = price(&usage(input, output), MODEL, rows).unwrap();
        assert_eq!((result.tier, result.cost.nano), (tier, nano));
    }
    assert_eq!(
        price(&usage(128_001, 200), MODEL, rows),
        Err(CalcError::TierUnmatched)
    );
}

#[test]
fn prices_every_component_at_the_selected_tier() {
    let rows = r#"
{"from": "2026-01-01", "prompt_max": 200000, "input": "3", "cache_read": "0.30", "cache_write_5m": "3.75", "output": "15"},
{"from": "2026-01-01", "input": "6", "cache_read": "0.60", "cache_write_5m": "7.50", "output": "22.50"}
"#;
    let mut request = usage(1_200, 2_000);
    request.tokens.cache_read = 230_000;
    request.tokens.cache_write_5m = 7_212;
    request.tokens.reasoning = 500;
    let high = price(&request, MODEL, rows).unwrap();
    assert_eq!((high.tier, high.cost.nano), (1, 244_290_000));
    let lines: Vec<_> = high
        .lines
        .iter()
        .map(|line| {
            (
                line.field,
                line.tokens,
                line.unit_price_micro,
                line.amount_nano,
            )
        })
        .collect();
    assert_eq!(
        lines,
        [
            ("input", 1_200, Some(6_000_000), Some(7_200_000)),
            ("cache_read", 230_000, Some(600_000), Some(138_000_000)),
            ("cache_write_5m", 7_212, Some(7_500_000), Some(54_090_000)),
            ("cache_write_1h", 0, None, Some(0)),
            ("output", 2_000, Some(22_500_000), Some(45_000_000)),
        ]
    );
    let input_only = MODEL.replace("prompt_total", "input_only");
    let low = price(&request, &input_only, rows).unwrap();
    assert_eq!((low.tier, low.cost.nano), (0, 129_645_000));
}

#[test]
fn selects_effective_date_in_utc_within_service_tier() {
    let rows = r#"
{"from": "2026-02-01", "input": "2"},
{"from": "2026-01-01", "input": "1"},
{"from": "2026-01-01", "service_tier": "priority", "input": "3"}
"#;
    let mut request = usage(1, 0);
    request.ts = "2025-12-31T23:59:59.999999999Z".parse().unwrap();
    assert_eq!(
        price(&request, MODEL, rows),
        Err(CalcError::NoEffectivePrice)
    );

    request.ts = "2026-02-01T07:59:59+08:00".parse().unwrap();
    let previous = price(&request, MODEL, rows).unwrap();
    assert_eq!(previous.price_from, "2026-01-01".parse().unwrap());
    assert_eq!(previous.cost.nano, 1_000);
    request.service_tier = ServiceTier::Priority;
    assert_eq!(price(&request, MODEL, rows).unwrap().cost.nano, 3_000);

    request.ts = "2026-02-01T08:00:00+08:00".parse().unwrap();
    let priority = price(&request, MODEL, rows).unwrap();
    assert_eq!(priority.price_from, "2026-01-01".parse().unwrap());
    assert_eq!(priority.cost.nano, 3_000);
    request.service_tier = ServiceTier::Standard;
    let current = price(&request, MODEL, rows).unwrap();
    assert_eq!(current.price_from, "2026-02-01".parse().unwrap());
    assert_eq!(current.cost.nano, 2_000);
}

#[test]
fn newer_standard_price_does_not_replace_priority_price() {
    let rows = r#"
{"from": "2025-01-01", "service_tier": "priority", "input": "3"},
{"from": "2026-06-01", "input": "2"}
"#;
    let mut request = usage(1, 0);
    request.ts = "2026-07-01T00:00:00Z".parse().unwrap();
    request.service_tier = ServiceTier::Priority;
    let result = price(&request, MODEL, rows).unwrap();
    assert_eq!(result.price_from, "2025-01-01".parse().unwrap());
    assert_eq!(result.cost.nano, 3_000);
}

#[test]
fn distinguishes_future_prices_from_missing_service_tier() {
    let rows = r#"
{"from": "2026-01-01", "input": "1"},
{"from": "2026-06-01", "service_tier": "priority", "input": "3"}
"#;
    let mut request = usage(1, 0);
    request.service_tier = ServiceTier::Priority;
    let error = price(&request, MODEL, rows).unwrap_err();
    assert_eq!(error, CalcError::UnpricedVariant);
    assert_eq!(error.pricing_status(), Some(PricingStatus::UnpricedVariant));

    request.service_tier = ServiceTier::Flex;
    assert_eq!(
        price(&request, MODEL, rows),
        Err(CalcError::UnpricedVariant)
    );
}

#[test]
fn matches_the_model_as_written_regardless_of_provider() {
    let qualified = MODEL
        .replace("\"id\": \"example\"", "\"id\": \"qualified\"")
        .replace("example-model", "example-vendor/example-*")
        .replace("USD", "CNY");
    let models = format!(
        "{},{}",
        model_json(MODEL, r#"{"from": "2026-01-01", "input": "1"}"#),
        model_json(&qualified, r#"{"from": "2026-01-01", "input": "2"}"#)
    );
    let mut request = usage(1, 0);
    for provider in ["Example-Vendor", "other-vendor"] {
        request.provider = Some(provider.into());
        let result = price_models(&request, &models).unwrap();
        assert_eq!(result.price_model, "example");
        assert_eq!(
            result.cost,
            Money {
                nano: 1_000,
                currency: Currency::Usd
            }
        );
    }
    request.model = "example-vendor/example-model".into();
    let result = price_models(&request, &models).unwrap();
    assert_eq!(result.price_model, "qualified");
    assert_eq!(
        result.cost,
        Money {
            nano: 2_000,
            currency: Currency::Cny
        }
    );
    request.model = "unknown-model".into();
    assert_eq!(
        price_models(&request, &models),
        Err(CalcError::UnpricedModel)
    );
}

/// 自 2026-01-01 起生效、字段为 `fields` 的一条价格行。
fn row(fields: &str) -> String {
    format!(r#"{{"from": "2026-01-01", {fields}}}"#)
}

#[test]
fn missing_price_is_allowed_only_for_zero_tokens() {
    let rows = row(r#""input": "1""#);
    let mut request = usage(2, 0);
    let result = price(&request, MODEL, &rows).unwrap();
    assert_eq!(result.cost.nano, 2_000);
    assert_eq!(
        result.lines.last(),
        Some(&ExplainLine {
            field: "output",
            tokens: 0,
            unit_price_micro: None,
            amount_nano: Some(0),
        })
    );
    request.tokens.cache_write_1h = 1;
    assert_eq!(
        price(&request, MODEL, &rows),
        Err(CalcError::UnpricedComponent {
            field: "cache_write_1h"
        })
    );
}

#[test]
fn rounds_each_component_to_even_before_summing() {
    let rows = row(
        r#""input": "0.000500", "cache_read": "0.001500", "cache_write_5m": "0.002500",
"cache_write_1h": "0.000499", "output": "0.000501""#,
    );
    let mut request = usage(1, 1);
    request.tokens.cache_read = 1;
    request.tokens.cache_write_5m = 1;
    request.tokens.cache_write_1h = 1;
    let result = price(&request, MODEL, &rows).unwrap();
    let amounts: Vec<_> = result.lines.iter().map(|line| line.amount_nano).collect();
    assert_eq!(amounts, [Some(0), Some(2), Some(2), Some(0), Some(1)]);
    assert_eq!(result.cost.nano, 5);
}

#[test]
fn aggregate_requires_a_single_unbounded_tier() {
    let mut request = usage(100, 0);
    request.granularity = Granularity::Aggregate;
    let linear = row(r#""input": "1""#);
    let result = price(&request, MODEL, &linear).unwrap();
    assert_eq!((result.tier, result.cost.nano), (0, 100_000));

    let bounded = row(r#""input": "1", "prompt_max": 1000"#);
    let output_tiered = format!("{linear},{}", row(r#""input": "1", "output_max": 1000"#));
    for rows in [bounded, output_tiered] {
        assert_eq!(price(&request, MODEL, &rows), Err(CalcError::TierUnknown));
    }
}

#[test]
fn reports_component_and_total_overflow() {
    let rows = row(r#""input": "1", "output": "1""#);
    let max_tokens = (i64::MAX as u64) / 1_000;
    assert_eq!(
        price(&usage(max_tokens, 0), MODEL, &rows)
            .unwrap()
            .cost
            .nano,
        9_223_372_036_854_775_000
    );
    for request in [usage(max_tokens + 1, 0), usage(max_tokens, 1)] {
        assert_eq!(
            price(&request, MODEL, &rows),
            Err(CalcError::AmountOverflow)
        );
    }
    let mut request = usage(u64::MAX, 0);
    request.tokens.cache_read = 1;
    assert_eq!(
        price(&request, MODEL, &rows),
        Err(CalcError::Basis(ModelError::Overflow))
    );
}

#[test]
fn maps_business_failures_to_pricing_statuses() {
    for (error, status) in [
        (CalcError::UnpricedModel, PricingStatus::UnpricedModel),
        (CalcError::NoEffectivePrice, PricingStatus::NoEffectivePrice),
        (CalcError::UnpricedVariant, PricingStatus::UnpricedVariant),
        (
            CalcError::UnpricedComponent { field: "input" },
            PricingStatus::UnpricedComponent,
        ),
        (CalcError::TierUnmatched, PricingStatus::TierUnmatched),
        (CalcError::TierUnknown, PricingStatus::TierUnknown),
    ] {
        assert_eq!(error.pricing_status(), Some(status));
    }
    assert_eq!(CalcError::AmountOverflow.pricing_status(), None);
    assert_eq!(
        CalcError::Basis(ModelError::Overflow).pricing_status(),
        None
    );
}
