mod common;

use std::sync::Arc;

use common::vendor_table;
use model::{Granularity, ServiceTier, TokenCounts, UsageRecord};
use pricing::{PriceMatcher, calculate};

fn openai_table() -> pricing::PriceTable {
    vendor_table("openai")
}

/// 原文未列出、未对照的条目保持 2026-12-07，其余已对照条目为 2026-12-19。
fn expected_checked(id: &str) -> &'static str {
    match id {
        "gpt-5" | "gpt-5-mini" | "gpt-5-nano" | "gpt-5-pro" | "o3" | "o3-pro" => "2026-12-07",
        _ => "2026-12-19",
    }
}

fn usage(ts: &str, service_tier: ServiceTier, input: u64, output: u64) -> UsageRecord {
    UsageRecord {
        plugin_id: "example".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: ts.parse().unwrap(),
        model: "gpt-6.3-astra".into(),
        provider: None,
        service_tier,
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

#[test]
fn every_model_has_a_source_and_checked_date() {
    let table = openai_table();

    assert_eq!(table.models.len(), 32);
    for model in &table.models {
        assert!(!model.source_url.is_empty(), "{} 缺少来源链接", model.id);
        assert_eq!(
            model.checked.to_string(),
            expected_checked(&model.id),
            "{}",
            model.id
        );
        assert!(
            model
                .groups
                .iter()
                .any(|group| group.service_tier == ServiceTier::Standard),
            "{} 缺少 standard 价格组",
            model.id
        );
    }
}

#[test]
fn standard_long_context_models_use_the_documented_threshold() {
    let table = openai_table();

    for id in [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6-astra",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6-luna",
        "gpt-6-sol",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
        "gpt-5.5",
        "gpt-5.5-pro",
        "gpt-5.4",
        "gpt-5.4-pro",
    ] {
        let model = table
            .models
            .iter()
            .find(|model| model.id == id)
            .unwrap_or_else(|| panic!("应包含 {id}"));
        let standard = model
            .groups
            .iter()
            .find(|group| group.service_tier == ServiceTier::Standard)
            .expect("应包含 standard 价格组");

        assert_eq!(standard.tiers.len(), 2, "{id} 应有短档和长档");
        assert_eq!(standard.tiers[0].prompt_max, Some(272_000), "{id}");
        assert_eq!(standard.tiers[1].prompt_max, None, "{id}");
    }
}

#[test]
fn priority_long_context_models_use_the_documented_threshold() {
    let table = openai_table();

    for id in [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6-astra",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6-luna",
        "gpt-6-sol",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
    ] {
        let model = table
            .models
            .iter()
            .find(|model| model.id == id)
            .unwrap_or_else(|| panic!("应包含 {id}"));
        let priority = model
            .groups
            .iter()
            .find(|group| group.service_tier == ServiceTier::Priority)
            .unwrap_or_else(|| panic!("{id} 缺少 priority 价格组"));

        assert_eq!(priority.tiers.len(), 2, "{id} 应有短档和长档");
        assert_eq!(priority.tiers[0].prompt_max, Some(272_000), "{id}");
        assert_eq!(priority.tiers[1].prompt_max, None, "{id}");
    }
}

#[test]
fn gpt_6_3_astra_tier_boundary_at_272000_input_tokens() {
    let table = openai_table();
    let matcher = PriceMatcher::new(Arc::new(table));

    // (服务层级, 输入 token, 落档序号, 输入单价微元/M)
    for (tier, input, index, unit_micro) in [
        (ServiceTier::Standard, 272_000, 0, 8_000_000),
        (ServiceTier::Standard, 272_001, 1, 16_000_000),
        (ServiceTier::Priority, 272_000, 0, 16_000_000),
        (ServiceTier::Priority, 272_001, 1, 32_000_000),
    ] {
        let priced = calculate(&usage("2026-12-19T00:00:00Z", tier, input, 0), &matcher)
            .unwrap_or_else(|error| panic!("{tier:?} {input} 应计价：{error:?}"));
        assert_eq!(priced.tier, index, "{tier:?} {input}");
        let line = priced
            .lines
            .iter()
            .find(|line| line.field == "input")
            .expect("应包含输入行");
        assert_eq!(line.unit_price_micro, Some(unit_micro), "{tier:?} {input}");
    }
}

#[test]
fn gpt_5_6_and_later_rows_have_cache_write_at_1_25x_input() {
    let table = openai_table();
    let ids = [
        "gpt-6.3-astra",
        "gpt-6.2-astra",
        "gpt-6.2-sol",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
        "gpt-6-astra",
        "gpt-6-sol",
        "gpt-6-luna",
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
    ];
    for id in ids {
        let model = table
            .models
            .iter()
            .find(|model| model.id == id)
            .unwrap_or_else(|| panic!("应包含 {id}"));
        assert!(!model.groups.is_empty(), "{id}");
        for group in &model.groups {
            for tier in &group.tiers {
                let input = tier
                    .input
                    .unwrap_or_else(|| panic!("{id} 的价格行缺少输入单价"));
                let cache_write = tier
                    .cache_write_5m
                    .unwrap_or_else(|| panic!("{id} 的价格行缺少缓存写入单价"));
                // 微元单价的 4 倍比较，避免整数除法舍入。
                assert_eq!(cache_write * 4, input * 5, "{id}");
            }
        }
    }
}

#[test]
fn every_priority_group_has_at_least_one_tier() {
    let table = openai_table();

    for model in &table.models {
        for group in model
            .groups
            .iter()
            .filter(|group| group.service_tier == ServiceTier::Priority)
        {
            assert!(!group.tiers.is_empty(), "{} 的 priority 组为空", model.id);
        }
    }
}
