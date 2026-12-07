//! Codex 的 `config.toml`：用 `toml_edit` 改写，保留注释与顺序。

use std::path::Path;

use serde_json::Value as Json;
use toml_edit::{Array, DocumentMut, InlineTable, Item, RawString, Table, TomlError, Value};

use crate::{
    SwitchError,
    content::{Custom, Generated, parse_error},
};

const PROVIDERS: &str = "model_providers";
const PROVIDER_ID: &str = "pikatok";
/// 固定受管理的顶层键；此外整个 `model_providers.pikatok` 表受管理。
const FIXED_KEYS: [&str; 2] = ["model_provider", "profile"];

pub(crate) fn generate(
    path: &Path,
    existing: Option<&[u8]>,
    custom: Option<&Custom>,
    previous_keys: &[String],
) -> Result<Generated, SwitchError> {
    let text = std::str::from_utf8(existing.unwrap_or_default())
        .map_err(|_| parse_error(path, "不是 UTF-8 文本"))?;
    let mut document: DocumentMut = text.parse().map_err(|error: TomlError| {
        // 错误的完整文字会引用出错行，只取原因与行号；部分错误 message 为空时给固定说明。
        let start = error.span().map_or(0, |span| span.start);
        let line = text[..start].matches('\n').count() + 1;
        let reason = match error.message().trim() {
            "" => "语法错误",
            message => message,
        };
        parse_error(path, format!("第 {line} 行: {reason}"))
    })?;

    let mut written_keys = Vec::new();
    if let Some(custom) = custom {
        set(&mut document, "model_provider", PROVIDER_ID.into());
        written_keys.push("model_provider".to_owned());
        if let Some(&model) = custom.models.get("default") {
            set(&mut document, "model", model.into());
            written_keys.push("model".to_owned());
        }
        write_provider(path, &mut document, custom)?;
        written_keys.push(format!("{PROVIDERS}.{PROVIDER_ID}"));
    } else {
        remove_provider(path, &mut document)?;
    }

    // 按文件中的顺序删除，使保留下来的注释顺序不变。
    let obsolete: Vec<String> = document
        .iter()
        .map(|(key, _)| key.to_owned())
        .filter(|key| {
            (FIXED_KEYS.contains(&key.as_str()) || previous_keys.contains(key))
                && !written_keys.contains(key)
        })
        .collect();
    let mut head = String::new();
    for key in obsolete {
        remove_key(&mut document, &key, &mut head);
    }

    Ok(Generated {
        content: format!("{head}{document}"),
        written_keys,
    })
}

/// 写顶层键；键已存在时只换值，保留它的注释与位置。
fn set(document: &mut DocumentMut, key: &str, mut value: Value) {
    match document.get_mut(key).and_then(Item::as_value_mut) {
        Some(old) => {
            *value.decor_mut() = old.decor().clone();
            *old = value;
        }
        None => {
            document.insert(key, Item::Value(value));
        }
    }
}

fn write_provider(
    path: &Path,
    document: &mut DocumentMut,
    custom: &Custom,
) -> Result<(), SwitchError> {
    let mut entries = vec![
        ("name", Value::from(custom.name)),
        ("base_url", custom.base_url.into()),
        ("wire_api", "responses".into()),
        ("experimental_bearer_token", custom.secret.into()),
    ];
    for (name, value) in custom.extra {
        let value = toml_value(value)
            .ok_or_else(|| SwitchError::InvalidProfile(format!("extra.{name}")))?;
        entries.push((name, value));
    }

    let providers = document
        .entry(PROVIDERS)
        .or_insert_with(|| {
            // 隐式表不输出自己的表头。
            let mut table = Table::new();
            table.set_implicit(true);
            Item::Table(table)
        })
        .as_table_like_mut()
        .ok_or_else(|| parse_error(path, "model_providers 不是表"))?;
    if let Some(table) = providers.get_mut(PROVIDER_ID).and_then(Item::as_table_mut) {
        // 沿用原表头的位置与注释。
        table.clear();
        for (key, value) in entries {
            table.insert(key, Item::Value(value));
        }
    } else {
        let mut table = Table::new();
        for (key, value) in entries {
            table.insert(key, Item::Value(value));
        }
        providers.insert(PROVIDER_ID, Item::Table(table));
    }
    Ok(())
}

fn remove_provider(path: &Path, document: &mut DocumentMut) -> Result<(), SwitchError> {
    let Some(providers) = document.get_mut(PROVIDERS) else {
        return Ok(());
    };
    let removed = providers
        .as_table_like_mut()
        .ok_or_else(|| parse_error(path, "model_providers 不是表"))?
        .remove(PROVIDER_ID);
    // 表头上方的注释不随表删除，移到文件末尾。
    if let Some(Item::Table(table)) = removed
        && let Some(comment) = comment(table.decor().prefix())
    {
        let trailing = document.trailing().as_str().unwrap_or_default();
        document.set_trailing(format!("{comment}{trailing}"));
    }
    Ok(())
}

/// 删除顶层键。键上方独立成行的注释不随键删除：接到前一个键之后，前面没有键时
/// 放到文件开头（`head`）。
fn remove_key(document: &mut DocumentMut, key: &str, head: &mut String) {
    let root = document.as_table_mut();
    let kept = root
        .key(key)
        .and_then(|key| comment(key.leaf_decor().prefix()))
        .map(str::to_owned);
    let previous = root
        .iter()
        .take_while(|(name, _)| *name != key)
        .filter(|(_, item)| item.is_value())
        .last()
        .map(|(name, _)| name.to_owned());
    root.remove(key);
    let Some(kept) = kept else {
        return;
    };
    match previous.and_then(|name| root.get_mut(&name)?.as_value_mut()) {
        Some(value) => {
            let suffix = value.decor().suffix().and_then(RawString::as_str);
            // 注释以换行结束，其后只可能是被删键的缩进。
            let lines = kept.rsplit_once('\n').map_or(&*kept, |(lines, _)| lines);
            let suffix = format!("{}\n{lines}", suffix.unwrap_or_default());
            value.decor_mut().set_suffix(suffix);
        }
        None => head.push_str(&kept),
    }
}

/// 装饰文字中含注释时返回它。
fn comment(decor: Option<&RawString>) -> Option<&str> {
    decor?.as_str().filter(|text| text.contains('#'))
}

/// JSON 值转 TOML 值；TOML 没有 null，超出 64 位的整数也无法表示。
fn toml_value(value: &Json) -> Option<Value> {
    match value {
        Json::Null => None,
        Json::Bool(value) => Some((*value).into()),
        Json::Number(value) => value.to_string().parse().ok(),
        Json::String(value) => Some(value.as_str().into()),
        Json::Array(items) => items
            .iter()
            .map(toml_value)
            .collect::<Option<Array>>()
            .map(Value::Array),
        Json::Object(fields) => fields
            .iter()
            .map(|(key, value)| Some((key.as_str(), toml_value(value)?)))
            .collect::<Option<InlineTable>>()
            .map(Value::InlineTable),
    }
}
