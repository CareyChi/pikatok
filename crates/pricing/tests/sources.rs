use std::io::Cursor;

use jiff::civil::date;
use model::ServiceTier;
use pricing::sources::{
    Observe, SourceCache, SourceSpec, SourceUnit, SourceValidators, extract, merge_price_layers,
    parse_unit_price, public_https_host, read_bounded, reconcile_history,
};
use pricing::{PriceMatcher, PriceTable, model_digest, parse_price_table};

fn spec(overrides: serde_json::Value) -> SourceSpec {
    let mut base = serde_json::json!({
        "url":"https://example.com/prices",
        "provider": "example",
        "id": "fixture",
        "first_party": true,
        "format": "json",
        "rows": "/items",
        "fields": {"model": "/model", "input": "/input", "output": "/output", "cache_read": "/cached"}
    });
    let serde_json::Value::Object(fields) = overrides else {
        panic!("fixture overrides must be an object");
    };
    base.as_object_mut().unwrap().extend(fields);
    serde_json::from_value(base).unwrap()
}

fn raw(spec: &SourceSpec, input: &str) -> PriceTable {
    extract(
        spec,
        format!(r#"{{"items":[{{"model":"sample","input":{input},"output":"3.7"}}]}}"#).as_bytes(),
        date(2026, 12, 22),
    )
    .unwrap()
}

#[test]
fn exact_exponents_never_round_to_the_wrong_cost_or_zero() {
    assert_eq!(
        parse_unit_price("7.53219e-7", SourceUnit::PerToken).unwrap(),
        753219
    );
    assert_eq!(
        parse_unit_price(r"\$1,001.00001", SourceUnit::PerMillion).unwrap(),
        1_001_000_010
    );
    assert_eq!(
        parse_unit_price("$0.20 / MTok", SourceUnit::PerMillion).unwrap(),
        200_000
    );
    for value in [
        "1.01e-12", "-5", "4e1000", "12,34", "NaN", "2元", "1GB", "1.2.3", "0.0e",
    ] {
        assert!(
            parse_unit_price(value, SourceUnit::PerToken).is_err(),
            "{value}"
        );
    }
    let mut source = spec(serde_json::json!({"unit":"per_token"}));
    source.required_models.push("sample".into());
    let table = raw(&source, "7.53219e-7");
    assert_eq!(table.models[0].groups[0].tiers[0].input, Some(753_219));
}

#[test]
fn json_wildcards_map_providers_without_floating_or_reseller_leaks() {
    let source = spec(serde_json::json!({
        "rows":"/*/models/*", "unit":"per_token", "first_party":false,
        "fields":{"model":"@key","provider":"@parent","input":"/cost/input","output":"/cost/output"},
        "required_models":["sample"],
        "provider_map":{"origin":{"provider":"example","first_party":true},"retail":{"provider":"retailer","first_party":false}}
    }));
    let body = br#"{"origin":{"models":{"sample":{"cost":{"input":1e-6,"output":"0.000003"}}}},
        "retail":{"models":{"sample":{"cost":{"input":9e-6,"output":1e-5}}}},
        "unknown":{"models":{"sample":{"cost":{"input":8e-6,"output":9e-6}}}}}"#;
    let table = extract(&source, body, date(2026, 12, 22)).unwrap();
    let matcher = PriceMatcher::new(table.into());
    let first = matcher.find(None, "sample").unwrap().0;
    let reseller = matcher.find(Some("retailer"), "sample").unwrap().0;
    assert_eq!(first.groups[0].tiers[0].input, Some(1_000_000));
    assert_eq!(reseller.groups[0].tiers[0].input, Some(9_000_000));
    assert_eq!(matcher.find(Some("example"), "sample").unwrap().0, first);
    assert!(
        matcher
            .find(Some("retail"), "sample")
            .is_some_and(|(m, _)| m.id == first.id)
    );
}

