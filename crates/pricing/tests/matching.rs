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
fn provider_does_not_override_exact_model() {
    let input = document(&[
        model("qualified", r#""Vendor/Family-*""#),
        model("plain", r#""Family-One""#),
    ]);
    let table = parse_price_table(&input).unwrap();
    let matcher = PriceMatcher::new(Arc::new(table));
    let (matched, rule) = matcher.find(Some("vEnDoR"), "fAmIlY-OnE").unwrap();
    assert_eq!(matched.id, "plain");
    assert_eq!(rule, "Family-One");
    let (matched, rule) = matcher.find(Some("other"), "FAMILY-ONE").unwrap();
    assert_eq!((matched.id.as_str(), rule), ("plain", "Family-One"));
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
    let (matched, rule) = matcher
        .find(Some("vENDOR"), "vendor/fAMILY-pRO-tWO")
        .unwrap();
    assert_eq!((matched.id.as_str(), rule), ("long", "Vendor/Family-Pro-*"));
    let (matched, rule) = matcher.find(Some("vendor"), "vendor/family-other").unwrap();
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
    }
    assert_eq!(matcher.find(None, "other_model").unwrap().0.id, "dated");
}

#[test]
fn fallback_preserves_versions_variants_and_estimates_invalid_dates() {
    let input = document(&[
        model("published", r#""Example-V4-1-Flash""#),
        model("v25", r#""example-v2-5-flash""#),
    ]);
    let matcher = PriceMatcher::new(Arc::new(parse_price_table(&input).unwrap()));
    for raw in [
        "example-v4-flash",
        "example-v4.2-flash",
        "example-v4.1-flash-eco",
        "sn-example-v4.1-flash",
        "sub2-example-5-flash",
        "example-v4.1-flash-20250229",
        "example-v4.1-flash-2026-04-31",
        "example-v4.1-flash-0000",
        "example-v4.1-flash-1331",
    ] {
        assert!(
            matcher
                .resolve("", raw, jiff::Timestamp::MIN)
                .unwrap()
                .is_estimated()
        );
    }
    for raw in [
        "unknown-flash",
        "sn-example-v4.1-pro",
        "example-v4.1-flash-fast",
        "example-v4.1-flash-lite",
        "example-v4.1-flash-mini",
        "example-v4.1-flash-vision",
        "unknown",
        "nested/unknown-free",
    ] {
        assert!(matcher.find(None, raw).is_none(), "{raw}");
    }
    for raw in ["example-v4.1-flash-0229", "example-v4.1-flash-2024-02-29"] {
        assert_eq!(matcher.find(None, raw).unwrap().0.id, "published");
    }
    assert_eq!(matcher.find(None, "2.5-flash-example").unwrap().0.id, "v25");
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
fn normalized_lookup_shares_gateway_prices_without_expanding_wildcards() {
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
        (None, "nested/example_v4.1_flash", "resale"),
        (Some("proxy"), "family-4.1", "fallback"),
    ] {
        assert_eq!(matcher.find(provider, raw).unwrap().0.id, expected);
    }
    for raw in ["nested/private_v5", "private-v5-tiered"] {
        assert_eq!(matcher.find(None, raw).unwrap().0.id, "gateway-only");
    }
    assert!(matcher.find(None, "other/only_this_model").is_none());
}

#[test]
fn qualified_floating_alias_keeps_the_bare_price_when_catalog_forms_collide() {
    use pricing::{MatchKind, ModelMap};

    let priced = |id, rules| {
        parse_price_table(&document(&[model(id, rules).replace(
            r#""prices": []"#,
            r#""prices": [{"from":"2025-01-01","input":"1","output":"2"}]"#,
        )]))
        .unwrap()
    };
    let official = priced("prism-v4.1-flash-1214", r#""prism-v4.1-flash""#);
    // 合并时目录层的 id 去掉命名空间，成为和原厂浮动别名同名的隐式 id。
    let catalog = priced("catalog/prism-v4.1-flash", r#""catalog/prism-v4.1-flash""#);
    let table = merge_price_layers(&[&official, &catalog]).unwrap();
    let mut matcher = PriceMatcher::new(Arc::new(table));
    matcher
        .add_maps(
            "mapped",
            &[ModelMap {
                name: Some("gateway/prism-v4.1-flash".into()),
                pattern: None,
                model: "catalog/prism-v4.1-flash".into(),
                from: None,
            }],
        )
        .unwrap();
    let resolve = |plugin, name| matcher.resolve(plugin, name, jiff::Timestamp::MIN);
    let bare = resolve("", "prism-v4.1-flash").unwrap();
    assert_eq!(bare.model.id, "prism-v4.1-flash-1214");
    for raw in ["gateway/prism-v4.1-flash", "other/gateway/PRISM-V4.1-FLASH"] {
        let hit = resolve("", raw).unwrap();
        assert_eq!(hit.model.id, bare.model.id);
        assert_eq!(hit.kind, MatchKind::Normalized);
        assert!(!hit.is_estimated());
    }
    // 完整的命名空间规则、显式插件映射仍优先。近似拼写有歧义或跨档时不猜。
    let qualified = resolve("", "catalog/prism-v4.1-flash").unwrap();
    assert_eq!(qualified.kind, MatchKind::Exact);
    assert_eq!(qualified.model.id, "prism-v4.1-flash");
    let mapped = resolve("mapped", "gateway/prism-v4.1-flash").unwrap();
    assert_eq!(mapped.kind, MatchKind::Mapped);
    assert_eq!(mapped.model.id, qualified.model.id);
    assert!(resolve("", "gateway/prism-v4_1-flash").is_none());
    assert!(resolve("", "gateway/prism-v4.1-pro").is_none());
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
    assert!(matcher.find(None, "other/private-alias-v2.1").is_none());
    assert!(matcher.find(None, "other/private-test-a").is_none());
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
    assert!(matcher.find(None, "other/public_v2-1").is_some());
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

#[test]
fn linked_id_covers_aliases_and_preserves_estimation() {
    use pricing::{MatchKind, ModelLink, OverrideData};
    let priced = |id, rules, rate| {
        model(id, rules).replace(
            r#""prices": []"#,
            &format!(r#""prices":[{{"from":"2025-01-01","input":"{rate}","output":"1"}}]"#),
        )
    };
    let table = Arc::new(
        parse_price_table(&document(&[
            priced("family-4-mini", r#""alias-4-mini""#, 1),
            priced("target", r#""target""#, 2),
            priced("other", r#""other""#, 3),
        ]))
        .unwrap(),
    );
    let mut data = OverrideData::parse(r#"{"models":[]}"#).unwrap();
    let link = |model: &str, target: &str| ModelLink {
        model: model.into(),
        target: target.into(),
    };
    data.set_link(link("family-4-mini", "target")).unwrap();
    let initial = data.clone();
    assert!(data.set_link(link("TARGET", "other")).is_err());
    assert_eq!(data, initial);
    assert_eq!(
        OverrideData::parse(&data.serialize().unwrap()).unwrap(),
        data
    );
    let build = |d: &OverrideData| PriceMatcher::new(table.clone()).with_links(d).unwrap();
    let mut matcher = build(&data);
    matcher
        .add_maps(
            "example",
            &[pricing::ModelMap {
                name: Some("internal".into()),
                pattern: None,
                model: "family-4.1-mini".into(),
                from: Some("2026-01-01".into()),
            }],
        )
        .unwrap();
    let at = "2026-01-01T00:00:00Z".parse().unwrap();
    assert!(
        matcher
            .resolve("example", "internal", jiff::Timestamp::MIN)
            .is_none()
    );
    assert!(matcher.resolve("another", "internal", at).is_none());
    let mapped = matcher.resolve("example", "internal", at).unwrap();
    assert_eq!(mapped.model.id, "target");
    assert_eq!(mapped.kind, MatchKind::Linked);
    assert!(mapped.is_estimated());
    let names = [
        "alias-4-mini",
        "ALIAS-4-MINI",
        "Family_4_mini",
        "family-4-mini-high",
        "family-mini-4",
        "family-4.1-mini",
    ];
    for name in names {
        let hit = matcher.resolve("", name, jiff::Timestamp::MIN).unwrap();
        assert_eq!(hit.model.id, "target", "{name}");
        assert_eq!(hit.model.groups[0].tiers[0].input, Some(2_000_000));
        assert_eq!(hit.kind, MatchKind::Linked);
        assert_eq!(hit.is_estimated(), name == "family-4.1-mini");
    }
    let mut changed = (*table).clone();
    changed
        .models
        .iter_mut()
        .find(|m| m.id == "target")
        .unwrap()
        .groups[0]
        .tiers[0]
        .input = Some(4_000_000);
    let updated = PriceMatcher::new(Arc::new(changed))
        .with_links(&data)
        .unwrap();
    assert_eq!(
        updated.find(None, "ALIAS-4-MINI").unwrap().0.groups[0].tiers[0].input,
        Some(4_000_000)
    );
    data.set_link(link("alias-4-mini", "other")).unwrap();
    assert_eq!(
        build(&data).find(None, "ALIAS-4-MINI").unwrap().0.id,
        "other"
    );
    data.unlink("alias-4-mini");
    data.unlink("FAMILY-4-MINI");
    let restored = build(&data);
    for name in names {
        let original = restored.find(None, name).unwrap().0;
        assert_eq!(original.id, "family-4-mini");
        assert_eq!(original.groups[0].tiers[0].input, Some(1_000_000));
    }
}

#[test]
fn parsed_names_keep_tiers_and_prefer_exact_updates() {
    use pricing::MatchKind;
    let mut models = Vec::new();
    for id in [
        "claude-sonnet-4-5",
        "hy4-flash",
        "hy4",
        "deepseek-v4.1-flash",
        "qwen-max",
        "qwen5",
        "gpt-x",
        "example-2",
    ] {
        models.push(model(id, &format!("\"{id}\"")));
    }
    let build =
        |rows: &[String]| PriceMatcher::new(Arc::new(parse_price_table(&document(rows)).unwrap()));
    let matcher = build(&models);
    let at = jiff::Timestamp::MIN;
    for name in [
        "Claude Sonnet 4.5",
        "anthropic/claude-sonnet-4.5",
        "claude-4.5-sonnet",
        "claudesonnet4.5",
        "sonnet-4.5",
        "claude-sonnet-45",
        "claude-sonnet-4-5-thinking",
    ] {
        let hit = matcher.resolve("", name, at).unwrap();
        assert_eq!(hit.model.id, "claude-sonnet-4-5", "{name}");
        assert!(!hit.is_estimated());
    }
    for (name, id) in [
        ("hy4.1-flash", "hy4-flash"),
        ("ds-v4.1-flash-eco", "deepseek-v4.1-flash"),
    ] {
        let hit = matcher.resolve("", name, at).unwrap();
        assert_eq!(hit.model.id, id);
        assert!(hit.is_estimated());
    }
    for (name, id) in [
        ("qwen-max-high", "qwen-max"),
        ("example-2-max", "example-2"),
    ] {
        let hit = matcher.resolve("", name, at).unwrap();
        assert_eq!(hit.model.id, id);
        assert!(!hit.is_estimated());
    }
    for name in [
        "gpt-x-mini",
        "hy4-flashother",
        "my-local-llama",
        "123",
        "free-preview",
        "hy4!flash",
    ] {
        assert!(matcher.resolve("", name, at).is_none(), "{name}");
    }
    assert!(matcher.resolve("", &"hy4".repeat(100), at).is_none());
    assert!(matcher.resolve("", "qwen5-max", at).is_none());
    models.push(model("hy4.1-flash", r#""hy4.1-flash""#));
    assert_eq!(
        build(&models).resolve("", "hy4.1-flash", at).unwrap().kind,
        MatchKind::Exact
    );
}

#[test]
fn mapped_aliases_follow_the_entry_at_the_request_time() {
    let table = parse_price_table(&document(&[
        model("first", r#""alias""#),
        model("second", r#""second""#),
    ]))
    .unwrap();
    let mut matcher = PriceMatcher::new(Arc::new(table));
    let mut rules = vec![pricing::ModelMap {
        name: None,
        pattern: Some("^local:(.+)$".into()),
        model: "$1".into(),
        from: None,
    }];
    rules.push(pricing::ModelMap {
        model: "second".into(),
        from: Some("2026-01-01".into()),
        ..rules[0].clone()
    });
    matcher.add_maps("example", &rules).unwrap();
    for (at, id) in [
        ("2025-12-31T23:59:59Z", "first"),
        ("2026-01-01T00:00:00Z", "second"),
    ] {
        let hit = matcher
            .resolve("example", "local:alias", at.parse().unwrap())
            .unwrap();
        assert_eq!(hit.model.id, id);
        assert_eq!(hit.kind, pricing::MatchKind::Mapped);
    }
}

#[test]
fn builtin_variants_never_switch_to_another_entry() {
    let table = Arc::new(parse_price_table(include_str!("../data/prices.json")).unwrap());
    let matcher = PriceMatcher::new(table.clone());
    let words: serde_json::Value =
        serde_json::from_str(include_str!("../data/model-names.json")).unwrap();
    let at = jiff::Timestamp::MIN;
    for name in [
        "gemini-x-flash-image",
        "qwen3.5-35b",
        "gpt-x-realtime",
        "my-local-llama",
        "custom",
        "4.5",
        "high",
        "latest",
    ] {
        assert!(matcher.resolve("", name, at).is_none(), "{name}");
    }
    let family = regex::Regex::new(r"(?i)^[a-z]+").unwrap();
    let max_families: std::collections::HashSet<_> = table
        .models
        .iter()
        .filter(|m| {
            m.id.split(['-', '.', '_', ' '])
                .any(|word| word.eq_ignore_ascii_case("max"))
        })
        .map(|m| family.find(&m.id).unwrap().as_str().to_ascii_lowercase())
        .collect();
    for model in &table.models {
        for suffix in ["low", "medium", "high", "xhigh"] {
            let name = format!("{}-{suffix}", model.id);
            let hit = matcher
                .resolve("", &name, at)
                .unwrap_or_else(|| panic!("{name}"));
            assert_eq!(hit.model.id, model.id, "{name}");
            assert!(!hit.is_estimated(), "{name}");
        }
        let max = format!("{}-max", model.id);
        let result = matcher.resolve("", &max, at);
        if let Some(full) = table.models.iter().find(|m| m.id == max) {
            assert_eq!(result.unwrap().model.id, full.id);
            assert!(!result.unwrap().is_estimated());
        } else if max_families.contains(
            &family
                .find(&model.id)
                .unwrap()
                .as_str()
                .to_ascii_lowercase(),
        ) {
            assert!(result.is_none(), "{max}");
        } else {
            let hit = result.unwrap_or_else(|| panic!("{max}"));
            assert_eq!(hit.model.id, model.id, "{max}");
            assert!(!hit.is_estimated(), "{max}");
        }
        for tier in words["tiers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap())
            .filter(|tier| *tier != "max")
            .chain(["35b", "397b", "a3b", "8x7b"])
        {
            let name = format!("{}-{tier}", model.id);
            if let Some(hit) = matcher.resolve("", &name, at) {
                assert_ne!(hit.model.id, model.id, "{name}");
            }
        }
        for name in std::iter::once(&model.id).chain(&model.matches) {
            assert_eq!(matcher.find(None, name).unwrap().0.id, model.id, "{name}");
            let tail = name.rsplit('/').next().unwrap();
            let mut parts: Vec<String> = Vec::new();
            for part in tail.split('-') {
                if part.bytes().all(|b| b.is_ascii_digit())
                    && let Some(prev) = parts.last_mut()
                    && prev.ends_with(|c: char| c.is_ascii_digit())
                {
                    prev.push('-');
                    prev.push_str(part);
                } else {
                    parts.push(part.to_owned());
                }
            }
            parts.reverse();
            for variant in [
                tail.replace(['-', '.', '_', ' '], ""),
                parts.join("-"),
                tail.replace('.', "-"),
                tail.replace('-', "."),
                name.to_uppercase(),
            ] {
                if let Some((hit, _)) = matcher.find(None, &variant) {
                    assert_eq!(hit.id, model.id, "{name} -> {variant}");
                }
            }
        }
    }
}

#[test]
fn missing_link_and_repeated_changes_do_not_mutate_an_existing_snapshot() {
    use pricing::{ModelLink, OverrideData};
    let input = document(&[
        model("source", r#""alias""#),
        model("target", r#""target""#),
    ]);
    let mut table = parse_price_table(&input).unwrap();
    let mut data =
        OverrideData::parse(r#"{"models":[],"links":[{"model":"source","target":"missing"}]}"#)
            .unwrap();
    let old = PriceMatcher::new(Arc::new(table.clone()))
        .with_links(&data)
        .unwrap();
    assert!(old.missing_target("SOURCE"));
    for _ in 0..2 {
        data.set_link(ModelLink {
            model: "source".into(),
            target: "target".into(),
        })
        .unwrap();
    }
    assert_eq!(data.links.len(), 1);
    let new = PriceMatcher::new(Arc::new(table.clone()))
        .with_links(&data)
        .unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| assert_eq!(old.find(None, "alias").unwrap().0.id, "source"));
        scope.spawn(|| assert_eq!(new.find(None, "alias").unwrap().0.id, "target"));
    });
    data.set_price(table.models.remove(0));
    assert!(data.links.is_empty());
}

#[test]
fn failed_map_replacement_preserves_scoped_concurrent_reads() {
    let input = document(&[model("example-1", r#""example-1""#)]);
    let mut matcher = PriceMatcher::new(Arc::new(parse_price_table(&input).unwrap()));
    let map = pricing::ModelMap {
        name: Some("internal".into()),
        pattern: None,
        model: "example-1".into(),
        from: None,
    };
    matcher.add_maps("a", std::slice::from_ref(&map)).unwrap();
    assert!(matcher.add_maps("a", &[map.clone(), map]).is_err());
    std::thread::scope(|scope| {
        for plugin in ["a", "b"] {
            let matcher = &matcher;
            scope.spawn(move || {
                for _ in 0..2 {
                    let hit = matcher.resolve(plugin, "internal", jiff::Timestamp::MIN);
                    assert_eq!(
                        hit.map(|m| m.model.id.as_str()),
                        (plugin == "a").then_some("example-1")
                    );
                }
            });
        }
    });
}

#[test]
fn swapped_versions_never_count_as_exact() {
    let table = Arc::new(parse_price_table(include_str!("../data/prices.json")).unwrap());
    let matcher = PriceMatcher::new(table.clone());
    let at = jiff::Timestamp::MIN;
    let version = regex::Regex::new(r"([0-9]+)[.-]([0-9]+)(?:-|$)").unwrap();
    for model in &table.models {
        let Some(c) = version.captures(&model.id) else {
            continue;
        };
        if c[1] == c[2] || c[1].len() >= 4 || c[2].len() >= 4 {
            continue;
        }
        let range = c.get(1).unwrap().start()..c.get(2).unwrap().end();
        for separator in ["-", ".", ""] {
            let mut swapped = model.id.clone();
            swapped.replace_range(range.clone(), &format!("{}{separator}{}", &c[2], &c[1]));
            if let Some(hit) = matcher.resolve("", &swapped, at) {
                assert!(hit.model.id != model.id || hit.is_estimated(), "{swapped}");
            }
        }
    }
    let hit = matcher.resolve("", "claude-sonnet-5-4", at).unwrap();
    assert_eq!(hit.model.id, "claude-sonnet-5");
    assert!(hit.is_estimated());
    let hit = matcher.resolve("", "claude-sonnet-54", at);
    assert!(hit.is_none_or(|m| m.is_estimated()));
}

#[test]
fn written_version_boundaries_are_not_repartitioned() {
    let first = model("family-1-11", r#""family-1-11""#);
    let second = model("family-11-1", r#""family-11-1""#);
    let at = jiff::Timestamp::MIN;
    let build =
        |rows: &[String]| PriceMatcher::new(Arc::new(parse_price_table(&document(rows)).unwrap()));
    let matcher = build(std::slice::from_ref(&first));
    for name in ["family-11-1", "family11.1"] {
        assert!(
            matcher
                .resolve("", name, at)
                .is_none_or(|hit| hit.is_estimated()),
            "{name}"
        );
    }
    let matcher = build(&[first, second]);
    assert!(matcher.resolve("", "family-111", at).is_none());
}

#[test]
fn exact_only_tier_prevents_stripping_without_creating_new_matches() {
    let table = parse_overrides(&document(&[
        model("family-4-max", r#""private-4-max""#),
        model("family-5", r#""family-5""#),
        model("other-5", r#""other-5""#),
    ]))
    .unwrap();
    let matcher = PriceMatcher::new(Arc::new(table));
    let at = jiff::Timestamp::MIN;
    assert!(matcher.resolve("", "family-5-max", at).is_none());
    assert!(matcher.resolve("", "platform/private4max", at).is_none());
    assert_eq!(
        matcher.resolve("", "family-4-max", at).unwrap().model.id,
        "family-4-max"
    );
    let hit = matcher.resolve("", "other-5-max", at).unwrap();
    assert_eq!(hit.model.id, "other-5");
    assert!(!hit.is_estimated());
}

#[test]
fn discrete_evidence_matching_handles_noise_order_dates_and_guards() {
    let models: Vec<String> = [
        "alpha-v4.1-flash-1214",
        "alpha-v4.1-flash-1017",
        "alpha-v4-pro",
        "beta-k3.1-pro",
        "gamma-5.5",
        "delta-sonnet-4-5",
        "epsilon-4.6",
        "o3",
        "zeta-3.8-max",
    ]
    .into_iter()
    .map(|id| model(id, &format!("\"{id}\"")))
    .collect();
    let matcher = PriceMatcher::new(Arc::new(parse_price_table(&document(&models)).unwrap()));
    let at = jiff::Timestamp::MIN;

    for (raw, expected_id, expected_estimated) in [
        ("nq-alpha-flash-41-p", "alpha-v4.1-flash-1214", true),
        ("nq3-alpha-flash-41-p", "alpha-v4.1-flash-1214", true),
        ("p-41-flash-alpha-nq3", "alpha-v4.1-flash-1214", true),
        ("myalphaflash41", "alpha-v4.1-flash-1214", true),
        ("alpha_flash_nq3_v41", "alpha-v4.1-flash-1214", true),
        ("v2-zeta3.8-max", "zeta-3.8-max", true),
        ("xx-gamma55-high-p", "gamma-5.5", true),
        ("nq-sonnet-4.5", "delta-sonnet-4-5", true),
        ("sonnet-4.5", "delta-sonnet-4-5", false),
        ("4.5-sonnet-delta", "delta-sonnet-4-5", false),
        ("beta-delta-sonnet-4-5", "delta-sonnet-4-5", true),
        ("sn-alpha-v4-1-flash-1017-p", "alpha-v4.1-flash-1017", true),
        ("nq-o3-p", "o3", true),
        ("nq-20481-alpha-flash-41", "alpha-v4.1-flash-1214", true),
        ("alpha-v4.1-flash-128000", "alpha-v4.1-flash-1214", true),
    ] {
        let hit = matcher
            .resolve("", raw, at)
            .unwrap_or_else(|| panic!("expected hit for {raw}"));
        assert_eq!(hit.model.id, expected_id, "{raw}");
        assert_eq!(hit.is_estimated(), expected_estimated, "{raw}");
    }

    for raw in [
        "nq-alpha-ultra-41",
        "beta-k3.1-flashx",
        "flash2-beta-k3-1-pro",
        "team-pro",
        "gw-41",
        "auto",
        "my-custom-model-2",
        "o",
        "epsilon-4.6v",
        "nq-epsilon-4.6v-p",
        "alpha-max",
        "nq-deltasonnet4520251399",
        "delta-sonnet-128000",
    ] {
        assert!(matcher.resolve("", raw, at).is_none(), "{raw}");
    }
}

#[test]
fn builtin_noisy_names_keep_same_price_and_high_hit_rate() {
    let table = Arc::new(parse_price_table(include_str!("../data/prices.json")).unwrap());
    let matcher = PriceMatcher::new(table.clone());
    let at = jiff::Timestamp::MIN;

    let mut total = 0usize;
    let mut hits = 0usize;
    let mut wrong = Vec::new();
    let mut misses = Vec::new();

    for model in &table.models {
        for raw in std::iter::once(&model.id).chain(&model.matches) {
            if raw.ends_with('*') {
                continue;
            }
            let n = raw.rsplit('/').next().unwrap().to_ascii_lowercase();
            if n.is_empty()
                || !n.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                })
            {
                continue;
            }
            let bytes = n.as_bytes();
            let mut compact_dot = String::with_capacity(n.len());
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'.'
                    && i > 0
                    && i + 1 < bytes.len()
                    && bytes[i - 1].is_ascii_digit()
                    && bytes[i + 1].is_ascii_digit()
                {
                    continue;
                }
                compact_dot.push(b as char);
            }
            let variants = [
                format!("nq-{n}-p"),
                format!("nq3-{n}"),
                format!("{n}-gw7"),
                format!("nq_{}", n.replace('-', "_")),
                format!("nq-{}-gw", n.replace('.', "-")),
                format!("nq3-{compact_dot}-p"),
                format!("hub-gw3-{n}"),
                format!("nq-{n}-128000"),
            ];
            for variant in variants {
                total += 1;
                match matcher.resolve("", &variant, at) {
                    Some(hit) => {
                        hits += 1;
                        if hit.model.groups != model.groups {
                            wrong.push(format!(
                                "{variant}: expected {} got {}",
                                model.id, hit.model.id
                            ));
                        }
                    }
                    None => misses.push(format!("{variant} (from {})", model.id)),
                }
            }
        }
    }

    assert!(
        wrong.is_empty(),
        "price mismatches ({}): {:?}",
        wrong.len(),
        &wrong[..wrong.len().min(10)]
    );
    assert!(
        hits * 100 >= total * 95,
        "hit rate below 95%: {hits}/{total}; first misses: {:?}",
        &misses[..misses.len().min(10)]
    );

    for raw in ["claude-plus", "claude-max", "deepseek-plus"] {
        assert!(matcher.resolve("", raw, at).is_none(), "{raw}");
    }
}
