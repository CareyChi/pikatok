//! 插件清单加载、授权与重读判定。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use model::ExtraRoot;
use sha2::{Digest, Sha256};
use toml::{Table, Value};

use crate::{
    HostInfo, Language, Manifest, ManifestError, ValidationRule, Violation, parse_manifest,
    validate,
};

#[derive(Debug, Clone, Copy)]
pub struct BuiltinPlugin<'a> {
    pub directory: &'a str,
    pub manifest: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginStateRow {
    pub id: String,
    pub enabled: bool,
    pub last_detected: Option<bool>,
    pub approved_digest: Option<String>,
    /// 批准时的访问声明 JSON；只用于标出新增项，不参与授权判定。
    pub approved_access: Option<String>,
    pub extra_roots: Vec<ExtraRoot>,
    pub usage_digest: Option<String>,
    pub dedup_digest: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginSource {
    Builtin,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginStatus {
    Enabled,
    Disabled,
    NeedsApproval,
    NeedsReapproval,
    LoadFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDigests {
    pub access: String,
    pub usage: String,
    pub dedup: String,
    /// 按独立计时流标识记录读取签名，不触发普通用量重读。
    pub request_timing: BTreeMap<String, String>,
    /// 老清单中既有上下文后来只供标题使用时，仍识别其原有去重摘要。
    previous_session_context: Vec<String>,
}

#[derive(Debug)]
pub struct LoadedPlugin {
    pub id: String,
    pub source: PluginSource,
    pub manifest_path: PathBuf,
    pub status: PluginStatus,
    pub manifest: Option<Manifest>,
    /// 可展示的规范化访问声明。
    pub access: Option<Table>,
    pub digests: Option<PluginDigests>,
    pub extra_roots: Vec<ExtraRoot>,
    pub errors: Vec<PluginLoadError>,
}

impl LoadedPlugin {
    /// 开关不代表授权；加载失败、未经批准或待重新批准的清单都不可使用。
    pub fn authorized(&self) -> bool {
        matches!(self.status, PluginStatus::Enabled | PluginStatus::Disabled)
    }

    /// 语言插件的语言代码与词条。清单未通过校验或不是语言插件时为 None；调用方另须确认插件处于启用状态。
    pub fn language(&self) -> Option<&Language> {
        self.manifest.as_ref()?.language.as_ref()
    }
}

/// 读取已校验清单的首字推算标记；未知插件和未声明标记的旧清单均返回 false。
pub fn first_token_estimated(plugins: &[LoadedPlugin], plugin_id: &str) -> bool {
    plugins
        .iter()
        .find(|plugin| plugin.id == plugin_id)
        .and_then(|plugin| plugin.manifest.as_ref())
        .is_some_and(|manifest| manifest.plugin.first_token_estimated)
}

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("读取用户插件目录失败（{}）：{source}", path.display())]
    Directory { path: PathBuf, source: io::Error },
}

#[derive(Debug, thiserror::Error)]
pub enum PluginLoadError {
    #[error("读取清单失败：{0}")]
    Read(#[from] io::Error),
    #[error(transparent)]
    Parse(#[from] ManifestError),
    #[error("清单标识 {manifest_id} 与目录名不一致")]
    DirectoryId { manifest_id: String },
    #[error("只有内置插件可以声明 user_env")]
    UserEnvNotBuiltin,
    #[error(transparent)]
    Validation(#[from] Violation),
    #[error("无法序列化摘要输入：{0}")]
    Digest(#[from] toml::ser::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RereadAction {
    pub id: String,
    pub reread_needed: bool,
    pub drop_vanished: bool,
    pub usage_digest: String,
    pub dedup_digest: String,
}

/// user_dir 指向数据目录中的 plugins。按目录标识覆盖，再解析和校验选中的清单。
pub fn load_plugins(
    builtins: &[BuiltinPlugin<'_>],
    user_dir: &Path,
    host: &HostInfo,
    rows: &[PluginStateRow],
) -> Result<Vec<LoadedPlugin>, RegistryError> {
    let directory_error = |path: &Path, source| RegistryError::Directory {
        path: path.to_owned(),
        source,
    };
    let mut candidates: BTreeMap<_, _> = builtins
        .iter()
        .map(|builtin| {
            (
                builtin.directory.to_owned(),
                (
                    Path::new("plugins")
                        .join(builtin.directory)
                        .join("plugin.toml"),
                    Some(builtin.manifest),
                ),
            )
        })
        .collect();
    match fs::read_dir(user_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| directory_error(user_dir, error))?;
                let path = entry.path();
                if entry
                    .file_type()
                    .map_err(|error| directory_error(&path, error))?
                    .is_dir()
                {
                    candidates.insert(
                        entry.file_name().to_string_lossy().into_owned(),
                        (path.join("plugin.toml"), None),
                    );
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(directory_error(user_dir, error)),
    }
    let rows = index_rows(rows);
    Ok(candidates
        .into_iter()
        .map(|(id, (path, embedded))| {
            let row = rows.get(id.as_str()).copied();
            load_plugin(id, path, embedded, host, row)
        })
        .collect())
}

fn index_rows(rows: &[PluginStateRow]) -> BTreeMap<&str, &PluginStateRow> {
    rows.iter().map(|row| (row.id.as_str(), row)).collect()
}

/// 报表工具显式传入的样本允许在未安装客户端的机器上验证。已有开关和用户插件授权仍生效。
pub fn enable_explicit_builtins(plugins: &mut [LoadedPlugin], rows: &[PluginStateRow]) {
    for plugin in plugins {
        if plugin.source == PluginSource::Builtin
            && plugin.status == PluginStatus::Disabled
            && !rows.iter().any(|row| row.id == plugin.id)
        {
            plugin.status = PluginStatus::Enabled;
        }
    }
}

fn load_plugin(
    id: String,
    manifest_path: PathBuf,
    embedded: Option<&str>,
    host: &HostInfo,
    row: Option<&PluginStateRow>,
) -> LoadedPlugin {
    let source = if embedded.is_some() {
        PluginSource::Builtin
    } else {
        PluginSource::User
    };
    let mut plugin = LoadedPlugin {
        id,
        source,
        manifest_path,
        status: PluginStatus::LoadFailed,
        manifest: None,
        access: None,
        digests: None,
        extra_roots: row.map_or_else(Vec::new, |row| row.extra_roots.clone()),
        errors: Vec::new(),
    };
    let result = match embedded {
        Some(text) => prepare_plugin(&mut plugin, text, host, row),
        None => fs::read_to_string(&plugin.manifest_path)
            .map_err(PluginLoadError::from)
            .and_then(|text| prepare_plugin(&mut plugin, &text, host, row)),
    };
    if let Err(error) = result {
        plugin.errors.push(error);
    }
    plugin
}

fn prepare_plugin(
    plugin: &mut LoadedPlugin,
    text: &str,
    host: &HostInfo,
    row: Option<&PluginStateRow>,
) -> Result<(), PluginLoadError> {
    let manifest = parse_manifest(text)?;
    if manifest.plugin.id != plugin.id {
        plugin.errors.push(PluginLoadError::DirectoryId {
            manifest_id: manifest.plugin.id.clone(),
        });
    }
    if plugin.source == PluginSource::User && !manifest.user_env.is_empty() {
        plugin.errors.push(PluginLoadError::UserEnvNotBuiltin);
    }
    plugin
        .errors
        .extend(validate(&manifest, host).into_iter().map(|mut violation| {
            match violation.rule {
                ValidationRule::ApiVersion => {
                    violation.message = format!("需要适配 api_version {}", host.api_version);
                }
                ValidationRule::MinApp => {
                    if let Some(min_app) = &manifest.plugin.min_app {
                        violation.message = format!("{}（min_app: {min_app}）", violation.message);
                    }
                }
                _ => {}
            }
            PluginLoadError::Validation(violation)
        }));
    if !plugin.errors.is_empty() {
        return Ok(());
    }

    // E01 类型只支持反序列化。用同一份已校验清单的 TOML 树提取摘要字段。
    let raw: Table = text.parse().map_err(ManifestError::from)?;
    let access = access_declaration(&raw);
    let (usage, request_timing) = split_usage_declaration(&raw, &manifest)?;
    let dedup = dedup_declaration(&usage, SessionContext::WithSet);
    let mut previous_session_context = Vec::new();
    if tables(&usage, "stream").any(|s| tables(s, "rule").any(|r| r.contains_key("session_info"))) {
        for old in [SessionContext::Retain, SessionContext::OutputOnly] {
            let prior = dedup_declaration(&usage, old);
            if prior != dedup {
                previous_session_context.push(digest(&prior)?);
            }
        }
    }
    let digests = PluginDigests {
        access: digest(&access)?,
        usage: digest(&usage)?,
        request_timing,
        dedup: digest(&dedup)?,
        previous_session_context,
    };
    plugin.status = status(plugin.source, row, &digests.access, &manifest);
    plugin.manifest = Some(manifest);
    plugin.access = Some(access);
    plugin.digests = Some(digests);
    Ok(())
}

fn status(
    source: PluginSource,
    row: Option<&PluginStateRow>,
    access: &str,
    manifest: &Manifest,
) -> PluginStatus {
    if source == PluginSource::User {
        match row.and_then(|row| row.approved_digest.as_deref()) {
            None | Some("") => return PluginStatus::NeedsApproval,
            Some(approved) if approved != access => return PluginStatus::NeedsReapproval,
            Some(_) => {}
        }
    }
    if manifest.quota.is_some() && manifest.stream.is_empty() {
        return PluginStatus::Enabled;
    }
    if row.map_or(manifest.detect.is_some(), |row| !row.enabled) {
        PluginStatus::Disabled
    } else {
        PluginStatus::Enabled
    }
}

/// 只有已启用的插件可重读。调用方在重读结束后保存两个新摘要。
pub fn compare_digests(plugins: &[LoadedPlugin], rows: &[PluginStateRow]) -> Vec<RereadAction> {
    let rows = index_rows(rows);
    plugins
        .iter()
        .filter(|plugin| plugin.status == PluginStatus::Enabled)
        .filter_map(|plugin| {
            let digests = plugin.digests.as_ref()?;
            let row = rows.get(plugin.id.as_str());
            let old_usage = row.and_then(|row| row.usage_digest.as_deref());
            let old_dedup = row.and_then(|row| row.dedup_digest.as_deref());
            let drop_vanished = old_dedup != Some(digests.dedup.as_str())
                && !digests
                    .previous_session_context
                    .iter()
                    .any(|previous| old_dedup == Some(previous.as_str()));
            let reread_needed = old_dedup != Some(digests.dedup.as_str())
                || old_usage != Some(digests.usage.as_str());
            reread_needed.then(|| RereadAction {
                id: plugin.id.clone(),
                reread_needed,
                drop_vanished,
                usage_digest: digests.usage.clone(),
                dedup_digest: digests.dedup.clone(),
            })
        })
        .collect()
}

fn select(table: &Table, keys: &[&str]) -> Table {
    keys.iter()
        .filter_map(|&key| table.get(key).map(|value| (key.to_owned(), value.clone())))
        .collect()
}

fn tables<'a>(table: &'a Table, key: &str) -> impl Iterator<Item = &'a Table> {
    table
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_table)
}

fn is_timing_stream(stream: &Table) -> bool {
    stream.get("kind").and_then(Value::as_str) == Some("request_timing")
}

fn split_usage_declaration(
    raw: &Table,
    manifest: &Manifest,
) -> Result<(Table, BTreeMap<String, String>), toml::ser::Error> {
    let mut usage = select(raw, &["root", "stream"]);
    let mut signatures = BTreeMap::new();
    for stream in tables(raw, "stream").filter(|s| is_timing_stream(s)) {
        let ids = stream.get("roots").and_then(Value::as_array);
        let roots = tables(raw, "root")
            .filter(|root| match ids {
                Some(ids) => root.get("id").is_some_and(|id| ids.contains(id)),
                None => !root
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| manifest.is_timing_root(id)),
            })
            .cloned()
            .map(Value::Table)
            .collect();
        let signature = Table::from_iter([
            ("root".into(), Value::Array(roots)),
            ("stream".into(), Value::Table(stream.clone())),
        ]);
        signatures.insert(
            stream["id"].as_str().expect("已验证流标识").to_owned(),
            digest(&signature)?,
        );
    }
    if !signatures.is_empty() {
        for key in ["root", "stream"] {
            if let Some(Value::Array(items)) = usage.get_mut(key) {
                items.retain(|value| {
                    let t = value.as_table().expect("已验证清单声明");
                    if key == "stream" {
                        !is_timing_stream(t)
                    } else {
                        !t.get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| manifest.is_timing_root(id))
                    }
                });
                if items.is_empty() {
                    usage.remove(key);
                }
            }
        }
    }
    Ok((usage, signatures))
}

fn access_declaration(raw: &Table) -> Table {
    let mut access = select(raw, &["root", "credential"]);
    if let Some(Value::Table(detect)) = raw.get("detect") {
        let mut detect = detect.clone();
        for (_, value) in detect.iter_mut() {
            if let Value::Array(items) = value {
                normalize_strings(items, false);
            }
        }
        access.insert("detect".into(), Value::Table(detect));
    }
    let streams = tables(raw, "stream").map(|stream| {
        let mut fields = select(stream, &["id", "globs", "exclude", "roots"]);
        // 计时查询的范围也必须获批，旧清单的授权摘要保持原样。
        if is_timing_stream(stream) {
            fields.extend(select(stream, &["kind", "query"]));
        }
        for key in ["globs", "exclude", "roots"] {
            if let Some(Value::Array(values)) = fields.get_mut(key) {
                normalize_strings(values, false);
            }
        }
        Value::Table(fields)
    });
    access.insert("stream".into(), Value::Array(streams.collect()));
    // 新增正文路径、SQLite 读取范围必须重新授权；只改显示字段不影响用量摘要。
    let mut extra = std::collections::BTreeSet::new();
    for rule in tables(raw, "transcript") {
        let Some(stream) = rule.get("stream").and_then(Value::as_str) else {
            continue;
        };
        extra.insert((stream, "content"));
        for key in ["siblings", "query"] {
            if let Some(v) = rule.get(key).and_then(Value::as_str) {
                extra.insert((stream, v));
            }
        }
    }
    if !extra.is_empty() {
        access.insert(
            "transcript_access".into(),
            Value::Array(
                extra
                    .into_iter()
                    .map(|(id, v)| {
                        Value::Array(vec![Value::String(id.into()), Value::String(v.into())])
                    })
                    .collect(),
            ),
        );
    }

    let urls = tables(raw, "input")
        .filter(|input| input.get("type").and_then(Value::as_str) == Some("url"))
        .map(|input| Value::Table(select(input, &["id", "default"])));
    access.insert("url_input".into(), Value::Array(urls.collect()));

    if let Some(Value::Array(hosts)) = raw.get("quota").and_then(|quota| quota.get("hosts")) {
        let mut hosts = hosts.clone();
        normalize_strings(&mut hosts, true);
        if !hosts.is_empty() {
            access.insert("hosts".into(), Value::Array(hosts));
        }
    }
    if let Some(quota) = raw.get("quota").and_then(Value::as_table) {
        let commands: Vec<_> = tables(quota, "command")
            .map(|command| Value::Table(select(command, &["program", "args"])))
            .collect();
        // 不引入空字段，旧插件已批准的访问摘要保持不变；参数顺序影响授权。
        if !commands.is_empty() {
            access.insert("command".into(), Value::Array(commands));
        }
    }
    if let Some(declaration) = raw.get("pricing").and_then(Value::as_table) {
        let mut pricing_hosts = Vec::new();
        for source in tables(declaration, "source") {
            if let Some(host) = source
                .get("url")
                .and_then(Value::as_str)
                .and_then(pricing::sources::public_https_host)
            {
                pricing_hosts.push(Value::String(host.into()));
            }
            if let Some(Value::Array(hosts)) = source.get("redirect_hosts") {
                pricing_hosts.extend(hosts.iter().cloned());
            }
        }
        normalize_strings(&mut pricing_hosts, true);
        if !pricing_hosts.is_empty() {
            access.insert("pricing_hosts".into(), Value::Array(pricing_hosts));
        }
    }
    access
}

fn normalize_strings(values: &mut Vec<Value>, lowercase: bool) {
    if lowercase {
        for value in values.iter_mut() {
            if let Value::String(text) = value {
                text.make_ascii_lowercase();
            }
        }
    }
    values.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    values.dedup();
}

// 单纯增加推理强度或耗时字段不能使已消失文件的历史请求失效：
// - 推强度上下文沿用旧规则：只排除仅被 emit.effort 直接读取、且未被任何其他位置（含其他 set）引用的变量；
// - 计时上下文允许沿 set 依赖做间接闭包，只从 emit.duration_ms、emit.first_token_ms 出发；
// - 未声明这两个计时字段的清单结果与旧算法逐字节一致。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionContext {
    Retain,
    OutputOnly,
    WithSet,
}

