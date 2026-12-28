//! 插件清单、根目录与数据流统计的读取，在后台线程执行（dev-ui.md U08）。

use std::{
    collections::BTreeSet,
    error::Error,
    fs,
    path::{Path, PathBuf},
};

use model::ExtraRoot;
use plugin::{
    BuiltinPlugin, Environment, HostInfo, InputDefault, InputType, LoadedPlugin, Manifest,
    ManifestError, OperatingSystem, PluginLoadError, PluginSource, PluginStatus, RootError,
    load_plugins, parse_manifest, resolve_roots,
};
use serde::{Deserialize, Serialize};
use store::StreamStats;

use crate::{
    bridge::main_window::{
        ledger::format::plugin_color_index, plugin_meta::PluginMetas, ui::PluginOrigin,
    },
    usage::{PLUGIN_API_VERSION, read_plugin_rows},
};

/// 访问声明。序列化结果即 `plugins.approved_access`；`added` 只用于显示，不保存。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Access {
    pub paths: Vec<AccessPath>,
    pub hosts: Vec<AccessHost>,
    /// `url` 类型的输入。
    pub inputs: Vec<AccessInput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathKind {
    Detection,
    Root,
    Files,
    Excluded,
    Credential,
    Keychain,
    Command,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessPath {
    pub kind: PathKind,
    pub value: String,
    #[serde(skip)]
    pub added: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessHost {
    pub name: String,
    #[serde(skip)]
    pub added: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccessInput {
    pub id: String,
    /// 显示名不属于访问声明。
    #[serde(skip)]
    pub label: String,
    pub default: String,
    #[serde(skip)]
    pub added: bool,
}

impl Access {
    /// 标出批准时没有的项；`url` 输入按 id 与缺省值比较（decisions.md D59）。
    fn mark_added(&mut self, approved: &Self) {
        for path in &mut self.paths {
            path.added = !approved
                .paths
                .iter()
                .any(|old| old.kind == path.kind && old.value == path.value);
        }
        for host in &mut self.hosts {
            host.added = !approved.hosts.iter().any(|old| old.name == host.name);
        }
        for input in &mut self.inputs {
            input.added = !approved
                .inputs
                .iter()
                .any(|old| old.id == input.id && old.default == input.default);
        }
    }

    pub fn clear_added(&mut self) {
        self.paths.iter_mut().for_each(|path| path.added = false);
        self.hosts.iter_mut().for_each(|host| host.added = false);
        self.inputs.iter_mut().for_each(|input| input.added = false);
    }
}

#[derive(Debug, Clone)]
pub struct ManualRoot {
    pub root: ExtraRoot,
    pub exists: bool,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub badge: String,
    pub color_index: i32,
    pub version: String,
    pub origin: PluginOrigin,
    pub language: bool,
    pub usage: bool,
    pub quota: bool,
    pub status: PluginStatus,
    pub has_row: bool,
    pub installed: Option<bool>,
    /// 状态行存在且未启用：待授权的插件不再自动询问。
    pub declined: bool,
    pub access_digest: Option<String>,
    pub access: Access,
    /// 实际存在的自动根目录。
    pub auto_roots: Vec<(Option<String>, String)>,
    pub manual_roots: Vec<ManualRoot>,
    /// 根目录候选声明过的 `id`。
    pub root_ids: Vec<String>,
    pub takes_roots: bool,
    pub root_error: Option<String>,
    pub streams: Vec<String>,
    /// 清单中的 `notice`（plugin-spec.md §3.1）。
    pub notice: Option<String>,
    /// `[[user_env]]` 的 `clear_prompt`，按声明顺序（plugin-spec.md §3.5）。
    pub clear_prompts: Vec<String>,
    pub manifest_path: PathBuf,
    /// 行号（0 表示没有）与原因。
    pub errors: Vec<(i32, String)>,
}

impl Entry {
    pub fn pending(&self) -> bool {
        matches!(
            self.status,
            PluginStatus::NeedsApproval | PluginStatus::NeedsReapproval
        )
    }
}

/// 读取全部插件及其状态。
pub fn load(
    data_dir: &Path,
    db_path: &Path,
    builtins: &[(&str, &str)],
    env: &Result<Environment, RootError>,
) -> Result<Vec<Entry>, Box<dyn Error>> {
    let rows = read_plugin_rows(db_path)?;
    let embedded: Vec<_> = builtins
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
    let plugins = load_plugins(&embedded, &data_dir.join("plugins"), &host, &rows)?;
    plugins
        .into_iter()
        .map(|plugin| {
            let row = rows.iter().find(|row| row.id == plugin.id);
            let mut entry = describe(plugin, builtins, env);
            entry.has_row = row.is_some();
            if entry.installed.is_some() && !entry.pending() {
                entry.installed = Some(row.and_then(|r| r.last_detected).unwrap_or(false));
            }
            entry.declined = row.is_some_and(|row| !row.enabled);
            // 没有保存过声明时无可比对象，不标新增。
            if entry.status == PluginStatus::NeedsReapproval
                && let Some(approved) = row.and_then(|row| row.approved_access.as_deref())
            {
                entry.access.mark_added(&serde_json::from_str(approved)?);
            }
            Ok(entry)
        })
        .collect()
}

/// 读取账本中有用量的插件；结果按标识排序。
pub fn usage_ids(db_path: &Path) -> Result<Vec<String>, store::StoreError> {
    store::query_rollup_plugin_ids(&store::open_read_only(db_path)?)
}

/// 读取一个插件各数据流的统计。
pub fn stream_stats(db_path: &Path, plugin_id: &str) -> Result<Vec<StreamStats>, Box<dyn Error>> {
    let db = store::open_read_only(db_path)?;
    Ok(store::query_stream_stats(&db, Some(plugin_id))?)
}

fn describe(
    plugin: LoadedPlugin,
    builtins: &[(&str, &str)],
    env: &Result<Environment, RootError>,
) -> Entry {
    let builtin = builtins.iter().find(|(id, _)| *id == plugin.id);
    let origin = match plugin.source {
        PluginSource::Builtin => PluginOrigin::Builtin,
        PluginSource::User if builtin.is_some() => PluginOrigin::Override,
        PluginSource::User => PluginOrigin::User,
    };
    let errors = if plugin.errors.is_empty() {
        Vec::new()
    } else {
        // 读不出清单时该项错误已在列表中，名称退回标识。
        let text = match plugin.source {
            PluginSource::Builtin => builtin.map(|(_, text)| (*text).to_owned()),
            PluginSource::User => fs::read_to_string(&plugin.manifest_path).ok(),
        }
        .unwrap_or_default();
        plugin
            .errors
            .iter()
            .map(|error| error_line(error, &text))
            .collect()
    };
    // 加载失败的清单只要能解析，仍显示其名称与版本。
    let unvalidated = match (&plugin.manifest, plugin.source) {
        (Some(_), _) => None,
        (None, PluginSource::Builtin) => builtin.and_then(|(_, text)| parse_manifest(text).ok()),
        (None, PluginSource::User) => fs::read_to_string(&plugin.manifest_path)
            .ok()
            .and_then(|text| parse_manifest(&text).ok()),
    };
    let info = plugin
        .manifest
        .as_ref()
        .or(unvalidated.as_ref())
        .map(|manifest| &manifest.plugin);
    let name = info.map_or_else(|| plugin.id.clone(), |info| info.name.clone());
    let badge = info
        .and_then(|info| info.badge.clone())
        .unwrap_or_else(|| PluginMetas::default().get(&name).badge.to_string());

    let mut entry = Entry {
        color_index: plugin_color_index(&plugin.id),
        badge,
        version: info.map_or_else(String::new, |info| info.version.clone()),
        name,
        id: plugin.id,
        origin,
        language: info.is_some_and(|info| matches!(info.kind, plugin::PluginKind::Language)),
        usage: false,
        quota: false,
        status: plugin.status,
        has_row: false,
        installed: plugin
            .manifest
            .as_ref()
            .and_then(|m| m.detect.as_ref())
            .map(|_| false),
        declined: false,
        access_digest: plugin.digests.map(|digests| digests.access),
        access: Access::default(),
        auto_roots: Vec::new(),
        manual_roots: Vec::new(),
        root_ids: Vec::new(),
        takes_roots: false,
        root_error: None,
        streams: Vec::new(),
        notice: None,
        clear_prompts: Vec::new(),
        manifest_path: plugin.manifest_path,
        errors,
    };
    let Some(manifest) = plugin.manifest else {
        return entry;
    };

    entry.usage = !manifest.stream.is_empty();
    entry.quota = manifest.quota.is_some();
    entry.notice = manifest.plugin.notice.clone();
    entry.clear_prompts = manifest
        .user_env
        .iter()
        .map(|var| var.clear_prompt.clone())
        .collect();
    entry.access = access(&manifest);
    entry.streams = manifest.stream.iter().map(|s| s.id.clone()).collect();
    entry.takes_roots = !manifest.root.is_empty() || !manifest.stream.is_empty();
    entry.root_ids = manifest
        .root
        .iter()
        .filter_map(|root| root.id.clone())
        .fold(Vec::new(), |mut ids, id| {
            if !ids.contains(&id) {
                ids.push(id);
            }
            ids
        });
    entry.manual_roots = plugin
        .extra_roots
        .into_iter()
        .map(|root| ManualRoot {
            exists: root.path.exists(),
            root,
        })
        .collect();

    // 未经授权的插件不按其声明访问文件系统（architecture.md §6.1）。
    if entry.pending() {
        return entry;
    }
    let resolved = match env {
        Ok(env) => resolve_roots(&manifest.root, &[], env).map_err(|error| error.to_string()),
        Err(error) => Err(error.to_string()),
    };
    match resolved {
        Ok(resolution) => {
            entry.auto_roots = resolution
                .roots
                .into_iter()
                .map(|root| (root.id, root.path.display().to_string()))
                .collect();
            if !resolution.errors.is_empty() {
                entry.root_error = Some(
                    resolution
                        .errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("；"),
                );
            }
        }
        Err(error) => entry.root_error = Some(error),
    }
    entry
}

fn error_line(error: &PluginLoadError, text: &str) -> (i32, String) {
    if let PluginLoadError::Parse(ManifestError::Parse(parse)) = error {
        let line = parse
            .span()
            .and_then(|span| text.get(..span.start))
            .map_or(0, |head| head.matches('\n').count() as i32 + 1);
        return (line, parse.message().to_owned());
    }
    (0, error.to_string())
}

/// 清单中全部平台的访问声明（plugin-spec.md §2.2）。
fn access(manifest: &Manifest) -> Access {
    let mut paths = Vec::new();
    if let Some(d) = &manifest.detect {
        for (kind, entries) in [
            ("PATH", &d.commands),
            ("Path", &d.paths),
            ("Windows", &d.windows_apps),
            ("Linux desktop", &d.linux_desktop),
        ] {
            paths.extend(
                entries
                    .iter()
                    .map(|v| path(PathKind::Detection, format!("{kind}: {v}"))),
            );
        }
    }
    for root in &manifest.root {
        let prefix = root
            .id
            .as_ref()
            .map_or_else(String::new, |id| format!("{id}: "));
        let pointer = root.pointer.as_deref().unwrap_or_default();
        let candidates = [
            root.env.as_ref().map(|name| format!("{{env:{name}}}")),
            root.path.clone(),
            root.windows.as_ref().map(|path| format!("Windows: {path}")),
            root.macos.as_ref().map(|path| format!("macOS: {path}")),
            root.linux.as_ref().map(|path| format!("Linux: {path}")),
            root.json_file
                .as_ref()
                .map(|file| format!("{file}#{pointer}")),
            root.toml_file
                .as_ref()
                .map(|file| format!("TOML: {file}#{pointer}")),
        ];
        paths.extend(candidates.into_iter().flatten().map(|value| {
            let value = match &root.relative_to {
                Some(base) => format!("{prefix}{value} (relative_to: {base})"),
                None => format!("{prefix}{value}"),
            };
            path(PathKind::Root, value)
        }));
    }
    for stream in &manifest.stream {
        // 与摘要一致：根目录 id 的书写顺序不算声明变化。
        let prefix = stream.roots.as_ref().map_or_else(String::new, |roots| {
            let ids: BTreeSet<&str> = roots.iter().map(String::as_str).collect();
            format!("{}: ", Vec::from_iter(ids).join(", "))
        });
        paths.extend(
            stream
                .globs
                .iter()
                .map(|glob| path(PathKind::Files, format!("{prefix}{glob}"))),
        );
        paths.extend(
            stream
                .exclude
                .iter()
                .flatten()
                .map(|glob| path(PathKind::Excluded, format!("{prefix}{glob}"))),
        );
    }
    let mut transcript_paths = BTreeSet::new();
    for rule in &manifest.transcript {
        transcript_paths.insert(format!("{}: {}", crate::tr!("会话正文"), rule.stream));
        for value in [rule.siblings.as_deref(), rule.query.as_deref()]
            .into_iter()
            .flatten()
        {
            transcript_paths.insert(format!(
                "{}: {} · {value}",
                crate::tr!("会话正文"),
                rule.stream
            ));
        }
    }
    paths.extend(
        transcript_paths
            .into_iter()
            .map(|s| path(PathKind::Files, s)),
    );
    for source in manifest.credential.iter().flat_map(|c| &c.from) {
        let suffix = source.os.as_ref().map_or("", |os| match os {
            OperatingSystem::Windows => " (Windows)",
            OperatingSystem::Macos => " (macOS)",
            OperatingSystem::Linux => " (Linux)",
        });
        for file in [&source.root_file, &source.path].into_iter().flatten() {
            paths.push(path(PathKind::Credential, format!("{file}{suffix}")));
        }
        if let Some(service) = &source.keychain_service {
            let account = source
                .keychain_account
                .as_ref()
                .map_or_else(String::new, |account| format!(" / {account}"));
            paths.push(path(
                PathKind::Keychain,
                format!("{service}{account}{suffix}"),
            ));
        }
    }

    for command in manifest.quota.iter().flat_map(|quota| &quota.command) {
        let display = std::iter::once(&command.program)
            .chain(&command.args)
            .map(|part| {
                if !part.is_empty()
                    && part
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || b"-_./".contains(&ch))
                {
                    part.clone()
                } else {
                    // 保留参数边界；空串、空格、引号与不可见字符不应伪装成另一条声明。
                    format!("{part:?}")
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        paths.push(path(PathKind::Command, display));
    }
    let hosts = manifest
        .quota
        .iter()
        .flat_map(|quota| &quota.hosts)
        .map(|host| host.to_ascii_lowercase())
        .chain(
            manifest
                .pricing
                .iter()
                .flat_map(|p| &p.source)
                .flat_map(|s| s.hosts().unwrap_or_default()),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|name| AccessHost { name, added: false })
        .collect();
    let inputs = manifest
        .input
        .iter()
        .filter(|input| matches!(input.r#type, InputType::Url))
        .map(|input| {
            let default = match &input.default {
                Some(InputDefault::String(value)) => value.clone(),
                Some(InputDefault::Integer(value)) => value.to_string(),
                None => String::new(),
            };
            AccessInput {
                id: input.id.clone(),
                label: input.label.clone(),
                default,
                added: false,
            }
        })
        .collect();
    Access {
        paths,
        hosts,
        inputs,
    }
}

fn path(kind: PathKind, value: String) -> AccessPath {
    AccessPath {
        kind,
        value,
        added: false,
    }
}

#[cfg(test)]
mod command_access_tests {
    use super::*;

    #[test]
    fn command_arguments_keep_boundaries_and_mark_changes() {
        let text = r#"
[plugin]
api_version = 1
id = "example-local"
name = "Example"
version = "1.0.0"
kind = "service"
[quota]
account = "auto"
hosts = []
[quota.report]
[[quota.command]]
id = "usage"
program = "example-cli"
args = ["usage", "--format", "two words", ""]
"#;
        let first = access(&parse_manifest(text).unwrap());
        let command = first
            .paths
            .iter()
            .find(|p| p.kind == PathKind::Command)
            .unwrap();
        assert_eq!(
            command.value,
            r#"example-cli usage --format "two words" """#
        );
        let mut changed = access(&parse_manifest(&text.replace("two words", "report")).unwrap());
        changed.mark_added(&first);
        assert!(
            changed
                .paths
                .iter()
                .any(|p| p.kind == PathKind::Command && p.added)
        );
    }
}
