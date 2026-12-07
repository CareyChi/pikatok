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
