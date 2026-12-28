//! 界面语言：词条查找、占位符替换与 Slint 外部翻译器（plugin-spec.md §13、dev-ui.md U14）。
//!
//! `.slint` 的 `@tr()` 与应用层 Rust 拼装的界面文字都按原文整串查找当前语言插件的词条，
//! 找不到时显示原文。占位符规则与清单校验一致：`{}` 按出现顺序取参数，`{0}`、`{1}` 按序号取参数，
//! 字面花括号写作 `{{`、`}}`。

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::{Display, Write},
    fs,
    path::Path,
    sync::{Arc, RwLock},
};

use i_slint_core::translations::Translator;
use plugin::{BuiltinPlugin, HostInfo, PluginStatus, StringExpr, load_plugins};

use crate::{
    resources::builtin_plugins,
    usage::{PLUGIN_API_VERSION, read_plugin_rows},
};

/// 内置界面语言（简体中文）在设置文件中的取值。
pub const BUILTIN_LANGUAGE: &str = "zh-CN";

/// 一个已启用的语言插件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguagePlugin {
    pub id: String,
    /// 该语言的自称，显示在语言选项中。
    pub name: String,
    pub messages: BTreeMap<String, String>,
}

static MESSAGES: RwLock<Option<Arc<BTreeMap<String, String>>>> = RwLock::new(None);
static PLUGINS: RwLock<Vec<LanguagePlugin>> = RwLock::new(Vec::new());

/// 记录已启用的语言插件；随插件启停与重新加载更新。
pub fn set_plugins(plugins: Vec<LanguagePlugin>) {
    *PLUGINS.write().expect("语言插件锁已损坏") = plugins;
}

/// 按设置值切换界面语言；所选插件不可用时界面用内置中文，设置值保留。
pub fn apply_language(language: &str) {
    let messages = resolve(language, &PLUGINS.read().expect("语言插件锁已损坏")).cloned();
    apply(messages);
}

/// 切换界面语言；`None` 为内置简体中文。
///
/// 须在 Slint 平台创建之后的界面线程调用；调用后 `.slint` 的 `@tr()` 立即重新求值。
pub fn apply(messages: Option<BTreeMap<String, String>>) {
    let messages = messages.map(Arc::new);
    *MESSAGES.write().expect("界面词条锁已损坏") = messages.clone();
    let Some(context) = i_slint_core::SlintContext::current() else {
        return;
    };
    context.set_external_translator(
        messages.map(|messages| Box::new(Catalog(messages)) as Box<dyn Translator>),
    );
}

/// 按原文整串查找当前语言的词条并替换占位符；没有词条时显示原文。
pub fn translate(source: &str, args: &[&dyn Display]) -> String {
    let messages = MESSAGES.read().expect("界面词条锁已损坏");
    let template = messages
        .as_ref()
        .and_then(|messages| messages.get(source))
        .map_or(source, String::as_str);
    format_message(template, args)
}

/// 读取已启用的语言插件。
pub fn load_language_plugins(
    data_dir: &Path,
    db_path: &Path,
) -> Result<Vec<LanguagePlugin>, Box<dyn Error>> {
    let rows = read_plugin_rows(db_path)?;
    let builtin: Vec<_> = builtin_plugins()
        .iter()
        .map(|&(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect();
    let host = HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: env!("CARGO_PKG_VERSION").parse()?,
        other_ids: Vec::new(),
    };
    Ok(
        load_plugins(&builtin, &data_dir.join("plugins"), &host, &rows)?
            .into_iter()
            .filter(|plugin| plugin.status == PluginStatus::Enabled)
            .filter_map(|plugin| {
                let messages = plugin.language()?.messages.clone();
                let name = plugin.manifest.as_ref()?.plugin.name.clone();
                Some(LanguagePlugin {
                    id: plugin.id,
                    name,
                    messages,
                })
            })
            .collect(),
    )
}

/// 设置值对应的词条；插件不存在、未启用或加载失败时为 `None`，界面用内置中文，设置值保留。
pub fn resolve<'a>(
    language: &str,
    plugins: &'a [LanguagePlugin],
) -> Option<&'a BTreeMap<String, String>> {
    plugins
        .iter()
        .find(|plugin| plugin.id == language)
        .map(|plugin| &plugin.messages)
}

