use pricing::{
    PriceModel,
    sources::{SourceError, SourceSpec, extract},
};

fn extract_sample(id: &str, text: &str) -> Vec<PriceModel> {
    let sources: Vec<SourceSpec> =
        serde_json::from_str(include_str!("../../pricing/data/supplemental-sources.json")).unwrap();
    let spec = sources.iter().find(|spec| spec.id == id).expect(id);
    extract(spec, text.as_bytes(), jiff::civil::date(2026, 12, 21))
        .unwrap_or_else(|error| panic!("{id}: {error}"))
        .models
}

fn assert_input(models: &[PriceModel], id: &str, expected: i64) {
    let model = models.iter().find(|model| model.id == id).expect(id);
    assert_eq!(model.groups[0].tiers[0].input, Some(expected));
}

#[test]
fn byteplus_reads_byte_dance_only_and_preserves_the_upper_bound() {
    let quote = r#"## Large language models

### Pricing

#### Non\-audio input

| Provider | Model ID | Prompt length (K tokens) | Input | Cached input | Cache storage | Output |
| --- | --- | --- | --- | --- | --- | --- |
| ByteDance | dola-seed-2-1-turbo-260628 | [0, 256] | $0.50 | $0.10 | $0.0083 | $2.50 |
| | seed-2-0-lite-260428 | [0, 128] | $0.25 | $0.05 | $0.0083 | $2.00 |
| | | (128, 256] | $0.50 | $0.10 | $0.0083 | $4.00 |
| Other | third-party-model | [0, 128] | $0.50 | $0.10 | $0.0083 | $4.00 |"#;
    let source = serde_json::json!({"MDContent": quote}).to_string();
    let models = extract_sample("byteplus-official", &source);
    assert_eq!(models.len(), 2);
    assert_input(&models, "seed-2-0-lite-260428", 250_000);
    let model = models
        .iter()
        .find(|m| m.id == "seed-2-0-lite-260428")
        .unwrap();
    assert_eq!(model.groups[0].tiers[1].prompt_max, Some(256_000));
    assert_eq!(model.groups[0].tiers[0].cache_write_5m, None);
}

#[test]
fn third_party_shapes_choose_origin_and_keep_exact_scientific_notation() {
    let litellm = r#"{
        "claude-sonnet-5-5":{"mode":"chat","litellm_provider":"anthropic","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"cache_read_input_token_cost":1e-7},
        "gemini/gemini-helium":{"mode":"chat","litellm_provider":"gemini","input_cost_per_token":1.5e-6,"output_cost_per_token":7.5e-6},
        "gpt-unknown":{"mode":"chat","litellm_provider":"unknown-proxy","input_cost_per_token":0,"output_cost_per_token":0}
    }"#;
    let models = extract_sample("litellm", litellm);
    assert_eq!(models.len(), 2);
    assert_input(&models, "claude-sonnet-5-5", 2_000_000);
    let models_dev = r#"{
        "anthropic":{"models":{"claude-sonnet-5-5":{"cost":{"input":2,"output":10,"cache_read":0.1}}}},
        "google":{"models":{"gemini-helium":{"cost":{"input":1.5,"output":7.5}}}},
        "deepseek":{"models":{"deepseek-flash":{"cost":{"input":0.3,"output":1.2}}}},
        "minimax":{"models":{"MiniMax-M4":{"cost":{"input":0.8,"output":3.1}},"DeepSeek-Flash":{"cost":{"input":0.15,"output":0.6}}}},
        "tencent-tokenhub":{"models":{"hy4.2":{"cost":{"input":1,"output":2}}}},
        "openrouter":{"models":{"tencent/hy4.1-flash":{"cost":{"input":0.07,"output":0.28}},"anthropic/claude-sonnet-5-5":{"cost":{"input":3,"output":12}}}}
    }"#;
    let models = extract_sample("models.dev", models_dev);
    assert_input(&models, "claude-sonnet-5-5", 2_000_000);
    assert_input(&models, "deepseek-flash", 300_000);
    assert_input(&models, "minimax-m4", 800_000);
    assert_eq!(models.len(), 6);
    assert_input(&models, "hy4.2", 1_000_000);
    let matcher = pricing::PriceMatcher::new(pricing::PriceTable { models }.into());
    assert_eq!(
        matcher.find(None, "hy4.1-flash").unwrap().0.groups[0].tiers[0].input,
        Some(70_000)
    );
    let router = include_str!("../../../plugins/openrouter/fixtures/pricing/models.json");
    let models = extract_sample("openrouter", router);
    assert_input(&models, "openrouter/meta/muse-glimmer-1.5", 300_000);
    assert_input(
        &models,
        "openrouter/~deepseek/deepseek-pro-latest",
        1_320_000,
    );
}

