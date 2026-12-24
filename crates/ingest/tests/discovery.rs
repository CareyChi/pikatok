use ingest::Discovery;
use plugin::{Environment, LoadedPlugin, OperatingSystem, PluginSource, PluginStatus, UserRoot};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-discovery-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn discovery(home: &Path, roots: Vec<UserRoot>, streams: &str) -> Discovery {
    let text = format!(
        "[plugin]\napi_version=1\nid='fictional'\nname='Fictional'\nversion='1.0.0'\nkind='agent'\n{streams}"
    );
    let plugin = LoadedPlugin {
        id: "fictional".into(),
        source: PluginSource::Builtin,
        manifest_path: PathBuf::new(),
        status: PluginStatus::Enabled,
        manifest: Some(plugin::parse_manifest(&text).unwrap()),
        access: None,
        digests: None,
        extra_roots: vec![],
        errors: vec![],
    };
    let env = Environment {
        home: home.to_path_buf(),
        config: None,
        data: None,
        local_data: None,
        cache: None,
        persisted: None,
        variables: BTreeMap::new(),
        platform: OperatingSystem::Windows,
    };
    Discovery::new(
        &[plugin],
        &env,
        &HashMap::from([("fictional".into(), roots)]),
    )
    .unwrap()
}
fn root(id: &str, path: &Path) -> UserRoot {
    UserRoot {
        id: Some(id.into()),
        path: path.to_path_buf(),
    }
}

#[test]
fn matches_globs_exclusions_and_selected_roots() {
    let dir = TestDir::new();
    let a = dir.0.join("a");
    let b = dir.0.join("b");
    fs::create_dir_all(a.join("nested")).unwrap();
    fs::create_dir(&b).unwrap();
    for path in [
        a.join("nested/one.json"),
        a.join("nested/two.jsonl"),
        a.join("nested/skip.json"),
        b.join("one.json"),
    ] {
        fs::write(path, b"x").unwrap();
    }
    let d = discovery(
        &dir.0,
        vec![root("a", &a), root("b", &b)],
        "[[stream]]\nid='logs'\nglobs=['**/*.{json,jsonl}']\nexclude=['**/skip.*']\nroots=['a']\nformat='jsonl'\nrule=[]\n",
    );
    let mut paths: Vec<_> = d
        .list_files()
        .unwrap()
        .into_iter()
        .map(|f| {
            assert_eq!(f.size, 1);
            f.relative
        })
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        vec![
            PathBuf::from("nested/one.json"),
            PathBuf::from("nested/two.jsonl")
        ]
    );
    assert!(d.match_path(&b.join("one.json")).is_empty());
}

#[test]
fn refresh_uses_current_config_without_rebuilding_discovery() {
    let dir = TestDir::new();
    let config = dir.0.join("location.json");
    for name in ["first", "second"] {
        fs::create_dir(dir.0.join(name)).unwrap();
        fs::write(dir.0.join(name).join("entry.jsonl"), b"{}").unwrap();
    }
    fs::write(&config, r#"{"dir":"first"}"#).unwrap();
    let d = discovery(
        &dir.0,
        vec![],
        "[[root]]\njson_file='{home}/location.json'\npointer='/dir'\n[[stream]]\nid='events'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]",
    );
    assert_eq!(
        d.list_files().unwrap()[0].path,
        dir.0.join("first/entry.jsonl")
    );
    fs::write(config, r#"{"dir":"second"}"#).unwrap();
    d.refresh().unwrap();
    let files = d.list_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, dir.0.join("second/entry.jsonl"));
}

#[test]
fn missing_root_is_empty_and_sqlite_wal_maps_to_database() {
    let dir = TestDir::new();
    let missing = dir.0.join("missing");
    let d = discovery(
        &dir.0,
        vec![root("a", &missing)],
        "[[stream]]\nid='db'\nglobs=['*.db']\nformat='sqlite'\nrule=[]\n",
    );
    assert!(d.list_files().unwrap().is_empty());
    fs::create_dir(&missing).unwrap();
    fs::write(missing.join("sample.db"), b"db").unwrap();
    fs::write(missing.join("sample.db-wal"), b"wal").unwrap();
    let d = discovery(
        &dir.0,
        vec![root("a", &missing)],
        "[[stream]]\nid='db'\nglobs=['*']\nformat='sqlite'\nrule=[]\n",
    );
    assert_eq!(d.list_files().unwrap().len(), 1);
    assert_eq!(
        d.match_path(&missing.join("sample.db-wal"))[0].2,
        PathBuf::from("sample.db")
    );
    assert!(d.match_path(&missing.join("sample.db-shm")).is_empty());
}

#[test]
fn escaping_symlink_is_not_listed() {
    let dir = TestDir::new();
    let root_dir = dir.0.join("root");
    fs::create_dir(&root_dir).unwrap();
    let outside = dir.0.join("outside.json");
    fs::write(&outside, b"x").unwrap();
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&outside, root_dir.join("link.json"));
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&outside, root_dir.join("link.json"));
    if let Err(error) = result {
        eprintln!("跳过符号链接测试：{error}");
        return;
    }
    let d = discovery(
        &dir.0,
        vec![root("a", &root_dir)],
        "[[stream]]\nid='logs'\nglobs=['*.json']\nformat='jsonl'\nrule=[]\n",
    );
    assert!(d.list_files().unwrap().is_empty());
    assert!(d.match_path(&root_dir.join("link.json")).is_empty());
}

