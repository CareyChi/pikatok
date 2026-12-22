use pricing::{PriceError, builtin_price_table, model_digest, parse_price_table};
use std::path::Path;

const PRICES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/data/prices.json");

const MODEL: &str = r#"{
  "id": "fiction",
  "name": "Fiction",
  "match": ["fiction", "example/fiction-*"],
  "provider": "example",
  "currency": "USD",
  "basis": "prompt_total",
  "source_url": "https://example.com/prices",
  "checked": "2026-01-01",
  "prices": [PRICE_ROWS]
}"#;

const PRICE: &str = r#"{"from": "2026-01-01", "service_tier": "standard", "input": "0.075"}"#;

fn document(models: &[&str]) -> String {
    format!("{{\"models\": [\n{}\n]}}", models.join(",\n"))
}

fn table(model: &str, rows: &str) -> String {
    document(&[&model.replace("PRICE_ROWS", rows)])
}

/// 在单行价格对象末尾追加字段。
fn price_with(extra: &str) -> String {
    PRICE.replace('}', &format!(", {extra}}}"))
}

fn assert_json_error_on_line_of(text: &str, field: &str) {
    let error = parse_price_table(text).unwrap_err();
    let PriceError::Json { source } = error else {
        panic!("期望 JSON 解析错误，实际为 {error:?}");
    };
    let line = text[..text.find(field).unwrap()].matches('\n').count() + 1;
    assert_eq!(source.line(), line, "{source}");
    assert!(source.column() > 0, "{source}");
    assert!(source.to_string().contains(field), "{source}");
}