fn excluded_display_context(stream: &Table, mode: SessionContext) -> BTreeSet<&str> {
    fn refs<'a>(value: &'a Value, into: &mut BTreeSet<&'a str>) {
        match value {
            Value::Table(t) => {
                if let Some(name) = t.get("ctx").and_then(Value::as_str) {
                    into.insert(name);
                }
                for child in t.values() {
                    refs(child, into);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| refs(item, into)),
            _ => {}
        }
    }
    let mut effort_roots = BTreeSet::new();
    let mut timing_roots = BTreeSet::new();
    let mut other_roots = BTreeSet::new();
    let mut set_deps: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let with_set = mode == SessionContext::WithSet
        && tables(stream, "rule").any(|r| r.contains_key("session_info"));
    if let Some(doc) = stream.get("document_context") {
        if with_set && let Some(vars) = doc.as_table() {
            for (name, expr) in vars {
                refs(expr, set_deps.entry(name).or_default());
            }
        } else {
            refs(doc, &mut other_roots);
        }
    }
    for rule in tables(stream, "rule") {
        let info_only = rule.contains_key("session_info")
            && !["emit", "quota", "set"]
                .iter()
                .any(|key| rule.contains_key(*key));
        let sets = rule.get("set").and_then(Value::as_table);
        let metadata_output = rule.contains_key("session_info")
            && !rule.contains_key("emit")
            && !rule.contains_key("quota");
        if with_set
            && metadata_output
            && let Some(sets) = sets
        {
            timing_roots.extend(sets.keys().map(String::as_str));
        }
        for (key, value) in rule {
            let control = matches!(key.as_str(), "when" | "each");
            // 条件限定这个 set 何时生效；若该变量也参与用量，它及条件依赖都必须保留。
            if with_set
                && control
                && !rule.contains_key("emit")
                && !rule.contains_key("quota")
                && let Some(sets) = sets
            {
                for target in sets.keys() {
                    refs(value, set_deps.entry(target).or_default());
                }
                if metadata_output {
                    refs(value, &mut timing_roots);
                }
                continue;
            }
            if key == "session_info" || (info_only && control) {
                if mode != SessionContext::Retain {
                    refs(value, &mut timing_roots);
                }
                continue;
            }
            if key == "emit" {
                if let Some(emit) = value.as_table() {
                    for (field, expr) in emit {
                        refs(
                            expr,
                            match field.as_str() {
                                "effort" => &mut effort_roots,
                                "duration_ms" | "first_token_ms" => &mut timing_roots,
                                _ => &mut other_roots,
                            },
                        );
                    }
                }
            } else if key == "set" {
                if let Some(set) = value.as_table() {
                    for (name, expr) in set {
                        refs(expr, set_deps.entry(name.as_str()).or_default());
                    }
                }
            } else {
                refs(value, &mut other_roots);
            }
        }
    }

    let mut excluded = BTreeSet::new();
    for &name in &effort_roots {
        if !other_roots.contains(name)
            && !timing_roots.contains(name)
            && !set_deps.values().any(|deps| deps.contains(name))
        {
            excluded.insert(name);
        }
    }

    if !timing_roots.is_empty() {
        let mut timing_only = BTreeSet::new();
        let mut stack: Vec<&str> = timing_roots.into_iter().collect();
        while let Some(name) = stack.pop() {
            if timing_only.insert(name)
                && let Some(deps) = set_deps.get(name)
            {
                stack.extend(deps.iter().copied());
            }
        }
        let mut queue: Vec<&str> = other_roots.into_iter().chain(effort_roots).collect();
        for (&target, deps) in &set_deps {
            if !timing_only.contains(target) {
                queue.extend(deps.iter().copied());
            }
        }
        while let Some(name) = queue.pop() {
            if timing_only.remove(name)
                && let Some(deps) = set_deps.get(name)
            {
                queue.extend(deps.iter().copied());
            }
        }
        excluded.extend(timing_only);
    }

    excluded
}