#[test]
fn invalid_glob_is_reported_and_disabled_plugins_are_skipped() {
    let dir = TestDir::new();
    let text = "[plugin]\napi_version=1\nid='fictional'\nname='Fictional'\nversion='1.0.0'\nkind='agent'\n[[stream]]\nid='logs'\nglobs=['[']\nformat='jsonl'\nrule=[]\n";
    let mut plugin = LoadedPlugin {
        id: "fictional".into(),
        source: PluginSource::Builtin,
        manifest_path: PathBuf::new(),
        status: PluginStatus::Enabled,
        manifest: Some(plugin::parse_manifest(text).unwrap()),
        access: None,
        digests: None,
        extra_roots: vec![],
        errors: vec![],
    };
    let env = Environment {
        home: dir.0.clone(),
        config: None,
        data: None,
        local_data: None,
        cache: None,
        persisted: None,
        variables: BTreeMap::new(),
        platform: OperatingSystem::Windows,
    };
    assert!(Discovery::new(std::slice::from_ref(&plugin), &env, &HashMap::new()).is_err());
    plugin.status = PluginStatus::Disabled;
    assert!(
        Discovery::new(&[plugin], &env, &HashMap::new())
            .unwrap()
            .list_files()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn broken_root_in_one_plugin_does_not_block_other_plugins() {
    let dir = TestDir::new();
    let good_dir = dir.0.join("good");
    fs::create_dir(&good_dir).unwrap();
    fs::write(good_dir.join("a.jsonl"), b"{}\n").unwrap();
    fs::write(dir.0.join("broken.json"), b"{").unwrap();

    let broken_manifest = "[plugin]\napi_version=1\nid='broken'\nname='Broken'\nversion='1.0.0'\nkind='agent'\n[[root]]\njson_file='broken.json'\npointer='/dir'\n[[stream]]\nid='logs'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]\n";
    let good_manifest = "[plugin]\napi_version=1\nid='good'\nname='Good'\nversion='1.0.0'\nkind='agent'\n[[root]]\npath='good'\n[[stream]]\nid='logs'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]\n";
    let make = |id: &str, text: &str| LoadedPlugin {
        id: id.into(),
        source: PluginSource::Builtin,
        manifest_path: PathBuf::new(),
        status: PluginStatus::Enabled,
        manifest: Some(plugin::parse_manifest(text).unwrap()),
        access: None,
        digests: None,
        extra_roots: vec![],
        errors: vec![],
    };
    let env = Environment {
        home: dir.0.clone(),
        config: None,
        data: None,
        local_data: None,
        cache: None,
        persisted: None,
        variables: BTreeMap::new(),
        platform: OperatingSystem::Windows,
    };
    let discovery = Discovery::new(
        &[make("broken", broken_manifest), make("good", good_manifest)],
        &env,
        &HashMap::new(),
    )
    .unwrap();
    let errors = discovery.take_errors();
    assert_eq!(errors.len(), 1);
    let files = discovery.list_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].plugin_id, "good");
}

