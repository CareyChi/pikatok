//! Minimal public shapes. No full pages or authenticated records are needed.
use plugin::parse_manifest;
use pricing::{
    PriceModel,
    sources::{SourceError, extract},
};

macro_rules! prices {
    ($plugin:literal, $body:expr) => {{
        let manifest = parse_manifest(include_str!(concat!(
            "../../../plugins/",
            $plugin,
            "/plugin.toml"
        )))
        .unwrap();
        let pricing = manifest.pricing.unwrap();
        let body: &str = $body;
        extract(
            &pricing.source[0],
            body.as_bytes(),
            jiff::civil::date(2026, 12, 21),
        )
        .unwrap_or_else(|error| panic!("{}: {error}", $plugin))
        .models
    }};
}

fn quote<'a>(models: &'a [PriceModel], id: &str) -> &'a PriceModel {
    models.iter().find(|row| row.id == id).expect(id)
}

#[test]
fn embedded_flash_aliases_start_at_the_official_cutover() {
    let cutover: jiff::Timestamp = "2026-09-10T04:00:00Z".parse().unwrap();
    for text in [
        include_str!("../../../plugins/box-agent/plugin.toml"),
        include_str!("../../../plugins/raccoon-work/plugin.toml"),
    ] {
        let manifest = parse_manifest(text).unwrap();
        let table =
            pricing::parse_price_table(include_str!("../../pricing/data/prices.json")).unwrap();
        let mut matcher = pricing::PriceMatcher::new(std::sync::Arc::new(table.clone()));
        let maps = manifest.pricing.unwrap().model_map;
        matcher.add_maps(&manifest.plugin.id, &maps).unwrap();
        for (name, expected_id, input, output, read) in [
            (
                "sn-deepseek-v4-1-flash-1017",
                "deepseek-v4.1-flash-1017",
                300000,
                1200000,
                6000,
            ),
            (
                "sn-deepseek-v4-1-flash-1214",
                "deepseek-v4.1-flash-1214",
                300000,
                1200000,
                6000,
            ),
            (
                "sn-sensenova-6-9-flash",
                "sensenova-6.9-flash",
                150000,
                600000,
                15000,
            ),
            ("sn-minimax-m4", "MiniMax-M4", 800000, 3100000, 50000),
            ("sn-glm-5-3", "glm-5.3", 1400000, 4400000, 260000),
            ("sn-glm-5-3-flash", "glm-5.3-flash", 150000, 500000, 30000),
        ] {
            for alias in [name.to_owned(), format!("{name}-p")] {
                let hit = matcher
                    .resolve(&manifest.plugin.id, &alias, cutover)
                    .unwrap();
                assert_eq!(hit.kind, pricing::MatchKind::Mapped);
                assert_eq!(hit.model.id, expected_id, "{alias}");
                assert_quote(&table.models, &hit.model.id, input, output, Some(read));
                if name.contains("deepseek") {
                    assert_eq!(hit.model.groups[0].from.timestamp(), cutover);
                    assert_off_quote(
                        &table.models,
                        &hit.model.id,
                        [150000, 600000, 3000],
                        480,
                        Some("cn"),
                        &[("09:00", "12:00"), ("14:00", "18:00")],
                    );
                }
            }
        }
        for (name, expected_id) in [
            ("sn-qwen4-max", "qwen4-max"),
            ("sn-kimi-k3-1-pro", "kimi-k3.1-pro"),
        ] {
            for alias in [name.to_owned(), format!("{name}-p")] {
                let hit = matcher
                    .resolve(&manifest.plugin.id, &alias, cutover)
                    .unwrap();
                assert_eq!(hit.kind, pricing::MatchKind::Mapped);
                assert_eq!(hit.model.id, expected_id, "{alias}");
                assert!(!hit.is_estimated(), "{alias}");
            }
        }
        let estimated = matcher
            .resolve(&manifest.plugin.id, "sn-sensenova-6-8-flash", cutover)
            .unwrap();
        assert_eq!(estimated.model.id, "sensenova-6.9-flash");
        assert!(estimated.is_estimated());
        assert!(
            matcher
                .resolve(&manifest.plugin.id, "sn-sensenova-6-8-flash-lite", cutover)
                .is_none()
        );
        let kimi_table = pricing::parse_price_table(
            r#"{"models":[{"id":"kimi-k3.2-flash","name":"Kimi K3.2 Flash","match":["kimi-k3.2-flash"],"provider":"moonshot","currency":"USD","basis":"prompt_total","source_url":"https://example.com/pricing","checked":"2026-12-28","prices":[{"from":"2025-01-01","input":"0.15","output":"0.60"}]}]}"#,
        )
        .unwrap();
        let mut kimi_matcher = pricing::PriceMatcher::new(std::sync::Arc::new(kimi_table));
        kimi_matcher.add_maps(&manifest.plugin.id, &maps).unwrap();
        for alias in ["sn-kimi-k3-2-flash-p", "sn-kimi-k3-2-flash"] {
            let hit = kimi_matcher
                .resolve(&manifest.plugin.id, alias, cutover)
                .unwrap();
            assert_eq!(hit.model.id, "kimi-k3.2-flash", "{alias}");
            assert_eq!(hit.kind, pricing::MatchKind::Mapped);
            assert!(!hit.is_estimated(), "{alias}");
        }
    }
}

