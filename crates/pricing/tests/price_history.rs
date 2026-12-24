use std::sync::Arc;

use model::{Granularity, PricingStatus, ServiceTier, TokenCounts, UsageRecord};
use pricing::{
    PriceMatcher, PriceTable, parse_price_table, price,
    sources::{SourceCache, SourceSpec, merge_price_layers, reconcile_declared, reconcile_history},
};
use serde_json::{Value, json};

fn table(rows: &Value) -> Value {
    json!({"models":[{"id":"sample","name":"Sample","match":["sample"],"provider":"example","currency":"USD",
        "basis":"prompt_total","source_url":"https://example.com/snapshot","checked":"2026-12-01","prices":rows}]})
}
fn parsed(value: &Value) -> PriceTable {
    parse_price_table(&value.to_string()).unwrap()
}

fn scheduled(
    id: &str,
    offset: i16,
    peak: &Value,
    holidays: Option<&str>,
    cache: bool,
) -> PriceTable {
    let mut rates = json!({"from":"2026-08-17","input":"2","output":"6",
        "off_peak":{"input":"1","output":"3"},"schedule":id});
    if cache {
        rates["cache_read"] = json!("0.08");
        rates["off_peak"]["cache_read"] = json!("0.04");
        rates["cache_write_5m"] = json!("0.10");
        rates["off_peak"]["cache_write_5m"] = json!("0.05");
    }
    let mut schedule = json!({"id":id,"utc_offset_minutes":offset,"peak":peak,
        "source_url":format!("https://example.com/{id}"),
        "checked":if cache {"2026-12-22"} else {"2026-12-01"}});
    if let Some(holidays) = holidays {
        schedule["holidays"] = json!(holidays);
    }
    let mut doc = table(&json!([rates]));
    doc["schedules"] = json!([schedule]);
    parsed(&doc)
}

#[test]
fn flat_quote_never_inherits_cache_prices_from_a_peak_window() {
    let flat = parsed(&table(
        &json!([{"from":"2026-08-17","input":"2","output":"6"}]),
    ));
    let timed = scheduled(
        "low",
        0,
        &json!([{"days":[1],"start":"09:00","end":"10:00"}]),
        None,
        true,
    );
    let table = merge_price_layers(&[&flat, &timed]).unwrap();
    let tier = &table.models[0].groups[0].tiers[0];
    assert_eq!(tier.cache_read, None);
    assert_eq!(tier.cache_write_5m, None);
    assert!(tier.off_peak.is_none());
}

#[test]
fn equivalent_windows_supplement_without_spurious_history_or_billing_changes() {
    let high = scheduled(
        "new-name",
        480,
        &json!([{"days":[1],"start":"00:30","end":"02:00"}]),
        None,
        false,
    );
    let low = scheduled(
        "old-name",
        0,
        &json!([
            {"days":[7,7],"start":"17:00","end":"18:00"},
            {"days":[7],"start":"16:30","end":"17:00"},
            {"days":[7],"start":"16:45","end":"17:30"}
        ]),
        None,
        true,
    );
    let merged = merge_price_layers(&[&high, &low]).unwrap();
    let tier = &merged.models[0].groups[0].tiers[0];
    assert_eq!(tier.cache_read, Some(80_000));
    assert_eq!(tier.off_peak.as_ref().unwrap().cache_read, Some(40_000));
    assert_eq!(tier.cache_write_5m, Some(100_000));
    assert_eq!(tier.off_peak.as_ref().unwrap().cache_write_5m, Some(50_000));
    assert_eq!(
        pricing::billing_model_digest(&low.models[0]),
        pricing::billing_model_digest(&merged.models[0])
    );
    let mut explicitly_off_peak_only = high.clone();
    let tier = &mut explicitly_off_peak_only.models[0].groups[0].tiers[0];
    let off = tier.off_peak.as_mut().unwrap();
    off.cache_read = Some(50_000);
    off.cache_write_5m = Some(60_000);
    let merged_off_peak_only = merge_price_layers(&[&explicitly_off_peak_only, &low]).unwrap();
    let tier = &merged_off_peak_only.models[0].groups[0].tiers[0];
    assert_eq!(tier.cache_read, Some(80_000));
    assert_eq!(tier.cache_write_5m, Some(100_000));
    let off = tier.off_peak.as_ref().unwrap();
    assert_eq!(off.cache_read, Some(50_000));
    assert_eq!(off.cache_write_5m, Some(60_000));

    let later =
        reconcile_history(&low, &low, &[&merged, &low], "2026-12-23".parse().unwrap()).unwrap();
    assert_eq!(later.models[0].groups, low.models[0].groups);

    let calendar = scheduled(
        "local-holidays",
        480,
        &json!([{"days":[1],"start":"00:30","end":"02:00"}]),
        Some("cn"),
        false,
    );
    let merged = merge_price_layers(&[&calendar, &low]).unwrap();
    assert_eq!(merged.models[0].groups[0].tiers[0].cache_read, None);
}

