use schemars::{Schema, SchemaGenerator};
use serde_json::{Value, json};

use crate::Manifest;

// 这些规则同样用于加载时校验；根目录与特征文件之间的位置关系由运行时检查。
pub(crate) const NAME: &str = r"^[^/\\*?:\s\u0000](?:[^/\\*?:\u0000]*[^/\\*?:\s\u0000])?$";
pub(crate) const DESKTOP: &str = r"^(?:[^/\\*?:\s\u0000][^/\\*?:\u0000]*)?\.desktop$";
pub(crate) const APP: &str =
    r"^[^/\\*?:\s\u0000](?:[^/\\*?:\u0000]*\*|[^/\\*?:\u0000]*[^/\\*?:\s\u0000])?$";
pub(crate) const PATH: &str =
    r"^(?:[^{}*?\u0000]|\{(?:home|local_data|config|data|cache|env:[A-Za-z_][A-Za-z0-9_]*)\})+$";
pub(crate) const NON_FILE: &str = r"^\s|\s$|[/\\]$|(?:^|[/\\])\.{1,2}(?:[/\\]|$)";

pub(crate) fn detect_schema(schema: &mut Schema) {
    let obj = schema.as_object_mut().expect("detect 为对象");
    let properties = obj.get_mut("properties").unwrap();
    let mut any = Vec::new();
    for (key, item) in [
        (
            "commands",
            json!({"type":"string","pattern":NAME,"not":{"enum":[".",".."]}}),
        ),
        (
            "paths",
            json!({"type":"string","pattern":PATH,"not":{"pattern":NON_FILE}}),
        ),
        ("windows_apps", json!({"type":"string","pattern":APP})),
        ("linux_desktop", json!({"type":"string","pattern":DESKTOP})),
    ] {
        properties[key]["items"] = item;
        any.push(json!({"required":[key],"properties":{(key):{"minItems":1}}}));
    }
    obj.insert("anyOf".to_owned(), Value::Array(any));
}

pub(crate) fn quota_sources_schema(schema: &mut Schema) {
    schema.as_object_mut().expect("额度为对象").insert(
        "anyOf".into(),
        json!([
            {"required":["request"], "properties":{"request":{"minItems":1}}},
            {"required":["command"], "properties":{"command":{"minItems":1}}}
        ]),
    );
}

pub(crate) fn quota_command_schema(schema: &mut Schema) {
    let p = schema
        .as_object_mut()
        .expect("额度命令为对象")
        .get_mut("properties")
        .unwrap();
    p["id"]["pattern"] = json!(r"\S");
    p["program"]["maxLength"] = json!(128);
    p["program"]["pattern"] = json!(r"^[A-Za-z0-9](?:[A-Za-z0-9_.-]*[A-Za-z0-9_-])?$");
    p["args"]["items"]["not"] = json!({"pattern":r"\{\{|\}\}|[\u0000-\u001f\u007f-\u009f]"});
}

/// 生成插件清单的 JSON Schema。
pub fn manifest_schema_json() -> String {
    let mut schema = SchemaGenerator::default().into_root_schema_for::<Manifest>();
    let object = schema.as_object_mut().expect("清单 schema 根节点应为对象");
    object.insert("title".to_owned(), "Pikatok plugin manifest".into());
    object.insert(
        "if".into(),
        json!({"required":["detect"],"properties":{"detect":{"type":"object"}}}),
    );
    object.insert(
        "then".into(),
        json!({"properties":{"plugin":{"properties":{"kind":{"const":"agent"}}}}}),
    );

    let mut json = serde_json::to_string_pretty(&schema).expect("JSON Schema 序列化不应失败");
    json.push('\n');
    json
}