fn dedup_declaration(raw: &Table, mode: SessionContext) -> Table {
    let streams = tables(raw, "stream").filter_map(|stream| {
        let has_info = tables(stream, "rule").any(|r| r.contains_key("session_info"));
        if has_info
            && !tables(stream, "rule").any(|r| r.contains_key("emit") || r.contains_key("quota"))
        {
            // 独立元数据流没有可重新裁决的用量，即使它有自己的上下文。
            return None;
        }
        let mut fields = select(stream, &["document_context"]);
        let excluded = excluded_display_context(stream, mode);
        if has_info
            && mode != SessionContext::Retain
            && let Some(Value::Table(doc)) = fields.get_mut("document_context")
        {
            // 旧算法保留了仅供 effort / 耗时使用的文档上下文，只跳过本次新增的元数据专用变量。
            let prior = excluded_display_context(stream, SessionContext::Retain);
            doc.retain(|key, _| !excluded.contains(key) || prior.contains(key));
            if doc.is_empty() {
                fields.remove("document_context");
            }
        }
        let rules: Vec<_> = tables(stream, "rule")
            .filter_map(|rule| {
                let mut fields = select(rule, &["set", "on_duplicate"]);
                if rule.contains_key("session_info") && !rule.contains_key("emit") {
                    fields.remove("on_duplicate");
                }
                if !excluded.is_empty()
                    && let Some(Value::Table(set)) = fields.get_mut("set")
                {
                    set.retain(|name, _| !excluded.contains(name));
                    if set.is_empty() {
                        fields.remove("set");
                    }
                }
                if let Some(dedup) = rule.get("emit").and_then(|emit| emit.get("dedup")) {
                    fields.insert("dedup".into(), dedup.clone());
                }
                (!fields.is_empty()).then_some(Value::Table(fields))
            })
            .collect();
        if !rules.is_empty() {
            fields.insert("rule".into(), Value::Array(rules));
        }
        if fields.is_empty() {
            return None;
        }
        fields.extend(select(stream, &["id"]));
        Some(Value::Table(fields))
    });
    Table::from_iter([("stream".into(), Value::Array(streams.collect()))])
}