#[test]
fn first_success_after_offline_refresh_never_rewrites_existing_segments() {
    let base = parsed(&table(&json!([
        {"from":"2026-04-24","input":"3","output":"7"},
        {"from":"2026-08-17","input":"2","output":"7"},
        {"from":"2027-01-01","input":"8","output":"9"}
    ])));
    let mut cache = SourceCache {
        history: base.clone(),
        ..Default::default()
    };
    let spec:SourceSpec=serde_json::from_value(json!({"id":"sample","provider":"example","first_party":true,
        "format":"json","url":"https://example.com/prices","rows":"/items","fields":{"model":"/id","input":"/price","output":"=7"}})).unwrap();
    for (day, value) in [(22, 5), (23, 6), (24, 6)] {
        let ts = format!("2026-12-{day}T00:00:00Z").parse().unwrap();
        cache
            .observe(
                &spec,
                json!({"items":[{"id":"sample","price":value}]})
                    .to_string()
                    .as_bytes(),
                &Default::default(),
                ts,
            )
            .unwrap();
        let live = &cache.sources[&spec.key()].table;
        cache.history =
            reconcile_history(&cache.history, &base, &[live, &base], ts.into()).unwrap();
    }
    let offline = reconcile_history(
        &cache.history,
        &base,
        &[&base],
        "2026-12-25".parse().unwrap(),
    )
    .unwrap();
    assert_eq!(offline, cache.history);
    let prices: Vec<_> = cache.history.models[0]
        .groups
        .iter()
        .map(|g| (g.from.to_string(), g.tiers[0].input.unwrap()))
        .collect();
    assert_eq!(
        prices,
        [
            ("2026-04-24".to_string(), 3_000_000),
            ("2026-08-17".to_string(), 2_000_000),
            ("2026-12-22".to_string(), 5_000_000),
            ("2026-12-23".to_string(), 6_000_000),
            ("2027-01-01".to_string(), 8_000_000)
        ]
    );
}

#[test]
fn future_only_source_does_not_turn_bundled_fallback_into_observed_reversion() {
    let base = parsed(&table(
        &json!([{"from":"2026-01-01","input":"1","output":"7"}]),
    ));
    let previous = parsed(&table(&json!([
        {"from":"2026-01-01","input":"1","output":"7"},
        {"from":"2026-01-15","input":"2","output":"7"}
    ])));
    let upcoming = parsed(&table(
        &json!([{"from":"2026-01-30","input":"3","output":"7"}]),
    ));
    let reconciled = reconcile_declared(
        &previous,
        &base,
        &[&upcoming, &base],
        &[&upcoming],
        "2026-01-20T15:00:00Z".parse().unwrap(),
    )
    .unwrap();
    assert_eq!(reconciled.models[0].groups.len(), 3);
    assert_eq!(
        &reconciled.models[0].groups[..2],
        previous.models[0].groups.as_slice()
    );
    assert_eq!(reconciled.models[0].groups[2], upcoming.models[0].groups[0]);
    let matcher = PriceMatcher::new(Arc::new(reconciled));
    for (at, cost) in [
        ("2026-01-20T15:00:00Z", 2_000_000_000),
        ("2026-01-29T23:59:59.999Z", 2_000_000_000),
        ("2026-01-30T00:00:00Z", 3_000_000_000),
    ] {
        assert_eq!(
            price(&usage("sample", at), &matcher).cost.unwrap().nano,
            cost
        );
    }
}

