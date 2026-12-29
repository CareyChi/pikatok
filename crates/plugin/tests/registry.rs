use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use model::ExtraRoot;
use plugin::{
    BuiltinPlugin, HostInfo, LoadedPlugin, PluginLoadError, PluginSource, PluginStateRow,
    PluginStatus, ValidationRule, compare_digests, first_token_estimated, load_plugins,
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
fn first_token_provenance_is_display_only_and_looked_up_by_id() {
    let dir = Temp::new();
    let id = "example-agent";
    let original = dir.load(&[builtin(id, USAGE)], &[]);
    let state = row(&original[0], true);
    assert!(!first_token_estimated(&original, id));

    let marked = USAGE.replace("[plugin]", "[plugin]\nfirst_token_estimated = true");
    let updated = dir.load(&[builtin(id, &marked)], std::slice::from_ref(&state));
    assert!(first_token_estimated(&updated, id));
    assert!(!first_token_estimated(&updated, "missing"));
    assert_eq!(updated[0].digests, original[0].digests);
    assert!(compare_digests(&updated, &[state]).is_empty());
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
fn quota_only_status_uses_approval_not_the_saved_switch() {
    let dir = Temp::new();
    let builtins = [builtin("example-cloud", QUOTA)];
    let mut state = row(&dir.load(&builtins, &[])[0], false);
    let status =
        |state: &PluginStateRow| dir.load(&builtins, std::slice::from_ref(state))[0].status;
    assert_eq!(status(&state), PluginStatus::Enabled);
    dir.write("example-cloud", QUOTA);
    assert_eq!(status(&state), PluginStatus::Enabled);
    state.approved_digest = None;
    assert_eq!(status(&state), PluginStatus::NeedsApproval);
    state.enabled = true;
    assert_eq!(status(&state), PluginStatus::NeedsApproval);
    state.approved_digest = Some("old-access".into());
    assert_eq!(status(&state), PluginStatus::NeedsReapproval);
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
fn timing_fields_and_display_only_context_chains_preserve_dedup_digest() {
    let dir = Temp::new();
    let orig = dir.load(&[builtin("example-agent", USAGE)], &[]);
    let orig_digests = orig[0].digests.as_ref().unwrap().clone();
    let saved = row(&orig[0], true);

    let plan = |s: &str| {
        let loaded = dir.load(&[builtin("example-agent", s)], std::slice::from_ref(&saved));
        assert!(loaded[0].errors.is_empty(), "{:?}", loaded[0].errors);
        let digests = loaded[0].digests.as_ref().unwrap().clone();
        let actions = compare_digests(&loaded, std::slice::from_ref(&saved));
        (digests, actions)
    };

    // 插入仅写展示专用上下文（含间接读取 A -> B -> duration_ms，以及直接读取 first_token_ms）的新规则，
    // 不改变去重摘要，但改变用量摘要以触发重读。
    let inserted = USAGE.replace(
        "[[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"session_start\" }]",
        "[[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"req_start\" }]\n\
         set = { req_t0 = { path = \"/ts\" } }\n\n\
         [[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"req_mid\" }]\n\
         set = { req_t1 = { ctx = \"req_t0\" }, first_t = { path = \"/ts\" } }\n\n\
         [[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"session_start\" }]",
    ) + "\nemit.duration_ms = { elapsed = [{ ctx = \"req_t1\", time = \"rfc3339\" }, { path = \"/ts\", time = \"rfc3339\" }] }\n\
         emit.first_token_ms = { elapsed = [{ ctx = \"req_t0\", time = \"rfc3339\" }, { ctx = \"first_t\", time = \"rfc3339\" }] }\n";

    let (digests, actions) = plan(&inserted);
    assert_eq!(digests.dedup, orig_digests.dedup);
    assert_ne!(digests.usage, orig_digests.usage);
    assert_eq!(actions.len(), 1);
    assert!(actions[0].reread_needed);
    assert!(!actions[0].drop_vanished);

    // 修改新字段表达式会改变 usage 摘要，但仍不改变 dedup 摘要
    let modified_field = inserted.replace(
        "emit.first_token_ms = { elapsed = [{ ctx = \"req_t0\", time = \"rfc3339\" }, { ctx = \"first_t\", time = \"rfc3339\" }] }",
        "emit.first_token_ms = { first = [{ path = \"/ttft_ms\" }, { elapsed = [{ ctx = \"req_t0\", time = \"rfc3339\" }, { ctx = \"first_t\", time = \"rfc3339\" }] }] }",
    );
    let (digests2, actions2) = plan(&modified_field);
    assert_eq!(digests2.dedup, orig_digests.dedup);
    assert_ne!(digests2.usage, digests.usage);
    assert!(!actions2[0].drop_vanished);

    // 一旦上下文另被 dedup 引用，去重摘要必须变化
    let used_in_dedup = inserted.replace(
        "emit.dedup = [{ ctx = \"session\" }, { path = \"/request_id\" }]",
        "emit.dedup = [{ ctx = \"session\" }, { ctx = \"req_t1\" }, { path = \"/request_id\" }]",
    );
    let (digests_dedup, actions_dedup) = plan(&used_in_dedup);
    assert_ne!(digests_dedup.dedup, orig_digests.dedup);
    assert!(actions_dedup[0].drop_vanished);

    // 一旦上下文另被 when 条件引用，去重摘要必须变化
    let used_in_when = inserted.replace(
        "when = [\n  { path = \"/kind\", eq = \"usage\" },",
        "when = [\n  { path = \"/kind\", eq = \"usage\" },\n  { ctx = \"req_t0\", exists = true },",
    );
    let (digests_when, actions_when) = plan(&used_in_when);
    assert_ne!(digests_when.dedup, orig_digests.dedup);
    assert!(actions_when[0].drop_vanished);

    // 一旦上游上下文同时被非展示专用的 set 赋值引用，去重摘要必须变化
    let used_in_other_set = inserted.replace(
        "set = { session = { path = \"/session_id\" }, cwd = { path = \"/cwd\" } }",
        "set = { session = { first = [{ path = \"/session_id\" }, { ctx = \"req_t0\" }] }, cwd = { path = \"/cwd\" } }",
    );
    let (digests_set, actions_set) = plan(&used_in_other_set);
    assert_ne!(digests_set.dedup, orig_digests.dedup);
    assert!(actions_set[0].drop_vanished);
}

const TIMING_STREAM: &str = r#"
[[root]]
id = "timers"
path = "{home}/example/timing"

[[stream]]
id = "observations"
kind = "request_timing"
roots = ["timers"]
globs = ["*.db"]
format = "sqlite"
query = "SELECT idx, request, elapsed FROM observation WHERE idx > :cursor ORDER BY idx"
cursor = "idx"

[[stream.rule]]
request_timing.dedup = [{path = "/request"}]
request_timing.duration_ms = {path = "/elapsed"}
"#;

#[test]
fn timing_source_changes_require_access_but_not_usage_replay() {
    let dir = Temp::new();
    let load = |text: &str| {
        let mut plugins = dir.load(&[builtin("example-agent", text)], &[]);
        let plugin = plugins.remove(0);
        assert!(plugin.errors.is_empty(), "{:?}", plugin.errors);
        plugin
    };
    let original = load(USAGE);
    let text = format!("{USAGE}{TIMING_STREAM}");
    let changed = load(&text);
    let old = original.digests.as_ref().unwrap();
    let next = changed.digests.as_ref().unwrap();
    assert!(old.request_timing.is_empty());
    assert_eq!(next.request_timing.len(), 1);
    assert_ne!(next.access, old.access);
    assert_eq!(next.usage, old.usage);
    assert_eq!(next.dedup, old.dedup);
    assert!(compare_digests(std::slice::from_ref(&changed), &[row(&original, true)]).is_empty());

    for (from, to, needs_approval) in [
        ("FROM observation WHERE", "FROM measurements WHERE", true),
        ("{home}/example/timing", "{home}/example/logs", true),
        ("path = \"/elapsed\"", "path = \"/duration\"", false),
    ] {
        let revised = text.replace(from, to);
        let plugin = load(&revised);
        let revised_digests = plugin.digests.as_ref().unwrap();
        assert_ne!(
            next.request_timing["observations"],
            revised_digests.request_timing["observations"]
        );
        assert_eq!(next.usage, revised_digests.usage);
        assert_eq!(next.dedup, revised_digests.dedup);
        assert_eq!(next.access != revised_digests.access, needs_approval);
    }
    dir.write("example-agent", &text);
    let plugins = dir.load(&[], &[row(&original, true)]);
    assert_eq!(plugins[0].status, PluginStatus::NeedsReapproval);
}

#[test]
fn shared_timing_streams_preserve_usage_and_sign_only_their_actual_roots() {
    let dir = Temp::new();
    let load = |text: &str| {
        let mut plugins = dir.load(&[builtin("example-agent", text)], &[]);
        let plugin = plugins.remove(0);
        assert!(plugin.errors.is_empty(), "{:?}", plugin.errors);
        plugin.digests.unwrap()
    };
    let text = format!("{USAGE}{TIMING_STREAM}");
    let shared = r#"
[[stream]]
id = "shared"
kind = "request_timing"
format = "jsonl"
globs = ["sessions/**/*.jsonl"]

[[stream.rule]]
request_timing.dedup = [{path = "/request"}]
request_timing.duration_ms = {path = "/elapsed"}
"#;
    let text = format!("{text}{shared}");
    let previous = load(USAGE);
    let current = load(&text);
    assert_eq!(previous.usage, current.usage);
    assert_eq!(previous.dedup, current.dedup);
    assert_ne!(previous.access, current.access);
    assert_eq!(current.request_timing.len(), 2);

    let special_root = load(&text.replace("{home}/example/timing", "{home}/example/metrics"));
    assert_eq!(current.usage, special_root.usage);
    assert_eq!(
        current.request_timing["shared"],
        special_root.request_timing["shared"]
    );
    assert_ne!(
        current.request_timing["observations"],
        special_root.request_timing["observations"]
    );
    let normal_root = load(&text.replace("{home}/.example-agent", "{home}/example"));
    assert_ne!(
        current.request_timing["shared"],
        normal_root.request_timing["shared"]
    );
    assert_eq!(
        current.request_timing["observations"],
        normal_root.request_timing["observations"]
    );

    for setting in [
        "compression = \"zstd\"",
        "query = \"SELECT :cursor\"",
        "cursor = \"idx\"",
        "json_columns = [\"payload\"]",
    ] {
        let invalid = text.replace("id = \"shared\"", &format!("id = \"shared\"\n{setting}"));
        assert_eq!(
            dir.load(&[builtin("example-agent", &invalid)], &[])[0].status,
            PluginStatus::LoadFailed
        );
    }
}

#[test]
fn timing_only_streams_reject_invalid_roots_or_ordinary_emissions() {
    let dir = Temp::new();
    let text = format!("{USAGE}{TIMING_STREAM}");
    for invalid in [
        text.replace("format = \"sqlite\"", "format = \"jsonl\""),
        text.replace("roots = [\"timers\"]", "roots = []"),
        text.replace(
            "id = \"sessions\"",
            "id = \"sessions\"\nroots = [\"timers\"]",
        ),
        text.replace("kind = \"request_timing\"", ""),
        text.replace(
            "request_timing.dedup = [{path = \"/request\"}]",
            "request_timing.dedup = []",
        ),
        format!("{text}\non_duplicate = \"ignore\""),
        format!("{text}\nsession_info.session = {{path=\"/request\"}}"),
        format!("{text}\nemit.model = {{path=\"/model\"}}"),
    ] {
        let loaded = dir.load(&[builtin("example-agent", &invalid)], &[]);
        assert_eq!(loaded[0].status, PluginStatus::LoadFailed, "{invalid}");
    }
}

#[test]
fn effort_indirect_chain_matches_head_dedup_digest() {
    let dir = Temp::new();
    let effort_chain = r#"
[plugin]
api_version = 1
id = "example-effort-chain"
name = "Example Effort Chain"
version = "1.0.0"
kind = "agent"

[[stream]]
id = "events"
globs = ["*.jsonl"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "cfg" }]
set = { t0 = { path = "/raw_effort" } }

[[stream.rule]]
when = [{ path = "/kind", eq = "cfg2" }]
set = { t1 = { ctx = "t0" } }

[[stream.rule]]
when = [{ path = "/kind", eq = "usage" }]
emit.timestamp = { path = "/ts", time = "rfc3339" }
emit.model = { path = "/model" }
emit.effort = { ctx = "t1" }
emit.dedup = [{ path = "/id" }]
emit.input = { path = "/in" }
emit.output = { path = "/out" }
"#;
    // 对照 HEAD 旧算法：t1 仅被 emit.effort 直接读取故排除，t0 被 set t1 引用故保留。
    let without_t1 = effort_chain
        .replace(
            "[[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"cfg2\" }]\nset = { t1 = { ctx = \"t0\" } }\n\n",
            "",
        )
        .replace("emit.effort = { ctx = \"t1\" }\n", "");
    let without_t0_and_t1 = without_t1.replace(
        "[[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"cfg\" }]\nset = { t0 = { path = \"/raw_effort\" } }\n\n",
        "",
    );
    let direct_effort_only = without_t0_and_t1
        .replace(
            "[[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"usage\" }]",
            "[[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"cfg\" }]\nset = { eff = { path = \"/raw_effort\" } }\n\n[[stream.rule]]\nwhen = [{ path = \"/kind\", eq = \"usage\" }]",
        )
        .replace(
            "emit.model = { path = \"/model\" }",
            "emit.model = { path = \"/model\" }\nemit.effort = { ctx = \"eff\" }",
        );

    let digest_of = |manifest: &str| {
        let loaded = dir.load(&[builtin("example-effort-chain", manifest)], &[]);
        assert!(loaded[0].errors.is_empty(), "{:?}", loaded[0].errors);
        loaded[0].digests.as_ref().unwrap().dedup.clone()
    };

    let chain_digest = digest_of(effort_chain);
    let head_equiv_digest = digest_of(&without_t1);
    let dropped_t0_digest = digest_of(&without_t0_and_t1);
    let direct_effort_digest = digest_of(&direct_effort_only);

    assert_eq!(chain_digest, head_equiv_digest);
    assert_ne!(chain_digest, dropped_t0_digest);
    // 仅直接读取的推强度上下文仍被排除
    assert_eq!(direct_effort_digest, dropped_t0_digest);
    // 与 HEAD 算法（git show HEAD:crates/plugin/src/registry.rs）算出的固定 SHA-256 常量比对
    assert_eq!(
        chain_digest,
        "ac971eb9e4ee408745be2c7298a1763ea7030cdffbbac3e1262b14d0ef5c1391"
    );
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

#[test]
fn session_info_only_changes_replay_present_files_and_preserve_vanished_usage() {
    let dir = Temp::new();
    let original = dir.load(&[builtin("example-agent", USAGE)], &[]);
    let saved = row(&original[0], true);
    let plan = |text: &str, state: &PluginStateRow| {
        let loaded = dir.load(
            &[builtin("example-agent", text)],
            std::slice::from_ref(state),
        );
        assert!(loaded[0].errors.is_empty(), "{:?}", loaded[0].errors);
        compare_digests(&loaded, std::slice::from_ref(state))
    };
    let extra = r#"
[[stream]]
id = "names"
globs = ["names/*.json"]
format = "json"
records = "/names"
document_context = { sid = {path="/id"} }
[[stream.rule]]
session_info = {session={ctx="sid"},title={path="/name"}}
"#;
    let mixed = format!(
        "{USAGE}\nsession_info = {{session={{ctx='session'}}, parent={{ctx='ancestor'}}}}\n"
    );
    let helper =
        "[[stream.rule]]\nwhen=[{path='/kind',eq='link'}]\nset={ancestor={path='/parent'}}\n";
    let mixed = mixed.replacen("[[stream.rule]]", &format!("{helper}\n[[stream.rule]]"), 1);
    for text in [
        format!("{USAGE}{extra}"),
        mixed.clone(),
        format!("{mixed}{extra}"),
    ] {
        let actions = plan(&text, &saved);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].reread_needed && !actions[0].drop_vanished);
        assert_eq!(
            actions[0].dedup_digest,
            original[0].digests.as_ref().unwrap().dedup
        );
    }
    // 已有上下文过去未被引用，本次只增加使用它的输出，也不得删除消失文件。
    let old_with_helper = mixed.split("\nsession_info =").next().unwrap();
    let original = dir.load(&[builtin("example-agent", old_with_helper)], &[]);
    let actions = plan(&mixed, &row(&original[0], true));
    assert_eq!(actions.len(), 1);
    assert!(!actions[0].drop_vanished);
    // 真正改了所属请求的键时仍需裁决历史，不能被以上特例覆盖。
    let changed = mixed.replace(
        "emit.dedup = [{ ctx = \"session\" }",
        "emit.dedup = [{ ctx = \"ancestor\" }",
    );
    assert!(plan(&changed, &saved)[0].drop_vanished);
}

#[test]
fn session_only_set_and_guard_do_not_drop_vanished_usage_on_upgrade() {
    let dir = Temp::new();
    let load = |text: &str| {
        let mut plugins = dir.load(&[builtin("example-agent", text)], &[]);
        let plugin = plugins.remove(0);
        assert!(plugin.errors.is_empty(), "{:?}", plugin.errors);
        plugin
    };
    let original = load(USAGE);
    let extra = r#"
[[stream.rule]]
set = { name_ready = { path = "/ready" }, parent_id = { path = "/parent" } }
[[stream.rule]]
when = [{ ctx = "name_ready", eq = true }]
set = { display_name = {path = "/name"} }
session_info = {session={ctx="session"}, title={ctx="display_name"}, parent={ctx="parent_id"}}
"#;
    let text = format!("{USAGE}{extra}");
    let changed = load(&text);
    let plan = |plugin: &LoadedPlugin, saved: &PluginStateRow| {
        compare_digests(std::slice::from_ref(plugin), std::slice::from_ref(saved))
    };
    let assert_preserved = |plugin: &LoadedPlugin, saved: &PluginStateRow| {
        let actions = plan(plugin, saved);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].reread_needed && !actions[0].drop_vanished);
    };
    let saved = row(&original, true);
    assert_preserved(&changed, &saved);
    let canonical = row(&changed, true);
    assert_preserved(&original, &canonical);

    // 从两个修前清单的实际导入记录取得；分别对应尚未输出会话信息的清单，
    // 以及已经有会话信息、但旧算法仍把受条件约束的 set 算入的清单。
    for (usage, dedup) in [
        (
            "a4580331358fedd19a89daa15010e31470a7a15c9ea71dbb8dbc9e969d149e88",
            "e497f1ee977944fe5e36fc4e4ec040f040df34315c8d30c663b51121598cc0fa",
        ),
        (
            "a7bd267065abf31a1b99592042c9bf8b8ae4e69b0111e7c633606de823322b81",
            "c7a6b9051f35f120936d81fc2b61a677e43823ace35b6bf5603aeef8ee2b398f",
        ),
    ] {
        let mut prior = canonical.clone();
        prior.usage_digest = Some(usage.into());
        prior.dedup_digest = Some(dedup.into());
        assert_preserved(&changed, &prior);
        for field in ["name_ready", "display_name"] {
            let shared = load(&text.replace(
                "emit.dedup = [{ ctx = \"session\" }",
                &format!("emit.dedup = [{{ ctx = \"{field}\" }}"),
            ));
            assert!(plan(&shared, &saved)[0].drop_vanished);
            assert!(plan(&shared, &prior)[0].drop_vanished);
        }
    }

    let names_edited = load(
        &text
            .replace("/name", "/new_title")
            .replace("/ready", "/new_ready")
            .replace("/parent", "/new_parent"),
    );
    assert_preserved(&names_edited, &canonical);
    assert_preserved(&changed, &row(&names_edited, true));

    let accounting = text.replace(
        "emit.dedup = [{ ctx = \"session\" }",
        "emit.dedup = [{ ctx = \"display_name\" }",
    );
    let accounting_saved = row(&load(&accounting), true);
    let changed_shared_guard = load(&accounting.replace("/ready", "/new_ready"));
    assert!(plan(&changed_shared_guard, &accounting_saved)[0].drop_vanished);
    let changed_shared_set = load(&accounting.replace("/name", "/new_title"));
    assert!(plan(&changed_shared_set, &accounting_saved)[0].drop_vanished);
}