#[test]
fn selects_markdown_sections_and_full_tier_series() {
    let source = spec(serde_json::json!({
        "format":"table", "rows":"Text API > Standard",
        "fields":{"model":"Model"},
        "required_headers":["Model","Short input","Long input"],
        "required_models":["sample","another"],
        "series":[
            {"fields":{"input":"Short input","output":"Short output","prompt_max":"=271999"}},
            {"fields":{"input":"Long input","output":"Long output","prompt_max":"=unbounded"}}
        ]
    }));
    let body = br#"# Text API
## Standard
| Model | Short input | Short output | Long input | Long output |
| --- | --- | --- | --- | --- |
| [sample](https://example.com) | $1 | $2 | $3 | $4 |
| **another** | $2 | $3 | $4 | $5 |
## Batch
| Model | Short input | Short output | Long input | Long output |
| --- | --- | --- | --- | --- |
| sample | $100 | $200 | $300 | $400 |
"#;
    let table = extract(&source, body, date(2026, 12, 22)).unwrap();
    let sample = &table
        .models
        .iter()
        .find(|m| m.id == "sample")
        .unwrap()
        .groups[0];
    assert_eq!(sample.tiers[0].prompt_max, Some(271999));
    assert_eq!(sample.tiers[1].output, Some(4_000_000));
    let bad = String::from_utf8(body.to_vec())
        .unwrap()
        .replace("Short input", "changed");
    assert!(extract(&source, bad.as_bytes(), date(2026, 12, 22)).is_err());
}

#[test]
fn html_span_and_json_string_payload_use_the_same_table_rules() {
    let source = spec(serde_json::json!({
        "format":"table", "rows":"Paid > Language", "payload":r#""embedded":(?P<payload>"(?:\\.|[^"\\])*")"#,
        "fields":{"model":"Model","input":"Input","output":"Output","prompt_max":"Max"},
        "required_headers":["Model","Input","Output","Max"], "required_models":["sample","other"]
    }));
    let html = r#"<h1>Paid</h1><h2>Language</h2>
<table><tr><th>Model</th><th>Input</th><th>Output</th><th>Max</th></tr>
<tr><td rowspan="2"><a>sample</a></td><td>&#36;1</td><td>$3</td><td>200K</td></tr>
<tr><td>$2</td><td>$4</td><td>*</td></tr>
<tr><td>other</td><td>$2</td><td>$3</td><td>*</td></tr></table>"#;
    let body = serde_json::json!({"embedded":html}).to_string();
    let table = extract(&source, body.as_bytes(), date(2026, 12, 22)).unwrap();
    assert_eq!(table.models[1].groups[0].tiers[0].prompt_max, Some(200_000));
    assert_eq!(table.models[1].groups[0].tiers[0].input, Some(1_000_000));
    assert_eq!(table.models[1].groups[0].tiers[1].output, Some(4_000_000));
}

#[test]
fn embedded_capture_is_text_not_script() {
    let source = spec(serde_json::json!({
        "format":"regex", "rows":r#"model='(?P<id>[a-z]+)',in='(?P<cost>[0-9]+)',out='(?P<out>[0-9]+)'"#,
        "fields":{"model":"id","input":"cost","output":"out"},
        "required_models":["sample","other"]
    }));
    let table = extract(
        &source,
        b"<script>model='sample',in='5',out='9';model='other',in='4',out='8'</script>",
        date(2026, 12, 22),
    )
    .unwrap();
    assert_eq!(table.models[1].groups[0].tiers[0].output, Some(9_000_000));
    assert!(
        extract(
            &source,
            b"<script>model='sample',in='5',out='9'</script>",
            date(2026, 12, 22)
        )
        .is_err()
    );
}

fn history(prices: &str) -> PriceTable {
    parse_price_table(&format!(r#"{{"models":[{{"id":"sample","name":"Sample model","match":["sample"],"provider":"example","currency":"USD","basis":"prompt_total","source_url":"https://example.com/snapshot","checked":"2026-12-01","prices":[{prices}]}}]}}"#)).unwrap()
}

#[test]
fn historical_append_compares_effective_date_and_never_replaces_future() {
    let base = history(
        r#"{"from":"2025-01-01","input":"2.1","output":"3.7"},
        {"from":"2027-01-12","input":"8.3","output":"3.7"}"#,
    );
    let empty = PriceTable { models: vec![] };
    let same = raw(&spec(serde_json::json!({})), "2.1");
    let checked: model::PriceFrom = "2026-12-22".parse().unwrap();
    let first = reconcile_history(&empty, &base, &[&same, &base], checked).unwrap();
    assert_eq!(first.models[0].groups, base.models[0].groups);
    let adjusted = raw(&spec(serde_json::json!({})), "2.2");
    let second = reconcile_history(&first, &base, &[&adjusted, &base], checked).unwrap();
    let groups = &second.models[0].groups;
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[1].from, checked);
    assert_eq!(groups[1].tiers[0].input, Some(2_200_000));
    assert_eq!(groups[2], base.models[0].groups[1]);
    let again = reconcile_history(
        &second,
        &base,
        &[&adjusted, &base],
        "2026-12-23".parse().unwrap(),
    )
    .unwrap();
    assert_eq!(second.models[0].groups, again.models[0].groups);
    let first_quote = reconcile_history(&empty, &empty, &[&same], checked).unwrap();
    assert_eq!(
        first_quote.models[0].groups[0].from.to_string(),
        "2025-01-01"
    );
}

#[test]
fn only_the_same_full_boundary_can_fill_cache_and_fallback_fills_other_service() {
    let primary = history(
        r#"{"from":"2025-01-01","input":"1","output":"2"},
        {"from":"2026-06-01","service_tier":"priority","input":"9","output":"10"}"#,
    );
    let mismatched = history(
        r#"{"from":"2025-01-01","prompt_max":5,"input":"3","output":"5","cache_read":"1"},
        {"from":"2025-01-01","input":"9","output":"10","cache_read":"3"},
        {"from":"2025-01-01","service_tier":"batch","input":"4","output":"10"}"#,
    );
    let matching = history(
        r#"{"from":"2025-01-01","input":"6","output":"7","cache_read":"0.6"},
        {"from":"2025-01-01","service_tier":"batch","input":"8","output":"10"}"#,
    );
    let merged = merge_price_layers(&[&primary, &mismatched, &matching]).unwrap();
    let find = |service| {
        merged.models[0]
            .groups
            .iter()
            .find(|g| g.service_tier == service)
            .unwrap()
    };
    assert_eq!(find(ServiceTier::Standard).tiers[0].input, Some(1_000_000));
    assert_eq!(
        find(ServiceTier::Standard).tiers[0].cache_read,
        Some(600_000)
    );
    assert_eq!(find(ServiceTier::Priority).tiers[0].input, Some(9_000_000));
    assert_eq!(find(ServiceTier::Batch).tiers[0].input, Some(4_000_000));
}

#[test]
fn metadata_is_not_repriced() {
    let mut model = raw(&spec(serde_json::json!({})), "2").models.remove(0);
    let old = model_digest(&model);
    model.name = "Other label".into();
    model.source_url = "https://example.com/a".into();
    model.checked = date(2026, 12, 28);
    assert_eq!(model_digest(&model), old);
    model.groups[0].tiers[0].input = Some(1);
    assert_ne!(model_digest(&model), old);
}

#[test]
fn failures_and_304_preserve_last_good_conditionals_and_amounts() {
    let source = spec(serde_json::json!({"required_models":["sample"]}));
    let t0 = "2026-12-22T01:00:00Z".parse().unwrap();
    let t1 = "2026-12-22T02:00:00Z".parse().unwrap();
    let validators = SourceValidators {
        etag: Some("initial".into()),
        last_modified: None,
    };
    let body = br#"{"items":[{"model":"sample","input":2,"output":3}]}"#;
    let mut cache = SourceCache::default();
    assert!(cache.not_modified(&source, &validators, t0).is_err());
    assert_eq!(
        cache.observe(&source, body, &validators, t0).unwrap(),
        Observe::Parsed
    );
    let good = cache.clone();
    assert!(
        cache
            .observe(&source, b"{}", &SourceValidators::default(), t1)
            .is_err()
    );
    assert_eq!(cache, good);
    assert_eq!(
        cache
            .not_modified(&source, &SourceValidators::default(), t1)
            .unwrap(),
        Observe::Unchanged
    );
    assert_eq!(cache.sources[&source.key()].validators, validators);
    assert_eq!(cache.sources[&source.key()].checked_at, t1);
    assert_eq!(
        cache.observe(&source, body, &validators, t1).unwrap(),
        Observe::Unchanged
    );
    assert_eq!(read_bounded(Cursor::new(b"abc"), 3).unwrap(), b"abc");
    assert!(read_bounded(Cursor::new(b"abcd"), 3).is_err());
}

#[test]
fn cache_survives_round_trip_and_atomic_overwrite_without_retaining_body() {
    let t0 = "2026-12-22T01:00:00Z".parse().unwrap();
    let t1 = "2026-12-22T02:00:00Z".parse().unwrap();
    let source = spec(serde_json::json!({}));
    let dir = std::env::temp_dir().join(format!("pikatok-price-cache-test-{}", std::process::id()));
    let file = dir.join("pricing-sources.json");
    let mut cache = SourceCache::default();
    assert!(SourceCache::load(&file).unwrap().sources.is_empty());
    let body =
        br#"{"ignored":"remote_body_sentinel","items":[{"model":"sample","input":2,"output":3}]}"#;
    cache
        .observe(&source, body, &Default::default(), t0)
        .unwrap();
    cache.save(&file).unwrap();
    let first = SourceCache::load(&file).unwrap();
    assert_eq!(cache, first);
    cache
        .not_modified(&source, &Default::default(), t1)
        .unwrap();
    cache.save(&file).unwrap();
    assert_ne!(SourceCache::load(&file).unwrap(), first);
    assert!(
        !std::fs::read_to_string(&file)
            .unwrap()
            .contains("remote_body_sentinel")
    );
    std::fs::remove_file(file).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[test]
fn rejects_insecure_ambiguous_and_private_authorities() {
    for url in [
        "http://example.com",
        "https://a.biz@other.org/tab",
        "https://localhost",
        "https://example.com:443",
        "https://127.0.0.1",
        "https://example.com/a?apiKey=secret",
        "https://example.com/a#secret",
        "https://example.com/a?%74oken=one",
    ] {
        assert_eq!(public_https_host(url), None, "{url}");
    }
    assert_eq!(
        public_https_host("https://example.com/path?redirect=1"),
        Some("example.com")
    );
}

#[test]
fn declared_service_tier_missing_or_null_keeps_last_good_cache() {
    let mut source = spec(serde_json::json!({}));
    let now = "2026-12-22T01:00:00Z".parse().unwrap();
    let absent = br#"{"items":[{"model":"sample","input":2,"output":3}]}"#;
    assert_eq!(
        extract(&source, absent, date(2026, 12, 22)).unwrap().models[0].groups[0].service_tier,
        ServiceTier::Standard
    );
    source.fields.service_tier = Some("/metadata/tier".into());
    let mut cache = SourceCache::default();
    cache.observe(&source, br#"{"items":[{"model":"sample","input":2,"output":3,"metadata":{"tier":"priority"}}]}"#, &Default::default(), now).unwrap();
    let before = cache.clone();
    let null = br#"{"items":[{"model":"sample","input":2,"output":3,"metadata":{"tier":null}}]}"#;
    for broken in [&absent[..], &null[..]] {
        assert!(
            cache
                .observe(&source, broken, &Default::default(), now)
                .is_err()
        );
        assert_eq!(cache, before);
    }
}

#[test]
fn projects_large_catalog_rowwise_including_overlapping_object_and_leaf_selectors() {
    use std::fmt::Write as _;
    let source = spec(serde_json::json!({
        "rows":"/catalog/*/prices/*",
        "filters":{"/pricing/layers/0":"^\\{","/pricing/layers/0/flag":"^yes$", "/extra~1x/~0ok":"^true$"},
        "fields":{"model":"@parent","service_tier":"/tier","input":"/pricing/layers/0/p","output":"/pricing/layers/0/q"},
        "required_models":["alpha","beta"]
    }));
    let mut body = String::from(r#"{"catalog":{"alpha":{"prices":["#);
    let pad = "x".repeat(10_500);
    for i in 0..600 {
        if i == 300 {
            body.push_str(r#"]},"beta":{"prices":["#);
        } else if i != 0 {
            body.push(',');
        }
        let tier = if i % 2 == 0 { "standard" } else { "priority" };
        write!(body,r#"{{"unused":"{pad}","extra/x":{{"~ok":true}},"tier":"{tier}","pricing":{{"layers":[{{"flag":"yes","p":2.345678e0,"q":9}}]}}}}"#).unwrap();
    }
    body.push_str("]}}}");
    assert!(body.len() >= 6 * 1024 * 1024);
    let table = extract(&source, body.as_bytes(), date(2026, 12, 22)).unwrap();
    assert_eq!(table.models.len(), 2);
    for m in table.models {
        assert_eq!(m.groups.len(), 2);
        for group in m.groups {
            assert_eq!(group.tiers.len(), 1);
            assert_eq!(group.tiers[0].input, Some(2_345_678));
            assert_eq!(group.tiers[0].output, Some(9_000_000));
        }
    }
}

#[test]
fn row_limit_applies_before_filtering_and_propagates_through_nested_visitors() {
    let source = spec(serde_json::json!({ "filters":{"/ok":"yes"}}));
    let mut data = String::from(r#"{"items":["#);
    data.push_str(&"null,".repeat(65_536));
    data.push_str("null]}");
    let err = extract(&source, data.as_bytes(), date(2026, 12, 22)).unwrap_err();
    assert!(matches!(
        err,
        pricing::sources::SourceError::Structure("行数超过上限")
    ));
}

#[test]
fn new_tier_of_a_known_model_does_not_charge_requests_before_discovery() {
    let checked: model::PriceFrom = "2026-12-22".parse().unwrap();
    let baseline = history(r#"{"from":"2025-01-01","input":"2.1","output":"3.7"}"#);
    let new =
        history(r#"{"from":"2025-01-01","service_tier":"priority","input":"10","output":"20"}"#);
    let stable = reconcile_history(&baseline, &baseline, &[&new, &baseline], checked).unwrap();
    let priority = stable.models[0]
        .groups
        .iter()
        .find(|g| g.service_tier == ServiceTier::Priority)
        .unwrap();
    assert_eq!(priority.from, checked);
    let empty = PriceTable { models: Vec::new() };
    let initially_seen = reconcile_history(&empty, &empty, &[&new], checked).unwrap();
    assert_eq!(
        initially_seen.models[0].groups[0].from.to_string(),
        "2025-01-01"
    );
}

#[test]
fn small_source_cannot_amplify_span_text_or_cell_count_past_the_table_budget() {
    let source = spec(serde_json::json!({
        "format":"table","rows":"",
        "fields":{"model":"@1","input":"=1","output":"=2"}
    }));
    // 一小段文本同时横跨 64 列和 8 行；实际读取的源文件远小于预算。
    let pad = "x".repeat(96 * 1024);
    let text = format!(
        "<table><tr><th colspan='64' rowspan='8'>{pad}</th></tr>{}</table>",
        "<tr></tr>".repeat(7)
    );
    // 空字符串的跨度不产生显著的文本字节，但每个展开格仍占用内存。
    let cells = format!(
        "<table>{}</table>",
        "<tr><td colspan='64'></td></tr>".repeat(2049)
    );
    for body in [text, cells] {
        assert!(body.len() < 128 * 1024);
        assert!(matches!(
            extract(&source, body.as_bytes(), date(2026, 12, 22)),
            Err(pricing::sources::SourceError::Structure(
                "表格展开量超过上限"
            ))
        ));
    }
}
