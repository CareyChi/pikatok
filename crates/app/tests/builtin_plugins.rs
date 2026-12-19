mod common;

use std::path::Path;

use app::resources::builtin_plugins;
use plugin::{BuiltinPlugin, HostInfo, PluginStatus, load_plugins};

#[test]
fn builtin_plugins_match_repository_and_load() {
    common::init_resources();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let count = std::fs::read_dir(root)
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.path().is_dir() && entry.path().join("plugin.toml").is_file())
        .count();
    assert_eq!(builtin_plugins().len(), count);

    let builtins = builtin_plugins()
        .iter()
        .map(|(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect::<Vec<_>>();
    let host = HostInfo {
        api_version: 1,
        version: env!("CARGO_PKG_VERSION").parse().unwrap(),
        other_ids: Vec::new(),
    };
    let absent = std::env::temp_dir().join(format!("pikatok-builtins-{}", std::process::id()));
    let loaded = load_plugins(&builtins, &absent, &host, &[]).unwrap();
    assert_eq!(loaded.len(), count);
    for plugin in loaded {
        let manifest = plugin
            .manifest
            .as_ref()
            .unwrap_or_else(|| panic!("{}: {:?}", plugin.id, plugin.errors));
        // 全新库还没有一次已确认的安装观测：检测型 agent 暂不采集，其余内置插件仍默认开启。
        let expected = if manifest.detect.is_some() {
            PluginStatus::Disabled
        } else {
            PluginStatus::Enabled
        };
        assert_eq!(
            plugin.status, expected,
            "{}: {:?}",
            plugin.id, plugin.errors
        );
    }
}
