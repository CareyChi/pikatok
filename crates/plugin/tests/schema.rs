use std::fs;
use std::path::PathBuf;

use plugin::manifest_schema_json;

const REGENERATE_COMMAND: &str = "cargo test -p plugin --test schema -- --ignored regenerate";

fn schema_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../plugins/plugin.schema.json")
}

#[test]
fn checked_in_schema_matches_manifest() {
    let path = schema_path();
    let checked_in = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "无法读取 {}：{error}。使用 `{REGENERATE_COMMAND}` 重新生成。",
            path.display()
        )
    });
    let _: serde_json::Value = serde_json::from_str(&checked_in).unwrap_or_else(|error| {
        panic!(
            "{} 不是合法 JSON：{error}。使用 `{REGENERATE_COMMAND}` 重新生成。",
            path.display()
        )
    });

    assert_eq!(
        checked_in,
        manifest_schema_json(),
        "{} 与清单类型不一致。使用 `{REGENERATE_COMMAND}` 重新生成。",
        path.display()
    );
}

#[test]
#[ignore = "通过 cargo test -p plugin --test schema -- --ignored regenerate 重新生成 schema"]
fn regenerate() {
    let path = schema_path();
    fs::write(&path, manifest_schema_json())
        .unwrap_or_else(|error| panic!("无法写入 {}：{error}", path.display()));
}
