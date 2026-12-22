mod common;

use std::sync::Arc;

use common::vendor_table;
use model::{Granularity, ServiceTier, TokenCounts, UsageRecord};
use pricing::{CalcError, PriceMatcher, calculate};

/// Argon 的官方介绍价与当前价另于 12-22 核对。
fn expected_checked(id: &str) -> &'static str {
    match id {
        "gemini-4-argon" => "2026-12-22",
        _ => "2026-12-19",
    }
}

fn usage(ts: &str, input: u64, cache_write_5m: u64) -> UsageRecord {
    UsageRecord {
        plugin_id: "example".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: vec![],
        ts: ts.parse().unwrap(),
        model: "gemini-4-carbon".into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input,
            output: 0,
            cache_read: 0,
            cache_write_5m,
            cache_write_1h: 0,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

#[test]
fn google_price_table_loads_with_provenance() {
    let table = vendor_table("google");

    for model in table.models {
        assert!(!model.source_url.is_empty(), "{} 缺少来源链接", model.id);
        let expected_checked = expected_checked(&model.id);
        assert_eq!(model.checked.to_string(), expected_checked, "{}", model.id);
    }
}

#[test]
fn gemini_31_pro_has_two_standard_context_tiers() {
    let table = vendor_table("google");
    let model = table
        .models
        .iter()
        .find(|model| model.id == "gemini-3.1-pro-preview")
        .expect("应包含 Gemini 3.1 Pro Preview");
    let standard = model
        .groups
        .iter()
        .find(|group| group.service_tier == ServiceTier::Standard)
        .expect("应包含 standard 价格组");

    assert_eq!(standard.tiers.len(), 2);
    assert_eq!(standard.tiers[0].prompt_max, Some(200000));
    assert!(
        model
            .matches
            .iter()
            .any(|rule| rule == "gemini-3.1-pro-preview-customtools"),
        "customtools 端点与 Gemini 3.1 Pro Preview 同价，应加入匹配规则"
    );
}

#[test]
fn models_with_segmented_prices_have_2027_group() {
    let table = vendor_table("google");

    for id in ["gemini-3.8-flash", "gemini-3.6-flash"] {
        let model = table
            .models
            .iter()
            .find(|model| model.id == id)
            .unwrap_or_else(|| panic!("应包含 {id}"));
        assert!(
            model
                .groups
                .iter()
                .any(|group| group.from.to_string() == "2027-01-01"),
            "{id} 应包含 2027-01-01 生效的价格组"
        );
    }
}

#[test]
fn gemini_4_carbon_and_argon_effective_dates() {
    let table = vendor_table("google");

    let carbon = table
        .models
        .iter()
        .find(|model| model.id == "gemini-4-carbon")
        .expect("应包含 gemini-4-carbon");
    let carbon_groups: Vec<(ServiceTier, String)> = carbon
        .groups
        .iter()
        .map(|g| (g.service_tier, g.from.to_string()))
        .collect();
    assert_eq!(carbon_groups.len(), 5);
    assert!(carbon_groups.contains(&(ServiceTier::Standard, "2026-11-10".to_string())));
    assert!(carbon_groups.contains(&(ServiceTier::Standard, "2026-12-01".to_string())));
    assert!(carbon_groups.contains(&(ServiceTier::Priority, "2026-12-01".to_string())));
    assert!(carbon_groups.contains(&(ServiceTier::Standard, "2027-01-12".to_string())));
    assert!(carbon_groups.contains(&(ServiceTier::Priority, "2027-01-12".to_string())));
    let intro = carbon
        .groups
        .iter()
        .find(|g| g.service_tier == ServiceTier::Standard && g.from.to_string() == "2026-11-10")
        .expect("应包含 2026-11-10 优惠价组")
        .tiers
        .first()
        .expect("优惠价组应包含档位");
    assert_eq!(intro.input, Some(2_000_000));
    assert_eq!(intro.output, Some(10_000_000));
    assert_eq!(intro.cache_read, None);

    let argon = table
        .models
        .iter()
        .find(|model| model.id == "gemini-4-argon")
        .expect("应包含 gemini-4-argon");
    let argon_groups: Vec<(ServiceTier, String)> = argon
        .groups
        .iter()
        .map(|g| (g.service_tier, g.from.to_string()))
        .collect();
    assert_eq!(argon_groups.len(), 3);
    assert!(argon_groups.contains(&(ServiceTier::Standard, "2026-09-30".to_string())));
    let intro = &argon.groups[0].tiers[0];
    assert_eq!(
        (intro.input, intro.output, intro.cache_read),
        (Some(2_000_000), Some(10_000_000), Some(100_000))
    );
    assert!(argon_groups.contains(&(ServiceTier::Standard, "2026-12-01".to_string())));
    assert!(argon_groups.contains(&(ServiceTier::Priority, "2026-12-01".to_string())));
}

#[test]
fn gemini_4_models_cache_write_is_1_25x_base_input_from_2027_01_12() {
    let table = vendor_table("google");

    for id in [
        "gemini-4-carbon",
        "gemini-4-neon",
        "gemini-4-hydrogen",
        "gemini-helium",
    ] {
        let model = table
            .models
            .iter()
            .find(|model| model.id == id)
            .unwrap_or_else(|| panic!("应包含 {id}"));
        let groups: Vec<_> = model
            .groups
            .iter()
            .filter(|group| group.from.to_string() == "2027-01-12")
            .collect();
        assert_eq!(groups.len(), 2, "{id} 应有标准与优先两组 2027-01-12 价格");
        for group in groups {
            let tier = group.tiers.first().expect("应包含档位");
            let input = tier.input.expect("应包含输入单价");
            let cache_write = tier.cache_write_5m.expect("应包含缓存写入单价");
            assert_eq!(cache_write * 4, input * 5, "{id} {:?}", group.service_tier);
        }
    }
}

#[test]
fn gemini_4_carbon_switches_to_cache_write_price_on_2027_01_12_utc() {
    let table = vendor_table("google");
    let matcher = PriceMatcher::new(Arc::new(table));

    let before = calculate(&usage("2027-01-11T23:59:59Z", 1_000_000, 0), &matcher).unwrap();
    assert_eq!(before.price_from.to_string(), "2026-12-01");
    assert_eq!(before.cost.nano, 4_000_000_000);

    let after = calculate(&usage("2027-01-12T00:00:00Z", 1_000_000, 0), &matcher).unwrap();
    assert_eq!(after.price_from.to_string(), "2027-01-12");
    assert_eq!(after.cost.nano, 4_000_000_000);

    // 2027-01-11 的旧组没有缓存写入单价，写入 token 不计价。
    assert_eq!(
        calculate(&usage("2027-01-11T23:59:59Z", 0, 1_000_000), &matcher).err(),
        Some(CalcError::UnpricedComponent {
            field: "cache_write_5m"
        })
    );
    let written = calculate(&usage("2027-01-12T00:00:00Z", 0, 1_000_000), &matcher).unwrap();
    assert_eq!(written.price_from.to_string(), "2027-01-12");
    assert_eq!(written.cost.nano, 5_000_000_000);
}