#[test]
fn batch9_undated_supplement_starts_at_observation_for_historic_winner() {
    let high = parsed(&table(
        &json!([{"from":"2026-01-01","input":"2","output":"7","cache_write_5m":"3"}]),
    ));
    let low = parsed(&table(
        &json!([{"from":"2025-01-01","input":"90","output":"91","cache_read":"0.2","cache_write_5m":"92"}]),
    ));
    let empty = PriceTable { models: vec![] };
    let at = "2026-01-20T12:34:56Z".parse().unwrap();
    for (base, dated) in [(&high, vec![]), (&empty, vec![&high])] {
        let history = reconcile_declared(&high, base, &[&high, &low], &dated, at).unwrap();
        let groups = &history.models[0].groups;
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0], high.models[0].groups[0]);
        assert_eq!(groups[1].from, at);
        let tier = &groups[1].tiers[0];
        assert_eq!(
            (tier.input, tier.output),
            (Some(2_000_000), Some(7_000_000))
        );
        assert_eq!(tier.cache_read, Some(200_000));
        assert_eq!(tier.cache_write_5m, Some(3_000_000));
        assert_eq!(tier.cache_write_1h, None);
        let matcher = PriceMatcher::new(Arc::new(history.clone()));
        for (t, nano) in [
            ("2026-01-20T12:34:55.999Z", None),
            ("2026-01-20T12:34:56Z", Some(200_000_000)),
            ("2026-01-20T12:34:56.001Z", Some(200_000_000)),
        ] {
            let mut r = usage("sample", t);
            r.tokens.input = 0;
            r.tokens.cache_read = 1_000_000;
            assert_eq!(price(&r, &matcher).cost.map(|c| c.nano), nano, "{t}");
        }
        let later = "2026-01-21".parse().unwrap();
        let same = reconcile_declared(&history, base, &[&high, &low], &dated, later).unwrap();
        assert_eq!(same.models[0].groups, *groups);
        let mut changed = low.clone();
        changed.models[0].groups[0].tiers[0].cache_read = Some(300_000);
        let next = reconcile_declared(&same, base, &[&high, &changed], &dated, later).unwrap();
        assert_eq!(&next.models[0].groups[..2], groups.as_slice());
        assert_eq!(next.models[0].groups[2].tiers[0].cache_read, Some(300_000));
    }
}

#[test]
fn batch9_cache_observation_preserves_newer_effective_primary_quote() {
    let base = parsed(&table(&json!([
        {"from":"2026-01-01","input":"1","output":"2"},
        {"from":"2026-01-15","input":"5","output":"7","cache_write_5m":"3"}
    ])));
    let declared = parsed(&table(
        &json!([{"from":"2026-01-01","input":"4","output":"8"}]),
    ));
    let lower = parsed(&table(
        &json!([{"from":"2025-01-01","input":"9","output":"9","cache_read":"0.6","cache_write_5m":"4"}]),
    ));
    let at = "2026-01-22".parse().unwrap();
    let next =
        reconcile_declared(&base, &base, &[&declared, &base, &lower], &[&declared], at).unwrap();
    let tiers = &next.models[0].groups;
    assert_eq!(tiers.len(), 3);
    assert_eq!(tiers[1], base.models[0].groups[1]);
    assert_eq!(tiers[2].from, at);
    let t = &tiers[2].tiers[0];
    assert_eq!((t.input, t.output), (Some(5_000_000), Some(7_000_000)));
    assert_eq!(
        (t.cache_read, t.cache_write_5m),
        (Some(600_000), Some(3_000_000))
    );
}

#[test]
fn batch9_undated_supplement_uses_the_new_active_tier_boundaries() {
    let bundled = parsed(&table(&json!([
        {"from":"2026-01-01","input":"1","output":"2"},
        {"from":"2026-01-15","prompt_max":10,"input":"5","output":"7","cache_write_5m":"3"},
        {"from":"2026-01-15","input":"6","output":"8"}
    ])));
    let declared = parsed(&table(&json!([
        {"from":"2026-01-01","input":"4","output":"8","cache_write_1h":"17"}
    ])));
    let lower = parsed(&table(&json!([
        {"from":"2025-01-01","prompt_max":10,"input":"90","output":"91","cache_read":"0.2","cache_write_5m":"92"},
        {"from":"2025-01-01","input":"95","output":"96","cache_read":"0.3"}
    ])));
    let as_of = "2026-01-22".parse().unwrap();
    let next = reconcile_declared(
        &bundled,
        &bundled,
        &[&declared, &bundled, &lower],
        &[&declared],
        as_of,
    )
    .unwrap();
    let groups = &next.models[0].groups;
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0], declared.models[0].groups[0]);
    assert_eq!(groups[1], bundled.models[0].groups[1]);
    assert_eq!(groups[2].from, as_of);
    assert_eq!(groups[2].tiers.len(), 2);
    for (tier, input, output, read, short_write) in [
        (
            &groups[2].tiers[0],
            5_000_000,
            7_000_000,
            200_000,
            Some(3_000_000),
        ),
        (&groups[2].tiers[1], 6_000_000, 8_000_000, 300_000, None),
    ] {
        assert_eq!((tier.input, tier.output), (Some(input), Some(output)));
        assert_eq!(tier.cache_read, Some(read));
        assert_eq!(tier.cache_write_5m, short_write);
        assert_eq!(tier.cache_write_1h, None);
    }
}