fn assert_off_quote(
    models: &[PriceModel],
    id: &str,
    prices: [i64; 3],
    offset: i16,
    holidays: Option<&str>,
    windows: &[(&str, &str)],
) {
    let group = &quote(models, id).groups[0];
    let off = group.tiers[0].off_peak.as_ref().unwrap();
    assert_eq!(
        [off.input, off.output, off.cache_read],
        prices.map(Some),
        "{id}"
    );
    let schedule = group.schedule.as_ref().unwrap();
    assert_eq!(schedule.utc_offset_minutes, offset);
    assert_eq!(schedule.holidays.as_deref(), holidays);
    assert_eq!(schedule.peak.len(), windows.len());
    for (block, window) in schedule.peak.iter().zip(windows) {
        assert_eq!(&block.days, &[1, 2, 3, 4, 5]);
        assert_eq!((block.start.as_str(), block.end.as_str()), *window);
    }
}

fn assert_quote(models: &[PriceModel], id: &str, input: i64, output: i64, read: Option<i64>) {
    let model = quote(models, id);
    let row = &model.groups[0].tiers[0];
    assert_eq!(
        (row.input, row.output, row.cache_read),
        (Some(input), Some(output), read),
        "{id}"
    );
}

fn table(headers: &[&str], rows: &[&[&str]]) -> String {
    let header = headers
        .iter()
        .map(|v| format!("<th>{v}</th>"))
        .collect::<String>();
    let rows = rows
        .iter()
        .map(|row| {
            let cells = row
                .iter()
                .map(|v| format!("<td>{v}</td>"))
                .collect::<String>();
            format!("<tr>{cells}</tr>")
        })
        .collect::<String>();
    format!("<table><tr>{header}</tr>{rows}</table>")
}

#[test]
fn stepfun_tencent_and_mimo_select_the_text_realtime_tariffs() {
    let body = format!(
        "<h3>Pricing for Multimodal Reasoning Models</h3>{}",
        table(
            &[
                "Model",
                "Billing unit",
                "Input (cache miss)",
                "Input (cache hit)",
                "Output"
            ],
            &[
                &["step-5", "1M tokens", "$1.00", "$0.10", "$2.70"],
                &["step-3.7-flash", "1M tokens", "$0.20", "$0.04", "$1.15"]
            ]
        )
    );
    assert_quote(
        &prices!("stepfun", &body),
        "step-5",
        1_000_000,
        2_700_000,
        Some(100_000),
    );
    let body = "<table><tr><td>Model (API Parameter)</td><td>Input Tokens (USD / million tokens)</td><td>Output Tokens (USD / million tokens)</td><td>Cache (USD / million tokens)</td></tr>\
        <tr><td>hy4.1-new</td><td>1</td><td>2</td><td>0.1</td></tr>\
        <tr><td>hy4-image</td><td>1</td><td>2</td><td>0.1</td></tr>\
        <tr><td>hy4</td><td>0.834</td><td>2.501</td><td>0.042</td></tr>\
        <tr><td>hy4-flash</td><td>0.07</td><td>0.281</td><td>0.003</td></tr>\
        <tr><td>deepseek/deepseek-v4-pro</td><td>0.66</td><td>1.98</td><td>0.022</td></tr></table>";
    let models = prices!("codebuddy", &body);
    assert_quote(&models, "hy4", 834_000, 2_501_000, Some(42_000));
    assert_quote(&models, "hy4.1-new", 1_000_000, 2_000_000, Some(100_000));
    assert_eq!(models.len(), 3);
    let headers = [
        "Inference Type",
        "Model Name",
        "Input (Cache Hit)",
        "Input (Cache Miss)",
        "Output",
    ];
    let domestic = table(
        &headers,
        &[&["Real-time API", "mimo-v2.6-pro", "¥0.025", "¥3", "¥6"]],
    );
    let international = table(
        &headers,
        &[
            &[
                "Real-time API",
                "mimo-v2.6-pro",
                "$0.0036",
                "$0.435",
                "$0.87",
            ],
            &["", "mimo-v2.6-flash", "$0.0028", "$0.14", "$0.28"],
            &["Batch API", "mimo-v2.6-pro", "$0.0018", "$0.2175", "$0.435"],
        ],
    );
    let body = format!(
        "<h2>Domestic Pricing of the Model</h2>{domestic}<h2>Overseas Pricing of the Model</h2>{international}"
    );
    let models = prices!("xiaomi-mimo", &body);
    assert_quote(&models, "mimo-v2.6-pro", 435_000, 870_000, Some(3_600));
    assert_quote(&models, "mimo-v2.6-flash", 140_000, 280_000, Some(2_800));
}

