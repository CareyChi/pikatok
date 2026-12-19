//! 访问范围的兼容边界：正文投影不参与用量或去重摘要。
use plugin::{
    BuiltinPlugin, HostInfo, PluginStatus, ValidationRule, load_plugins, parse_manifest, validate,
};
const BASE: &str = r#"[plugin]
api_version=1
id="example"
name="Example"
version="1.0.0"
kind="agent"
[[root]]
path="{home}/fictional"
[[stream]]
id="events"
globs=["*.json"]
format="json"
records=""
rule=[]
"#;
fn host() -> HostInfo {
    HostInfo {
        api_version: 1,
        version: "1.0.0".parse().unwrap(),
        other_ids: vec![],
    }
}
fn validate_text(t: &str) -> Vec<ValidationRule> {
    validate(&parse_manifest(t).unwrap(), &host())
        .into_iter()
        .map(|v| v.rule)
        .collect()
}
#[test]
fn schema_scope_and_access_change_without_reread() {
    let a = "\n[[transcript]]\nstream='events'\nkind='user'\ntext={path='/message'}\n";
    let b = BASE.to_owned() + a;
    let d = |raw: &str| {
        let target =
            std::env::temp_dir().join(format!("pikatok-no-plugins-{}", std::process::id()));
        let plugins = load_plugins(
            &[BuiltinPlugin {
                directory: "example",
                manifest: raw,
            }],
            &target,
            &host(),
            &[],
        )
        .unwrap();
        assert_eq!(plugins[0].status, PluginStatus::Enabled);
        plugins[0].digests.clone().unwrap()
    };
    let old = d(BASE);
    let with = d(&b);
    let mapping = d(&b.replace("/message", "/text"));
    let extra = d(&(b.clone() + "siblings='messages/*.json'\n"));
    assert_ne!(old.access, with.access);
    assert_eq!(with.access, mapping.access);
    assert_ne!(with.access, extra.access);
    for next in [with, mapping, extra] {
        assert_eq!(old.usage, next.usage);
        assert_eq!(old.dedup, next.dedup);
    }
    assert!(validate_text(&(b.clone() + "siblings='messages/*.json'\n")).is_empty());
    for pattern in ["../*.json", "a/b/*.json", "a/../f", "a*/f"] {
        assert!(
            validate_text(&(b.clone() + &format!("siblings='{pattern}'\n")))
                .contains(&ValidationRule::Glob)
        );
    }
    assert!(
        validate_text(&b.replace("stream='events'", "stream='missing'"))
            .contains(&ValidationRule::Reference)
    );
}
#[test]
fn sqlite_stream_requires_one_parameterized_readonly_query() {
    let base = BASE.replace(
        "format=\"json\"\nrecords=\"\"",
        "format=\"sqlite\"\nquery='SELECT id FROM example WHERE id>:cursor'\ncursor='id'",
    );
    let t = base + "\n[[transcript]]\nstream='events'\nkind='assistant'\ntext={path='/x'}\n";
    assert!(validate_text(&t).contains(&ValidationRule::Sql));
    let q = "query='SELECT x FROM sample WHERE key=:session'\n";
    assert!(validate_text(&(t.clone() + q)).is_empty());
    assert!(
        validate_text(&(t.clone() + "query='SELECT x FROM sample'\n"))
            .contains(&ValidationRule::Sql)
    );
    assert!(
        validate_text(&(t.clone() + q + "\n[[transcript]]\nstream='events'\nkind='user'\n" + q))
            .contains(&ValidationRule::Sql)
    );
}
