use std::path::Path;

use ingest::{FileContext, Item, Output, StreamRunner};
use plugin::{FileInfo, parse_manifest};
use serde_json::{Value, json};

fn process(value: &Value) -> Output {
    let manifest = parse_manifest(
        r#"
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

[[stream.rule]]
[stream.rule.emit]
timestamp = { const = 1700000000, time = "unix_s" }
model = { const = "example-model" }
dedup = [{ path = "/id" }]
input = { const = 6 }
output = { const = 2 }
session_title = { path = "/title" }
"#,
    )
    .expect("虚构清单可解析");
    let runner =
        StreamRunner::new(&manifest.plugin.id, &manifest.stream[0]).expect("可创建规则执行器");
    let item = Item {
        value,
        raw: None,
        end_offset: 0,
        cursor: None,
    };
    let file = FileInfo {
        path: Path::new("example/events.jsonl"),
        relative: Path::new("events.jsonl"),
    };
    let mut output = Output::default();
    runner.process(&item, file, &mut FileContext::default(), &mut output);
    output
}

#[test]
fn preserves_title() {
    let output = process(&json!({"id": 1, "title": "示例会话"}));
    assert_eq!(output.bad_records, 0);
    assert_eq!(output.records.len(), 1);
    assert_eq!(
        output.records[0].0.session_title.as_deref(),
        Some("示例会话")
    );
}

#[test]
fn empty_and_missing_titles_are_absent() {
    for value in [json!({"id": 1, "title": ""}), json!({"id": 2})] {
        let output = process(&value);
        assert_eq!(output.bad_records, 0);
        assert_eq!(output.records.len(), 1);
        assert_eq!(output.records[0].0.session_title, None);
    }
}

#[test]
fn truncates_title_by_unicode_characters() {
    let title = format!("{}{}", "中a".repeat(100), "文".repeat(100));
    let output = process(&json!({"id": 1, "title": title}));
    assert_eq!(output.bad_records, 0);
    assert_eq!(output.records.len(), 1);
    assert_eq!(
        output.records[0].0.session_title.as_deref(),
        Some("中a".repeat(100).as_str())
    );
}

#[test]
fn rejects_non_string_title() {
    let output = process(&json!({"id": 1, "title": 42}));
    assert_eq!(output.bad_records, 1);
    assert!(output.records.is_empty());
    assert_eq!(
        output.last_error.as_deref(),
        Some("Type: emit.session_title")
    );
}
