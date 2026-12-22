use std::sync::Arc;

use pricing::sources::merge_price_layers;
use pricing::{PriceError, PriceMatcher, merge_overrides, parse_overrides, parse_price_table};

fn model(id: &str, rules: &str) -> String {
    format!(
        r#"{{"id": "{id}", "name": "Name of {id}", "match": [{rules}], "provider": "example",
"currency": "USD", "basis": "prompt_total", "source_url": "https://example.com/prices",
"checked": "2026-01-01", "prices": []}}"#
    )
}

fn document(models: &[String]) -> String {
    format!(r#"{{"models": [{}]}}"#, models.join(","))
}

#[test]
fn provider_form_precedes_model_even_when_model_is_exact() {
    let input = document(&[
        model("qualified", r#""Vendor/Family-*""#),
        model("plain", r#""Family-One""#),
    ]);
    let table = parse_price_table(&input).unwrap();
    let matcher = PriceMatcher::new(Arc::new(table));
    let (matched, rule) = matcher.find(Some("vEnDoR"), "fAmIlY-OnE").unwrap();
    assert_eq!(matched.id, "qualified");
    assert_eq!(rule, "Vendor/Family-*");
    let (matched, rule) = matcher.find(Some("other"), "FAMILY-ONE").unwrap();
    assert_eq!((matched.id.as_str(), rule), ("plain", "Family-One"));
}

#[test]
fn display_name_follows_matching_and_falls_back_to_the_log_name() {
    let input = document(&[
        model("qualified", r#""Vendor/Family-*""#),
        model("plain", r#""Family-One""#),
    ]);
    let matcher = PriceMatcher::new(Arc::new(parse_price_table(&input).unwrap()));
    assert_eq!(
        matcher.display_name(Some("vendor"), "family-one"),
        "Name of qualified"
    );
    assert_eq!(matcher.display_name(None, "FAMILY-ONE"), "Name of plain");
    assert_eq!(matcher.display_name(None, "Unknown-Model"), "Unknown-Model");
}

#[test]
fn exact_then_longest_prefix_are_case_insensitive() {
    let input = document(&[
        model("short", r#""Vendor/Family-*""#),
        model("long", r#""Vendor/Family-Pro-*""#),
        model("exact", r#""Vendor/Family-Pro-One""#),
    ]);
    let table = parse_price_table(&input).unwrap();
    let matcher = PriceMatcher::new(Arc::new(table));
    let (matched, rule) = matcher.find(Some("vENDOR"), "fAMILY-pRO-oNE").unwrap();
    assert_eq!(
        (matched.id.as_str(), rule),
        ("exact", "Vendor/Family-Pro-One")
    );
    let (matched, rule) = matcher.find(Some("vENDOR"), "fAMILY-pRO-tWO").unwrap();
    assert_eq!((matched.id.as_str(), rule), ("long", "Vendor/Family-Pro-*"));
    let (matched, rule) = matcher.find(Some("vendor"), "family-other").unwrap();
    assert_eq!((matched.id.as_str(), rule), ("short", "Vendor/Family-*"));
}

#[test]
fn absent_or_empty_provider_uses_the_full_model_name() {
    let input = document(&[model("qualified", r#""/a/b""#), model("plain", r#""a/b""#)]);
    let table = parse_price_table(&input).unwrap();
    let matcher = PriceMatcher::new(Arc::new(table));
    for provider in [None, Some("")] {
        let (matched, rule) = matcher.find(provider, "A/B").unwrap();
        assert_eq!((matched.id.as_str(), rule), ("plain", "a/b"));
    }
    assert!(matcher.find(None, "unknown").is_none());
    assert!(matcher.find(Some("vendor"), "unknown").is_none());
}

#[test]
fn loader_rejects_identical_prefixes_across_models() {
    let input = document(&[
        model("first", r#""Vendor/Family-*""#),
        model("second", r#""vENDOR/fAMILY-*""#),
    ]);
    assert!(matches!(
        parse_price_table(&input),
        Err(PriceError::MatchConflict { .. })
    ));
}

#[test]
fn rebuilding_index_uses_updated_table() {
    let old = parse_price_table(&document(&[model("old", r#""family""#)])).unwrap();
    let new = parse_price_table(&document(&[model("new", r#""family""#)])).unwrap();
    assert_eq!(
        PriceMatcher::new(Arc::new(old))
            .find(None, "family")
            .unwrap()
            .0
            .id,
        "old"
    );
    assert_eq!(
        PriceMatcher::new(Arc::new(new))
            .find(None, "family")
            .unwrap()
            .0
            .id,
        "new"
    );
}

#[test]
fn normalized_queries_share_the_billable_model_and_original_rule() {
    let input = document(&[
        model("published-id", r#""Example-V4.1-Flash-1214""#),
        model("dated", r#""other-model-2026-09-10""#),
    ]);
    let matcher = PriceMatcher::new(Arc::new(parse_price_table(&input).unwrap()));
    for raw in [
        "example-v4.1-flash",
        "proxy/team/EXAMPLE_V4.1 FLASH-free",
        "example-v4-1-flash-20260910-tiered",
        "example-v4-1-flash-tiered-0910",
    ] {
        let (found, rule) = matcher.find(Some("other-provider"), raw).unwrap();
        assert_eq!(
            (found.id.as_str(), rule),
            ("published-id", "Example-V4.1-Flash-1214")
        );
        assert_eq!(matcher.display_name(None, raw), "Name of published-id");
    }
    assert_eq!(matcher.find(None, "other_model").unwrap().0.id, "dated");
}

#[test]
fn fallback_preserves_versions_variants_and_rejects_invalid_dates() {
    let input = document(&[model("published", r#""Example-V4-1-Flash""#)]);
    let matcher = PriceMatcher::new(Arc::new(parse_price_table(&input).unwrap()));
    for raw in [
        "example-v4-flash",
        "example-v4.2-flash",
        "sn-example-v4.1-flash",
        "example-v4.1-flash-eco",
        "example-v4.1-flash-fast",
        "example-v4.1-flash-lite",
        "example-v4.1-flash-mini",
        "example-v4.1-flash-vision",
        "example-v4.1-flash-20250229",
        "example-v4.1-flash-2026-04-31",
        "example-v4.1-flash-0000",
        "example-v4.1-flash-1331",
        "unknown",
        "nested/unknown-free",
    ] {
        assert!(matcher.find(None, raw).is_none(), "{raw}");
    }
    for raw in ["example-v4.1-flash-0229", "example-v4.1-flash-2024-02-29"] {
        assert_eq!(matcher.find(None, raw).unwrap().0.id, "published");
    }
}

#[test]
fn ambiguous_normalized_forms_prefer_undated_then_latest() {
    let query = |models: &[String], name: &str| {
        let matcher = PriceMatcher::new(Arc::new(parse_price_table(&document(models)).unwrap()));
        matcher.find(None, name).unwrap().0.id.clone()
    };
    let mut entries = vec![
        model("nov", r#""example-v5-1128""#),
        model("dec", r#""example-v5-1201""#),
    ];
    assert_eq!(query(&entries, "proxy/example_v5"), "dec");
    entries.extend([
        model("latest", r#""example-v5-2026-01-01""#),
        model("prior", r#""example-v5-20251231""#),
    ]);
    assert_eq!(query(&entries, "proxy/example_v5"), "latest");
    entries.push(model("undated", r#""example-v5""#));
    assert_eq!(query(&entries, "proxy/example_v5"), "undated");
    // 已有的精确规则优先于规范化后的通用条目。
    assert_eq!(query(&entries, "example-v5-20251231"), "prior");
}

#[test]
fn normalized_lookup_never_borrows_a_gateway_price_or_expands_a_wildcard() {
    let input = document(&[
        model("resale", r#""gateway/example-v4.1-flash""#),
        model("official", r#""example-v4-1-flash-1214""#),
        model("gateway-only", r#""gateway/private-v5""#),
        model("prefix", r#""proxy/family-*""#),
        model("wild", r#""only-this-*""#),
        model("fallback", r#""family-4-1""#),
    ]);
    let matcher = PriceMatcher::new(Arc::new(parse_price_table(&input).unwrap()));
    for (provider, raw, expected) in [
        (Some("gateway"), "example-v4.1-flash", "resale"),
        (None, "nested/example_v4.1_flash", "official"),
        (Some("proxy"), "family-4.1", "prefix"),
    ] {
        assert_eq!(matcher.find(provider, raw).unwrap().0.id, expected);
    }
    for raw in [
        "nested/private_v5",
        "private-v5-tiered",
        "other/only_this_model",
    ] {
        assert!(matcher.find(None, raw).is_none(), "{raw}");
    }
}

#[test]
fn user_price_overrides_do_not_introduce_normalized_matches() {
    let baseline =
        parse_price_table(&document(&[model("official", r#""public-v2.1-1214""#)])).unwrap();
    let updates = parse_overrides(&document(&[
        model("official", r#""PUBLIC-v2.1-1214", "private-alias-v2.1""#)
            .replace("Name of official", "Edited price"),
        model("custom", r#""private-v2.1", "private-test-*""#),
    ]))
    .unwrap();
    let untrusted = PriceMatcher::new(Arc::new(updates.clone()));
    assert!(untrusted.find(None, "other/public_v2-1").is_none());
    let effective = merge_overrides(&baseline, &updates).unwrap();
    let matcher = PriceMatcher::new(Arc::new(effective));

    let (edited, rule) = matcher.find(None, "other/public_v2-1").unwrap();
    assert_eq!(edited.name, "Edited price");
    assert_eq!(rule, "PUBLIC-v2.1-1214");
    assert_eq!(matcher.find(None, "private-v2.1").unwrap().0.id, "custom");
    assert_eq!(matcher.find(None, "private-test-a").unwrap().0.id, "custom");
    assert_eq!(
        matcher.find(None, "private-alias-v2.1").unwrap().0.id,
        "official"
    );
    assert!(matcher.find(None, "other/private_v2-1").is_none());
    assert!(matcher.find(None, "other/private_alias_v2-1").is_none());
}

#[test]
fn switching_the_provider_does_not_relabel_a_normalized_price() {
    let entry = model("official", r#""public-v2.1""#);
    let baseline = parse_price_table(&document(std::slice::from_ref(&entry))).unwrap();
    let replacement = parse_overrides(&document(&[
        entry.replace(r#""provider": "example""#, r#""provider": "different""#)
    ]))
    .unwrap();
    let matcher = PriceMatcher::new(Arc::new(merge_overrides(&baseline, &replacement).unwrap()));
    assert!(matcher.find(None, "public-v2.1").is_some());
    assert!(matcher.find(None, "other/public_v2-1").is_none());
}

#[test]
fn layered_prices_do_not_transfer_trust_between_origins() {
    let fixture = |rules: &str, input: &str| {
        document(&[model("family", rules)]).replace(
            r#""prices": []"#,
            &format!(r#""prices": [{{"from":"2025-01-01","input":"{input}","output":"1"}}]"#),
        )
    };
    let official = parse_price_table(&fixture(r#""family-v2.1""#, "1")).unwrap();
    let private = parse_overrides(&fixture(r#""family-v2.1", "private-alias""#, "2")).unwrap();
    let private_first = merge_price_layers(&[&private, &official]).unwrap();
    let official_first = merge_price_layers(&[&official, &private]).unwrap();
    let private_first = PriceMatcher::new(Arc::new(private_first));
    let official_first = PriceMatcher::new(Arc::new(official_first));
    assert!(private_first.find(None, "family-v2.1").is_some());
    assert!(private_first.find(None, "other/family_v2-1").is_none());
    assert!(official_first.find(None, "other/family_v2-1").is_some());
    assert!(official_first.find(None, "private-alias").is_some());
    assert!(official_first.find(None, "other/private_alias").is_none());
}
