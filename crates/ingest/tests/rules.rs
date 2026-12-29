use std::path::Path;

use ingest::{FileContext, Item, Output, StreamRunner};
use model::{Currency, DuplicatePolicy, Granularity, Money, ServiceTier, Unit};
use plugin::{FileInfo, parse_manifest};
use serde_json::{Value, json};

const MANIFEST: &str = r#"
[plugin]
api_version = 1
id = "example"
name = "Example"
version = "1.0.0"
kind = "agent"
homepage = "https://example.com"

[[stream]]
id = "events"
globs = ["*.jsonl"]
format = "jsonl"
"#;

const EMIT: &str = r#"
[stream.rule.emit]
timestamp = { const = 1700000000, time = "unix_s" }
model = { const = "example-orbit" }
dedup = [{ path = "/id" }]
input = { const = 6 }
output = { const = 2 }
"#;

fn runner(rules: &str) -> StreamRunner {
    let manifest = parse_manifest(&format!("{MANIFEST}{rules}")).expect("虚构清单可解析");
    StreamRunner::new(&manifest.plugin.id, &manifest.stream[0]).expect("可创建规则执行器")
}

fn file() -> FileInfo<'static> {
    FileInfo {
        path: Path::new("example/events.jsonl"),
        relative: Path::new("events.jsonl"),
    }
}

#[test]
fn session_info_joins_context_without_storing_prompt_in_checkpoint_or_diagnostics() {
    let runner = runner(&format!(
        r#"
[[stream.rule]]
when = [{{path="/kind",eq="header"}}]
set = {{ s = {{path="/sid"}} }}
[[stream.rule]]
when = [{{path="/kind",eq="user"}},{{not={{path="/text",matches="^<"}}}}]
[stream.rule.session_info]
session = {{ctx="s"}}
prompt = {{path="/text"}}
[[stream.rule]]
when = [{{path="/kind",eq="work"}}]
{EMIT}
[stream.rule.session_info]
session = {{ctx="s"}}
title = {{path="/label"}}
parent = {{path="/parent"}}
time = {{const=1700000000,time="unix_s"}}
"#
    ));
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    for value in [
        json!({"kind":"header","sid":"example-session"}),
        json!({"kind":"user","text":"<fixture>injected"}),
        json!({"kind":"user","text":"  abcdef\r\n  ghijk 🪁 fixture-only-tail"}),
        json!({"kind":"work","id":"r","parent":"p","label":"fictional title longer than twelve"}),
    ] {
        runner.process(&item(&value, None), file(), &mut ctx, &mut out);
    }
    assert_eq!(
        (out.records.len(), out.session_info.len(), out.bad_records),
        (1, 2, 0)
    );
    assert_eq!(
        out.session_info[0].prompt.as_deref(),
        Some("abcdef ghijk 🪁 fixture-only-tail")
    );
    let label = &out.session_info[1];
    assert_eq!(label.session, "example-session");
    assert_eq!(label.plugin_id, "example");
    assert_eq!(label.parent.as_deref(), Some("p"));
    assert_eq!(label.time.unwrap().as_second(), 1_700_000_000);
    assert_eq!(
        label.title.as_deref(),
        Some("fictional title longer than twelve")
    );
    assert!(
        !serde_json::to_string(&ctx.to_state())
            .unwrap()
            .contains("abcdef")
    );
    let mut out = Output::default();
    runner.process(
        &item(
            &json!({"kind":"work","id":"r2","label":{"private-text":"never show"}}),
            None,
        ),
        file(),
        &mut ctx,
        &mut out,
    );
    assert_eq!((out.records.len(), out.bad_records), (1, 0));
    assert_eq!(out.last_error.as_deref(), Some("Type: session_info.title"));
}

#[test]
fn invalid_each_in_a_metadata_only_rule_is_not_a_failed_usage_record() {
    let runner = runner(
        r#"
[[stream.rule]]
each={path="/entries"}
[stream.rule.session_info]
session={const="fictional-session"}
title={item="/label"}
"#,
    );
    let mut out = Output::default();
    runner.process(
        &item(&json!({"entries":false}), None),
        file(),
        &mut FileContext::default(),
        &mut out,
    );
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.last_error.as_deref(), Some("Type: each.path"));
}

#[test]
fn even_indirect_prompt_context_only_checkpoints_the_preview_before_usage_exists() {
    let runner = runner(
        r#"
[[stream.rule]]
when = [{path="/kind",eq="user"}]
set = { raw = {path="/text"}, session = {path="/id"} }
[[stream.rule]]
when = [{path="/kind",eq="link"}]
set = { next = {first=[{ctx="raw"}]} }
[[stream.rule]]
when = [{path="/kind",eq="emit"}]
[stream.rule.session_info]
session={ctx="session"}
prompt={ctx="next"}
"#,
    );
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    let prefix = "一二三四五六七八九🪁".repeat(6);
    let preview = format!("{prefix}…");
    let secret = format!("   {prefix}   {}", "fixture-private".repeat(180));
    runner.process(
        &item(
            &json!({"kind":"user","text":secret,"id":"keep-this-session-id-unabridged"}),
            None,
        ),
        file(),
        &mut ctx,
        &mut out,
    );
    assert_eq!(out.bad_records, 0);
    assert_eq!(ctx.vars["raw"], json!(preview));
    let checkpoint = ctx.to_state();
    assert!(
        !serde_json::to_string(&checkpoint)
            .unwrap()
            .contains("fixture-private")
    );
    let mut resumed = FileContext::from_state(&checkpoint).unwrap();
    for kind in ["link", "emit"] {
        runner.process(
            &item(&json!({"kind":kind}), None),
            file(),
            &mut resumed,
            &mut out,
        );
    }
    assert_eq!(out.session_info.len(), 1);
    assert_eq!(
        out.session_info[0].session,
        "keep-this-session-id-unabridged"
    );
    assert_eq!(
        out.session_info[0].prompt.as_deref(),
        Some(preview.as_str())
    );
    assert!(
        !serde_json::to_string(&resumed.to_state())
            .unwrap()
            .contains("fixture-private")
    );
}