/// 替换占位符：`{}` 按出现顺序取参数，`{N}` 按序号取参数，`{{`、`}}` 为字面花括号。
/// 取不到参数的占位符与未转义的单个花括号原样保留。
fn format_message(template: &str, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut next = 0;
    let mut rest = template;
    while let Some(open) = rest.find(['{', '}']) {
        out.push_str(&rest[..open]);
        let tail = &rest[open..];
        let brace = tail.as_bytes()[0] as char;
        if tail.as_bytes().get(1) == Some(&tail.as_bytes()[0]) {
            out.push(brace);
            rest = &tail[2..];
            continue;
        }
        if brace == '}' {
            out.push('}');
            rest = &tail[1..];
            continue;
        }
        let Some(close) = tail.find('}') else {
            out.push_str(tail);
            return out;
        };
        let inner = &tail[1..close];
        let arg = if inner.is_empty() {
            let arg = args.get(next);
            next += 1;
            arg
        } else {
            inner
                .parse::<usize>()
                .ok()
                .and_then(|index| args.get(index))
        };
        match arg {
            Some(arg) => {
                let _ = write!(out, "{arg}");
            }
            None => out.push_str(&tail[..=close]),
        }
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Slint 的外部翻译器：只负责按原文整串查找词条，占位符由 Slint 自行替换。
struct Catalog(Arc<BTreeMap<String, String>>);

impl Translator for Catalog {
    fn translate<'a>(&'a self, string: &'a str, _context: Option<&'a str>) -> Cow<'a, str> {
        self.0
            .get(string)
            .map_or(Cow::Borrowed(string), |text| Cow::Borrowed(text.as_str()))
    }

    fn ntranslate<'a>(
        &'a self,
        n: u64,
        singular: &'a str,
        plural: &'a str,
        _context: Option<&'a str>,
    ) -> Cow<'a, str> {
        // 语言插件的词条没有复数形式，界面也不使用 `@tr(... | ...)`，按原文整串匹配单数形式。
        self.translate(if n == 1 { singular } else { plural }, None)
    }
}

/// 枚举程序内置的全部原文，供语言插件的词条覆盖比对测试使用：
/// `.slint` 的 `@tr()`、Rust 侧的 `tr!()` 与内置插件清单的显示文字（plugin-spec.md §13）。
///
/// 从源码目录读取，因此须在仓库内运行（`CARGO_MANIFEST_DIR` 指向 `crates/app`）。
pub fn source_texts() -> BTreeSet<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut texts = BTreeSet::new();
    for dir in ["ui", "src"] {
        collect_literals(&root.join(dir), &mut texts);
    }
    for &(_, manifest) in builtin_plugins() {
        manifest_display_texts(manifest, &mut texts);
    }
    texts.extend(quota::ALERT_TEMPLATES.iter().map(|text| (*text).to_owned()));
    texts
}

fn collect_literals(dir: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_literals(&path, out);
            continue;
        }
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        let marker = match path.extension().and_then(|ext| ext.to_str()) {
            Some("slint") => "@tr(",
            Some("rs") => "tr!(",
            _ => continue,
        };
        collect_literals_from_source(&source, marker, out);
    }
}

fn collect_literals_from_source(source: &str, marker: &str, out: &mut BTreeSet<String>) {
    let mut offset = 0;
    while let Some(rel) = source[offset..].find(marker) {
        let start = offset + rel;
        let after = start + marker.len();
        offset = after;
        if marker == "tr!("
            && source[..start]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '"' || ch == '\'')
        {
            continue;
        }
        if let Some(text) = string_literal(&source[after..]) {
            out.insert(text);
        }
    }
}

/// `rest` 以字符串字面量开头时返回其内容。
fn string_literal(rest: &str) -> Option<String> {
    let rest = rest.trim_start();
    let body = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = body.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '\n' => {
                    while chars
                        .next_if(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
                        .is_some()
                    {}
                }
                '\r' if chars.next_if_eq(&'\n').is_some() => {
                    while chars
                        .next_if(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
                        .is_some()
                    {}
                }
                other => out.push(other),
            },
            ch => out.push(ch),
        }
    }
    None
}

/// 清单中的显示文字：插件 `name`、`notice`、`[[user_env]]` 的 `clear_prompt`、`[[input]]` 的 `label`、额度窗口与余额的 `label`。
fn manifest_display_texts(text: &str, out: &mut BTreeSet<String>) {
    let Ok(manifest) = plugin::parse_manifest(text) else {
        return;
    };
    out.insert(manifest.plugin.name.clone());
    if let Some(notice) = &manifest.plugin.notice {
        out.insert(notice.clone());
    }
    out.extend(manifest.user_env.iter().map(|var| var.clear_prompt.clone()));
    out.extend(manifest.input.iter().map(|input| input.label.clone()));
    let Some(quota) = &manifest.quota else {
        return;
    };
    let labels = quota
        .report
        .window
        .iter()
        .flatten()
        .filter_map(|window| literal_label(window.label.as_ref()))
        .chain(
            quota
                .report
                .balance
                .iter()
                .flatten()
                .filter_map(|balance| literal_label(balance.label.as_ref())),
        );
    out.extend(labels);
}

