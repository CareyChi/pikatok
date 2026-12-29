//! 插件显示名称与字母标的共用读取入口（ui.md §2.4、plugin-spec.md §3.1）。
//!
//! 读取在调用方线程同步完成，每次调用重新加载内置与用户插件清单，不做缓存与监听。
//! 清单加载失败，或数据中出现的插件标识没有可用清单时，名称为插件标识本身，字母标按同一规则由它生成。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use plugin::{BuiltinPlugin, HostInfo, Manifest, RegistryError, load_plugins};

use crate::resources::builtin_plugins;

/// 本体支持的插件接口版本（plugin-spec.md §11），与用量线程保持一致。
use crate::usage::PLUGIN_API_VERSION;

/// 两个排序入口共享完整顺序：保留已保存的位置，未列出的插件（包括隐藏插件）按 ID 补齐。
pub(super) fn insert_plugin<'a>(
    mut order: Vec<String>,
    known: impl Iterator<Item = &'a str>,
    from: &str,
    to: &str,
) -> Option<Vec<String>> {
    if from == to {
        return None;
    }
    let mut missing: Vec<_> = known
        .filter(|id| !order.iter().any(|saved| saved == id))
        .collect();
    missing.sort_unstable();
    missing.dedup();
    order.extend(missing.into_iter().map(str::to_owned));
    let from = order.iter().position(|id| id == from)?;
    let to = order.iter().position(|id| id == to)?;
    let id = order.remove(from);
    order.insert(to, id);
    Some(order)
}

pub(super) fn reorder_account_ids(
    order: impl Iterator<Item = i64>,
    from: i64,
    to: i64,
) -> Option<Vec<i64>> {
    let order: Vec<_> = order.map(|id| id.to_string()).collect();
    insert_plugin(
        order,
        std::iter::empty(),
        &from.to_string(),
        &to.to_string(),
    )?
    .into_iter()
    .map(|id| id.parse().ok())
    .collect()
}

/// 插件的显示名称与字母标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMeta {
    /// 清单中的 `name`；没有可用清单时为插件标识。
    pub name: String,
    /// 清单中的 `badge`；缺省时由名称生成（ui.md §2.4）。没有可用清单时由插件标识生成。
    pub badge: String,
}

impl PluginMeta {
    pub(super) fn from_manifest(manifest: &Manifest) -> Self {
        let plugin = &manifest.plugin;
        Self {
            // 清单中的显示名按当前界面语言查找（plugin-spec.md §13）；字母标仍取原文。
            name: crate::tr!(&plugin.name),
            badge: plugin
                .badge
                .clone()
                .unwrap_or_else(|| generated_badge(&plugin.name)),
        }
    }

    fn from_id(id: &str) -> Self {
        Self {
            name: id.to_owned(),
            badge: generated_badge(id),
        }
    }
}

/// 某一时刻读取到的插件显示信息，按插件标识索引。
#[derive(Debug, Clone, Default)]
pub struct PluginMetas {
    by_id: BTreeMap<String, PluginMeta>,
    estimated_first_tokens: BTreeSet<String>,
    quota_groups: BTreeMap<String, Vec<plugin::QuotaGroup>>,
}

impl PluginMetas {
    pub(crate) fn quota_groups(&self, plugin_id: &str) -> &[plugin::QuotaGroup] {
        self.quota_groups.get(plugin_id).map_or(&[], Vec::as_slice)
    }

    pub(super) fn insert(&mut self, id: String, meta: PluginMeta) {
        self.by_id.insert(id, meta);
    }

    /// 从已经通过校验的同一份清单提取展示与额度分组信息，不重复读插件。
    pub(super) fn insert_manifest(&mut self, id: &str, manifest: &Manifest) {
        self.insert(id.to_owned(), PluginMeta::from_manifest(manifest));
        if manifest.plugin.first_token_estimated {
            self.estimated_first_tokens.insert(id.to_owned());
        } else {
            self.estimated_first_tokens.remove(id);
        }
        if let Some(quota) = &manifest.quota
            && !quota.group.is_empty()
        {
            self.quota_groups.insert(id.to_owned(), quota.group.clone());
        }
    }

    pub(super) fn first_token_estimated(&self, id: &str) -> bool {
        self.estimated_first_tokens.contains(id)
    }

    /// 取插件的显示名称与字母标。标识没有可用清单时，以标识本身作为名称。
    pub fn get(&self, id: &str) -> PluginMeta {
        self.by_id
            .get(id)
            .cloned()
            .unwrap_or_else(|| PluginMeta::from_id(id))
    }
}

