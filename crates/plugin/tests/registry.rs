use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use model::ExtraRoot;
use plugin::{
    BuiltinPlugin, HostInfo, LoadedPlugin, PluginLoadError, PluginSource, PluginStateRow,
    PluginStatus, ValidationRule, compare_digests, load_plugins,
};

const BASE: &str =
    "[plugin]\napi_version=1\nid='example'\nname='Example'\nversion='1.0.0'\nkind='agent'\n";
const USAGE: &str = include_str!("fixtures/example-1.toml");
const QUOTA: &str = include_str!("fixtures/example-2.toml");

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "pikatok-registry-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn write(&self, id: &str, text: &str) {
        let path = self.0.join(id);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("plugin.toml"), text).unwrap();
    }

    fn load(&self, builtins: &[BuiltinPlugin<'_>], rows: &[PluginStateRow]) -> Vec<LoadedPlugin> {
        load_plugins(
            builtins,
            &self.0,
            &HostInfo {
                api_version: 1,
                version: "1.0.0".parse().unwrap(),
                other_ids: Vec::new(),
            },
            rows,
        )
        .unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn builtin<'a>(directory: &'a str, manifest: &'a str) -> BuiltinPlugin<'a> {
    BuiltinPlugin {
        directory,
        manifest,
    }
}

fn row(plugin: &LoadedPlugin, enabled: bool) -> PluginStateRow {
    let digests = plugin.digests.as_ref().unwrap();
    PluginStateRow {
        id: plugin.id.clone(),
        enabled,
        last_detected: None,
        approved_digest: Some(digests.access.clone()),
        approved_access: None,
        extra_roots: Vec::new(),
        usage_digest: Some(digests.usage.clone()),
        dedup_digest: Some(digests.dedup.clone()),
    }
}

#[test]
fn user_override_has_its_own_approval() {
    let dir = Temp::new();
    let builtins = [builtin("example", BASE)];
    dir.write("example", &BASE.replace("Example", "Override"));
    let plugins = dir.load(&builtins, &[]);
    assert_eq!(plugins.len(), 1);
    let plugin = &plugins[0];
    assert_eq!(plugin.source, PluginSource::User);
    assert_eq!(plugin.manifest.as_ref().unwrap().plugin.name, "Override");
    assert_eq!(plugin.status, PluginStatus::NeedsApproval);

    dir.write("example", "[");
    let plugins = dir.load(&builtins, &[]);
    assert_eq!(plugins[0].source, PluginSource::User);
    assert_eq!(plugins[0].status, PluginStatus::LoadFailed);
}

#[test]
fn only_builtin_plugins_declare_user_env() {
    let dir = Temp::new();
    let manifest = format!(
        "{BASE}[[user_env]]\nname='EXAMPLE_FLAG'\nvalue='1'\nclear_prompt='是否关闭示例能力？'\n"
    );
    let builtins = [builtin("example", &manifest)];
    let plugins = dir.load(&builtins, &[]);
    assert_eq!(plugins[0].status, PluginStatus::Enabled);
    assert_eq!(plugins[0].manifest.as_ref().unwrap().user_env.len(), 1);

    // 与内置插件同 id 的用户插件同样不能声明
    dir.write("example", &manifest);
    let plugins = dir.load(&builtins, &[]);
    assert_eq!(plugins[0].source, PluginSource::User);
    assert_eq!(plugins[0].status, PluginStatus::LoadFailed);
    assert!(plugins[0].manifest.is_none());
    assert!(matches!(
        plugins[0].errors.as_slice(),
        [PluginLoadError::UserEnvNotBuiltin]
    ));
}

#[test]
fn invalid_plugins_are_isolated() {
    let dir = Temp::new();
    let invalid = [
        ("bad-parse", "[".into()),
        ("bad-api", BASE.replace("api_version=1", "api_version=2")),
        ("bad-min", format!("{BASE}min_app='2.0.0'\n")),
        ("bad-badge", format!("{BASE}badge='abc'\n")),
    ];
    for (id, text) in invalid {
        dir.write(id, &text.replace("id='example'", &format!("id='{id}'")));
    }
    let plugins = dir.load(&[builtin("example", BASE)], &[]);
    let by_id = |id| plugins.iter().find(|plugin| plugin.id == id).unwrap();
    for id in ["bad-parse", "bad-api", "bad-min", "bad-badge"] {
        assert_eq!(by_id(id).status, PluginStatus::LoadFailed);
        assert!(by_id(id).manifest.is_none());
    }
    assert!(matches!(
        by_id("bad-parse").errors.as_slice(),
        [PluginLoadError::Parse(_)]
    ));
    for (id, expected) in [
        ("bad-api", ValidationRule::ApiVersion),
        ("bad-min", ValidationRule::MinApp),
        ("bad-badge", ValidationRule::Badge),
    ] {
        assert!(
            matches!(&by_id(id).errors[0], PluginLoadError::Validation(v) if v.rule == expected)
        );
    }
    assert!(
        by_id("bad-api").errors[0]
            .to_string()
            .contains("需要适配 api_version 1")
    );
    assert!(by_id("bad-min").errors[0].to_string().contains("2.0.0"));
    assert_eq!(by_id("example").status, PluginStatus::Enabled);
}

#[test]
fn access_changes_require_reapproval() {
    let dir = Temp::new();
    let quota = QUOTA.replace(
        "[quota]",
        "[[input]]\nid='endpoint'\nlabel='Endpoint'\ntype='url'\ndefault='https://example.com'\n\
         [[credential]]\nid='login'\nfrom=[{path='{home}/.example-login'}]\nformat='json'\n\
         fields={token='/access_token'}\n\n[quota]",
    );
    for (id, original, before, after) in [
        (
            "example-agent",
            USAGE,
            "{home}/.example-agent",
            "{home}/.other-agent",
        ),
        ("example-agent", USAGE, "sessions/**/*.jsonl", "**/*.jsonl"),
        (
            "example-cloud",
            quota.as_str(),
            "hosts = [\"api.example.com\"]",
            "hosts = [\"api.example.com\", \"example.com\"]",
        ),
        (
            "example-cloud",
            quota.as_str(),
            "default='https://example.com'",
            "default='https://api.example.com'",
        ),
        (
            "example-cloud",
            quota.as_str(),
            "token='/access_token'",
            "token='/other_token'",
        ),
    ] {
        dir.write(id, original);
        let plugins = dir.load(&[], &[]);
        let approved = row(plugins.iter().find(|plugin| plugin.id == id).unwrap(), true);
        dir.write(id, &original.replace(before, after));
        let plugins = dir.load(&[], &[approved]);
        let plugin = plugins.iter().find(|plugin| plugin.id == id).unwrap();
        assert_eq!(
            plugin.status,
            PluginStatus::NeedsReapproval,
            "{before}: {:?}",
            plugin.errors
        );
        assert!(plugin.access.is_some());
    }
}

#[test]
fn status_honors_approval_and_enabled_flag() {
    let dir = Temp::new();
    let builtins = [builtin("example", BASE)];
    let mut state = row(&dir.load(&builtins, &[])[0], false);
    let manual = ExtraRoot {
        id: None,
        path: PathBuf::from("example-data"),
    };
    state.extra_roots.push(manual.clone());
    assert_eq!(
        dir.load(&builtins, std::slice::from_ref(&state))[0].status,
        PluginStatus::Disabled
    );
    dir.write("example", &BASE.replace("Example", "Renamed"));
    let plugins = dir.load(&builtins, std::slice::from_ref(&state));
    assert_eq!(plugins[0].status, PluginStatus::Disabled);
    assert_eq!(plugins[0].extra_roots, [manual]);
    assert!(compare_digests(&plugins, std::slice::from_ref(&state)).is_empty());
    state.enabled = true;
    assert_eq!(
        dir.load(&builtins, std::slice::from_ref(&state))[0].status,
        PluginStatus::Enabled
    );
    state.approved_digest = None;
    let plugins = dir.load(&builtins, std::slice::from_ref(&state));
    assert_eq!(plugins[0].status, PluginStatus::NeedsApproval);
    assert!(compare_digests(&plugins, &[]).is_empty());
    state.enabled = false;
    assert_eq!(
        dir.load(&builtins, &[state])[0].status,
        PluginStatus::NeedsApproval
    );
}

#[test]
fn effort_context_changes_replay_usage_but_keep_vanished_requests() {
    let dir = Temp::new();
    let orig = dir.load(&[builtin("example-agent", USAGE)], &[]);
    let saved = row(&orig[0], true);
    let changed = USAGE.replace(
        "set = { session =",
        "set = { effort_level = { path = '/effort' }, session =",
    ) + "\nemit.effort = { ctx = 'effort_level' }\n";
    let plan = |s: &str| {
        let loaded = dir.load(&[builtin("example-agent", s)], std::slice::from_ref(&saved));
        assert!(loaded[0].errors.is_empty(), "{:?}", loaded[0].errors);
        compare_digests(&loaded, std::slice::from_ref(&saved))
    };
    assert_eq!(plan(&changed).len(), 1);
    assert!(!plan(&changed)[0].drop_vanished);
    let changed_keys = changed.replace(
        "ctx = \"session\" }, { path = \"/request_id\"",
        "ctx = \"effort_level\" }, { path = \"/request_id\"",
    );
    assert!(plan(&changed_keys)[0].drop_vanished);
}

#[test]
fn usage_and_dedup_changes_plan_reread() {
    let dir = Temp::new();
    let original = dir.load(&[builtin("example-agent", USAGE)], &[]);
    let mut stored = row(&original[0], true);
    assert!(compare_digests(&original, std::slice::from_ref(&stored)).is_empty());

    for (changed, drop_vanished) in [
        (
            USAGE.replace(
                "path = \"/usage/completion_tokens\" }\nemit.reasoning",
                "path = \"/usage/output_tokens\" }\nemit.reasoning",
            ),
            false,
        ),
        (
            USAGE.replace("path = \"/request_id\"", "path = \"/alternate_id\""),
            true,
        ),
        (format!("{USAGE}\non_duplicate = \"max\"\n"), true),
        (
            USAGE.replace(
                "session = { path = \"/session_id\" }",
                "session = { path = \"/other_session_id\" }",
            ),
            true,
        ),
    ] {
        let plugins = dir.load(
            &[builtin("example-agent", &changed)],
            std::slice::from_ref(&stored),
        );
        assert_eq!(
            plugins[0].status,
            PluginStatus::Enabled,
            "{:?}",
            plugins[0].errors
        );
        let actions = compare_digests(&plugins, std::slice::from_ref(&stored));
        let [action] = actions.as_slice() else {
            panic!("{actions:?}")
        };
        let digests = plugins[0].digests.as_ref().unwrap();
        assert_eq!(action.id, "example-agent");
        assert!(action.reread_needed);
        assert_eq!(action.drop_vanished, drop_vanished);
        assert_eq!(action.usage_digest, digests.usage);
        assert_eq!(action.dedup_digest, digests.dedup);
    }
    stored.usage_digest = Some(String::new());
    assert!(!compare_digests(&original, std::slice::from_ref(&stored))[0].drop_vanished);
    stored
        .usage_digest
        .clone_from(&original[0].digests.as_ref().map(|d| d.usage.clone()));
    stored.dedup_digest = None;
    assert!(compare_digests(&original, &[stored])[0].drop_vanished);
}

#[test]
fn quota_changes_do_not_plan_reread() {
    let dir = Temp::new();
    let original = dir.load(&[builtin("example-cloud", QUOTA)], &[]);
    let stored = row(&original[0], true);
    let changed = QUOTA.replace(
        "account = \"manual\"",
        "account = \"manual\"\nrefresh_secs = 120",
    );
    let plugins = dir.load(
        &[builtin("example-cloud", &changed)],
        std::slice::from_ref(&stored),
    );
    assert_eq!(plugins[0].status, PluginStatus::Enabled);
    assert_eq!(plugins[0].digests, original[0].digests);
    assert!(compare_digests(&plugins, &[stored]).is_empty());
}

#[test]
fn canonical_digest_is_stable() {
    let dir = Temp::new();
    let original = dir.load(&[builtin("example", BASE)], &[]);
    let reordered = "[plugin]\nversion='1.0.0'\nkind='agent'\nname='Example'\n# comment\nid='example'\napi_version=1\n";
    let plugins = dir.load(&[builtin("example", reordered)], &[]);
    let digests = original[0].digests.as_ref().unwrap();
    assert_eq!(plugins[0].digests.as_ref(), Some(digests));
    assert_eq!(
        digests.access,
        "f9ca64c4adf648a9de7259079e5242b543fecd5711741c3304149d4a58bbf6bb"
    );
}

#[test]
fn language_plugin_exposes_code_and_messages_once_enabled() {
    let dir = Temp::new();
    dir.write("lang-en", include_str!("fixtures/language.toml"));
    let plugins = dir.load(&[], &[]);
    assert_eq!(plugins[0].status, PluginStatus::NeedsApproval);
    assert!(plugins[0].language().is_some());
    let access = plugins[0].access.as_ref().unwrap();
    assert!(
        access
            .values()
            .all(|value| value.as_array().is_some_and(Vec::is_empty))
    );

    let plugins = dir.load(&[], &[row(&plugins[0], true)]);
    let plugin = &plugins[0];
    assert_eq!(plugin.status, PluginStatus::Enabled);
    let language = plugin.language().unwrap();
    assert_eq!(language.code, "en");
    assert_eq!(language.messages["账本"], "Ledger");
    assert_eq!(language.messages.len(), 3);
}

#[test]
fn language_accessor_is_empty_for_invalid_or_non_language_plugins() {
    let dir = Temp::new();
    dir.write(
        "lang-en",
        "[plugin]\napi_version=1\nid='lang-en'\nname='English'\nversion='1.0.0'\nkind='language'\n",
    );
    dir.write("example", BASE);
    let plugins = dir.load(&[], &[]);
    for plugin in &plugins {
        assert!(plugin.language().is_none(), "{}", plugin.id);
    }
    let invalid = plugins.iter().find(|p| p.id == "lang-en").unwrap();
    assert_eq!(invalid.status, PluginStatus::LoadFailed);
}

#[test]
fn detection_is_validated_and_requires_approval_when_its_scope_changes() {
    let dir = Temp::new();
    let original =
        format!("{BASE}[detect]\ncommands=['alpha','beta']\nwindows_apps=['Example App *']\n");
    dir.write("example", &original);
    let plugins = dir.load(&[], &[]);
    assert_eq!(plugins[0].status, PluginStatus::NeedsApproval);
    let approved = row(&plugins[0], true);
    dir.write(
        "example",
        &original.replace("'alpha','beta'", "'beta','alpha'"),
    );
    assert_eq!(
        dir.load(&[], std::slice::from_ref(&approved))[0].status,
        PluginStatus::Enabled
    );
    dir.write("example", &format!("{original}paths=['{{home}}/bin/tool']"));
    assert_eq!(
        dir.load(&[], &[approved])[0].status,
        PluginStatus::NeedsReapproval
    );
    for decl in [
        "",
        "commands=['../invalid']",
        "windows_apps=['*']",
        "linux_desktop=['dir/x.desktop']",
        "paths=['{unknown}/bin']",
    ] {
        dir.write("example", &format!("{BASE}[detect]\n{decl}"));
        assert_eq!(dir.load(&[], &[])[0].status, PluginStatus::LoadFailed);
    }
}

#[test]
fn detection_declarations_match_editor_cases_and_reject_markers_in_declared_data() {
    let dir = Temp::new();
    let cases: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/detect-cases.json")).unwrap();
    for case in cases.as_array().unwrap() {
        let manifest = &case["manifest"];
        let mut text = BASE.replace(
            "'agent'",
            &format!("'{}'", manifest["plugin"]["kind"].as_str().unwrap()),
        );
        if let Some(detect) = manifest.get("detect") {
            text.push_str("[detect]\n");
            text.push_str(&toml::to_string(detect).unwrap());
        }
        dir.write("example", &text);
        assert_eq!(
            dir.load(&[], &[])[0].status != PluginStatus::LoadFailed,
            case["valid"],
            "{text}"
        );
    }
    for (root, path, valid) in [
        ("path='{home}/logs'", "{home}/logs", false),
        ("path='{home}/logs'", "{home}/logs/runtime.exe", false),
        ("path='{home}/logs'", "{home}/logs-old/bin/runtime", true),
        (
            "windows='{local_data}/Client/Logs'",
            "{env:LOCALAPPDATA}/client/logs/runtime",
            false,
        ),
        ("linux='data/logs'", "{home}/data/logs/runtime", false),
        ("env='SAMPLE_LOGDIR'", "{env:SAMPLE_LOGDIR}/runtime", false),
        (
            "json_file='{home}/config.json'\npointer='/logs'",
            "{home}/config.json",
            false,
        ),
    ] {
        let text = format!("{BASE}[detect]\npaths=['{path}']\n[[root]]\n{root}");
        dir.write("example", &text);
        assert_eq!(
            dir.load(&[], &[])[0].status != PluginStatus::LoadFailed,
            valid,
            "{text}"
        );
    }
}