fn item<'a>(value: &'a Value, raw: Option<&'a [u8]>) -> Item<'a> {
    Item {
        value,
        raw,
        end_offset: 0,
        cursor: None,
    }
}

#[test]
fn all_matching_rules_run_in_order_and_keep_dedup_policy() {
    let runner = runner(&format!(
        r#"
granularity = "aggregate"
[[stream.rule]]
set = {{ name = {{ path = "/name" }} }}
{EMIT}
[[stream.rule]]
when = [{{ ctx = "name", exists = true }}]
on_duplicate = "replace"
[stream.rule.emit]
timestamp = {{ const = 1700000000, time = "unix_s" }}
model = {{ ctx = "name" }}
dedup = [{{ path = "/id" }}]
input = {{ const = 8 }}
output = {{ const = 3 }}
service_tier = {{ const = "priority" }}
subagent = {{ const = true }}
reported_cost = {{ const = "0.000000123" }}
"#
    ));
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    let value = json!({"id": "example-request", "name": "example-comet"});
    runner.process(&item(&value, None), file(), &mut ctx, &mut out);
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.records.len(), 2);
    let (first, first_policy) = &out.records[0];
    let (second, second_policy) = &out.records[1];
    assert_eq!(first.model, "example-orbit");
    assert_eq!(second.model, "example-comet");
    assert_eq!(first.dedup, second.dedup);
    assert_eq!(*first_policy, DuplicatePolicy::Ignore);
    assert_eq!(*second_policy, DuplicatePolicy::Replace);
    assert_eq!(first.granularity, Granularity::Aggregate);
    assert_eq!(first.service_tier, ServiceTier::Standard);
    assert_eq!(second.service_tier, ServiceTier::Priority);
    assert!(!first.subagent);
    assert!(second.subagent);
    assert_eq!(
        second.reported_cost,
        Some(Money {
            nano: 123,
            currency: Currency::Usd
        })
    );
    let mut repeated = Output::default();
    runner.process(&item(&value, None), file(), &mut ctx, &mut repeated);
    assert_eq!(repeated.records, out.records);
}

#[test]
fn resumes_file_context_and_delta_without_sharing_between_files() {
    let runner = runner(
        r#"
[[stream.rule]]
when = [{ path = "/kind", eq = "header" }]
set = { name = { path = "/model" } }

[[stream.rule]]
when = [{ path = "/kind", eq = "usage" }]
[stream.rule.emit]
timestamp = { const = 1700000000, time = "unix_s" }
model = { ctx = "name" }
dedup = [{ path = "/id" }]
input = { first = [{ path = "/single" }, { delta = { path = "/total" } }] }
output = { const = 2 }
"#,
    );
    let mut ctx = FileContext::default();
    let mut first = Output::default();
    for value in [
        json!({"kind": "header", "model": "example-comet"}),
        json!({"kind": "usage", "id": 1, "total": 21, "single": 4}),
        json!({"kind": "usage", "total": 25}),
    ] {
        runner.process(&item(&value, None), file(), &mut ctx, &mut first);
    }
    assert_eq!(first.records[0].0.tokens.input, 4);
    assert_eq!(first.bad_records, 1);
    let saved = ctx.to_state();
    let last = json!({"kind": "usage", "id": 3, "total": 30});
    let mut separate = Output::default();
    runner.process(
        &item(&last, None),
        file(),
        &mut FileContext::default(),
        &mut separate,
    );
    assert_eq!(separate.bad_records, 1);
    assert!(separate.records.is_empty());

    let mut resumed_ctx = FileContext::from_state(&saved).expect("可从文件状态恢复");
    let mut resumed = Output::default();
    runner.process(&item(&last, None), file(), &mut resumed_ctx, &mut resumed);
    assert_eq!(resumed.bad_records, 0);
    assert_eq!(resumed.records[0].0.model, "example-comet");
    assert_eq!(resumed.records[0].0.tokens.input, 5);

    let mut invalid = saved;
    invalid.insert("delta".into(), json!(null));
    assert!(FileContext::from_state(&invalid).is_err());

    let doc_manifest = parse_manifest(&format!(
        "{}\nrecords = \"\"\ndocument_context = {{ a_name = {{ path = \"/name\" }}, b_value = {{ path = \"/value\" }} }}\n[[stream.rule]]\n{EMIT}",
        MANIFEST.replace("\"jsonl\"", "\"json\"")
    ))
    .expect("虚构文档清单可解析");
    let doc_runner = StreamRunner::new(&doc_manifest.plugin.id, &doc_manifest.stream[0])
        .expect("可创建文档规则执行器");
    let before = resumed_ctx.to_state();
    let invalid_doc = json!({"name": "example-other", "value": []});
    assert!(
        doc_runner
            .document_context(&invalid_doc, &mut resumed_ctx, file())
            .is_err()
    );
    assert_eq!(resumed_ctx.to_state(), before);
    let valid_doc = json!({"name": "example-other", "value": 12});
    doc_runner
        .document_context(&valid_doc, &mut resumed_ctx, file())
        .expect("可初始化文档上下文");
    assert_eq!(resumed_ctx.vars["a_name"], json!("example-other"));
    assert_eq!(resumed_ctx.vars["b_value"], json!(12));
}