#[test]
fn valid_groups_and_precise_prices() {
    let rows = r#"
{"from": "2026-01-01", "service_tier": "standard", "prompt_max": 32000, "output_max": 200,
 "input": "0.075", "cache_read": "0.000001"},
{"from": "2026-01-01", "service_tier": "standard", "prompt_max": 32000, "input": "1.25"},
{"from": "2026-01-01", "input": "2"},
{"from": "2026-02-01", "service_tier": "standard", "input": "3"},
{"from": "2026-01-01", "service_tier": "priority", "output": "4.125"}
"#;
    let parsed = parse_price_table(&table(MODEL, rows)).unwrap();
    assert_eq!(parsed.models[0].name, "Fiction");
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
fn equal_instants_share_duplicate_detection_and_legacy_digest() {
    let digest = |row: &str| {
        pricing::billing_model_digest(&parse_price_table(&table(MODEL, row)).unwrap().models[0])
    };
    // Date-only v1 digest before instant support, independently derived from its wire format.
    assert_eq!(
        digest(PRICE),
        [
            12, 0, 46, 242, 227, 52, 23, 132, 18, 182, 169, 35, 24, 23, 17, 138, 18, 118, 192, 161,
            243, 125, 115, 251, 44, 27, 15, 245, 169, 29, 36, 229
        ]
    );
    let alias = PRICE.replace("2026-01-01", "2026-01-01T08:00:00+08:00");
    assert_eq!(digest(PRICE), digest(&alias));
    assert_ne!(
        digest(PRICE),
        digest(&PRICE.replace("2026-01-01", "2026-01-01T00:00:01Z"))
    );
    assert!(matches!(
        parse_price_table(&table(MODEL, &format!("{alias},{PRICE}"))),
        Err(PriceError::DuplicateTier { .. })
    ));
}

#[test]
fn rejects_unknown_fields_with_line_and_column() {
    let model = MODEL.replace(
        "\"provider\"",
        "\"unknown_model_field\": 1,\n  \"provider\"",
    );
    assert_json_error_on_line_of(&table(&model, PRICE), "unknown_model_field");

    let price = format!("\n{}", price_with("\"cache_reed\": \"0.30\""));
    assert_json_error_on_line_of(&table(MODEL, &price), "cache_reed");

    let top_level = table(MODEL, PRICE).replacen('{', "{\n\"unknown_root_field\": 1,", 1);
    assert_json_error_on_line_of(&top_level, "unknown_root_field");
}

#[test]
fn requires_models_and_name() {
    assert!(matches!(
        parse_price_table("{}"),
        Err(PriceError::Json { source }) if source.to_string().contains("models")
    ));
    let missing = MODEL.replace("\"name\": \"Fiction\",", "");
    assert!(matches!(
        parse_price_table(&table(&missing, PRICE)),
        Err(PriceError::Json { source })
            if source.to_string().contains("name") && source.line() > 1
    ));
    let empty = MODEL.replace("\"Fiction\"", "\"\"");
    assert!(matches!(
        parse_price_table(&table(&empty, PRICE)),
        Err(PriceError::InvalidValue { ref id, field: "name", .. }) if id == "fiction"
    ));
}

#[test]
fn rejects_empty_model_match_with_id() {
    let model = MODEL.replace("[\"fiction\", \"example/fiction-*\"]", "[]");
    assert!(matches!(
        parse_price_table(&table(&model, PRICE)),
        Err(PriceError::InvalidValue {
            ref id,
            field: "match",
            value,
        }) if id == "fiction" && value == "[]"
    ));
}

#[test]
fn rejects_duplicate_ids_and_conflicting_matches() {
    let model = MODEL.replace("PRICE_ROWS", PRICE);
    assert!(matches!(
        parse_price_table(&document(&[&model, &model])),
        Err(PriceError::DuplicateId { .. })
    ));
    let other = model
        .replace("\"id\": \"fiction\"", "\"id\": \"other\"")
        .replace("\"fiction\", \"example/fiction-*\"", "\"FICTION\"");
    assert!(matches!(
        parse_price_table(&document(&[&model, &other])),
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
        Err(PriceError::InvalidMatch { id, pattern }) if id == "fiction" && pattern.is_empty()
    ));
}

#[test]
fn validates_model_values_and_dates() {
    for (original, replacement, field) in [
        ("\"USD\"", "\"EUR\"", "currency"),
        ("\"prompt_total\"", "\"unknown\"", "basis"),
        (
            "\"checked\": \"2026-01-01\"",
            "\"checked\": \"2026-02-30\"",
            "checked",
        ),
        ("\"https://example.com/prices\"", "\"\"", "source_url"),
    ] {
        let model = MODEL.replace(original, replacement);
        assert!(
            matches!(parse_price_table(&table(&model, PRICE)), Err(PriceError::InvalidValue { field: actual, .. }) if actual == field)
        );
    }
    for field in ["source_url", "checked"] {
        let key = format!("\"{field}\"");
        let model = MODEL
            .lines()
            .filter(|line| !line.trim_start().starts_with(&key))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(matches!(
            parse_price_table(&table(&model, PRICE)),
            Err(PriceError::MissingField { field: actual, .. }) if actual == field
        ));
    }
    for (original, replacement, field) in [
        ("\"standard\"", "\"unknown\"", "service_tier"),
        ("\"2026-01-01\"", "\"2026-02-30\"", "from"),
    ] {
        let price = PRICE.replace(original, replacement);
        assert!(
            matches!(parse_price_table(&table(MODEL, &price)), Err(PriceError::InvalidValue { ref id, field: actual, .. }) if id == "fiction" && actual == field)
        );
    }
}

#[test]
fn validates_tiers_and_limits() {
    assert!(matches!(
        parse_price_table(&table(MODEL, &format!("{PRICE},{PRICE}"))),
        Err(PriceError::DuplicateTier { .. })
    ));
    let output_only = price_with("\"output_max\": 200");
    assert!(matches!(
        parse_price_table(&table(MODEL, &output_only)),
        Err(PriceError::MissingOutputUnbounded {
            prompt_max: None,
            ..
        })
    ));
    let prompt_output = price_with("\"prompt_max\": 32000, \"output_max\": 200");
    assert!(matches!(
        parse_price_table(&table(MODEL, &prompt_output)),
        Err(PriceError::MissingOutputUnbounded {
            prompt_max: Some(32000),
            ..
        })
    ));
    for field in ["prompt_max", "output_max"] {
        for value in [0, -1] {
            let price = price_with(&format!("\"{field}\": {value}"));
            assert!(
                matches!(parse_price_table(&table(MODEL, &price)), Err(PriceError::InvalidValue { field: actual, .. }) if actual == field)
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
    let number = PRICE.replace("\"0.075\"", "0.075");
    assert!(matches!(
        parse_price_table(&table(MODEL, &number)),
        Err(PriceError::Json { source }) if source.line() > 1 && source.column() > 0
    ));
}

#[test]
fn syntax_errors_fixture_and_digest() {
    let syntax = parse_price_table("{\"models\": [\n").unwrap_err();
    assert!(matches!(syntax, PriceError::Json { ref source } if source.line() == 2));
    let builtin = parse_price_table(include_str!("fixtures/example.json")).unwrap();
    assert_eq!(builtin.models[0].groups[0].tiers[0].input, Some(75_000));
    let first = parse_price_table(&table(MODEL, PRICE)).unwrap();
    let renamed = MODEL.replace("\"Fiction\"", "\"Fiction Renamed\"");
    let renamed = parse_price_table(&table(&renamed, PRICE)).unwrap();
    let changed = parse_price_table(&table(MODEL, &PRICE.replace("0.075", "0.076"))).unwrap();
    assert_eq!(
        model_digest(&first.models[0]),
        model_digest(&renamed.models[0]),
        "name 不进条目摘要"
    );
    assert_ne!(
        model_digest(&first.models[0]),
        model_digest(&changed.models[0])
    );
}

#[test]
fn builtin_table_loads_all_vendors() {
    let table = builtin_price_table(Path::new(PRICES)).expect("内置价格表应成功加载");
    assert!(!table.models.is_empty(), "内置价格表不应为空");
    for provider in ["anthropic", "openai", "google"] {
        assert!(
            table.models.iter().any(|model| model.provider == provider),
            "内置价格表缺少 {provider} 模型"
        );
    }
}

#[test]
fn override_file_reports_model_id() {
    let path = std::env::temp_dir().join(format!("pikatok-pricing-{}.json", std::process::id()));
    std::fs::write(&path, table(MODEL, &PRICE.replace("standard", "invalid"))).unwrap();
    let error = pricing::load_override(&path).unwrap_err();
    std::fs::remove_file(path).unwrap();
    assert!(matches!(
        error,
        PriceError::InvalidValue { ref id, field: "service_tier", .. } if id == "fiction"
    ));
}
