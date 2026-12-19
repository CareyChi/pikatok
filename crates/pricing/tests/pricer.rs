use std::{collections::BTreeMap, sync::Arc};

use model::{Currency, Granularity, PricingStatus, ServiceTier, TokenCounts, UsageRecord};
use pricing::{
    PriceMatcher, PriceTable, explain, make_pricer, make_pricer_with_plugin_prices,
    parse_price_table, price,
};

const MODEL: &str = r#"
"id": "fictional",
"name": "Fictional",
"match": ["fictional-*"],
"provider": "vendor",
"currency": "USD",
"basis": "prompt_total",
"source_url": "https://example.com/prices",
"checked": "2026-01-01"
"#;
const ROW: &str = r#"{"from": "2026-01-01", "input": "1", "output": "2"}"#;

fn table(rows: &str) -> PriceTable {
    let text = format!(r#"{{"models": [{{{MODEL}, "prices": [{rows}]}}]}}"#);
    parse_price_table(&text).unwrap()
}

fn bounded_row(prompt_max: u32) -> String {
    ROW.replace('}', &format!(r#", "prompt_max": {prompt_max}}}"#))
}

fn record() -> UsageRecord {
    UsageRecord {
        plugin_id: "fixture".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: "2026-02-01T00:00:00Z".parse().unwrap(),
        model: "fictional-one".into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: 5,
            output: 3,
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

fn verify(
    record: &UsageRecord,
    table: &PriceTable,
    status: PricingStatus,
    model: Option<&str>,
    from: Option<&str>,
    tier: Option<u8>,
    facts: &[&str],
) {
    let matcher = PriceMatcher::new(Arc::new(table.clone()));
    let actual = price(record, &matcher);
    assert_eq!(actual.status, status);
    assert_eq!(actual.price_model.as_deref(), model);
    assert_eq!(
        actual.price_from.map(|date| date.to_string()),
        from.map(str::to_owned)
    );
    assert_eq!(actual.tier, tier);
    assert_eq!(actual.cost.is_some(), status == PricingStatus::Priced);
    let explanation = explain(record, &matcher);
    assert_eq!(explanation.priced, actual);
    let text = explanation.tier_rule.as_deref().unwrap();
    for fact in facts {
        assert!(text.contains(fact), "{text:?} 缺少 {fact:?}");
    }
    if let Some(cost) = actual.cost {
        assert_eq!(
            explanation
                .lines
                .iter()
                .map(|line| line.amount_nano.unwrap())
                .sum::<i64>(),
            cost.nano
        );
        assert!(text.contains(&cost.nano.to_string()));
    }
}

#[test]
fn priced_includes_formula_and_selected_tier() {
    let table = table(&bounded_row(10));
    verify(
        &record(),
        &table,
        PricingStatus::Priced,
        Some("fictional"),
        Some("2026-01-01"),
        Some(0),
        &["fictional-*", "≤ 10", "四舍六入五成双"],
    );
    let explanation = explain(&record(), &PriceMatcher::new(Arc::new(table)));
    assert_eq!(explanation.basis_tokens, Some(5));
    assert_eq!(explanation.priced.cost.unwrap().nano, 11_000);
    assert_eq!(explanation.lines[0].unit_price_micro, Some(1_000_000));
}

#[test]
fn unknown_model_and_future_price() {
    let table = table(ROW);
    let mut usage = record();
    usage.model = "missing".into();
    verify(
        &usage,
        &table,
        PricingStatus::UnpricedModel,
        None,
        None,
        None,
        &["unpriced_model", "missing"],
    );
    usage = record();
    usage.ts = "2025-01-01T00:00:00Z".parse().unwrap();
    verify(
        &usage,
        &table,
        PricingStatus::UnpricedVariant,
        Some("fictional"),
        None,
        None,
        &["unpriced_variant", "fictional-one", "standard", "生效价格"],
    );
}

#[test]
fn absent_variant() {
    let mut usage = record();
    usage.service_tier = ServiceTier::Priority;
    verify(
        &usage,
        &table(ROW),
        PricingStatus::UnpricedVariant,
        Some("fictional"),
        None,
        None,
        &["unpriced_variant", "priority"],
    );
}

#[test]
fn missing_component() {
    let mut usage = record();
    usage.tokens.cache_read = 1;
    verify(
        &usage,
        &table(ROW),
        PricingStatus::UnpricedComponent,
        Some("fictional"),
        Some("2026-01-01"),
        Some(0),
        &["unpriced_component", "cache_read"],
    );
}

#[test]
fn unmatched_tier() {
    verify(
        &record(),
        &table(&bounded_row(4)),
        PricingStatus::TierUnmatched,
        Some("fictional"),
        Some("2026-01-01"),
        None,
        &["tier_unmatched", "5", "3"],
    );
}

#[test]
fn aggregate_tier_unknown() {
    let mut usage = record();
    usage.granularity = Granularity::Aggregate;
    verify(
        &usage,
        &table(&bounded_row(10)),
        PricingStatus::TierUnknown,
        Some("fictional"),
        Some("2026-01-01"),
        None,
        &["tier_unknown", "fictional-one"],
    );
}

#[test]
fn injected_pricer_keeps_its_table() {
    let old = Arc::new(table(ROW));
    let new = Arc::new(table(&ROW.replace(r#""input": "1""#, r#""input": "3""#)));
    let first = make_pricer(old.clone());
    let second = make_pricer(new);
    assert_eq!(first(&record()), price(&record(), &PriceMatcher::new(old)));
    assert_ne!(first(&record()).cost, second(&record()).cost);
}

#[test]
fn injected_plugin_prices_are_scoped_and_fall_back_on_model_miss() {
    let global = Arc::new(table(ROW));
    let mut qualified = table(&ROW.replace(r#""input": "1""#, r#""input": "3""#));
    qualified.models[0].matches = vec!["vendor/fictional-one".into()];
    qualified.models[0].currency = Currency::Cny;
    let unqualified = table(&ROW.replace(r#""input": "1""#, r#""input": "4""#));
    let mut unrelated = table(ROW);
    unrelated.models[0].matches = vec!["unrelated".into()];
    let pricer = make_pricer_with_plugin_prices(
        global,
        BTreeMap::from([
            ("qualified".into(), Arc::new(qualified)),
            ("unqualified".into(), Arc::new(unqualified)),
            ("unrelated".into(), Arc::new(unrelated)),
        ]),
    );

    let mut usage = record();
    usage.provider = Some("vendor".into());
    for (plugin, currency, nano) in [
        ("qualified", Currency::Cny, 21_000),
        ("unqualified", Currency::Usd, 26_000),
        ("unrelated", Currency::Usd, 11_000),
        ("without-table", Currency::Usd, 11_000),
    ] {
        usage.plugin_id = plugin.into();
        let priced = pricer(&usage);
        assert_eq!(priced.status, PricingStatus::Priced);
        let cost = priced.cost.unwrap();
        assert_eq!(cost.currency, currency);
        assert_eq!(cost.nano, nano);
    }
}

#[test]
fn matched_plugin_model_keeps_its_unpriced_status() {
    let mut plugin = table(&bounded_row(4).replace("2026-01-01", "2026-03-01"));
    plugin.models[0].id = "plugin-fictional".into();
    let pricer = make_pricer_with_plugin_prices(
        Arc::new(table(ROW)),
        BTreeMap::from([("fixture".into(), Arc::new(plugin))]),
    );
    let mut usage = record();
    let future = pricer(&usage);
    assert_eq!(future.status, PricingStatus::UnpricedVariant);
    assert_eq!(future.price_model.as_deref(), Some("plugin-fictional"));
    assert_eq!(future.price_from, None);
    assert_eq!(future.tier, None);
    assert_eq!(future.cost, None);

    usage.ts = "2026-03-01T00:00:00Z".parse().unwrap();
    let over_limit = pricer(&usage);
    assert_eq!(over_limit.status, PricingStatus::TierUnmatched);
    assert_eq!(over_limit.price_model.as_deref(), Some("plugin-fictional"));
    assert_eq!(over_limit.price_from, Some("2026-03-01".parse().unwrap()));
    assert_eq!(over_limit.tier, None);
    assert_eq!(over_limit.cost, None);
}

#[test]
fn prices_many_records_with_many_models() {
    let template = table(ROW).models.remove(0);
    let models = (0..200)
        .map(|index| {
            let mut model = template.clone();
            model.id = format!("fictional-{index}");
            model.matches = vec![format!("fictional-{index}-*")];
            model
        })
        .collect();
    let pricer = make_pricer(Arc::new(PriceTable { models }));
    let mut usage = record();
    for index in 0..100_000 {
        let id = format!("fictional-{}", index % 200);
        usage.model = format!("{id}-request");
        let priced = pricer(&usage);
        assert_eq!(priced.status, PricingStatus::Priced);
        assert_eq!(priced.price_model.as_deref(), Some(id.as_str()));
        assert_eq!(priced.cost.unwrap().nano, 11_000);
    }
}

#[test]
fn overflow_is_not_priced() {
    let mut usage = record();
    usage.tokens.input = u64::MAX;
    verify(
        &usage,
        &table(ROW),
        PricingStatus::UnpricedComponent,
        Some("fictional"),
        Some("2026-01-01"),
        Some(0),
        &["unpriced_component", "金额超出可表示范围"],
    );
    usage.tokens.cache_read = 1;
    verify(
        &usage,
        &table(ROW),
        PricingStatus::UnpricedComponent,
        Some("fictional"),
        Some("2026-01-01"),
        None,
        &["计档量超出可表示范围"],
    );
}

#[test]
fn tier_index_above_u8_range_is_not_priced() {
    let rows: Vec<_> = (1..=257).map(bounded_row).collect();
    let table = table(&rows.join(","));
    let mut usage = record();
    usage.tokens.input = 256;
    verify(
        &usage,
        &table,
        PricingStatus::Priced,
        Some("fictional"),
        Some("2026-01-01"),
        Some(255),
        &["第 256 档"],
    );
    usage.tokens.input = 257;
    verify(
        &usage,
        &table,
        PricingStatus::UnpricedComponent,
        Some("fictional"),
        Some("2026-01-01"),
        None,
        &["第 257 档", "档位序号超出可表示范围"],
    );
}

#[test]
fn component_rounding_past_i64_max_is_not_priced() {
    let table = table(&ROW.replace(r#""input": "1""#, r#""input": "0.000500""#));
    let mut usage = record();
    usage.tokens.output = 0;
    usage.tokens.input = u64::MAX - 1;
    let matcher = PriceMatcher::new(Arc::new(table.clone()));
    assert_eq!(price(&usage, &matcher).cost.unwrap().nano, i64::MAX);

    // 每个 token 值半纳元，增加一个 token 后奇数整数部分向上取偶。
    usage.tokens.input = u64::MAX;
    verify(
        &usage,
        &table,
        PricingStatus::UnpricedComponent,
        Some("fictional"),
        Some("2026-01-01"),
        Some(0),
        &["unpriced_component", "金额超出可表示范围"],
    );
}
