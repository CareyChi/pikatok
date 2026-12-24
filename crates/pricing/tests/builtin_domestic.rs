mod common;

use std::{path::Path, sync::Arc};

use common::vendor_table;
use model::{Currency, ServiceTier};
use pricing::{PriceMatcher, PriceModel, PriceTable, builtin_price_table};

const PRICES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/data/prices.json");

const DOMESTIC: [&str; 5] = ["zhipu", "moonshot", "minimax", "qwen", "mimo"];

fn model<'a>(table: &'a PriceTable, id: &str) -> &'a PriceModel {
    table
        .models
        .iter()
        .find(|model| model.id == id)
        .unwrap_or_else(|| panic!("应包含 {id}"))
}

#[test]
fn domestic_snapshots_are_usd_with_source_and_checked_date() {
    for provider in DOMESTIC {
        let table = vendor_table(provider);
        for model in &table.models {
            assert_eq!(model.currency, Currency::Usd, "{}", model.id);
            assert!(!model.source_url.is_empty(), "{} 缺少来源链接", model.id);
            assert!(
                model.checked >= jiff::civil::date(2026, 12, 22),
                "{}",
                model.id
            );
        }
    }
}

#[test]
fn domestic_history_still_has_an_initial_group_per_tier() {
    for provider in DOMESTIC {
        let table = vendor_table(provider);
        for model in &table.models {
            for service_tier in model.groups.iter().map(|group| group.service_tier) {
                assert!(
                    model.groups.iter().any(|group| {
                        group.service_tier == service_tier
                            && group.from.to_string().as_str() <= "2025-01-01"
                    }),
                    "{} 的生效日晚于 2025-01-01，历史请求会未定价",
                    model.id
                );
            }
        }
    }
}

#[test]
fn zhipu_glm_51_upper_bound_of_32k_half_open_range_is_31999() {
    let table = vendor_table("zhipu");
    let groups = &model(&table, "glm-5.1").groups;
    let tiers = &groups[0].tiers;

    assert_eq!(tiers.len(), 2);
    assert_eq!(tiers[0].prompt_max, Some(31999));
    assert_eq!(tiers[1].prompt_max, None);
    assert_eq!(groups[1].from.to_string(), "2026-12-21");
    assert_eq!(groups[1].tiers.len(), 1);
    assert_eq!(groups[1].tiers[0].prompt_max, None);
}

#[test]
fn zhipu_glm_47_splits_output_below_0_2k_in_the_first_32k_tier() {
    let table = vendor_table("zhipu");
    let tiers = &model(&table, "glm-4.7").groups[0].tiers;

    assert_eq!(tiers.len(), 3);
    assert_eq!(tiers[0].prompt_max, Some(31999));
    assert_eq!(tiers[0].output_max, Some(199));
    assert_eq!(tiers[1].prompt_max, Some(31999));
    assert_eq!(tiers[1].output_max, None);
    assert_eq!(tiers[2].prompt_max, Some(199999));
}

#[test]
fn minimax_m3_priority_tier_is_one_and_a_half_times_standard() {
    let table = vendor_table("minimax");
    let model = model(&table, "MiniMax-M3");
    let standard = model
        .groups
        .iter()
        .find(|group| group.service_tier == ServiceTier::Standard)
        .expect("应包含 standard 价格组");
    let priority = model
        .groups
        .iter()
        .find(|group| group.service_tier == ServiceTier::Priority)
        .expect("应包含 priority 价格组");

    assert_eq!(standard.tiers.len(), priority.tiers.len());
    for (base, fast) in standard.tiers.iter().zip(&priority.tiers) {
        assert_eq!(base.prompt_max, fast.prompt_max);
        for (base_price, fast_price) in [
            (base.input, fast.input),
            (base.output, fast.output),
            (base.cache_read, fast.cache_read),
        ] {
            let base_price = base_price.expect("标准层级应有单价");
            let fast_price = fast_price.expect("优先层级应有单价");
            assert_eq!(fast_price * 2, base_price * 3);
        }
    }
}

#[test]
fn minimax_matches_official_name_and_provider_prefixed_names() {
    let matcher = PriceMatcher::new(Arc::new(
        builtin_price_table(Path::new(PRICES)).expect("内置价格表应加载成功"),
    ));

    for (provider, name) in [
        (Some("minimax"), "MiniMax-M3.1-Flash"),
        (None, "minimax/MiniMax-M3.1-Flash"),
        (None, "MiniMax-M3.1-Flash"),
    ] {
        let (found, _) = matcher
            .find(provider, name)
            .unwrap_or_else(|| panic!("{provider:?} {name} 应匹配"));
        assert_eq!(found.id, "MiniMax-M3.1-Flash");
    }
}

#[test]
fn excluded_models_do_not_match_any_builtin_rule() {
    let matcher = PriceMatcher::new(Arc::new(
        builtin_price_table(Path::new(PRICES)).expect("内置价格表应加载成功"),
    ));

    for tier in ["flash", "flashx"] {
        let name = format!("glm-4.7-{tier}");
        let hit = matcher.resolve("", &name, jiff::Timestamp::MIN).unwrap();
        assert!(hit.is_estimated());
        assert_eq!(hit.model.id, format!("glm-5.3-{tier}"));
    }
    for (provider, name) in [
        ("qwen", "qwen-long"),
        ("qwen", "qwen-mt-plus"),
        ("zhipu", "glm-4-plus"),
    ] {
        assert!(
            matcher.find(Some(provider), name).is_none(),
            "{name} 不应录入内置价格表"
        );
    }
}

#[test]
fn qwen_plus_uses_newest_dated_snapshot_only_via_normalized_fallback() {
    let table = builtin_price_table(Path::new(PRICES)).expect("内置价格表应加载成功");
    let mut explicit = table.clone();
    for model in &mut explicit.models {
        model.normalized_matches.clear();
    }
    assert!(
        PriceMatcher::new(Arc::new(explicit))
            .find(Some("qwen"), "qwen-plus")
            .is_none(),
        "浮动名称没有明确录入的单独报价"
    );

    let matcher = PriceMatcher::new(Arc::new(table));
    let (snapshot, rule) = matcher.find(Some("qwen"), "qwen-plus").unwrap();
    assert_eq!(snapshot.id, "qwen-plus-2025-01-25");
    assert_eq!(rule, "qwen-plus-2025-01-25");
    assert_eq!(
        matcher
            .find(Some("qwen"), "qwen-plus-2025-01-12")
            .unwrap()
            .0
            .id,
        "qwen-plus-2025-01-12"
    );
}