#[test]
fn each_filters_elements_and_isolates_failures() {
    let runner = runner(
        r#"
[[stream.rule]]
each = { path = "/models", where = [{ path = "/keep", eq = true }] }
[stream.rule.emit]
timestamp = { const = 1700000000, time = "unix_s" }
model = { first = [{ key = true }, { item = "/name" }] }
dedup = [{ path = "/id" }, { first = [{ key = true }, { item = "/name" }] }]
input = { item = "/input" }
output = { const = 2 }
"#,
    );
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    for value in [
        json!({"id": 1, "models": {
            "example-orbit": {"keep": true, "input": 7},
            "example-comet": {"keep": true, "input": "private-value"},
            "example-moon": {"keep": false}
        }}),
        json!({"id": 2, "models": [{"keep": true, "name": "example-star", "input": 9}]}),
        json!({"id": 3, "models": []}),
        json!({"id": 4}),
    ] {
        runner.process(&item(&value, None), file(), &mut ctx, &mut out);
    }
    assert_eq!(out.bad_records, 1);
    assert_eq!(out.last_error.as_deref(), Some("Type: emit.input"));
    assert_eq!(out.records.len(), 2);
    assert_eq!(out.records[0].0.model, "example-orbit");
    assert_eq!(out.records[1].0.model, "example-star");
    assert_eq!(
        out.records[1].0.dedup_parts,
        vec![json!(2), json!("example-star")]
    );
}

#[test]
fn quota_omits_missing_optional_windows_and_discards_incomplete_reports() {
    let runner = runner(&format!(
        r#"
[[stream.rule]]
quota_time = {{ path = "/at", time = "unix_s" }}
quota = [
  {{ id = "percent", used_percent = {{ const = "12.3456" }}, window_minutes = {{ const = 60 }} }},
  {{ id = "ratio", used = {{ const = 1 }}, limit = {{ const = 8 }}, unit = "requests" }},
  {{ id = "optional", optional = true, used_percent = {{ path = "/optional" }} }},
  {{ id = "required", used_percent = {{ path = "/required" }} }}
]
{EMIT}
"#
    ));
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    let first = json!({"id": 1, "at": 1700000000, "required": 120});
    runner.process(&item(&first, None), file(), &mut ctx, &mut out);
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.quota.len(), 1);
    let (windows, at) = &out.quota[0];
    assert_eq!(at.as_second(), 1700000000);
    assert_eq!(
        windows.iter().map(|w| w.id.as_str()).collect::<Vec<_>>(),
        ["percent", "ratio", "required"]
    );
    assert_eq!(windows[0].used_ppm, 123_456);
    assert_eq!(windows[0].unit, Unit::Percent);
    assert_eq!(windows[0].label.as_deref(), Some("1h"));
    assert_eq!(windows[1].used_ppm, 125_000);
    assert_eq!(windows[1].unit, Unit::Requests);
    assert_eq!(windows[2].used_ppm, 1_000_000);
    let second = json!({"id": 2, "at": 1700000001, "optional": 1});
    runner.process(&item(&second, None), file(), &mut ctx, &mut out);
    assert_eq!(out.bad_records, 1);
    assert_eq!(out.quota.len(), 1);
    assert_eq!(out.records.len(), 2);
    assert_eq!(
        out.last_error.as_deref(),
        Some("Missing: quota[3].used_percent")
    );
    let third = json!({"id": 3, "at": 1700000002, "required": 9, "optional": "private-value"});
    runner.process(&item(&third, None), file(), &mut ctx, &mut out);
    assert_eq!(out.bad_records, 2);
    assert_eq!(out.quota.len(), 1);
    assert_eq!(out.records.len(), 3);
    assert_eq!(
        out.last_error.as_deref(),
        Some("Decimal: quota[2].used_percent")
    );
}

#[test]
fn prefilter_preserves_outputs_including_escaped_json() {
    let runner = runner(&format!(
        r#"
[[stream.rule]]
when = [{{ path = "/kind", eq = "usage" }}, {{ path = "/type", eq = "request" }}]
{EMIT}
[[stream.rule]]
when = [{{ path = "/kind", eq = "summary" }}, {{ path = "/route", eq = "/example" }}]
{EMIT}
"#
    ));
    let filter = runner.prefilter().expect("每条规则都有可提取的字面量");
    let lines = [
        br#"{"id":1,"kind":"usage","type":"request"}"#.as_slice(),
        br#"{"id":2,"kind":"usage","type":"other"}"#,
        br#"{"id":3,"kind":"summary","route":"/example"}"#,
        br#"{"id":4,"kind":"\u0075sage","type":"request"}"#,
        br#"{"id":5,"kind":"not-usage","type":"request"}"#,
        br#"{"id":6,"kind":"Usage","type":"request"}"#,
        br#"{"id":7,"kind":"other","kind":"usage","type":"request"}"#,
        br#"{"id":8,"kind":"usage","kind":"other","type":"request"}"#,
    ];
    assert!(!filter.accepts(lines[1]));
    assert!(!filter.accepts(lines[4]));
    assert!(!filter.accepts(lines[5]));
    let execute = |filtered: bool| {
        let mut ctx = FileContext::default();
        let mut out = Output::default();
        for line in lines {
            if !filtered || filter.accepts(line) {
                let value = serde_json::from_slice(line).expect("虚构行是有效 JSON");
                runner.process(&item(&value, Some(line)), file(), &mut ctx, &mut out);
            }
        }
        out
    };
    let full = execute(false);
    let filtered = execute(true);
    assert_eq!(
        full.records
            .iter()
            .map(|(record, _)| &record.dedup_parts[0])
            .collect::<Vec<_>>(),
        [&json!(1), &json!(3), &json!(4), &json!(7)]
    );
    assert_eq!(full.records, filtered.records);
    assert_eq!(full.quota, filtered.quota);
    assert_eq!(full.bad_records, filtered.bad_records);
    assert_eq!(full.last_error, filtered.last_error);
}

