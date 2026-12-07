use model::ServiceTier;
use pricing::parse_price_table;

const GOOGLE: &str = include_str!("../data/google.toml");

#[test]
fn google_price_table_loads_with_provenance() {
    let table = parse_price_table(GOOGLE).expect("Google 价格表应加载成功");

    for model in table.models {
        assert!(!model.source_url.is_empty(), "{} 缺少来源链接", model.id);
        assert_eq!(model.checked.to_string(), "2026-12-07", "{}", model.id);
    }
}

#[test]
fn gemini_31_pro_has_two_standard_context_tiers() {
    let table = parse_price_table(GOOGLE).expect("Google 价格表应加载成功");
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
}

#[test]
fn models_with_segmented_prices_have_2027_group() {
    let table = parse_price_table(GOOGLE).expect("Google 价格表应加载成功");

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