/// 读取内置插件与 `data_dir/plugins` 下的用户插件清单。同标识的用户插件覆盖内置插件，与用量线程的加载结果一致。
///
/// 只收录清单加载成功的插件；加载失败的插件由 [`PluginMetas::get`] 以标识显示。
pub fn read_plugin_metas(data_dir: &Path) -> Result<PluginMetas, RegistryError> {
    let mut metas = PluginMetas::default();
    for (id, manifest) in read_plugin_manifests(data_dir)? {
        metas.insert_manifest(&id, &manifest);
    }
    Ok(metas)
}

/// 读取内置插件与 `data_dir/plugins` 下的用户插件清单，按插件标识索引。
///
/// 只收录清单加载成功的插件；加载失败的插件不在其中。
pub fn read_plugin_manifests(data_dir: &Path) -> Result<BTreeMap<String, Manifest>, RegistryError> {
    let builtin: Vec<_> = builtin_plugins()
        .iter()
        .map(|&(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect();
    let host = HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: env!("CARGO_PKG_VERSION")
            .parse()
            .expect("包版本号是合法的语义化版本"),
        other_ids: Vec::new(),
    };
    // 名称与字母标不随启用状态变化，因此不读取插件状态表。
    let plugins = load_plugins(&builtin, &data_dir.join("plugins"), &host, &[])?;
    Ok(plugins
        .into_iter()
        .filter_map(|plugin| Some((plugin.id, plugin.manifest?)))
        .collect())
}

/// 由名称生成字母标：取前两个单词的首字母；只有一个单词时取前两个字母；结果转大写（ui.md §2.4）。
fn generated_badge(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let letters: String = match words.as_slice() {
        [] => String::new(),
        [only] => only.chars().take(2).collect(),
        [first, second, ..] => first
            .chars()
            .take(1)
            .chain(second.chars().take(1))
            .collect(),
    };
    letters.to_uppercase()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;
    use crate::resources::init_from_repository;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            init_from_repository();
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "pikatok-plugin-meta-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        /// 在数据目录的 `plugins/<directory>/plugin.toml` 写入清单。
        fn user_manifest(&self, directory: &str, text: &str) {
            let dir = self.0.join("plugins").join(directory);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("plugin.toml"), text).unwrap();
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let cleanup = fs::remove_dir_all(&self.0);
            if !std::thread::panicking() {
                cleanup.unwrap();
            }
        }
    }

    fn first_builtin() -> (&'static str, &'static str) {
        init_from_repository();
        builtin_plugins()
            .first()
            .copied()
            .expect("至少有一个内置插件")
    }

    #[test]
    fn generated_badge_uses_leading_letters_of_the_first_two_words() {
        assert_eq!(generated_badge("Example Agent Login"), "EA");
        assert_eq!(generated_badge("example"), "EX");
        assert_eq!(generated_badge("x"), "X");
        assert_eq!(generated_badge("通义 灵码"), "通灵");
    }

    #[test]
    fn id_without_manifest_is_its_own_name() {
        assert_eq!(
            PluginMetas::default().get("example-agent"),
            PluginMeta {
                name: "example-agent".into(),
                badge: "EX".into(),
            }
        );
    }

    #[test]
    fn every_builtin_manifest_supplies_its_name_and_badge() {
        let dir = TestDir::new();
        let metas = read_plugin_metas(&dir.0).unwrap();
        for &(directory, text) in builtin_plugins() {
            let plugin = plugin::parse_manifest(text).unwrap().plugin;
            let expected = PluginMeta {
                name: plugin.name.clone(),
                badge: plugin
                    .badge
                    .unwrap_or_else(|| generated_badge(&plugin.name)),
            };
            assert_eq!(metas.get(directory), expected, "{directory}");
        }
    }

    #[test]
    fn user_manifest_with_the_same_id_overrides_the_builtin_name() {
        let (directory, text) = first_builtin();
        let name = plugin::parse_manifest(text).unwrap().plugin.name;
        let renamed = text.replacen(
            &format!("name = \"{name}\""),
            "name = \"Example Override\"",
            1,
        );
        let dir = TestDir::new();
        dir.user_manifest(directory, &renamed);
        let metas = read_plugin_metas(&dir.0).unwrap();
        assert_eq!(metas.get(directory).name, "Example Override");
    }

    #[test]
    fn user_manifest_that_fails_to_load_is_shown_by_its_id() {
        let (_, text) = first_builtin();
        let dir = TestDir::new();
        // 目录名与清单中的标识不一致，加载失败。
        dir.user_manifest("example-broken", text);
        let metas = read_plugin_metas(&dir.0).unwrap();
        assert_eq!(
            metas.get("example-broken"),
            PluginMeta {
                name: "example-broken".into(),
                badge: "EX".into(),
            }
        );
    }
}