#[test]
fn pruned_roots_reach_recursive_tail_and_independent_nested_root() {
    let dir = TestDir::new();
    let nested = dir.0.join("other/deep/child");
    fs::create_dir_all(&nested).unwrap();
    fs::create_dir_all(dir.0.join("allowed/a/b")).unwrap();
    fs::write(nested.join("sample.log"), b"x").unwrap();
    fs::write(dir.0.join("allowed/a/b/sample.jsonl"), b"{}").unwrap();
    let d = discovery(
        &dir.0,
        vec![root("outer", &dir.0), root("inner", &nested)],
        "[[stream]]\nid='recursive'\nglobs=['allowed/**']\nroots=['outer']\nformat='jsonl'\nrule=[]\n[[stream]]\nid='flat'\nglobs=['*.log']\nroots=['inner']\nformat='jsonl'\nrule=[]",
    );
    let files = d.list_files().unwrap();
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .any(|f| f.stream_id == "recursive"
                && f.relative == Path::new("allowed/a/b/sample.jsonl"))
    );
    assert!(
        files
            .iter()
            .any(|f| f.stream_id == "flat" && f.relative == Path::new("sample.log"))
    );
}

#[test]
fn declaration_order_wins_over_lexical_root_and_stream_names() {
    let dir = TestDir::new();
    let (z, a) = (dir.0.join("z"), dir.0.join("a"));
    for root in [&z, &a] {
        fs::create_dir(root).unwrap();
        fs::write(root.join("sample.jsonl"), b"x").unwrap();
    }
    let d = discovery(
        &dir.0,
        vec![root("z", &z), root("a", &a)],
        "[[stream]]\nid='z'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]\n[[stream]]\nid='a'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]\n",
    );
    let entries: Vec<_> = d
        .list_files()
        .unwrap()
        .into_iter()
        .map(|f| (f.path, f.stream_id))
        .collect();
    assert_eq!(
        entries,
        vec![
            (z.join("sample.jsonl"), "z".into()),
            (z.join("sample.jsonl"), "a".into()),
            (a.join("sample.jsonl"), "z".into()),
            (a.join("sample.jsonl"), "a".into())
        ]
    );
}

#[test]
fn successive_scans_track_directory_and_file_changes() {
    use std::io::Write;

    let dir = TestDir::new();
    let d = discovery(
        &dir.0,
        vec![root("logs", &dir.0)],
        "[[stream]]\nid='logs'\nglobs=['**/*.jsonl']\nformat='jsonl'\nrule=[]",
    );
    assert!(d.list_files().unwrap().is_empty());
    let path = dir.0.join("first.jsonl");
    let mut file = fs::File::create(&path).unwrap();
    file.write_all(b"a").unwrap();
    file.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
        .unwrap();
    drop(file);
    let first = d.list_files().unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].size, 1);
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"bc")
        .unwrap();
    let updated = d.list_files().unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(updated[0].path, path);
    assert_eq!(updated[0].size, 3);
    assert_ne!(updated[0].mtime, first[0].mtime);
    assert_eq!(
        updated[0].mtime,
        jiff::Timestamp::try_from(fs::metadata(&path).unwrap().modified().unwrap()).unwrap()
    );
    fs::remove_file(path).unwrap();
    assert!(d.list_files().unwrap().is_empty());
    let nested = dir.0.join("new");
    fs::create_dir(&nested).unwrap();
    let child = nested.join("child.jsonl");
    fs::write(&child, b"x").unwrap();
    let files = d.list_files().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, child);
    assert!(d.take_errors().is_empty());
}

#[test]
fn refresh_reloads_json_root_and_reports_invalid_json() {
    let dir = TestDir::new();
    let config = dir.0.join("root.json");
    for name in ["one", "two"] {
        let folder = dir.0.join(name);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("item.jsonl"), b"x").unwrap();
    }
    fs::write(&config, r#"{"dir":"one"}"#).unwrap();
    let d = discovery(
        &dir.0,
        vec![],
        "[[root]]\njson_file='root.json'\npointer='/dir'\n[[stream]]\nid='logs'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]",
    );
    for name in ["one", "two"] {
        fs::write(&config, format!(r#"{{"dir":"{name}"}}"#)).unwrap();
        d.refresh().unwrap();
        let files = d.list_files().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, dir.0.join(name).join("item.jsonl"));
    }
    assert!(d.take_errors().is_empty());
    fs::write(config, "{").unwrap();
    d.refresh().unwrap();
    assert!(d.list_files().unwrap().is_empty());
    assert_eq!(d.take_errors().len(), 1);
}
