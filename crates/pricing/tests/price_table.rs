use pricing::{PriceError, builtin_price_table, model_digest, parse_price_table};

const MODEL: &str = r#"
[[model]]
id = "fiction"
provider = "example"
currency = "USD"
basis = "prompt_total"
match = ["fiction", "example/fiction-*"]
source_url = "https://example.com/prices"
checked = "2026-01-01"
"#;

const PRICE: &str = r#"
[[price]]
model = "fiction"
from = "2026-01-01"
service_tier = "standard"
input = "0.075"
"#;

fn table(model: &str, price: &str) -> String {
    format!("{model}\n{price}")
}

fn assert_toml_error_starts_at(text: &str, field: &str) {
    let error = parse_price_table(text).unwrap_err();
    let PriceError::Toml { source } = error else {
        panic!("期望 TOML 解析错误，实际为 {error:?}");
    };
    let span = source.span().expect("TOML 解析错误应包含位置");
    assert_eq!(span.start, text.find(field).unwrap(), "{source}");
}

#[test]
fn valid_groups_and_precise_prices() {
    let input = format!(
        r#"{MODEL}
[[price]]
model = "fiction"
from = "2026-01-01"
service_tier = "standard"
prompt_max = 32000
output_max = 200
input = "0.075"
cache_read = "0.000001"
[[price]]
model = "fiction"
from = "2026-01-01"
service_tier = "standard"
prompt_max = 32000
input = "1.25"
[[price]]
model = "fiction"
from = "2026-01-01"
service_tier = "standard"
input = "2"
[[price]]
model = "fiction"
from = "2026-02-01"
service_tier = "standard"
input = "3"
[[price]]
model = "fiction"
from = "2026-01-01"
service_tier = "priority"
output = "4.125"
"#
    );
    let parsed = parse_price_table(&input).unwrap();
    let groups = &parsed.models[0].groups;
    assert_eq!(groups.len(), 3);
    let standard = groups
        .iter()
        .find(|g| {
            g.from.to_string() == "2026-01-01" && g.service_tier == model::ServiceTier::Standard
        })
        .unwrap();
    assert_eq!(standard.tiers.len(), 3);
    assert_eq!(standard.tiers[0].input, Some(75_000));
    assert_eq!(standard.tiers[0].cache_read, Some(1));
    assert_eq!(standard.tiers[1].input, Some(1_250_000));
    assert_eq!(standard.tiers[2].input, Some(2_000_000));
}

#[test]
fn rejects_unknown_fields_with_precise_positions() {
    let model = format!("{MODEL}unknown_model_field = \"unexpected\"\n");
    let model_input = table(&model, PRICE);
    assert_toml_error_starts_at(&model_input, "unknown_model_field");

    let price = PRICE.replace(
        "input = \"0.075\"",
        "cache_reed = \"0.30\"\ninput = \"0.075\"",
    );
    let price_input = table(MODEL, &price);
    assert_toml_error_starts_at(&price_input, "cache_reed");

    let top_level_input = format!("unknown_root_field = \"unexpected\"\n{MODEL}{PRICE}");
    assert_toml_error_starts_at(&top_level_input, "unknown_root_field");
}

#[test]
fn rejects_empty_model_match_with_id_and_location() {
    let model = MODEL.replace("match = [\"fiction\", \"example/fiction-*\"]", "match = []");
    assert!(matches!(
        parse_price_table(&table(&model, PRICE)),
        Err(PriceError::InvalidValue {
            ref id,
            field: "match",
            value,
            location,
        }) if id == "fiction" && value == "[]" && location.line > 1 && location.column > 0
    ));
}

#[test]
fn rejects_duplicate_ids_and_conflicting_matches() {
    assert!(matches!(
        parse_price_table(&table(MODEL, MODEL)),
        Err(PriceError::DuplicateId { .. })
    ));
    let other = MODEL
        .replace("id = \"fiction\"", "id = \"other\"")
        .replace("\"fiction\", \"example/fiction-*\"", "\"FICTION\"");
    assert!(matches!(
        parse_price_table(&table(MODEL, &other)),
        Err(PriceError::MatchConflict { .. })
    ));
}

#[test]
fn validates_match_wildcards() {
    for pattern in ["*", "*abc", "abc*def", "abc**"] {
        let model = MODEL.replace(
            "\"fiction\", \"example/fiction-*\"",
            &format!("\"{pattern}\""),
        );
        assert!(
            matches!(
                parse_price_table(&table(&model, PRICE)),
                Err(PriceError::InvalidMatch { .. })
            ),
            "{pattern}"
        );
    }
}

#[test]
fn rejects_empty_match_pattern() {
    let model = MODEL.replace("\"example/fiction-*\"", "\"\"");
    assert!(matches!(
        parse_price_table(&table(&model, PRICE)),
        Err(PriceError::InvalidMatch { id, pattern, .. }) if id == "fiction" && pattern.is_empty()
    ));
}