#[test]
fn litellm_requires_complete_tiers_and_never_ignores_unhandled_threshold_keys() {
    let fixture = r#"{
        "claude-sonnet-5-5":{"mode":"chat","litellm_provider":"anthropic","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"cache_creation_input_token_cost_above_1hr":4e-6},
        "gemini/gemini-helium":{"mode":"chat","litellm_provider":"gemini","input_cost_per_token":1.5e-6,"output_cost_per_token":7.5e-6},
        "gpt-complete":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"input_cost_per_token_above_128k_tokens":4e-6,"output_cost_per_token_above_128k_tokens":2e-5,"cache_read_input_token_cost_above_128k_tokens":5e-7},
        "gpt-output-only":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"output_cost_per_token_above_128k_tokens":2e-5},
        "gpt-cache-only":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"cache_read_input_token_cost_above_256k_tokens":5e-7},
        "gpt-unknown-bound":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"input_cost_per_token_above_777k_tokens":4e-6,"output_cost_per_token_above_777k_tokens":2e-5},
        "gpt-complete-plus-unhandled":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"input_cost_per_token_above_128k_tokens":4e-6,"output_cost_per_token_above_128k_tokens":2e-5,"cache_creation_input_token_cost_above_777k_tokens":null},
        "gpt-extra-component":{"mode":"chat","litellm_provider":"openai","input_cost_per_token":2e-6,"output_cost_per_token":1e-5,"input_cost_per_token_above_128k_tokens":4e-6,"output_cost_per_token_above_128k_tokens":2e-5,"cache_creation_input_token_cost_above_128k_tokens":5e-7}
    }"#;
    let models = extract_sample("litellm", fixture);
    assert_eq!(models.len(), 3);
    let m = models.iter().find(|m| m.id == "gpt-complete").unwrap();
    let tiers = &m.groups[0].tiers;
    assert_eq!(tiers.len(), 2);
    assert_eq!(
        (tiers[0].prompt_max, tiers[0].input),
        (Some(128_000), Some(2_000_000))
    );
    assert_eq!(
        (tiers[1].prompt_max, tiers[1].input),
        (None, Some(4_000_000))
    );
    assert_eq!(tiers[1].cache_read, Some(500_000));
    assert_input(&models, "claude-sonnet-5-5", 2_000_000);
    assert_input(&models, "gemini-helium", 1_500_000);
}

fn simple_source() -> SourceSpec {
    serde_json::from_value(serde_json::json!({
        "id": "synthetic", "url": "https://pricing.example.com/models",
        "provider": "example", "first_party": true, "format": "json",
        "rows": "/data",
        "fields": { "model": "/id", "input": "/input", "output": "/output", "prompt_max": "/bound" },
    }))
    .unwrap()
}

#[test]
fn source_rejects_bounds_that_cannot_round_trip_to_the_price_table() {
    let spec = simple_source();
    let day = jiff::civil::date(2026, 12, 21);
    let valid =
        br#"{"data":[{"id":"model","input":"1","output":"2","bound":9223372036854775807}]}"#;
    let table = extract(&spec, valid, day).unwrap();
    assert_eq!(
        table.models[0].groups[0].tiers[0].prompt_max,
        Some(i64::MAX.unsigned_abs())
    );
    let overflow =
        br#"{"data":[{"id":"model","input":"1","output":"2","bound":9223372036854775808}]}"#;
    assert!(matches!(
        extract(&spec, overflow, day),
        Err(SourceError::Structure(_))
    ));
}

#[test]
fn source_rejects_shared_matching_aliases_before_they_can_be_saved() {
    let mut spec = simple_source();
    spec.aliases.insert("alpha".to_owned(), "shared".to_owned());
    spec.aliases.insert("shared".to_owned(), "other".to_owned());
    let text = br#"{"data":[
        {"id":"alpha","input":"1","output":"2","bound":128000},
        {"id":"shared","input":"3","output":"4","bound":128000}
    ]}"#;
    let day = jiff::civil::date(2026, 12, 21);
    assert!(matches!(
        extract(&spec, text, day),
        Err(SourceError::Structure(_))
    ));
}
