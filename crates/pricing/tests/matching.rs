use std::sync::Arc;

use pricing::{PriceError, PriceMatcher, parse_price_table};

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
