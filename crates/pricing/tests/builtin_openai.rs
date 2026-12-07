use model::ServiceTier;
use pricing::parse_price_table;

const OPENAI: &str = include_str!("../data/openai.toml");

fn openai_table() -> pricing::PriceTable {
    parse_price_table(OPENAI).expect("OpenAI 价格表应加载成功")
}
#[test]
fn every_model_has_a_source_and_checked_date() {
    let table = openai_table();

    assert_eq!(table.models.len(), 31);
    for model in &table.models {
        assert!(!model.source_url.is_empty(), "{} 缺少来源链接", model.id);
        assert_eq!(model.checked.to_string(), "2026-12-07", "{}", model.id);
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
