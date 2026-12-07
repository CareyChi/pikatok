use schemars::SchemaGenerator;

use crate::Manifest;

/// 生成插件清单的 JSON Schema。
pub fn manifest_schema_json() -> String {
    let mut schema = SchemaGenerator::default().into_root_schema_for::<Manifest>();
    schema
        .as_object_mut()
        .expect("清单 schema 根节点应为对象")
        .insert("title".to_owned(), "Pikatok plugin manifest".into());

    let mut json = serde_json::to_string_pretty(&schema).expect("JSON Schema 序列化不应失败");
    json.push('\n');
    json
}
