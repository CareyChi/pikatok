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
        PricingStatus::NoEffectivePrice,
        Some("fictional"),
        None,
        None,
        &["no_effective_price", "fictional-one", "2026-01-01"],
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
fn injected_plugin_prices_are_global_and_supplement_only() {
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
    for (plugin, currency, nano) in [
        ("qualified", Currency::Usd, 11_000),
        ("unqualified", Currency::Usd, 11_000),
        ("unrelated", Currency::Usd, 11_000),
        ("without-table", Currency::Usd, 11_000),
    ] {
        usage.provider = Some(plugin.into());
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
        Arc::new(PriceTable { models: vec![] }),
        BTreeMap::from([("fixture".into(), Arc::new(plugin))]),
    );
    let mut usage = record();
    let future = pricer(&usage);
    assert_eq!(future.status, PricingStatus::NoEffectivePrice);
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

fn period_table() -> PriceTable {
    let schedule = serde_json::json!({"id":"week","utc_offset_minutes":480,"peak":[{"days":[1,2,3,4,5],"start":"09:00","end":"12:00"},{"days":[1,2,3,4,5],"start":"14:00","end":"18:00"}],"holidays":"cn","source_url":"https://example.com/rates","checked":"2026-01-01"});
    let text = serde_json::json!({"schedules":[schedule],"models":[{"id":"fixture","name":"Fixture","provider":"vendor","match":["fictional-one"],"currency":"USD","basis":"input_only","source_url":"https://example.com/rates","checked":"2026-01-01","prices":[{"from":"2025-01-01","input":"2","output":"4","schedule":"week","off_peak":{"input":"1","output":"2"}}]}]});
    parse_price_table(&text.to_string()).unwrap()
}

#[test]
fn intraday_change_selects_absolute_group_before_evaluating_its_schedule() {
    let mut prices = period_table();
    let schedule = &mut prices.models[0].groups[0];
    schedule.from = "2026-08-17T00:00:00+08:00".parse().unwrap();
    let mut earlier_flat = table(ROW).models.remove(0).groups.remove(0);
    let mut latest_flat = earlier_flat.clone();
    latest_flat.from = "2026-09-10T04:00:00Z".parse().unwrap();
    earlier_flat.from = "2026-08-01".parse().unwrap();
    prices.models[0].groups.extend([latest_flat, earlier_flat]);
    let matcher = PriceMatcher::new(Arc::new(prices));
    let mut u = record();
    for (ts, from, period) in [
        ("2026-08-16T15:59:59.999Z", "2026-08-01", None),
        (
            "2026-08-16T16:00:00Z",
            "2026-08-16T16:00:00Z",
            Some("off_peak"),
        ),
        (
            "2026-08-16T16:00:00.001Z",
            "2026-08-16T16:00:00Z",
            Some("off_peak"),
        ),
        ("2026-08-18T01:30:00Z", "2026-08-16T16:00:00Z", Some("peak")),
        (
            "2026-09-10T03:59:59.999Z",
            "2026-08-16T16:00:00Z",
            Some("peak"),
        ),
        ("2026-09-10T04:00:00Z", "2026-09-10T04:00:00Z", None),
        ("2026-09-10T04:00:00.001Z", "2026-09-10T04:00:00Z", None),
    ] {
        u.ts = ts.parse().unwrap();
        let explanation = explain(&u, &matcher);
        assert_eq!(
            explanation.priced.price_from,
            Some(from.parse().unwrap()),
            "{ts}"
        );
        assert_eq!(explanation.period, period, "{ts}");
        assert_eq!(
            explanation.priced.cost.unwrap().nano,
            if period == Some("peak") {
                22_000
            } else {
                11_000
            },
            "{ts}"
        );
    }
}

#[test]
fn schedule_uses_local_calendar_and_exclusive_peak_end() {
    let table = Arc::new(period_table());
    let matcher = PriceMatcher::new(table);
    let mut u = record();
    for (ts, peak) in [
        ("2026-08-18T00:59:59.999Z", false),
        ("2026-08-18T01:00:00.000Z", true),
        ("2026-08-18T01:00:00.001Z", true),
        ("2026-08-18T03:59:59.999Z", true),
        ("2026-08-18T04:00:00.000Z", false),
        ("2026-08-18T04:00:00.001Z", false),
        ("2026-08-18T05:59:59.999Z", false),
        ("2026-08-18T06:00:00.000Z", true),
        ("2026-08-18T06:00:00.001Z", true),
        ("2026-08-18T09:59:59.999Z", true),
        ("2026-08-18T10:00:00.000Z", false),
        ("2026-08-18T10:00:00.001Z", false),
        ("2026-08-22T01:00:00Z", false),
        ("2026-02-18T01:30:00Z", false),
        ("2026-09-20T01:00:00Z", false),
        ("2028-01-04T01:30:00Z", true),
    ] {
        u.ts = ts.parse().unwrap();
        let e = explain(&u, &matcher);
        assert_eq!(e.period, Some(if peak { "peak" } else { "off_peak" }));
        assert_eq!(
            e.priced.cost.unwrap().nano,
            if peak { 22000 } else { 11000 },
            "{ts}"
        );
        assert!(
            e.tier_rule
                .unwrap()
                .contains(if peak { "高峰" } else { "空闲" })
        );
        assert_eq!(
            e.lines[0].unit_price_micro,
            Some(if peak { 2000000 } else { 1000000 })
        );
        assert_eq!(price(&u, &matcher), e.priced);
    }
    u.granularity = Granularity::Aggregate;
    u.ts = "2026-02-18T01:00:00Z".parse().unwrap();
    assert_eq!(price(&u, &matcher).cost.unwrap().nano, 22000);
}

#[test]
fn scoped_policy_replaces_schedule_and_settings_are_reversible() {
    use pricing::{PluginSchedule, PricingPolicy, explain_with_policy, make_pricer_with_policy};
    let rule = |v| serde_json::from_value::<PluginSchedule>(v).unwrap();
    let p = PricingPolicy {
        peak_pricing: true,
        plugin_rules: BTreeMap::from([(
            "fixture".into(),
            vec![
                rule(
                    serde_json::json!({"models":["fictional-*"],"utc_offset_minutes":480,"peak":[{"days":[2],"start":"00:15","end":"01:15"}],"off_peak_percent":25}),
                ),
                rule(
                    serde_json::json!({"models":["fictional-*"],"provider":"special","flat":true}),
                ),
            ],
        )]),
    };
    let table = Arc::new(period_table());
    let matcher = PriceMatcher::new(table.clone());
    let mut u = record();
    for (ts, provider, plugin, expected) in [
        ("2026-08-17T16:30:00Z", None, "fixture", 22000), // UTC 周一，北京已周二
        ("2026-08-18T01:30:00Z", None, "fixture", 5500),
        ("2026-08-18T01:30:00Z", Some("other"), "fixture", 5500),
        ("2026-08-18T05:30:00Z", Some("special"), "fixture", 22000),
        ("2026-08-18T05:30:00Z", None, "another", 11000),
    ] {
        u.ts = ts.parse().unwrap();
        u.provider = provider.map(str::to_owned);
        u.plugin_id = plugin.into();
        for (on, nano) in [(true, expected), (false, 22000), (true, expected)] {
            let mut policy = p.clone();
            policy.peak_pricing = on;
            let e = explain_with_policy(&u, &matcher, &policy);
            let price = make_pricer_with_policy(table.clone(), BTreeMap::new(), policy)(&u);
            assert_eq!(
                price.cost.unwrap().nano,
                nano,
                "{ts} {provider:?} {plugin} {on}"
            );
            assert_eq!(price, e.priced);
        }
    }
}

#[test]
fn rejects_partial_or_mismatched_off_peak_groups() {
    let good = serde_json::json!({"id":"s","utc_offset_minutes":480,"peak":[{"days":[1],"start":"09:00","end":"12:00"}],"source_url":"https://example.com/p","checked":"2026-01-01"});
    let row = serde_json::json!({"from":"2025-01-01","input":"1","output":"2","off_peak":{"input":"0.5","output":"1"},"schedule":"s"});
    let make = |sch: serde_json::Value, rows: Vec<serde_json::Value>| {
        serde_json::json!({"schedules":[sch],"models":[{"id":"m","name":"M","provider":"vendor","match":["m"],"currency":"USD","basis":"input_only","source_url":"https://example.com/p","checked":"2026-01-01","prices":rows}]}).to_string()
    };
    assert!(parse_price_table(&make(good.clone(), vec![row.clone()])).is_ok());
    for k in ["schedule", "off_peak"] {
        let mut bad = row.clone();
        bad.as_object_mut().unwrap().remove(k);
        assert!(parse_price_table(&make(good.clone(), vec![bad])).is_err());
    }
    let mut bad = row.clone();
    bad["off_peak"].as_object_mut().unwrap().remove("output");
    assert!(parse_price_table(&make(good.clone(), vec![bad])).is_err());
    let mut flat = row.clone();
    flat.as_object_mut().unwrap().remove("off_peak");
    flat.as_object_mut().unwrap().remove("schedule");
    flat["prompt_max"] = 100.into();
    assert!(parse_price_table(&make(good.clone(), vec![row.clone(), flat])).is_err());
    for (days, start, end) in [
        (vec![0], "09:00", "12:00"),
        (vec![2], "23:00", "01:00"),
        (vec![1], "09:00", "09:00"),
    ] {
        let mut sch = good.clone();
        sch["peak"] = serde_json::json!([{"days":days,"start":start,"end":end}]);
        assert!(parse_price_table(&make(sch, vec![row.clone()])).is_err());
    }
}

#[test]
fn percentage_uses_half_even_at_one_micro_unit() {
    let mut table = period_table();
    let t = &mut table.models[0].groups[0].tiers[0];
    t.input = Some(5);
    t.output = Some(7);
    let m = PriceMatcher::new(Arc::new(table));
    let mut u = record();
    u.ts = "2026-08-22T00:00:00Z".parse().unwrap();
    let rules=serde_json::from_value(serde_json::json!([{"models":["fixture"],"utc_offset_minutes":0,"peak":[{"days":[1],"start":"00:00","end":"24:00"}],"off_peak_percent":50}])).unwrap();
    let p = pricing::PricingPolicy {
        peak_pricing: true,
        plugin_rules: BTreeMap::from([("fixture".into(), rules)]),
    };
    let e = pricing::explain_with_policy(&u, &m, &p);
    assert_eq!(e.lines[0].unit_price_micro, Some(2));
    assert_eq!(e.lines[4].unit_price_micro, Some(4));
}

#[test]
fn pricing_policy_hash_is_scoped_to_the_effective_rule() {
    use pricing::{PluginSchedule, PricingPolicy};
    let active_model = &period_table().models[0];
    let flat_model = &table(ROW).models[0];
    let mut on = PricingPolicy::default();
    let normal = |m: &pricing::PriceModel, p: &PricingPolicy| {
        p.context_digest("fixture", None, "fictional-one", m)
    };
    let on_hash = normal(active_model, &on);
    assert!(on_hash.is_some());
    on.peak_pricing = false;
    assert_ne!(normal(active_model, &on), on_hash);
    assert!(normal(flat_model, &on).is_none());
    on.peak_pricing = true;
    assert_eq!(normal(active_model, &on), on_hash);
    let rule: PluginSchedule = serde_json::from_value(
        serde_json::json!({"models":["fictional-*"],"provider":"special","flat":true}),
    )
    .unwrap();
    on.plugin_rules.insert("fixture".into(), vec![rule]);
    assert_eq!(normal(active_model, &on), on_hash);
    let fixed = on.context_digest("fixture", Some("special"), "fictional-one", active_model);
    on.peak_pricing = false;
    assert_eq!(
        on.context_digest("fixture", Some("special"), "fictional-one", active_model),
        fixed
    );
}

#[test]
fn batch9_exact_schedule_ties_use_declaration_order_not_name_length() {
    let matcher = PriceMatcher::new(Arc::new(period_table()));
    let mut u = record();
    u.provider = Some("vendor".into());
    u.ts = "2026-08-22T00:00:00Z".parse().unwrap();
    let flat = |name| serde_json::json!({"models":[name],"provider":"vendor","flat":true});
    let off = |name| {
        serde_json::json!({"models":[name],"provider":"vendor",
        "utc_offset_minutes":0,"peak":[{"days":[1],"start":"09:00","end":"12:00"}],"off_peak_percent":25})
    };
    for (rules, expected) in [
        (vec![flat("fixture"), off("fictional-one")], 22_000),
        (vec![off("fictional-one"), flat("fixture")], 5_500),
        (vec![flat("fi*"), off("fictional-*")], 5_500),
        (vec![off("fictional-*"), flat("fictional-one")], 22_000),
    ] {
        let policy = pricing::PricingPolicy {
            peak_pricing: true,
            plugin_rules: BTreeMap::from([(
                "fixture".into(),
                rules
                    .into_iter()
                    .map(|r| serde_json::from_value(r).unwrap())
                    .collect(),
            )]),
        };
        assert_eq!(
            pricing::explain_with_policy(&u, &matcher, &policy)
                .priced
                .cost
                .unwrap()
                .nano,
            expected
        );
    }
}
