use std::{fs, path::Path};

use plugin::parse_manifest;
use quota::check_sample;

#[test]
fn builtin_quota_samples() {
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    for entry in fs::read_dir(plugins).expect("读取内置插件目录") {
        let dir = entry.expect("读取内置插件条目").path();
        let cases = dir.join("fixtures/quota");
        if !cases.is_dir() {
            continue;
        }
        let manifest =
            parse_manifest(&fs::read_to_string(dir.join("plugin.toml")).unwrap()).unwrap();
        for entry in fs::read_dir(cases).unwrap() {
            let case = entry.unwrap().path();
            if case.is_dir() {
                let differences = check_sample(&manifest, &case)
                    .unwrap_or_else(|error| panic!("{}：{error}", case.display()));
                assert!(
                    differences.is_empty(),
                    "{}：{differences:?}",
                    case.display()
                );
            }
        }
    }
}

#[test]
fn compares_synthetic_requests_and_report() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/synthetic");
    let manifest = parse_manifest(&fs::read_to_string(dir.join("plugin.toml")).unwrap()).unwrap();
    let cases = dir.join("fixtures/quota");
    assert_eq!(
        check_sample(&manifest, &cases.join("matching")).unwrap(),
        Vec::<String>::new()
    );
    let differences = check_sample(&manifest, &cases.join("mismatching")).unwrap();
    assert_eq!(differences.len(), 2, "{differences:?}");
    assert_eq!(differences[0], "请求 1 的 headers 不一致");
    assert!(differences[1].starts_with("额度结果不一致"));
}

/// 新能力随插件声明最低本体版本；同一份发布清单在旧宿主不可用，
/// 到达声明版本之后仍须满足全部普通清单校验，而不是特判跳过。
#[test]
fn shipped_commands_respect_host_version() {
    use plugin::{HostInfo, ValidationRule, validate};
    let plugins = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let mut checked = 0;
    for entry in fs::read_dir(plugins).unwrap() {
        let path = entry.unwrap().path().join("plugin.toml");
        if !path.is_file() {
            continue;
        }
        let manifest = parse_manifest(&fs::read_to_string(path).unwrap()).unwrap();
        if manifest.quota.as_ref().is_none_or(|q| q.command.is_empty()) {
            continue;
        }
        let mut host = HostInfo {
            api_version: manifest.plugin.api_version,
            version: env!("CARGO_PKG_VERSION").parse().unwrap(),
            other_ids: Vec::new(),
        };
        let minimum = manifest
            .plugin
            .min_app
            .as_deref()
            .expect("命令清单声明最低宿主版本")
            .parse()
            .unwrap();
        assert!(
            minimum <= host.version,
            "{} 超过宿主版本",
            manifest.plugin.id
        );
        assert_eq!(validate(&manifest, &host), vec![]);
        host.version = minimum;
        assert_eq!(validate(&manifest, &host), vec![]);
        let oldest = "0.0.0-0".parse().unwrap();
        if oldest < host.version {
            host.version = oldest;
            let violations = validate(&manifest, &host);
            assert_eq!(violations.len(), 1, "{violations:?}");
            assert_eq!(violations[0].rule, ValidationRule::MinApp);
        }
        checked += 1;
    }
    assert!(checked > 0);
}