#[test]
fn gateway_quotes_preserve_units_and_discount_rules() {
    let novita = r#"{"data":[
        {"id":"tencent/hy4","pricing":{"prompt":{"price_per_m":4170,"price_per_m_decimal":"0.417"},"completion":{"price_per_m_decimal":"1.2505"},"input_cache_read":{"price_per_m_decimal":"0.021"}}},
        {"id":"deepseek/deepseek-v4.1-flash-1214","pricing":{"prompt":{"price_per_m_decimal":"0.30"},"completion":{"price_per_m_decimal":"1.20"}}}
    ]}"#;
    let models = prices!("novita", novita);
    assert_quote(
        &models,
        "novita/tencent/hy4",
        417_000,
        1_250_500,
        Some(21_000),
    );
    assert_eq!(
        models
            .iter()
            .find(|v| v.id.ends_with("/hy4"))
            .unwrap()
            .matches,
        ["novita/tencent/hy4"]
    );
    let router = include_str!("../../../plugins/openrouter/fixtures/pricing/models.json");
    let models = prices!("openrouter", router);
    assert_quote(
        &models,
        "openrouter/prime-intellect/intellect-4",
        100_000,
        400_000,
        Some(10_000),
    );
    assert!(
        quote(&models, "openrouter/prime-intellect/intellect-4").groups[0]
            .schedule
            .is_none()
    );
    assert_eq!(models.len(), 4);
    for id in [
        "openrouter/deepseek/deepseek-v4-pro-0813",
        "openrouter/~deepseek/deepseek-pro-latest",
    ] {
        assert_quote(&models, id, 1_320_000, 3_960_000, Some(44_000));
        assert_off_quote(
            &models,
            id,
            [660_000, 1_980_000, 22_000],
            0,
            None,
            &[("01:00", "04:00"), ("06:00", "10:00")],
        );
    }
    let zenmux = r#"{"data":[
        {"id":"meituan/longcat-2.6-flash-preview","pricings":{"prompt":[{"unit":"perMTokens","currency":"USD","value":0.75}],"completion":[{"unit":"perMTokens","currency":"USD","value":3}],"input_cache_read":[{"unit":"perMTokens","currency":"USD","value":0.015}]}},
        {"id":"google/gemini-helium","pricings":{"prompt":[{"unit":"perMTokens","currency":"USD","value":1.5}],"completion":[{"unit":"perMTokens","currency":"USD","value":7.5}],"input_cache_read":[{"unit":"perMTokens","currency":"USD","value":0.075}]}},
        {"id":"unsupported/ambiguous","pricings":{"prompt":[{"unit":"perMTokens","currency":"USD","value":1.5},{"unit":"perMTokens","currency":"USD","value":2}],"completion":[{"unit":"perMTokens","currency":"USD","value":7.5}]}},
        {"id":"unsupported/submicro","pricings":{"prompt":[{"unit":"perMTokens","currency":"USD","value":0.44785478}],"completion":[{"unit":"perMTokens","currency":"USD","value":2.23927388}]}}
    ]}"#;
    let models = prices!("zenmux", zenmux);
    assert_quote(
        &models,
        "zenmux/google/gemini-helium",
        1_500_000,
        7_500_000,
        Some(75_000),
    );
    assert_eq!(models.len(), 2);
    let ollama = table(
        &["Model", "Input", "Cached input", "Output"],
        &[
            &["beam", "$0.125", "$0.015", "$0.40"],
            &["gemma4", "$0.14", "$0.05", "$0.40"],
            &["beam (Off-Peak)", "$0.06", "$0.009", "$0.20"],
            &["clef", "$0.24", "-", "-"],
            &["deepseek-v4.1-flash", "$0.30", "$0.006", "$1.20"],
            &["deepseek-v4.1-flash (Off-Peak)", "$0.15", "$0.003", "$0.60"],
            &["deepseek-v4-pro", "$1.32", "$0.044", "$3.96"],
            &["deepseek-v4-pro (Off-Peak)", "$0.66", "$0.022", "$1.98"],
        ],
    );
    let models = prices!("ollama-cloud", &ollama);
    assert_quote(&models, "ollama/beam", 125_000, 400_000, Some(15_000));
    assert!(quote(&models, "ollama/beam").groups[0].schedule.is_none());
    assert_eq!(models.len(), 4);
    assert_quote(
        &models,
        "ollama/deepseek-v4.1-flash",
        300_000,
        1_200_000,
        Some(6_000),
    );
    assert_quote(
        &models,
        "ollama/deepseek-v4-pro",
        1_320_000,
        3_960_000,
        Some(44_000),
    );
    for (id, prices) in [
        ("ollama/deepseek-v4.1-flash", [150_000, 600_000, 3_000]),
        ("ollama/deepseek-v4-pro", [660_000, 1_980_000, 22_000]),
    ] {
        assert_off_quote(&models, id, prices, 0, None, &[("12:00", "18:00")]);
    }
    let mismatched = ollama.replace("deepseek-v4-pro (Off-Peak)", "beam (Off-Peak)");
    let source = parse_manifest(include_str!("../../../plugins/ollama-cloud/plugin.toml"))
        .unwrap()
        .pricing
        .unwrap();
    assert!(matches!(
        extract(
            &source.source[0],
            mismatched.as_bytes(),
            jiff::civil::date(2026, 12, 22)
        ),
        Err(SourceError::MissingRequired)
    ));

    let opencode = format!(
        "<h1>Console models</h1><h2>Pricing</h2>{}",
        table(
            &["Model", "Input", "Output", "Cached Read", "Cached Write"],
            &[
                &["Claude Sonnet 5.5", "$2.00", "$10.00", "$0.10", "$2.50"],
                &["Gemini Helium", "$1.50", "$7.50", "$0.075", "-"],
            ]
        )
    );
    assert_quote(
        &prices!("opencode", &opencode),
        "opencode/claude-sonnet-5-5",
        2_000_000,
        10_000_000,
        Some(100_000),
    );
}

