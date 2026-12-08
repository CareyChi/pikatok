//! 内置英文语言插件覆盖与占位符校验（plugin-spec.md §13）。

mod common;

use std::{collections::BTreeSet, fs, path::Path};

use app::i18n;
use plugin::{Expr, HostInfo, StringExpr, parse_manifest, validate};

/// 提取模板中的占位符参数索引集合：`{}` 按出现顺序编号，`{N}` 取序号，`{{`、`}}` 为字面花括号。
fn placeholder_indices(template: &str) -> Result<BTreeSet<usize>, String> {
    let mut indices = BTreeSet::new();
    let mut next = 0usize;
    let mut rest = template;
    while let Some(pos) = rest.find(['{', '}']) {
        let tail = &rest[pos..];
        let brace = tail.as_bytes()[0];
        if tail.as_bytes().get(1) == Some(&brace) {
            rest = &tail[2..];
            continue;
        }
        if brace == b'}' {
            return Err(format!("未转义的 `}}`：{template:?}"));
        }
        let Some(close) = tail.find('}') else {
            return Err(format!("未闭合的 `{{`：{template:?}"));
        };
        let inner = &tail[1..close];
        if inner.is_empty() {
            indices.insert(next);
            next += 1;
        } else {
            let index = inner
                .parse::<usize>()
                .map_err(|_| format!("无效占位符 `{{{inner}}}`：{template:?}"))?;
            indices.insert(index);
        }
        rest = &tail[close + 1..];
    }
    Ok(indices)
}

#[test]
fn lang_en_covers_all_source_texts_with_matching_placeholders() {
    common::init_resources();
    let manifest_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/lang-en/plugin.toml");
    let content = fs::read_to_string(&manifest_path)
        .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", manifest_path.display()));
    let manifest = parse_manifest(&content).expect("解析 plugins/lang-en/plugin.toml 失败");

    let host = HostInfo {
        api_version: 1,
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        other_ids: Vec::new(),
    };
    let violations = validate(&manifest, &host);
    assert!(
        violations.is_empty(),
        "plugins/lang-en/plugin.toml 清单校验失败：{violations:?}"
    );

    let language = manifest
        .language
        .as_ref()
        .expect("plugins/lang-en/plugin.toml 缺少 [language] 段");

    let sources = i18n::source_texts();
    let mut missing = Vec::new();
    let mut empty = Vec::new();
    let mut mismatched = Vec::new();

    for source in &sources {
        match language.messages.get(source) {
            None => missing.push(source.as_str()),
            Some(translation) if translation.trim().is_empty() => empty.push(source.as_str()),
            Some(translation) => {
                let expected = placeholder_indices(source)
                    .unwrap_or_else(|err| panic!("原文占位符无效：{err}"));
                let actual = placeholder_indices(translation)
                    .unwrap_or_else(|err| panic!("译文占位符无效（原文 {source:?}）：{err}"));
                if expected != actual {
                    mismatched.push(format!(
                        "{source:?} -> {translation:?} (期望 {expected:?}，实际 {actual:?})"
                    ));
                }
            }
        }
    }

    assert!(
        missing.is_empty(),
        "plugins/lang-en/plugin.toml 缺失 {} / {} 条原文：\n{}",
        missing.len(),
        sources.len(),
        missing
            .iter()
            .map(|text| format!("  {text:?}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(empty.is_empty(), "以下原文的译文为空：\n{empty:#?}");
    assert!(
        mismatched.is_empty(),
        "以下词条的占位符集合与原文不一致：\n{}",
        mismatched.join("\n")
    );
}

fn collect_non_ascii_constants(expr: &Expr, out: &mut Vec<String>) {
    if let Some(s) = expr.r#const.as_ref().and_then(|v| v.as_str())
        && !s.is_ascii()
    {
        out.push(s.to_owned());
    }
    if let Some(s) = expr.default.as_ref().and_then(|v| v.as_str())
        && !s.is_ascii()
    {
        out.push(s.to_owned());
    }
    if let Some(table) = &expr.table {
        for v in table.values() {
            if let Some(s) = v.as_str()
                && !s.is_ascii()
            {
                out.push(s.to_owned());
            }
        }
    }
    for list in [
        &expr.first,
        &expr.max,
        &expr.sum,
        &expr.sub,
        &expr.mul,
        &expr.div,
        &expr.concat,
    ]
    .into_iter()
    .flatten()
    {
        for child in list {
            collect_non_ascii_constants(child, out);
        }
    }
    for child in [&expr.delta, &expr.find, &expr.map, &expr.regex]
        .into_iter()
        .flatten()
    {
        collect_non_ascii_constants(child, out);
    }
}

#[test]
fn builtin_plugin_quota_label_exprs_have_no_non_ascii_constants() {
    let plugins_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let mut entries: Vec<_> = fs::read_dir(&plugins_dir)
        .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", plugins_dir.display()))
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("plugin.toml"))
        .filter(|path| path.is_file())
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "未找到内置插件清单");

    let mut violations = Vec::new();
    for path in entries {
        let content = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("读取 {} 失败：{err}", path.display()));
        let manifest = parse_manifest(&content)
            .unwrap_or_else(|err| panic!("解析 {} 失败：{err}", path.display()));
        let plugin_id = &manifest.plugin.id;

        if let Some(quota) = &manifest.quota {
            for (idx, window) in quota.report.window.iter().flatten().enumerate() {
                if let Some(StringExpr::Expr(expr)) = &window.label {
                    let mut found = Vec::new();
                    collect_non_ascii_constants(expr, &mut found);
                    if !found.is_empty() {
                        violations.push(format!(
                            "{plugin_id} quota.report.window[{idx}].label 含非 ASCII 常量：{found:?}"
                        ));
                    }
                }
            }
            for (idx, balance) in quota.report.balance.iter().flatten().enumerate() {
                if let Some(StringExpr::Expr(expr)) = &balance.label {
                    let mut found = Vec::new();
                    collect_non_ascii_constants(expr, &mut found);
                    if !found.is_empty() {
                        violations.push(format!(
                            "{plugin_id} quota.report.balance[{idx}].label 含非 ASCII 常量：{found:?}"
                        ));
                    }
                }
            }
        }

        for stream in &manifest.stream {
            for (rule_idx, rule) in stream.rule.iter().enumerate() {
                for (win_idx, window) in rule.quota.iter().flatten().enumerate() {
                    if let Some(StringExpr::Expr(expr)) = &window.label {
                        let mut found = Vec::new();
                        collect_non_ascii_constants(expr, &mut found);
                        if !found.is_empty() {
                            violations.push(format!(
                                "{plugin_id} stream[{}].rule[{rule_idx}].quota[{win_idx}].label 含非 ASCII 常量：{found:?}",
                                stream.id
                            ));
                        }
                    }
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "内置插件清单的非字面量额度标签包含无法翻译的非 ASCII 字符串常量：\n{}",
        violations.join("\n")
    );
}
