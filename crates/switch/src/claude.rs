//! Claude Code 的 `settings.json`：保序改写，未改动的值保留原文。

use std::path::Path;

use indexmap::IndexMap;
use serde_json::value::{RawValue, to_raw_value};

use crate::{
    SwitchError,
    content::{Custom, Generated, parse_error},
};

type Object = IndexMap<String, Box<RawValue>>;

const FIXED_KEYS: [&str; 9] = [
    "env.ANTHROPIC_BASE_URL",
    "env.ANTHROPIC_AUTH_TOKEN",
    "env.ANTHROPIC_API_KEY",
    "env.ANTHROPIC_MODEL",
    "env.ANTHROPIC_DEFAULT_OPUS_MODEL",
    "env.ANTHROPIC_DEFAULT_SONNET_MODEL",
    "env.ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "env.ANTHROPIC_DEFAULT_FABLE_MODEL",
    "apiKeyHelper",
];

/// 模型映射的键与对应的环境变量。
const MODEL_VARIABLES: [(&str, &str); 5] = [
    ("default", "ANTHROPIC_MODEL"),
    ("opus", "ANTHROPIC_DEFAULT_OPUS_MODEL"),
    ("sonnet", "ANTHROPIC_DEFAULT_SONNET_MODEL"),
    ("haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL"),
    ("fable", "ANTHROPIC_DEFAULT_FABLE_MODEL"),
];

pub(crate) fn generate(
    path: &Path,
    existing: Option<&[u8]>,
    custom: Option<&Custom>,
    previous_keys: &[String],
) -> Result<Generated, SwitchError> {
    let mut root: Object = match existing {
        Some(content) => serde_json::from_slice(content).map_err(|error| {
            // serde_json 的错误文字可能带出字符串值，只报位置。
            let (line, column) = (error.line(), error.column());
            parse_error(path, format!("第 {line} 行第 {column} 列不是 JSON 对象"))
        })?,
        None => Object::new(),
    };
    let mut env: Object = match root.get("env") {
        Some(value) => serde_json::from_str(value.get())
            .map_err(|_| parse_error(path, "env 不是 JSON 对象"))?,
        None => Object::new(),
    };

    let mut written = Object::new();
    if let Some(custom) = custom {
        written.insert("ANTHROPIC_BASE_URL".to_owned(), string(custom.base_url));
        written.insert("ANTHROPIC_AUTH_TOKEN".to_owned(), string(custom.secret));
        for (key, variable) in MODEL_VARIABLES {
            if let Some(model) = custom.models.get(key) {
                written.insert(variable.to_owned(), string(model));
            }
        }
        for (name, value) in custom.extra {
            let value = value
                .as_str()
                .ok_or_else(|| SwitchError::InvalidProfile(format!("extra.{name}")))?;
            written.insert(name.clone(), string(value));
        }
    }
    let written_keys = written.keys().map(|name| format!("env.{name}")).collect();

    // 即将写入的键原地更新，不先删除，以保持位置。
    for key in FIXED_KEYS
        .into_iter()
        .chain(previous_keys.iter().map(String::as_str))
    {
        match key.strip_prefix("env.") {
            Some(name) if written.contains_key(name) => {}
            Some(name) => {
                env.shift_remove(name);
            }
            None => {
                root.shift_remove(key);
            }
        }
    }
    env.extend(written);

    if env.is_empty() {
        root.shift_remove("env");
    } else {
        // env 嵌在顶层对象内，多缩进一层；JSON 字符串内没有裸换行。
        let nested = pretty(&env).replace('\n', "\n  ");
        let nested = RawValue::from_string(nested).expect("缩进不改变 JSON 的有效性");
        root.insert("env".to_owned(), nested);
    }
    Ok(Generated {
        content: pretty(&root) + "\n",
        written_keys,
    })
}

fn string(value: &str) -> Box<RawValue> {
    to_raw_value(value).expect("字符串可序列化")
}

fn pretty(object: &Object) -> String {
    serde_json::to_string_pretty(object).expect("字符串键与已解析的值可序列化")
}