#[test]
fn origin_markdown_and_small_embedded_shapes_keep_exact_amounts() {
    let anth = "| Claude Sonnet 5.5 | $2 / MTok | $2.50 / MTok | $4 / MTok | $0.10 / MTok<sup>2</sup> | $10 / MTok |\n| Claude Fable 5.2 | $8 / MTok | $10 / MTok | $16 / MTok | $0.20 / MTok | $40 / MTok |";
    assert_quote(
        &prices!("claude-code", anth),
        "claude-sonnet-5-5",
        2_000_000,
        10_000_000,
        Some(100_000),
    );
    let openai = "### Standard pricing data\n| Model | Short context input | Short context output | Short context cached input | Short context 30m write | Long context input | Long context output | Long context cached input | Long context 30m write |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n| gpt-6.3-astra | $8 | $40 | $0.40 | $10 | $16 | $60 | $0.8 | $20 |\n\n| Model | Input | Output | Cached input |\n| --- | --- | --- | --- |\n| gpt-5.4-mini | $0.75 | $4.50 | $0.075 |";
    let models = prices!("codex", openai);
    assert_quote(
        &models,
        "gpt-6.3-astra",
        8_000_000,
        40_000_000,
        Some(400_000),
    );
    assert_eq!(
        models
            .iter()
            .find(|v| v.id == "gpt-6.3-astra")
            .unwrap()
            .groups[0]
            .tiers[0]
            .prompt_max,
        Some(272_000)
    );
    let kimi = r#"[[jsx(link,{children:`kimi-k3.1-pro`}),`$2.00 / MTok`,`$10.00 / MTok`,`$0.20 / MTok`,`$2.00 / MTok`,`$4.00 / MTok`],[`kimi-k2.7-code`,`$0.95 / MTok`,`$4.00 / MTok`,`$0.19 / MTok`]]"#;
    assert_quote(
        &prices!("kimi-code", kimi),
        "kimi-k2.7-code",
        950_000,
        4_000_000,
        Some(190_000),
    );
    let minimax = include_str!("../../../plugins/minimax-coding/fixtures/pricing/resale.md");
    let models = prices!("minimax-coding", minimax);
    assert_quote(&models, "minimax-m4", 800_000, 3_100_000, Some(50_000));
    assert!(quote(&models, "minimax-m4").groups[0].schedule.is_none());
    let resale = "minimax/deepseek-v4.1-flash-1214";
    assert_quote(&models, resale, 300_000, 1_200_000, Some(6_000));
    assert_off_quote(
        &models,
        resale,
        [150_000, 600_000, 3_000],
        480,
        Some("cn"),
        &[("09:00", "12:00"), ("14:00", "18:00")],
    );
    assert!(
        quote(&models, resale)
            .matches
            .iter()
            .all(|name| name.starts_with("minimax/"))
    );
    let zai = r#"### Latest Models
| Model | Input | Cached Input | Output |
| :- | :- | :- | :- |
| GLM-5.4 | \$1.4 | \$0.26 | \$4.4 |
| GLM-5.3-Flash | \$0.15 | \$0.03 | \$0.50 |"#;
    assert_quote(
        &prices!("zcode", zai),
        "glm-5.4",
        1_400_000,
        4_400_000,
        Some(260_000),
    );
    let xai = "## Models\n| Model | Input / 1M tokens | Cached input / 1M tokens | Output / 1M tokens |\n| --- | --- | --- | --- |\n| grok-4.7 (< 200k prompt tokens) | $2 | $0.50 | $6 |\n| grok-4.7 (≥ 200k prompt tokens) | $4 | $1 | $12 |\n| grok-4.6 (< 200k prompt tokens) | $2 | $0.50 | $6 |\n| grok-4.6 (≥ 200k prompt tokens) | $4 | $1 | $12 |";
    let models = prices!("grok-build", xai);
    assert_quote(&models, "grok-4.7", 2_000_000, 6_000_000, Some(500_000));
    assert_eq!(models[0].groups[0].tiers[0].prompt_max, Some(199_999));
    let ds = include_str!("../../../plugins/deepseek/fixtures/pricing/current.md");
    let models = prices!("deepseek", ds);
    assert_eq!(models, prices!("deepseek-harness", ds));
    for id in ["deepseek-v4.1-flash-1214", "deepseek-v4-flash"] {
        assert_quote(&models, id, 300_000, 1_200_000, Some(6_000));
        assert_off_quote(
            &models,
            id,
            [150_000, 600_000, 3_000],
            480,
            Some("cn"),
            &[("09:00", "12:00"), ("14:00", "18:00")],
        );
    }
    assert_quote(
        &models,
        "deepseek-v4-pro-0813",
        1_320_000,
        3_960_000,
        Some(44_000),
    );
    assert_off_quote(
        &models,
        "deepseek-v4-pro-0813",
        [660_000, 1_980_000, 22_000],
        480,
        Some("cn"),
        &[("09:00", "12:00"), ("14:00", "18:00")],
    );
}

#[test]
fn gateway_schedule_drift_does_not_turn_off_peak_into_a_flat_quote() {
    let router = include_str!("../../../plugins/openrouter/fixtures/pricing/models.json");
    let mut body: serde_json::Value = serde_json::from_str(router).unwrap();
    body["data"][2]["pricing"]["overrides"][2]["utc_end"] = 401.into();
    let models = prices!("openrouter", &body.to_string());
    assert!(
        models
            .iter()
            .all(|row| row.id != "openrouter/deepseek/deepseek-v4-pro-0813")
    );
    assert_eq!(models.len(), 3);
    // Independent models remain covered, even if the two DeepSeek slots no longer match.
    assert_quote(
        &models,
        "openrouter/meta/muse-glimmer-1.5",
        300_000,
        1_200_000,
        Some(40_000),
    );
    body["data"][2]["pricing"]["overrides"][2]["utc_end"] = 400.into();
    body["data"][2]["pricing"]["overrides"][4]["prompt"] = "1.51e-6".into();
    let spec = parse_manifest(include_str!("../../../plugins/openrouter/plugin.toml"))
        .unwrap()
        .pricing
        .unwrap();
    assert!(matches!(
        extract(
            &spec.source[0],
            body.to_string().as_bytes(),
            jiff::civil::date(2026, 12, 22)
        ),
        Err(SourceError::Structure(_))
    ));
}