fn literal_label(label: Option<&StringExpr>) -> Option<String> {
    match label? {
        StringExpr::Literal(text) => Some(text.clone()),
        StringExpr::Expr(_) => None,
    }
}

/// `@tr()` 与 `tr!()` 的 Rust 侧入口：原文必须是字符串字面量，以便枚举。
#[macro_export]
macro_rules! tr {
    ($source:expr) => {
        $crate::i18n::translate($source, &[])
    };
    ($source:expr, $($arg:expr),+ $(,)?) => {
        $crate::i18n::translate($source, &[$( &($arg) as &dyn ::std::fmt::Display ),+])
    };
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// 当前语言是进程内的一份状态，本模块的测试串行切换。
    static LANGUAGE: Mutex<()> = Mutex::new(());

    fn messages(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|&(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    #[test]
    fn placeholders_take_arguments_in_order_or_by_index() {
        let none: [&dyn Display; 0] = [];
        assert_eq!(format_message("账本", &none), "账本");
        assert_eq!(
            format_message("已导入 {} 个请求", &[&12]),
            "已导入 12 个请求"
        );
        assert_eq!(
            format_message("{0}-{1}-{2}", &[&2026, &12, &7]),
            "2026-12-7"
        );
        assert_eq!(format_message("{} 与 {}", &[&"甲", &"乙"]), "甲 与 乙");
        assert_eq!(format_message("{{}} {}", &[&1]), "{} 1");
        assert_eq!(format_message("{{{}}}", &[&1]), "{1}");
        // 取不到参数的占位符原样保留
        assert_eq!(format_message("{} {}", &[&1]), "1 {}");
        assert_eq!(format_message("{1}", &[&1]), "{1}");
        assert_eq!(format_message("未闭合 {", &none), "未闭合 {");
    }

    #[test]
    fn missing_entry_falls_back_to_the_original() {
        let _guard = LANGUAGE.lock().unwrap();
        apply(Some(messages(&[("账本", "Ledger")])));
        assert_eq!(translate("账本", &[]), "Ledger");
        assert_eq!(translate("概览", &[]), "概览");
        assert_eq!(translate("已导入 {} 个请求", &[&3]), "已导入 3 个请求");
        apply(Some(messages(&[(
            "已导入 {} 个请求",
            "{} requests imported",
        )])));
        assert_eq!(translate("已导入 {} 个请求", &[&3]), "3 requests imported");
        apply(None);
        assert_eq!(translate("账本", &[]), "账本");
    }

    #[test]
    fn unavailable_plugin_falls_back_to_builtin_chinese() {
        let plugins = [LanguagePlugin {
            id: "lang-example".into(),
            name: "Example".into(),
            messages: messages(&[("账本", "Ledger")]),
        }];
        assert_eq!(resolve("lang-example", &plugins).unwrap()["账本"], "Ledger");
        // 插件不存在或未启用（不在已启用列表中）时回落内置中文
        assert!(resolve("lang-missing", &plugins).is_none());
        assert!(resolve(BUILTIN_LANGUAGE, &plugins).is_none());
    }

    #[test]
    fn enumeration_covers_slint_rust_and_manifest_display_text() {
        crate::resources::init_from_repository();
        let texts = source_texts();
        // .slint 的 @tr()
        assert!(texts.contains("外观与语言"), ".slint");
        // Rust 侧的 tr!()
        assert!(texts.contains("简体中文"), "Rust");
        assert!(
            texts.iter().any(|text| text.contains("{}")),
            "带占位符的原文"
        );
    }

    #[test]
    fn scanner_ignores_non_standalone_tr_calls_and_decodes_escapes() {
        let sample = [
            "let a = ",
            "tr",
            "!(\"正常词条\");\n",
            "let b = include_s",
            "tr",
            "!(\"ignored.toml\");\n",
            "let c = my_",
            "tr",
            "!(\"also_ignored\");\n",
            "let d = \"",
            "tr",
            "!(\\\"quoted\\\")\";\n",
            "let e = ",
            "tr",
            "!(\"第一行\\n第二行\\t\\\"引号\\\"\\\\反斜杠\");\n",
            "let f = ",
            "tr",
            "!(\"续行\\\n                拼接\");\n",
        ]
        .concat();
        let mut out = BTreeSet::new();
        collect_literals_from_source(&sample, "tr!(", &mut out);
        assert!(out.contains("正常词条"));
        assert!(out.contains("第一行\n第二行\t\"引号\"\\反斜杠"));
        assert!(out.contains("续行拼接"));
        assert!(!out.contains("ignored.toml"));
        assert!(!out.contains("also_ignored"));
        assert_eq!(out.len(), 3);

        // Windows CRLF 行尾续行
        assert_eq!(
            string_literal("\"行一\\\r\n    行二\"").as_deref(),
            Some("行一行二")
        );
    }
}