#[test]
fn batch9_same_second_declared_and_observed_quote_stays_at_its_first_boundary() {
    let base = parsed(&table(
        &json!([{"from":"2026-01-01","input":"1","output":"2"}]),
    ));
    let declared = parsed(&table(&json!([
        {"from":"2026-01-20T12:34:56Z","input":"4","output":"8"}
    ])));
    let lower = parsed(&table(&json!([
        {"from":"2025-01-01","input":"90","output":"91","cache_read":"0.2"}
    ])));
    let at = "2026-01-20T12:34:56Z".parse().unwrap();
    let next_at = "2026-01-20T12:34:57Z".parse().unwrap();
    let first =
        reconcile_declared(&base, &base, &[&declared, &base, &lower], &[&declared], at).unwrap();
    let groups = &first.models[0].groups;
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[1].from, at);
    assert_eq!(groups[1].tiers[0].cache_read, Some(200_000));
    // 304 still uses the same cached quote; it must not move the first observation forward.
    let unchanged = reconcile_declared(
        &first,
        &base,
        &[&declared, &base, &lower],
        &[&declared],
        next_at,
    )
    .unwrap();
    assert_eq!(unchanged.models[0].groups, *groups);
    let mut changed = lower.clone();
    changed.models[0].groups[0].tiers[0].cache_read = Some(300_000);
    let next = reconcile_declared(
        &first,
        &base,
        &[&declared, &base, &changed],
        &[&declared],
        next_at,
    )
    .unwrap();
    assert_eq!(&next.models[0].groups[..2], groups.as_slice());
    assert_eq!(next.models[0].groups[2].tiers[0].cache_read, Some(300_000));
    let mut correction = declared.clone();
    let tier = &mut correction.models[0].groups[0].tiers[0];
    tier.input = Some(5_000_000);
    tier.cache_read = Some(900_000);
    let corrected = reconcile_declared(
        &first,
        &base,
        &[&correction, &base, &changed],
        &[&correction],
        next_at,
    )
    .unwrap();
    assert_eq!(corrected.models[0].groups.len(), 2);
    let t = &corrected.models[0].groups.last().unwrap().tiers[0];
    assert_eq!((t.input, t.cache_read), (Some(5_000_000), Some(900_000)));
}

#[test]
fn effective_declared_source_does_not_get_a_second_observation_boundary() {
    let base = parsed(&table(&json!([
        {"from":"2026-01-01","input":"4","output":"7"},
        {"from":"2026-01-15","input":"2","output":"7"}
    ])));
    let declared = parsed(&table(
        &json!([{"from":"2026-01-01","input":"1","output":"7"}]),
    ));
    let expected = [
        declared.models[0].groups[0].clone(),
        base.models[0].groups[1].clone(),
    ];
    let mut history = base.clone();
    for at in [
        "2026-01-10T10:00:00Z",
        "2026-01-20T10:00:00Z",
        "2026-01-21T10:00:00Z",
    ] {
        history = reconcile_declared(
            &history,
            &base,
            &[&declared, &base],
            &[&declared],
            at.parse().unwrap(),
        )
        .unwrap();
        assert_eq!(history.models[0].groups.as_slice(), expected.as_slice());
    }
}

