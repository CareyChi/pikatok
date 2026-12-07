use pricing::{Basis, parse_price_table};

fn anthropic_table() -> pricing::PriceTable {
    parse_price_table(include_str!("../data/anthropic.toml")).expect("Anthropic 价格表应可加载")
}

#[test]
fn every_model_has_a_source_and_checked_date() {
    let table = anthropic_table();

    for model in &table.models {
        assert!(!model.source_url.is_empty(), "{} 缺少来源", model.id);
        assert_eq!(model.checked.to_string(), "2026-12-07", "{}", model.id);
    }
}

#[test]
fn haiku_55_has_the_documented_prompt_threshold() {
    let table = anthropic_table();
    let model = table
        .models
        .iter()
        .find(|model| model.id == "claude-haiku-5-5")
        .expect("价格表应包含 Haiku 5.5");

    assert_eq!(model.groups.len(), 1);
    assert_eq!(model.groups[0].tiers.len(), 2);
    assert_eq!(model.groups[0].tiers[0].prompt_max, Some(100_000));
    assert_eq!(model.groups[0].tiers[1].prompt_max, None);
}

#[test]
fn prompt_total_models_use_whole_request_prompt_tiers() {
    let table = anthropic_table();

    for model in &table.models {
        assert_eq!(model.basis, Basis::PromptTotal, "{}", model.id);
        for group in &model.groups {
            assert!(
                group.tiers.iter().all(|tier| tier.output_max.is_none()),
                "{} 的档位不得按输出长度拆分",
                model.id
            );
            assert_eq!(
                group
                    .tiers
                    .iter()
                    .filter(|tier| tier.prompt_max.is_none())
                    .count(),
                1,
                "{} 每组价格必须有唯一的无上限整单档",
                model.id
            );
        }
    }
}