#[test]
fn invalid_set_values_leave_prior_variables_and_count_once() {
    let runner = runner(
        r#"
[[stream.rule]]
set = { a_name = { path = "/text" }, b_flag = { path = "/flag" }, c_count = { path = "/count" }, d_empty = { path = "/missing" } }
"#,
    );
    let mut ctx = FileContext::default();
    ctx.vars.insert("a_name".into(), json!("example-comet"));
    ctx.vars.insert("b_flag".into(), json!(true));
    let mut out = Output::default();
    let value = json!({"text": "é".repeat(513), "flag": ["private-value"], "count": 5});
    runner.process(&item(&value, None), file(), &mut ctx, &mut out);
    assert_eq!(out.bad_records, 1);
    assert_eq!(out.last_error.as_deref(), Some("Type: set.b_flag"));
    assert_eq!(ctx.vars["a_name"], json!("example-comet"));
    assert_eq!(ctx.vars["b_flag"], json!(true));
    assert_eq!(ctx.vars["c_count"], json!(5));
    assert_eq!(ctx.vars["d_empty"], Value::Null);
}

#[test]
fn missing_or_null_dedup_fails_without_using_record_values_in_error() {
    let runner = runner(&format!("[[stream.rule]]\n{EMIT}"));
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    for value in [json!({"other": "private-value"}), json!({"id": null})] {
        runner.process(&item(&value, None), file(), &mut ctx, &mut out);
    }
    assert_eq!(out.bad_records, 2);
    assert_eq!(out.last_error.as_deref(), Some("Missing: emit.dedup[0]"));
    assert!(out.records.is_empty());
}

#[test]
fn large_delta_baselines_round_trip_and_overflow_does_not_replace_them() {
    let expression =
        r#"{ delta = { sum = [{ path = "/total", as = "int" }, { path = "/extra" }] } }"#;
    let emit = EMIT.replace("{ const = 6 }", expression);
    let runner = runner(&format!("[[stream.rule]]\n{emit}"));
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    let base = json!({"id": 1, "total": (i128::MAX - 1).to_string(), "extra": 1});
    runner.process(&item(&base, None), file(), &mut ctx, &mut out);
    assert_eq!(out.bad_records, 1);
    assert_eq!(out.last_error.as_deref(), Some("Range: emit.input"));
    assert!(out.records.is_empty());

    let saved = serde_json::to_string(&ctx.to_state()).unwrap();
    let mut ctx = FileContext::from_state(&serde_json::from_str(&saved).unwrap()).unwrap();
    for (id, extra) in [(2, 2), (3, 1)] {
        let next = json!({"id": id, "total": (i128::MAX - 1).to_string(), "extra": extra});
        runner.process(&item(&next, None), file(), &mut ctx, &mut out);
    }
    assert_eq!(out.bad_records, 2);
    assert_eq!(out.last_error.as_deref(), Some("Delta: emit.input"));
    assert_eq!(out.records.len(), 1);
    assert_eq!(out.records[0].0.tokens.input, 0);
}

#[test]
fn decimal_context_and_dedup_preserve_value_and_distinguish_strings() {
    let emit = EMIT.replace(
        r#"{ path = "/id" }"#,
        r#"{ first = [{ path = "/id" }, { ctx = "number" }] }"#,
    );
    let runner = runner(&format!(
        r#"
[[stream.rule]]
when = [{{ path = "/number", exists = true }}]
set = {{ number = {{ path = "/number", as = "decimal" }} }}
[[stream.rule]]
{emit}
"#
    ));
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    for value in [
        json!({"number": "9007199254740993.1"}),
        json!({"number": "9007199254740993.2"}),
        json!({"id": "9007199254740993.2"}),
        json!({}),
    ] {
        runner.process(&item(&value, None), file(), &mut ctx, &mut out);
        ctx = FileContext::from_state(&ctx.to_state()).unwrap();
    }
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.records.len(), 4);
    let first = &out.records[0].0;
    let second = &out.records[1].0;
    let string = &out.records[2].0;
    assert_eq!(first.dedup_parts[0].to_string(), "9007199254740993.1");
    assert_eq!(second.dedup_parts[0].to_string(), "9007199254740993.2");
    assert_eq!(string.dedup_parts[0], json!("9007199254740993.2"));
    assert_ne!(first.dedup, second.dedup);
    assert_ne!(second.dedup, string.dedup);
    assert_eq!(second.dedup, out.records[3].0.dedup);
}

