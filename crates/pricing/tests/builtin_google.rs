use model::ServiceTier;
use pricing::parse_price_table;

const GOOGLE: &str = include_str!("../data/google.toml");

#[test]
fn google_price_table_loads_with_provenance() {
    let table = parse_price_table(GOOGLE).expect("Google 价格表应加载成功");

    for model in table.models {
        assert!(!model.source_url.is_empty(), "{} 缺少来源链接", model.id);
        let expected_checked = match model.id.as_str() {
            "gemini-4-carbon" | "gemini-4-argon" => "2026-12-08",
            _ => "2026-12-07",
        };
        assert_eq!(model.checked.to_string(), expected_checked, "{}", model.id);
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

#[test]
fn gemini_4_carbon_and_argon_effective_dates() {
    let table = parse_price_table(GOOGLE).expect("Google 价格表应加载成功");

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
    assert_eq!(carbon_groups.len(), 3);
    assert!(carbon_groups.contains(&(ServiceTier::Standard, "2026-11-10".to_string())));
    assert!(carbon_groups.contains(&(ServiceTier::Standard, "2026-12-01".to_string())));
    assert!(carbon_groups.contains(&(ServiceTier::Priority, "2026-12-01".to_string())));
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
    assert_eq!(argon_groups.len(), 2);
    assert!(argon_groups.contains(&(ServiceTier::Standard, "2026-12-01".to_string())));
    assert!(argon_groups.contains(&(ServiceTier::Priority, "2026-12-01".to_string())));
}