fn gemini_flat(id: &str, free: &str, input: &str, output: &str, hit: &str) -> String {
    format!(
        r#"## Gemini {{#{id}}}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;{free}&lt;/th&gt;&lt;th&gt;{input}&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price (including thinking tokens)&lt;/td&gt;&lt;td&gt;{free}&lt;/td&gt;&lt;td&gt;{output}&lt;/td&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Context caching price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;{hit}&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
    )
}

fn gemini_required_models() -> String {
    gemini_flat(
        "gemini-4-carbon",
        "Not available",
        "$4.00",
        "$20.00",
        "$0.20",
    ) + &gemini_flat("gemini-4-neon", "Not available", "$3.00", "$15.00", "$0.15")
        + &gemini_flat(
            "gemini-helium",
            "Free of charge",
            "$1.50",
            "$7.50",
            "$0.075 Implicit caching only (explicit caching is not supported).",
        )
        + &gemini_flat(
            "gemini-4-hydrogen",
            "Free of charge",
            "$1.50",
            "$7.50",
            "$0.075",
        )
        + &gemini_flat(
            "gemini-3.5-flash-lite",
            "Free of charge",
            "$0.30 (text / image / video / audio)",
            "$2.50",
            "$0.03\n$1.00 / 1,000,000 tokens per hour (storage price)",
        )
}