#[test]
fn legacy_cache_removes_unfounded_start_keeps_other_history_and_is_read_only() {
    let mut base = table(&json!([
        {"from":"2026-04-24","input":"4","output":"9"},
        {"from":"2026-08-17","input":"2","output":"6","off_peak":{"input":"1","output":"3"},"schedule":"fixture"}
    ]));
    base["schedules"] = json!([{"id":"fixture","utc_offset_minutes":0,"peak":[{"days":[1],"start":"09:00","end":"10:00"}],"source_url":"https://example.com/schedule","checked":"2026-12-01"}]);
    let mut legacy = table(&json!([{"from":"2025-01-01","input":"2","output":"6"}]));
    let mut extra = legacy["models"][0].clone();
    extra["id"] = json!("other");
    extra["match"] = json!(["other"]);
    legacy["models"].as_array_mut().unwrap().push(extra);
    let spec:SourceSpec=serde_json::from_value(json!({"id":"fixture","provider":"example","first_party":true,"format":"json","url":"https://example.com/prices","rows":"/items","fields":{"model":"/id","input":"/input","output":"/output"}})).unwrap();
    let key = spec.key();
    let wire=json!({"version":1,"history":legacy,"sources":{(key.clone()):{"checked_at":"2026-12-19T00:00:00Z","validators":{"etag":"old"},"hash":"a".repeat(64),"table":legacy}}}).to_string();
    let file = std::env::temp_dir().join(format!(
        "pikatok-legacy-price-fixture-{}.json",
        std::process::id()
    ));
    std::fs::write(&file, &wire).unwrap();
    let cache = SourceCache::load_with_baseline(&file, &parsed(&base)).unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), wire);
    assert_eq!(
        cache.history.models[0].groups,
        parsed(&base).models[0].groups
    );
    assert_eq!(cache.history.models[1].id, "other");
    assert_eq!(cache.sources[&key].table.models.len(), 1);
    assert_eq!(cache.sources[&key].table.models[0].id, "other");
    assert!(cache.sources[&key].validators.etag.is_none());
    cache.save(&file).unwrap();
    assert_eq!(
        SourceCache::load_with_baseline(&file, &parsed(&base)).unwrap(),
        cache
    );
    std::fs::remove_file(file).unwrap();
}

#[test]
fn v2_date_only_cache_load_does_not_rewrite_disk_or_reprice_history() {
    let doc = table(&json!([
        {"from":"2025-01-01","input":"3","output":"7"},
        {"from":"2026-08-17","input":"2","output":"7"}
    ]));
    let source = table(&json!([{"from":"2025-01-01","input":"2","output":"7"}]));
    let key = "a".repeat(64);
    let wire = json!({"version":2,"sources":{(key.clone()):{"checked_at":"2026-12-21T20:00:00Z","validators":{},"hash":"b".repeat(64),"table":source}},"history":doc}).to_string();
    let path =
        std::env::temp_dir().join(format!("pikatok-v2-date-cache-{}.json", std::process::id()));
    std::fs::write(&path, &wire).unwrap();
    let empty = PriceTable { models: vec![] };
    let cache = SourceCache::load_with_baseline(&path, &empty).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), wire.as_bytes());
    std::fs::remove_file(path).unwrap();
    let expected = parsed(&doc);
    assert_eq!(cache.history, expected);
    let next = reconcile_history(
        &cache.history,
        &empty,
        &[&cache.sources[&key].table],
        "2026-12-22T12:34:56Z".parse().unwrap(),
    )
    .unwrap();
    assert_eq!(next.models[0].groups, expected.models[0].groups);
    assert_eq!(
        pricing::table_digests(&next),
        pricing::table_digests(&expected)
    );
}

#[test]
fn rolling_quotes_on_old_and_current_aliases_preserve_precutover_flash_rates() {
    let document: Value = serde_json::from_str(include_str!("../data/prices.json")).unwrap();
    let base = parsed(&document);
    let mut cache = SourceCache {
        history: base.clone(),
        ..Default::default()
    };
    let mut source = json!({"id":"official","provider":"deepseek","first_party":true,
        "format":"json","url":"https://example.com/prices","rows":"/rows",
        "fields":{"model":"/model","input":"/input","output":"=1.2","cache_read":"=0.006",
            "off_peak_input":"/off","off_peak_output":"=0.6","off_peak_cache_read":"=0.003"}});
    source["schedule"] = document["schedules"][0].clone();
    let spec: SourceSpec = serde_json::from_value(source).unwrap();
    let ids = ["deepseek-v4-flash", "deepseek-v4.1-flash-1214"];
    for (day, peak, off) in [(22, "0.33", "0.16"), (23, "0.36", "0.18")] {
        let ts = format!("2026-12-{day}T01:00:00Z").parse().unwrap();
        let rows = ids.map(|m| json!({"model":m,"input":peak,"off":off}));
        cache
            .observe(
                &spec,
                json!({"rows":rows}).to_string().as_bytes(),
                &Default::default(),
                ts,
            )
            .unwrap();
        let live = &cache.sources[&spec.key()].table;
        cache.history =
            reconcile_history(&cache.history, &base, &[live, &base], ts.into()).unwrap();
    }
    let matcher = PriceMatcher::new(Arc::new(cache.history));
    for id in ids {
        for (at, expected) in [
            ("2026-12-22T02:00:00Z", 330_000_000),
            ("2026-12-23T02:00:00Z", 360_000_000),
            ("2026-12-23T12:00:00Z", 180_000_000),
        ] {
            assert_eq!(price(&usage(id, at), &matcher).cost.unwrap().nano, expected);
        }
    }
    assert_eq!(
        price(&usage(ids[0], "2026-09-09T02:00:00Z"), &matcher)
            .cost
            .unwrap()
            .nano,
        440_000_000
    );
    assert_eq!(
        price(&usage(ids[1], "2026-09-09T02:00:00Z"), &matcher).status,
        PricingStatus::NoEffectivePrice
    );
}