#[test]
fn quota_discards_duplicate_ids_including_expanded_windows() {
    let runner = runner(&format!(
        r#"
[[stream.rule]]
quota_time = {{ const = 1700000000, time = "unix_s" }}
quota = [
  {{ id = "primary", used_percent = {{ const = 1 }} }},
  {{ id = {{ path = "/secondary" }}, used_percent = {{ const = 2 }} }},
  {{ each = {{ path = "/windows" }}, id = {{ item = "/name" }}, used_percent = {{ const = 3 }} }}
]
{EMIT}
"#
    ));
    let cases = [
        json!({"id": 1, "secondary": "primary"}),
        json!({"id": 2, "secondary": "secondary", "windows": [{"name": "primary"}]}),
        json!({"id": 3, "secondary": "secondary", "windows": [{"name": "extra"}, {"name": "extra"}]}),
    ];
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    for value in &cases {
        runner.process(&item(value, None), file(), &mut ctx, &mut out);
    }
    assert_eq!(out.bad_records, 3);
    assert!(out.quota.is_empty());
    assert_eq!(out.records.len(), 3);
    assert_eq!(out.last_error.as_deref(), Some("bad_response: quota[2].id"));
    let valid = json!({"id": 4, "secondary": "secondary", "windows": [{"name": "extra"}]});
    for _ in 0..2 {
        runner.process(&item(&valid, None), file(), &mut ctx, &mut out);
    }
    assert_eq!(out.bad_records, 3);
    assert_eq!(out.quota.len(), 2);
    assert_eq!(out.quota[0], out.quota[1]);
}

#[test]
fn quota_rounds_ratio_once_with_half_even_ties() {
    let runner = runner(
        r#"
[[stream.rule]]
quota_time = { const = 1700000000, time = "unix_s" }
quota = [{ id = "ratio", used = { path = "/used" }, limit = { path = "/limit" } }]
"#,
    );
    for (used, limit, expected) in [
        ("14999", "10000000000", 1),
        ("5000", "10000000000", 0),
        ("5001", "10000000000", 1),
        ("15000", "10000000000", 2),
        ("149999999999.999999999", "100000000000000000", 1),
        (
            "75000000000000000000000000000",
            "150000000000000000000000000000",
            500_000,
        ),
    ] {
        let mut out = Output::default();
        let value = json!({"used": used, "limit": limit});
        runner.process(
            &item(&value, None),
            file(),
            &mut FileContext::default(),
            &mut out,
        );
        assert_eq!(out.bad_records, 0, "{value}");
        assert_eq!(out.quota[0].0[0].used_ppm, expected, "{value}");
    }
}

#[test]
fn quota_does_not_emit_when_all_windows_are_missing_or_filtered_out() {
    let runner = runner(
        r#"
[[stream.rule]]
quota_time = { const = 1700000000, time = "unix_s" }
quota = [{ id = "optional", optional = true, used_percent = { path = "/optional" } }]

[[stream.rule]]
quota_time = { const = 1700000000, time = "unix_s" }
quota = [{ each = { path = "/windows", where = [{ path = "/active", eq = true }] }, id = { item = "/name" }, used_percent = { const = 1 } }]
"#,
    );
    let value = json!({"windows": [{"name": "inactive", "active": false}]});
    let mut out = Output::default();
    runner.process(
        &item(&value, None),
        file(),
        &mut FileContext::default(),
        &mut out,
    );
    assert_eq!(out.bad_records, 0);
    assert!(out.quota.is_empty());
}