#[test]
fn escaped_html_pricing_uses_only_published_international_and_paid_tables() {
    let tiered = r#"## Gemini 3.1 Pro Preview {#gemini-3.1-pro-preview}

*[`gemini-3.1-pro-preview`](/docs/models/gemini-3.1-pro-preview#customtools)*

Standard

&lt;table&gt;
&lt;thead&gt;&lt;tr&gt;&lt;th&gt;Feature&lt;/th&gt;&lt;th&gt;Free Tier&lt;/th&gt;&lt;th&gt;Paid Tier, per 1M tokens in USD&lt;/th&gt;&lt;/tr&gt;&lt;/thead&gt;
&lt;tbody&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$2.00, prompts &lt;= 200k tokens
$4.00, prompts &gt; 200k tokens&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price (including thinking tokens)&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$12.00, prompts &lt;= 200k tokens
$18.00, prompts &gt; 200k&lt;/td&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Context caching price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$0.20, prompts &lt;= 200k tokens
$0.40, prompts &gt; 200k
$4.50 / 1,000,000 tokens per hour (storage price)&lt;/td&gt;&lt;/tr&gt;
&lt;/tbody&gt;
&lt;/table&gt;
"#;
    let scheduled = gemini_flat(
        "gemini-3.8-flash",
        "Free of charge",
        "$0.75 through December 31, 2026.\n$1.50 starting January 1, 2027.",
        "$3.75 through December 31, 2026.\n$7.50 starting January 1, 2027.",
        "$0.075 through December 31, 2026.\n$0.15 starting January 1, 2027.",
    );
    let audio_and_image = gemini_flat(
        "gemini-tts-demo",
        "Free of charge",
        "$0.50 (text)",
        "$10.00 (audio)",
        "Not available",
    ) + &gemini_flat(
        "gemini-image-demo",
        "Not available",
        "$0.50 (text/image)",
        "$3.00 (text and thinking)\n$60.00 (images)",
        "Not available",
    );
    let google = gemini_required_models()
        + &gemini_flat(
            "gemini-next-text",
            "Not available",
            "$0.25 (text / image / video)\n$0.50 (audio)",
            "$1.50",
            "$0.025 (text / image / video)\n$0.05 (audio)\n$1.00 / 1,000,000 tokens per hour (storage price)",
        )
        + tiered
        + &scheduled
        + &audio_and_image;
    let models = prices!("gemini-cli", &google);
    assert_eq!(models, prices!("antigravity", &google));
    assert_eq!(models.len(), 7);
    assert_quote(&models, "gemini-helium", 1_500_000, 7_500_000, Some(75_000));
    assert_quote(
        &models,
        "gemini-3.5-flash-lite",
        300_000,
        2_500_000,
        Some(30_000),
    );
    assert_quote(
        &models,
        "gemini-next-text",
        250_000,
        1_500_000,
        Some(25_000),
    );
    let pro = models
        .iter()
        .find(|row| row.id == "gemini-3.1-pro-preview")
        .expect("gemini-3.1-pro-preview");
    let tiers = &pro.groups[0].tiers;
    assert_eq!(tiers.len(), 2);
    assert_eq!(
        (
            tiers[0].prompt_max,
            tiers[0].input,
            tiers[0].output,
            tiers[0].cache_read
        ),
        (
            Some(200_000),
            Some(2_000_000),
            Some(12_000_000),
            Some(200_000)
        )
    );
    assert_eq!(
        (
            tiers[1].prompt_max,
            tiers[1].input,
            tiers[1].output,
            tiers[1].cache_read
        ),
        (None, Some(4_000_000), Some(18_000_000), Some(400_000))
    );
    for excluded in ["gemini-3.8-flash", "gemini-tts-demo", "gemini-image-demo"] {
        assert!(
            models.iter().all(|row| row.id != excluded),
            "{excluded} 不应被提取"
        );
    }
    let qwen = r#"<Tab title="Singapore">
<table><tr><td>qwen4-max </td><td>International</td><td>Non-thinking and thinking modes</td><td>0\<Token≤1M</td><td>\$1.5</td><td>\$4.5</td></tr>
<tr><td>qwen3.8-max </td><td>International</td><td>Non-thinking and thinking modes</td><td>0\<Token≤1M</td><td>\$2</td><td>\$6</td></tr></table></Tab>"#;
    assert_quote(
        &prices!("qoder-cn", qwen),
        "qwen3.8-max",
        2_000_000,
        6_000_000,
        None,
    );
    let sense = "The model's API is priced at US$0.15 per million input tokens and US$0.60 per million output tokens, with cached input tokens priced at US$0.015 per million tokens.";
    assert_quote(
        &prices!("raccoon-work", sense),
        "sensenova-6.9-flash",
        150_000,
        600_000,
        Some(15_000),
    );
}

#[test]
fn google_pricing_guards_headings_sections_caching_thresholds_and_required_models() {
    let body = gemini_required_models()
        // ### 锚点不得被当成模型标题
        + r#"### Notes {#notes}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$1.00&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;th&gt;$2.00&lt;/th&gt;&lt;/tr&gt;
&lt;/table&gt;
### Notes Valid {#notes-valid}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$1.00&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.00&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
        // 标题与 Standard 之间有普通 ### 及更深标题时仍可提取
        + r#"## Gemini With Subheading {#gemini-with-sub}

### Overview
Details about this model.

#### Capabilities
Text and multimodal input.

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Free of charge&lt;/th&gt;&lt;th&gt;$0.40&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Free of charge&lt;/td&gt;&lt;td&gt;$1.60&lt;/td&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Context caching price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;Free of charge&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
        // 页面上确实没有缓存行（表尾或其他特性行紧随输出行）时仍可提取
        + r#"## Gemini No Cache End {#gemini-no-cache-end}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.60&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.40&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini No Cache Grounding {#gemini-no-cache-grounding}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.70&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.80&lt;/td&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Grounding with Google Search&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$35 / 1,000 requests&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
        // 不跨二级标题：无 Standard 表的模型不得吃掉下一节模型的价格
        + r#"## Gemini Empty Section {#gemini-empty-section}

Coming soon.

## Gemini Next Section {#gemini-next-section}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.80&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$3.20&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
        // 缩进的二级标题同样终止当前模型小节
        + r#"## Gemini Indented Next Empty {#gemini-indented-next-empty}

Coming soon.

  ## Gemini Indented Next Target {#gemini-indented-next-target}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.90&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$3.60&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
        // Batch / Flex / Priority 小节不得当成 Standard（含缩进、粗体强调与 HTML 标题）
        + r#"## Gemini Batch Only {#gemini-batch-only}

### Batch

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.50&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.50&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Indented Batch {#gemini-indented-batch}

  ### Batch

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.50&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.50&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Bold Batch {#gemini-bold-batch}

### **Batch**

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.50&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.50&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Html Batch {#gemini-html-batch}

<h3>Batch</h3>

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.50&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.50&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Flex Prose {#gemini-flex-prose}

### Flex

50% discount from Standard
&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$0.50&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$2.50&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Priority Only {#gemini-priority-only}

### Priority

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$2.00&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$8.00&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
        // 仅缓存单元格含未来价时整个模型不提取（含 Implicit 与存储价后缀跨行未来价、分档缓存未来价）
        + &gemini_flat(
            "gemini-cache-future",
            "Free of charge",
            "$1.00",
            "$5.00",
            "$0.10 through December 31, 2026.\n$0.20 starting January 1, 2027.",
        )
        + &gemini_flat(
            "gemini-cache-implicit-future",
            "Free of charge",
            "$1.00",
            "$5.00",
            "$0.10 Implicit caching only (explicit caching is not supported).\n$0.15 starting January 1, 2027.",
        )
        + &gemini_flat(
            "gemini-cache-storage-future",
            "Free of charge",
            "$1.00",
            "$5.00",
            "$0.10\n$1.00 / 1,000,000 tokens per hour (storage price)\n$0.15 starting January 1, 2027.",
        )
        + r#"## Gemini Tier Cache Future {#gemini-tier-cache-future}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$2.00, prompts &lt;= 200k tokens
$4.00, prompts &gt; 200k tokens&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$12.00, prompts &lt;= 200k tokens
$18.00, prompts &gt; 200k&lt;/td&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Context caching price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$0.20, prompts &lt;= 200k tokens
$0.40, prompts &gt; 200k
$4.50 / 1,000,000 tokens per hour (storage price)
$0.30 starting January 1, 2027.&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#
        // 分档阈值不一致或非 200k 时整个模型不提取
        + r#"## Gemini Tier Mismatch Input {#gemini-tier-mismatch-input}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$2.00, prompts &lt;= 200k tokens
$4.00, prompts &gt; 256k tokens&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$12.00, prompts &lt;= 200k tokens
$18.00, prompts &gt; 200k&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Tier Mismatch Output {#gemini-tier-mismatch-output}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$2.00, prompts &lt;= 200k tokens
$4.00, prompts &gt; 200k tokens&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$12.00, prompts &lt;= 128k tokens
$18.00, prompts &gt; 128k&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Tier Mismatch Cache {#gemini-tier-mismatch-cache}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$2.00, prompts &lt;= 200k tokens
$4.00, prompts &gt; 200k tokens&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$12.00, prompts &lt;= 200k tokens
$18.00, prompts &gt; 200k&lt;/td&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Context caching price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$0.20, prompts &lt;= 200k tokens
$0.40, prompts &gt; 128k&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;

## Gemini Tier Other Limit {#gemini-tier-other-limit}

Standard

&lt;table&gt;
&lt;tr&gt;&lt;th&gt;Input price&lt;/th&gt;&lt;th&gt;Not available&lt;/th&gt;&lt;th&gt;$2.00, prompts &lt;= 128k tokens
$4.00, prompts &gt; 128k tokens&lt;/th&gt;&lt;/tr&gt;
&lt;tr&gt;&lt;td&gt;Output price&lt;/td&gt;&lt;td&gt;Not available&lt;/td&gt;&lt;td&gt;$12.00, prompts &lt;= 128k tokens
$18.00, prompts &gt; 128k&lt;/td&gt;&lt;/tr&gt;
&lt;/table&gt;
"#;

    let models = prices!("gemini-cli", &body);
    assert_eq!(models, prices!("antigravity", &body));
    assert_quote(&models, "gemini-helium", 1_500_000, 7_500_000, Some(75_000));
    assert_quote(
        &models,
        "gemini-3.5-flash-lite",
        300_000,
        2_500_000,
        Some(30_000),
    );
    assert_quote(&models, "gemini-with-sub", 400_000, 1_600_000, None);
    assert_quote(&models, "gemini-no-cache-end", 600_000, 2_400_000, None);
    assert_quote(
        &models,
        "gemini-no-cache-grounding",
        700_000,
        2_800_000,
        None,
    );
    assert_quote(&models, "gemini-next-section", 800_000, 3_200_000, None);
    assert_eq!(models.len(), 9);
    for excluded in [
        "notes",
        "notes-valid",
        "gemini-empty-section",
        "gemini-indented-next-empty",
        "gemini-indented-next-target",
        "gemini-batch-only",
        "gemini-indented-batch",
        "gemini-bold-batch",
        "gemini-html-batch",
        "gemini-flex-prose",
        "gemini-priority-only",
        "gemini-cache-future",
        "gemini-cache-implicit-future",
        "gemini-cache-storage-future",
        "gemini-tier-cache-future",
        "gemini-tier-mismatch-input",
        "gemini-tier-mismatch-output",
        "gemini-tier-mismatch-cache",
        "gemini-tier-other-limit",
    ] {
        assert!(
            models.iter().all(|row| row.id != excluded),
            "{excluded} 不应被提取"
        );
    }

    // 缺少必需模型（如 gemini-4-carbon）时报错
    let missing_required =
        gemini_flat("gemini-4-neon", "Not available", "$3.00", "$15.00", "$0.15")
            + &gemini_flat(
                "gemini-helium",
                "Free of charge",
                "$1.50",
                "$7.50",
                "$0.075",
            )
            + &gemini_flat(
                "gemini-4-hydrogen",
                "Free of charge",
                "$1.50",
                "$7.50",
                "$0.075",
            )
            + &gemini_flat(
                "gemini-3.5-flash-lite",
                "Free of charge",
                "$0.30",
                "$2.50",
                "$0.03",
            );
    for manifest_src in [
        include_str!("../../../plugins/gemini-cli/plugin.toml"),
        include_str!("../../../plugins/antigravity/plugin.toml"),
    ] {
        let manifest = parse_manifest(manifest_src).unwrap();
        let err = extract(
            &manifest.pricing.unwrap().source[0],
            missing_required.as_bytes(),
            jiff::civil::date(2026, 12, 22),
        )
        .unwrap_err();
        assert!(
            matches!(err, SourceError::MissingRequired),
            "缺少必需模型应报 MissingRequired，实际为：{err}"
        );
    }
}

#[test]
fn qoder_global_prices_match_named_models_and_cutovers() {
    let manifest = parse_manifest(include_str!("../../../plugins/qoder-cn/plugin.toml")).unwrap();
    let global =
        pricing::parse_price_table(include_str!("../../pricing/data/prices.json")).unwrap();
    let mut matcher = pricing::PriceMatcher::new(std::sync::Arc::new(global.clone()));
    matcher
        .add_maps(&manifest.plugin.id, &manifest.pricing.unwrap().model_map)
        .unwrap();
    for (alias, from, input, output, read) in [
        ("dfmodel", "2026-09-10T04:00:00Z", 300000, 1200000, 6000),
        (
            "mmodel_latest",
            "2026-12-04T16:00:00Z",
            800000,
            3100000,
            50000,
        ),
    ] {
        assert!(
            matcher
                .resolve(&manifest.plugin.id, alias, jiff::Timestamp::MIN)
                .is_none()
        );
        let hit = matcher
            .resolve(&manifest.plugin.id, alias, from.parse().unwrap())
            .unwrap();
        assert_quote(&global.models, &hit.model.id, input, output, Some(read));
    }
    assert!(manifest.plugin.prices_json.is_none());
    for (alias, id, input, output, read, write) in [
        (
            "qmodel_latest",
            "qwen4-max",
            1_500_000,
            4_500_000,
            75_000,
            None,
        ),
        (
            "qfmodel",
            "qwen3.8-flash",
            150_000,
            470_000,
            16_000,
            Some(200_000),
        ),
    ] {
        let hit = matcher
            .resolve(&manifest.plugin.id, alias, jiff::Timestamp::MIN)
            .unwrap();
        assert_eq!(hit.model.id, id);
        assert!(!hit.is_estimated());
        assert_quote(&global.models, id, input, output, Some(read));
        assert_eq!(hit.model.groups[0].tiers[0].cache_write_5m, write);
    }
    assert_off_quote(
        &global.models,
        "deepseek-v4.1-flash-1214",
        [150_000, 600_000, 3_000],
        480,
        Some("cn"),
        &[("09:00", "12:00"), ("14:00", "18:00")],
    );
}

#[test]
fn command_code_extracts_tiers_schedule_rewrites_and_excludes_deals() {
    let payload = r#"{"rows":[
        {"id":"claude-opus-5-6","tiers":[{"label":"Standard","rates":{"input":10,"output":30,"cacheRead":1,"cacheWrite":12.5}}]},
        {"id":"gpt-6.3-astra","tiers":[{"label":"Standard","context":"≤ 272K","rates":{"input":2,"output":8,"cacheRead":0.2},"listRates":"$33:props:rows:1:tiers:0:listRates"},{"label":"Long","context":"> 272K","rates":{"input":4,"output":16,"cacheRead":0.4}}]},
        {"id":"demo-three-tier","tiers":[{"label":"Short","context":"≤ 128K","rates":{"input":1,"output":3,"cacheRead":0.1}},{"label":"Medium","context":"≤ 256K","rates":{"input":2,"output":6,"cacheRead":0.2}},{"label":"Long","context":"> 256K","rates":{"input":4,"output":12,"cacheRead":0.4}}]},
        {"id":"demo-peak-model","tiers":[{"label":"Off-peak","rates":{"input":0.5,"output":1.5,"cacheRead":0.05}}],"timeOfDay":{"windows":"01–04 & 06–10 UTC, Mon–Fri","peak":{"input":1,"output":3,"cacheRead":0.1}}},
        {"id":"demo-deal-model","deal":{"discountPercent":50},"tiers":[{"label":"Promo","rates":{"input":0.1,"output":0.2}}]},
        {"id":"qwen-3.8-max","tiers":[{"label":"Standard","rates":{"input":1.2,"output":4.8,"cacheRead":0.12}}]}
    ]}"#;
    let escaped = payload
        .lines()
        .map(str::trim)
        .collect::<String>()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let body = format!(r#"self.__next_f.push([1,"33:[\"$\",\"$L1\",null,{escaped}]\n"])"#);
    let models = prices!("command-code", &body);
    assert_eq!(models.len(), 5);
    assert!(models.iter().all(|m| !m.id.contains("deal")));

    assert_quote(
        &models,
        "command-code/claude-opus-5-6",
        10_000_000,
        30_000_000,
        Some(1_000_000),
    );
    assert_eq!(
        quote(&models, "command-code/claude-opus-5-6").groups[0].tiers[0].cache_write_5m,
        Some(12_500_000)
    );

    let two_tier = &quote(&models, "command-code/gpt-6.3-astra").groups[0].tiers;
    assert_eq!(two_tier.len(), 2);
    assert_eq!(two_tier[0].prompt_max, Some(272_000));
    assert_eq!(two_tier[0].input, Some(2_000_000));
    assert_eq!(two_tier[1].prompt_max, None);
    assert_eq!(two_tier[1].input, Some(4_000_000));

    let three_tier = &quote(&models, "command-code/demo-three-tier").groups[0].tiers;
    assert_eq!(three_tier.len(), 3);
    assert_eq!(three_tier[0].prompt_max, Some(128_000));
    assert_eq!(three_tier[0].input, Some(1_000_000));
    assert_eq!(three_tier[1].prompt_max, Some(256_000));
    assert_eq!(three_tier[1].input, Some(2_000_000));
    assert_eq!(three_tier[2].prompt_max, None);
    assert_eq!(three_tier[2].input, Some(4_000_000));

    assert_quote(
        &models,
        "command-code/demo-peak-model",
        1_000_000,
        3_000_000,
        Some(100_000),
    );
    assert_off_quote(
        &models,
        "command-code/demo-peak-model",
        [500_000, 1_500_000, 50_000],
        0,
        None,
        &[("01:00", "04:00"), ("06:00", "10:00")],
    );

    assert_quote(
        &models,
        "command-code/qwen3.8-max",
        1_200_000,
        4_800_000,
        Some(120_000),
    );

    let matcher = pricing::PriceMatcher::new(std::sync::Arc::new(pricing::PriceTable { models }));
    let usage = |model: &str, ts: &str, input: u64| model::UsageRecord {
        plugin_id: "command-code".into(),
        stream_id: "sessions".into(),
        dedup: [0; 32],
        dedup_parts: Vec::new(),
        ts: ts.parse().unwrap(),
        model: model.into(),
        effort: None,
        provider: None,
        service_tier: model::ServiceTier::Standard,
        session: None,
        session_title: None,
        cwd: None,
        subagent: false,
        granularity: model::Granularity::Request,
        tokens: model::TokenCounts {
            input,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 0,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    };

    let low = pricing::calculate(
        &usage(
            "command-code/gpt-6.3-astra",
            "2026-12-28T05:00:00Z",
            272_000,
        ),
        &matcher,
    )
    .unwrap();
    assert_eq!(low.tier, 0);
    assert_eq!(low.cost.nano, 544_000_000);

    let high = pricing::calculate(
        &usage(
            "command-code/gpt-6.3-astra",
            "2026-12-28T05:00:00Z",
            272_001,
        ),
        &matcher,
    )
    .unwrap();
    assert_eq!(high.tier, 1);
    assert_eq!(high.cost.nano, 1_088_004_000);

    let peak = pricing::calculate(
        &usage(
            "command-code/demo-peak-model",
            "2026-12-28T02:00:00Z",
            1_000_000,
        ),
        &matcher,
    )
    .unwrap();
    assert_eq!(peak.cost.nano, 1_000_000_000);

    let off_peak = pricing::calculate(
        &usage(
            "command-code/demo-peak-model",
            "2026-12-28T05:00:00Z",
            1_000_000,
        ),
        &matcher,
    )
    .unwrap();
    assert_eq!(off_peak.cost.nano, 500_000_000);
}