#[test]
fn validates_model_values_and_dates() {
    for (original, replacement, field) in [
        ("currency = \"USD\"", "currency = \"EUR\"", "currency"),
        ("basis = \"prompt_total\"", "basis = \"unknown\"", "basis"),
        (
            "checked = \"2026-01-01\"",
            "checked = \"2026-02-30\"",
            "checked",
        ),
        (
            "source_url = \"https://example.com/prices\"",
            "source_url = \"\"",
            "source_url",
        ),
    ] {
        let model = MODEL.replace(original, replacement);
        assert!(
            matches!(parse_price_table(&table(&model, PRICE)), Err(PriceError::InvalidValue { field: actual, .. }) if actual == field)
        );
    }
    for field in ["source_url", "checked"] {
        let model = MODEL
            .lines()
            .filter(|line| !line.starts_with(field))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            parse_price_table(&table(&model, PRICE)),
            Err(PriceError::MissingField { field: actual, .. }) if actual == field
        ));
    }
    for (original, replacement, field) in [
        (
            "service_tier = \"standard\"",
            "service_tier = \"unknown\"",
            "service_tier",
        ),
        ("from = \"2026-01-01\"", "from = \"2026-02-30\"", "from"),
    ] {
        let price = PRICE.replace(original, replacement);
        assert!(
            matches!(parse_price_table(&table(MODEL, &price)), Err(PriceError::InvalidValue { field: actual, .. }) if actual == field)
        );
    }
    let price = PRICE.replace("model = \"fiction\"", "model = \"missing\"");
    assert!(matches!(
        parse_price_table(&table(MODEL, &price)),
        Err(PriceError::UnknownModel { .. })
    ));
}

#[test]
fn validates_tiers_and_limits() {
    assert!(matches!(
        parse_price_table(&format!("{MODEL}{PRICE}{PRICE}")),
        Err(PriceError::DuplicateTier { .. })
    ));
    let output_only = format!("{PRICE}\noutput_max = 200\n");
    assert!(matches!(
        parse_price_table(&table(MODEL, &output_only)),
        Err(PriceError::MissingOutputUnbounded {
            prompt_max: None,
            ..
        })
    ));
    let prompt_output = format!("{PRICE}\nprompt_max = 32000\noutput_max = 200\n");
    assert!(matches!(
        parse_price_table(&table(MODEL, &prompt_output)),
        Err(PriceError::MissingOutputUnbounded {
            prompt_max: Some(32000),
            ..
        })
    ));
    for field in ["prompt_max", "output_max"] {
        for value in [0, -1] {
            let input = format!("{MODEL}{PRICE}\n{field} = {value}\n");
            assert!(
                matches!(parse_price_table(&input), Err(PriceError::InvalidValue { field: actual, .. }) if actual == field)
            );
        }
    }
}

#[test]
fn validates_prices_without_floating_point() {
    for value in ["-1", "0.0000001", "1.1234560", "1e3", "", "9223372036855"] {
        let price = PRICE.replace("0.075", value);
        assert!(
            matches!(
                parse_price_table(&table(MODEL, &price)),
                Err(PriceError::InvalidValue { field: "input", .. })
            ),
            "{value}"
        );
    }
}

#[test]
fn locations_and_fixture_and_digest() {
    let error =
        parse_price_table(&table(MODEL, &PRICE.replace("standard", "invalid"))).unwrap_err();
    assert!(
        matches!(error, PriceError::InvalidValue { ref id, location, .. } if id == "fiction" && location.line > 1 && location.column > 0)
    );
    let syntax = parse_price_table("[[model]\n").unwrap_err();
    assert!(matches!(syntax, PriceError::Toml { ref source } if source.span().is_some()));
    let builtin = parse_price_table(include_str!("fixtures/example.toml")).unwrap();
    assert_eq!(builtin.models[0].groups[0].tiers[0].input, Some(75_000));
    let first = parse_price_table(&table(MODEL, PRICE)).unwrap();
    let same = parse_price_table(&table(MODEL, PRICE)).unwrap();
    let changed = parse_price_table(&table(MODEL, &PRICE.replace("0.075", "0.076"))).unwrap();
    assert_eq!(
        model_digest(&first.models[0]),
        model_digest(&same.models[0])
    );
    assert_ne!(
        model_digest(&first.models[0]),
        model_digest(&changed.models[0])
    );
}

#[test]
fn builtin_table_loads_all_vendors() {
    let table = builtin_price_table().expect("内置价格表应成功加载");
    assert!(!table.models.is_empty(), "内置价格表不应为空");
    for provider in ["anthropic", "openai", "google"] {
        assert!(
            table.models.iter().any(|model| model.provider == provider),
            "内置价格表缺少 {provider} 模型"
        );
    }
}

#[test]
fn builtin_table_loads() {
    let result = builtin_price_table();
    assert!(result.is_ok(), "{result:?}");
}

#[test]
fn override_file_returns_validation_location() {
    let path = std::env::temp_dir().join(format!("pikatok-pricing-{}.toml", std::process::id()));
    std::fs::write(&path, table(MODEL, &PRICE.replace("standard", "invalid"))).unwrap();
    let error = pricing::load_override(&path).unwrap_err();
    std::fs::remove_file(path).unwrap();
    assert!(
        matches!(error, PriceError::InvalidValue { field: "service_tier", location, .. } if location.line > 1)
    );
}