#[test]
fn adding_a_command_to_an_approved_user_plugin_requires_new_approval() {
    let dir = Temp::new();
    dir.write("example", BASE);
    let old = dir.load(&[], &[]).remove(0);
    let approved = row(&old, true);
    let (program, args) = plugin::SUPPORTED_QUOTA_COMMANDS.first().unwrap();
    let args = serde_json::to_string(args).unwrap();
    let with_command = format!(
        "{BASE}[quota]\nhosts=[]\naccount='auto'\n[[quota.command]]\nid='read'\nprogram='{program}'\nargs={args}\n[[quota.report.window]]\nid='window'\nused_percent={{response='read',path='/percent'}}\n"
    );
    dir.write("example", &with_command);
    let changed = dir.load(&[], &[approved]).remove(0);
    assert_eq!(changed.status, PluginStatus::NeedsReapproval);
    let approved = row(&changed, true);
    assert_eq!(
        dir.load(&[], std::slice::from_ref(&approved))[0].status,
        PluginStatus::Enabled
    );
    dir.write("example", BASE);
    assert_eq!(
        dir.load(&[], &[approved])[0].status,
        PluginStatus::NeedsReapproval
    );
}

#[test]
fn root_extensions_preserve_old_hashes_and_require_new_approval() {
    let dir = Temp::new();
    let old = format!("{BASE}[[root]]\njson_file='loc.json'\npointer='/dir'\n");
    dir.write("example", &old);
    let prev = dir.load(&[], &[]);
    let approved = row(&prev[0], true);
    assert_eq!(
        approved.approved_digest.as_deref(),
        Some("90409bf3d590706d6f79419680a0b0277b3d56687a6cc64600292ceba75ed191")
    );
    assert_eq!(
        approved.usage_digest.as_deref(),
        Some("71a669c56c2136fb7c15cbaee1853a233ee9ef80372dea25e1cf94da77945f6f")
    );
    for text in [
        old.replace("json_file", "toml_file"),
        format!("{old}relative_to='base'\n"),
    ] {
        dir.write("example", &text);
        let loaded = dir.load(&[], std::slice::from_ref(&approved));
        assert_eq!(loaded[0].status, PluginStatus::NeedsReapproval);
        assert_ne!(
            loaded[0].digests.as_ref().unwrap().usage,
            approved.usage_digest.as_deref().unwrap()
        );
    }
}

#[test]
fn credential_root_exclusions_change_approval_without_usage_reread() {
    let dir = Temp::new();
    let excluded = format!(
        "{BASE}[[root]]\nid='archive'\npath='old'\n[[credential]]\nid='c'\nfrom=[{{root_file='token',exclude_roots=['archive']}}]\nformat='text'\nfields={{value=''}}\n"
    );
    let old = excluded.replace(",exclude_roots=['archive']", "");
    dir.write("example", &old);
    let approved = row(&dir.load(&[], &[])[0], true);
    dir.write("example", &excluded);
    let changed = dir.load(&[], std::slice::from_ref(&approved)).remove(0);
    assert_eq!(changed.status, PluginStatus::NeedsReapproval);
    let digests = changed.digests.as_ref().unwrap();
    assert_eq!(Some(&digests.usage), approved.usage_digest.as_ref());
    let approved = row(&changed, true);
    dir.write("example", &old);
    assert_eq!(
        dir.load(&[], &[approved])[0].status,
        PluginStatus::NeedsReapproval
    );
}