fn usage(model: &str, at: &str) -> UsageRecord {
    UsageRecord {
        plugin_id: "fixture".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: at.parse().unwrap(),
        model: model.into(),
        effort: None,
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: 1_000_000,
            output: 0,
            reasoning: 0,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}
#[test]
fn packaged_snapshot_bills_each_historical_boundary_and_preserves_distinct_versions() {
    let m = PriceMatcher::new(Arc::new(
        parse_price_table(include_str!("../data/prices.json")).unwrap(),
    ));
    for (model, at, nano) in [
        ("deepseek-v4-pro", "2026-08-16T02:00:00Z", 1_740_000_000),
        ("deepseek-v4-pro", "2026-08-16T15:59:59.999Z", 1_740_000_000),
        ("deepseek-v4-pro", "2026-08-17T00:00:00+08:00", 660_000_000),
        ("deepseek-v4-pro", "2026-08-16T16:00:00.001Z", 660_000_000),
        ("deepseek-v4-pro", "2026-08-17T02:00:00Z", 1_320_000_000),
        ("deepseek-v4-pro", "2026-08-17T12:00:00Z", 660_000_000),
        ("deepseek-v4-flash", "2026-08-16T02:00:00Z", 140_000_000),
        ("deepseek-v4-flash", "2026-08-17T02:00:00Z", 440_000_000),
        ("deepseek-v4-flash", "2026-09-09T02:00:00Z", 440_000_000),
        ("deepseek-v4-flash", "2026-09-10T02:00:00Z", 440_000_000),
        ("deepseek-v4-flash", "2026-09-10T03:59:59.999Z", 440_000_000),
        ("deepseek-v4-flash", "2026-09-10T04:00:00Z", 150_000_000),
        ("deepseek-v4-flash", "2026-09-10T04:00:00.001Z", 150_000_000),
        ("deepseek-flash", "2026-09-10T12:00:00Z", 150_000_000),
        ("gemini-4-argon", "2026-11-25T02:00:00Z", 2_000_000_000),
        ("gemini-4-argon", "2026-12-01T02:00:00Z", 4_000_000_000),
    ] {
        assert_eq!(
            price(&usage(model, at), &m).cost.unwrap().nano,
            nano,
            "{model} {at}"
        );
    }
    let mut r = usage("deepseek-flash", "2026-09-10T03:59:59.999Z");
    assert_eq!(price(&r, &m).status, PricingStatus::NoEffectivePrice);
    r = usage("gemini-4-argon", "2026-11-24T02:00:00Z");
    r.service_tier = ServiceTier::Priority;
    assert_eq!(price(&r, &m).status, PricingStatus::UnpricedVariant);
    let request = usage("deepseek-v4.1-flash-eco", "2026-12-18T02:00:00Z");
    let hit = m
        .resolve(&request.plugin_id, &request.model, request.ts)
        .unwrap();
    assert!(hit.is_estimated());
    assert_eq!(hit.model.id, "deepseek-v4.1-flash-1214");
    let priced = price(&request, &m);
    assert_eq!(priced.status, PricingStatus::Priced);
    assert_eq!(
        priced.price_model.as_deref(),
        Some("deepseek-v4.1-flash-1214")
    );
    assert_eq!(
        priced.cost.unwrap().nano,
        price(&usage("deepseek-v4.1-flash", "2026-12-18T02:00:00Z"), &m)
            .cost
            .unwrap()
            .nano
    );
}
