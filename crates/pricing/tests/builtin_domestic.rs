use std::sync::Arc;

use model::{Currency, ServiceTier};
use pricing::{PriceMatcher, PriceModel, PriceTable, builtin_price_table, parse_price_table};

const ZHIPU: &str = include_str!("../data/zhipu.toml");
const MOONSHOT: &str = include_str!("../data/moonshot.toml");
const MINIMAX: &str = include_str!("../data/minimax.toml");
const QWEN: &str = include_str!("../data/qwen.toml");
const MIMO: &str = include_str!("../data/mimo.toml");

const DOMESTIC: [(&str, &str); 5] = [
    ("zhipu", ZHIPU),
    ("moonshot", MOONSHOT),
    ("minimax", MINIMAX),
    ("qwen", QWEN),
    ("mimo", MIMO),
];

fn model<'a>(table: &'a PriceTable, id: &str) -> &'a PriceModel {
    table
        .models
        .iter()
        .find(|model| model.id == id)
        .unwrap_or_else(|| panic!("应包含 {id}"))
}

#[test]
fn domestic_files_are_cny_with_source_and_checked_date() {
    for (name, text) in DOMESTIC {
        let table =
            parse_price_table(text).unwrap_or_else(|error| panic!("{name} 应加载成功：{error}"));
        for model in &table.models {
            assert_eq!(model.currency, Currency::Cny, "{}", model.id);
            assert!(!model.source_url.is_empty(), "{} 缺少来源链接", model.id);
            assert_eq!(model.checked.to_string(), "2026-12-07", "{}", model.id);
        }
    }
}

#[test]
fn domestic_price_groups_start_no_later_than_2025_01_01() {
    for (name, text) in DOMESTIC {
        let table =
            parse_price_table(text).unwrap_or_else(|error| panic!("{name} 应加载成功：{error}"));
        for model in &table.models {
            for group in &model.groups {
                assert!(
                    group.from.to_string().as_str() <= "2025-01-01",
                    "{} 的生效日晚于 2025-01-01，历史请求会未定价",
                    model.id
                );
            }
        }
    }
}

#[test]
fn zhipu_glm_51_upper_bound_of_32k_half_open_range_is_31999() {
    let table = parse_price_table(ZHIPU).expect("智谱价格表应加载成功");
    let tiers = &model(&table, "glm-5.1").groups[0].tiers;

    assert_eq!(tiers.len(), 2);
    assert_eq!(tiers[0].prompt_max, Some(31999));
    assert_eq!(tiers[1].prompt_max, None);
}

#[test]
fn zhipu_glm_47_splits_output_below_0_2k_in_the_first_32k_tier() {
    let table = parse_price_table(ZHIPU).expect("智谱价格表应加载成功");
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
    let table = parse_price_table(MINIMAX).expect("MiniMax 价格表应加载成功");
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
        builtin_price_table().expect("内置价格表应加载成功"),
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
        builtin_price_table().expect("内置价格表应加载成功"),
    ));

    for (provider, name) in [
        ("qwen", "qwen-plus"),
        ("qwen", "qwen-long"),
        ("qwen", "qwen-mt-plus"),
        ("zhipu", "glm-4.7-flash"),
        ("zhipu", "glm-4.7-flashx"),
        ("zhipu", "glm-4-plus"),
    ] {
        assert!(
            matcher.find(Some(provider), name).is_none(),
            "{name} 不应录入内置价格表"
        );
    }
}