#[test]
fn negative_delta_preserves_file_baseline_and_nonnegative_reset_replaces_it() {
    let emit = EMIT.replace("{ const = 6 }", r#"{ delta = { path = "/total" } }"#);
    let runner = runner(&format!("[[stream.rule]]\n{emit}"));
    // 同一执行器并行处理两个文件上下文，基准各自独立。
    let run = |name: &str, totals: [i64; 5]| {
        let mut ctx = FileContext::default();
        let mut out = Output::default();
        let path = Path::new("example").join(name);
        let file = FileInfo {
            path: &path,
            relative: Path::new(name),
        };
        for (id, total) in totals.into_iter().enumerate() {
            let value = json!({"id": id, "total": total});
            runner.process(&item(&value, None), file, &mut ctx, &mut out);
            ctx = FileContext::from_state(&ctx.to_state()).unwrap();
        }
        out
    };
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| run("first.jsonl", [21, -1, 25, 0, 4]));
        let second = scope.spawn(|| run("second.jsonl", [100, -2, 102, 1, 7]));
        [
            (first.join().unwrap(), [21, 4, 0, 4]),
            (second.join().unwrap(), [100, 2, 1, 6]),
        ]
    });
    for (out, expected) in results {
        assert_eq!(out.bad_records, 1);
        assert_eq!(out.last_error.as_deref(), Some("Delta: emit.input"));
        assert_eq!(
            out.records
                .iter()
                .map(|(record, _)| record.tokens.input)
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn document_context_rolls_back_an_already_evaluated_delta_on_failure() {
    let manifest = parse_manifest(&format!(
        r#"
{}
records = ""
document_context = {{ a_count = {{ delta = {{ path = "/total" }} }}, b_label = {{ path = "/label" }} }}
[[stream.rule]]
{EMIT}
"#,
        MANIFEST.replace("\"jsonl\"", "\"json\"")
    ))
    .unwrap();
    let runner = StreamRunner::new(&manifest.plugin.id, &manifest.stream[0]).unwrap();
    let mut ctx = FileContext::default();
    let first = json!({"total": 10, "label": "example-first"});
    runner.document_context(&first, &mut ctx, file()).unwrap();
    let before = ctx.to_state();
    let invalid = json!({"total": 12, "label": []});
    assert!(runner.document_context(&invalid, &mut ctx, file()).is_err());
    assert_eq!(ctx.to_state(), before);
    let next = json!({"total": 15, "label": "example-next"});
    runner.document_context(&next, &mut ctx, file()).unwrap();
    assert_eq!(ctx.vars["a_count"], json!(5));
}

#[test]
fn max_policy_keeps_repeated_keys_and_emits_each_snapshot() {
    let emit = EMIT.replace("{ const = 6 }", r#"{ path = "/input" }"#);
    let runner = runner(&format!("[[stream.rule]]\non_duplicate = \"max\"\n{emit}"));
    let mut ctx = FileContext::default();
    let mut out = Output::default();
    for input in [3, 5] {
        let value = json!({"id": "example-repeat", "input": input});
        runner.process(&item(&value, None), file(), &mut ctx, &mut out);
    }
    assert_eq!(out.bad_records, 0);
    let [(first, first_policy), (second, second_policy)] = out.records.as_slice() else {
        panic!("应产出两条快照");
    };
    assert_eq!(first.dedup, second.dedup);
    assert_eq!(
        (*first_policy, *second_policy),
        (DuplicatePolicy::Max, DuplicatePolicy::Max)
    );
    assert_eq!((first.tokens.input, second.tokens.input), (3, 5));
}

#[test]
fn emit_rejects_excess_reasoning_and_unknown_service_tier() {
    let runner = runner(&format!(
        r#"
[[stream.rule]]
{EMIT}
reasoning = {{ path = "/reasoning" }}
service_tier = {{ path = "/tier" }}
"#
    ));
    for (value, reason) in [
        (
            json!({"id": 1, "reasoning": 3, "tier": "standard"}),
            "Range: emit.reasoning",
        ),
        (
            json!({"id": 2, "reasoning": 2, "tier": "example-unknown"}),
            "Type: emit.service_tier",
        ),
    ] {
        let mut out = Output::default();
        runner.process(
            &item(&value, None),
            file(),
            &mut FileContext::default(),
            &mut out,
        );
        assert_eq!(out.bad_records, 1);
        assert_eq!(out.last_error.as_deref(), Some(reason));
        assert!(out.records.is_empty());
    }
}

#[test]
fn emit_accepts_cny_and_omits_cost_in_unsupported_currencies() {
    let runner = runner(&format!(
        r#"
[[stream.rule]]
{EMIT}
reported_cost = {{ const = "0.000000123" }}
reported_currency = {{ path = "/currency" }}
"#
    ));
    for (currency, expected) in [
        (
            "CNY",
            Some(Money {
                nano: 123,
                currency: Currency::Cny,
            }),
        ),
        ("EUR", None),
    ] {
        let value = json!({"id": 1, "currency": currency});
        let mut out = Output::default();
        runner.process(
            &item(&value, None),
            file(),
            &mut FileContext::default(),
            &mut out,
        );
        assert_eq!(out.bad_records, 0);
        assert_eq!(out.records[0].0.reported_cost, expected);
    }
}

#[test]
fn quota_rejects_negative_usage_nonpositive_limits_and_invalid_money_currencies() {
    let runner = runner(
        r#"
[[stream.rule]]
when = [{ path = "/percent", exists = true }]
quota_time = { const = 1700000000, time = "unix_s" }
quota = [{ id = "percent", used_percent = { path = "/percent" } }]

[[stream.rule]]
when = [{ path = "/used", exists = true }]
quota_time = { const = 1700000000, time = "unix_s" }
quota = [{ id = "balance", used = { path = "/used" }, limit = { path = "/limit" }, unit = "money", currency = { path = "/currency" } }]
"#,
    );
    for (value, reason) in [
        (json!({"percent": -1}), "Negative: quota[0].used_percent"),
        (
            json!({"used": -1, "limit": 5, "currency": "USD"}),
            "Negative: quota[0].used",
        ),
        (
            json!({"used": 1, "limit": 0, "currency": "USD"}),
            "Range: quota[0].limit",
        ),
        (
            json!({"used": 1, "limit": -5, "currency": "USD"}),
            "Range: quota[0].limit",
        ),
        (json!({"used": 1, "limit": 5}), "Missing: quota[0].currency"),
        (
            json!({"used": 1, "limit": 5, "currency": "EUR"}),
            "Type: quota[0].currency",
        ),
    ] {
        let mut out = Output::default();
        runner.process(
            &item(&value, None),
            file(),
            &mut FileContext::default(),
            &mut out,
        );
        assert_eq!(out.bad_records, 1, "{value}");
        assert_eq!(out.last_error.as_deref(), Some(reason));
        assert!(out.quota.is_empty());
    }
    for (currency, unit) in [("USD", Currency::Usd), ("CNY", Currency::Cny)] {
        let value = json!({"used": 1, "limit": 5, "currency": currency});
        let mut out = Output::default();
        runner.process(
            &item(&value, None),
            file(),
            &mut FileContext::default(),
            &mut out,
        );
        assert_eq!(out.bad_records, 0);
        assert_eq!(out.quota[0].0[0].unit, Unit::Money(unit));
    }
}

#[test]
fn prefilter_accepts_required_keys_without_string_equality() {
    let runner = runner(&format!(
        r#"
[[stream.rule]]
when = [{{ path = "/kind", eq = "usage" }}]
{EMIT}
[[stream.rule]]
when = [{{ path = "/other", exists = true }}]
{EMIT}
"#
    ));
    let filter = runner.prefilter().unwrap();
    assert!(filter.accepts(br#"{"other":42}"#));
    assert!(!filter.accepts(br#"{"irrelevant":42}"#));
}

#[test]
fn restore_rejects_oversized_and_nonscalar_context_values() {
    for (value, message) in [
        (json!("é".repeat(513)), "Range: candidate"),
        (json!([false]), "Type: candidate"),
        (json!({"nested": false}), "Type: candidate"),
    ] {
        let state = json!({"vars": {"candidate": value}});
        let result = FileContext::from_state(state.as_object().unwrap());
        assert!(matches!(result, Err(ingest::IngestError::Manifest(reason)) if reason == message));
    }
}

#[test]
fn timing_fields_map_values_and_cross_record_elapsed_survives_resume() {
    let runner = runner(
        r#"
[[stream.rule]]
when = [{ path = "/kind", eq = "start" }]
set = { start_ts = { path = "/ts" } }

[[stream.rule]]
when = [{ path = "/kind", eq = "first_chunk" }]
set = { ttft = { elapsed = [{ ctx = "start_ts", time = "rfc3339" }, { path = "/ts", time = "rfc3339" }] } }

[[stream.rule]]
when = [{ path = "/kind", eq = "usage" }]
[stream.rule.emit]
timestamp = { path = "/ts", time = "rfc3339" }
model = { const = "example-orbit" }
dedup = [{ path = "/id" }]
input = { const = 10 }
output = { const = 4 }
duration_ms = { first = [{ path = "/duration_ms" }, { elapsed = [{ ctx = "start_ts", time = "rfc3339" }, { path = "/ts", time = "rfc3339" }] }] }
first_token_ms = { first = [{ path = "/first_token_ms" }, { ctx = "ttft" }] }
"#,
    );

    let mut ctx = FileContext::default();
    let mut out = Output::default();
    // 1. 缺失两个耗时字段时为 None
    runner.process(
        &item(
            &json!({"kind": "usage", "id": 1, "ts": "2026-01-01T00:00:01.000Z"}),
            None,
        ),
        file(),
        &mut ctx,
        &mut out,
    );
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.records[0].0.duration_ms, None);
    assert_eq!(out.records[0].0.first_token_ms, None);

    // 2. 跨记录 set 起始时间 -> 增量续读恢复上下文 -> 收到首块与结束记录并计时
    runner.process(
        &item(
            &json!({"kind": "start", "ts": "2026-01-01T00:00:10.000Z"}),
            None,
        ),
        file(),
        &mut ctx,
        &mut out,
    );
    let saved = ctx.to_state();
    let mut resumed_ctx = FileContext::from_state(&saved).expect("可恢复含起始时间的上下文");
    runner.process(
        &item(
            &json!({"kind": "first_chunk", "ts": "2026-01-01T00:00:10.350Z"}),
            None,
        ),
        file(),
        &mut resumed_ctx,
        &mut out,
    );
    runner.process(
        &item(
            &json!({"kind": "usage", "id": 2, "ts": "2026-01-01T00:00:12.500Z"}),
            None,
        ),
        file(),
        &mut resumed_ctx,
        &mut out,
    );
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.records[1].0.duration_ms, Some(2500));
    assert_eq!(out.records[1].0.first_token_ms, Some(350));

    // 3. 日志直接给出耗时字段时优先使用（first 短路）；不能以缓存的首字覆盖越界值。
    runner.process(
        &item(
            &json!({"kind": "usage", "id": 3, "ts": "2026-01-01T00:00:15.000Z", "duration_ms": 0, "first_token_ms": 120}),
            None,
        ),
        file(),
        &mut resumed_ctx,
        &mut out,
    );
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.records[2].0.duration_ms, Some(0));
    assert_eq!(out.records[2].0.first_token_ms, None);

    // 4. 负耗时只影响耗时本身，独立有效的首字、用量仍可使用。
    runner.process(
        &item(
            &json!({"kind": "usage", "id": 4, "ts": "2026-01-01T00:00:16.000Z", "duration_ms": -1}),
            None,
        ),
        file(),
        &mut resumed_ctx,
        &mut out,
    );
    assert_eq!(out.bad_records, 0);
    assert_eq!(out.records[3].0.duration_ms, None);
    assert_eq!(out.records[3].0.first_token_ms, Some(350));
    assert_eq!(out.records[3].0.tokens.input, 10);
    assert_eq!(out.records[3].0.tokens.output, 4);

    for (first, expected) in [
        (json!(-1), None),
        (json!("invalid"), None),
        (json!(u64::MAX), None),
        (json!(0), Some(0)),
        (json!(400), Some(400)),
    ] {
        runner.process(
            &item(
                &json!({"kind":"usage","id":5,"ts":"2026-01-01T00:00:16Z","duration_ms":400,"first_token_ms":first}),
                None,
            ),
            file(),
            &mut resumed_ctx,
            &mut out,
        );
        let record = &out.records.last().unwrap().0;
        assert_eq!(out.bad_records, 0);
        assert_eq!(record.duration_ms, Some(400));
        assert_eq!(record.first_token_ms, expected);
        assert_eq!((record.tokens.input, record.tokens.output), (10, 4));
    }
}

#[test]
fn inserting_timing_rule_before_delta_rule_produces_same_deltas_on_reread() {
    let base_rules = r#"
[[stream.rule]]
when = [{ path = "/kind", eq = "usage" }]
[stream.rule.emit]
timestamp = { path = "/ts", time = "rfc3339" }
model = { const = "example-orbit" }
dedup = [{ path = "/id" }]
input = { delta = { path = "/total_in" } }
output = { const = 2 }
"#;
    let updated_rules = format!(
        r#"
[[stream.rule]]
when = [{{ path = "/kind", eq = "start" }}]
set = {{ start_ts = {{ path = "/ts" }} }}
{base_rules}
duration_ms = {{ elapsed = [{{ ctx = "start_ts", time = "rfc3339" }}, {{ path = "/ts", time = "rfc3339" }}] }}
"#
    );
    let records = [
        json!({"kind": "start", "ts": "2026-01-01T00:00:00.000Z"}),
        json!({"kind": "usage", "id": 1, "ts": "2026-01-01T00:00:01.000Z", "total_in": 10}),
        json!({"kind": "start", "ts": "2026-01-01T00:00:02.000Z"}),
        json!({"kind": "usage", "id": 2, "ts": "2026-01-01T00:00:03.200Z", "total_in": 25}),
    ];
    let run = |rules: &str| {
        let runner = runner(rules);
        let mut ctx = FileContext::default();
        let mut out = Output::default();
        for record in &records {
            runner.process(&item(record, None), file(), &mut ctx, &mut out);
        }
        assert_eq!(out.bad_records, 0);
        out.records
    };
    let before = run(base_rules);
    let after = run(&updated_rules);
    assert_eq!(
        before
            .iter()
            .map(|(r, _)| r.tokens.input)
            .collect::<Vec<_>>(),
        vec![10, 15]
    );
    assert_eq!(
        after
            .iter()
            .map(|(r, _)| r.tokens.input)
            .collect::<Vec<_>>(),
        vec![10, 15]
    );
    assert_eq!(
        after.iter().map(|(r, _)| r.duration_ms).collect::<Vec<_>>(),
        vec![Some(1000), Some(1200)]
    );
}

#[test]
fn keyed_elapsed_coexists_with_delta_survives_resume_and_restores_legacy_context() {
    let runner = runner(
        r#"
[[stream.rule]]
when = [{ path = "/kind", eq = "start" }]
set = { start_ts = { path = "/ts" } }

[[stream.rule]]
when = [{ path = "/kind", eq = "usage" }]
[stream.rule.emit]
timestamp = { path = "/ts", time = "rfc3339" }
model = { const = "example-orbit" }
dedup = [{ path = "/id" }]
input = { delta = { path = "/total_in" } }
output = { const = 2 }
duration_ms = { elapsed = [{ ctx = "start_ts", time = "rfc3339" }, { path = "/ts", time = "rfc3339" }], key = { path = "/req_id" } }
"#,
    );

    let mut ctx = FileContext::default();
    let mut out = Output::default();
    let feed = |ctx: &mut FileContext, out: &mut Output, value: Value| {
        runner.process(&item(&value, None), file(), ctx, out);
    };

    // start=10:00:00，标识 A 两行（10:00:01、10:00:03），行间开始时间更新为 10:00:02
    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "start", "ts": "2026-01-01T10:00:00Z"}),
    );
    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "usage", "id": 1, "req_id": "A", "ts": "2026-01-01T10:00:01Z", "total_in": 10}),
    );
    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "start", "ts": "2026-01-01T10:00:02Z"}),
    );

    // 增量续读跨步骤保持状态
    let saved_json = serde_json::to_string(&ctx.to_state()).unwrap();
    let mut ctx = FileContext::from_state(&serde_json::from_str(&saved_json).unwrap()).unwrap();

    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "usage", "id": 2, "req_id": "A", "ts": "2026-01-01T10:00:03Z", "total_in": 16}),
    );
    // key 缺失：结果不存在且状态不变
    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "usage", "id": 3, "ts": "2026-01-01T10:00:04Z", "total_in": 20}),
    );
    // 标识 B (10:00:05) -> 3000（从 10:00:02 起）
    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "usage", "id": 4, "req_id": "B", "ts": "2026-01-01T10:00:05Z", "total_in": 25}),
    );
    // 标识 C 而开始时间未更新 -> None；标识 D 同样 None
    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "usage", "id": 5, "req_id": "C", "ts": "2026-01-01T10:00:08Z", "total_in": 31}),
    );
    feed(
        &mut ctx,
        &mut out,
        json!({"kind": "usage", "id": 6, "req_id": "D", "ts": "2026-01-01T10:00:10Z", "total_in": 40}),
    );

    assert_eq!(out.bad_records, 0);
    assert_eq!(
        out.records
            .iter()
            .map(|(r, _)| (r.tokens.input, r.duration_ms))
            .collect::<Vec<_>>(),
        vec![
            (10, Some(1000)),
            (6, Some(3000)),
            (4, None),
            (5, Some(3000)),
            (6, None),
            (9, None),
        ]
    );

    // 从没有 elapsed 字段的旧上下文恢复，delta 既有键格式不变
    let legacy_state = json!({
        "vars": {"start_ts": "2026-01-01T10:00:00Z"},
        "delta": {
            "baselines": {
                "6:events:1:10:emit.input": {"Integer": 40}
            }
        }
    });
    let mut legacy_ctx = FileContext::from_state(legacy_state.as_object().unwrap()).unwrap();
    let mut legacy_out = Output::default();
    feed(
        &mut legacy_ctx,
        &mut legacy_out,
        json!({"kind": "usage", "id": 7, "req_id": "L", "ts": "2026-01-01T10:00:02Z", "total_in": 55}),
    );
    assert_eq!(legacy_out.bad_records, 0);
    assert_eq!(legacy_out.records[0].0.tokens.input, 15);
    assert_eq!(legacy_out.records[0].0.duration_ms, Some(2000));
}