fn digest(table: &Table) -> Result<String, toml::ser::Error> {
    let canonical = toml::to_string(table)?;
    Ok(format!("{:x}", Sha256::digest(canonical.as_bytes())))
}

#[cfg(test)]
mod quota_access_tests {
    use super::*;

    #[test]
    fn command_access_tracks_program_and_argument_boundaries_and_order() {
        let access = |p: &str, a: &str| {
            let raw: Table = format!("[[quota.command]]\nid='id'\nprogram='{p}'\nargs={a}")
                .parse()
                .unwrap();
            access_declaration(&raw)
        };
        let first = access("example", "['a','b']");
        assert_ne!(first, access("another", "['a','b']"));
        assert_ne!(first, access("example", "['b','a']"));
        assert_ne!(first, access("example", "['a b']"));
        assert!(!access_declaration(&Table::new()).contains_key("command"));
    }

    #[test]
    fn pricing_initial_and_redirect_hosts_are_part_of_access_not_usage() {
        let make_raw = |host, redirects: &str| -> Table {
            format!("[[pricing.source]]\nurl='https://{host}/prices'\nredirect_hosts={redirects}\n")
                .parse()
                .unwrap()
        };
        let raw = make_raw("p.example.com", "['a.example.com', 'b.example.com']");
        let changed = make_raw("p.example.com", "['a.example.com', 'c.example.com']");
        let reordered = make_raw("P.example.com", "['b.example.com', 'a.example.com']");
        assert_ne!(access_declaration(&raw), access_declaration(&changed));
        assert_eq!(access_declaration(&raw), access_declaration(&reordered));
        assert_ne!(
            access_declaration(&raw),
            access_declaration(&make_raw(
                "q.example.com",
                "['a.example.com', 'b.example.com']"
            ))
        );
        assert!(!access_declaration(&Table::new()).contains_key("pricing_hosts"));
    }
}
