use crossbeam_channel::{Receiver, unbounded};
use ingest::{Discovery, Watcher};
use plugin::{Environment, LoadedPlugin, OperatingSystem, PluginSource, PluginStatus, UserRoot};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-watcher-{}-{}-{}",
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
fn discovery(home: &Path, root: &Path) -> Discovery {
    let text = "[plugin]\napi_version=1\nid='fictional'\nname='Fictional'\nversion='1.0.0'\nkind='agent'\n[[stream]]\nid='logs'\nglobs=['**/*.jsonl']\nformat='jsonl'\nrule=[]\n";
    discovery_with_manifest(home, root, text)
}

fn discovery_with_manifest(home: &Path, root: &Path, text: &str) -> Discovery {
    let plugin = LoadedPlugin {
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
        &HashMap::from([(
            "fictional".into(),
            vec![UserRoot {
                id: None,
                path: root.to_path_buf(),
            }],
        )]),
    )
    .unwrap()
}

#[test]
fn sqlite_wal_event_emits_database_path() {
    let dir = TestDir::new();
    let db = dir.0.join("sample.db");
    fs::write(&db, b"db").unwrap();
    let text = "[plugin]\napi_version=1\nid='fictional'\nname='Fictional'\nversion='1.0.0'\nkind='agent'\n[[stream]]\nid='db'\nglobs=['*.db']\nformat='sqlite'\nrule=[]\n";
    let d = discovery_with_manifest(&dir.0, &dir.0, text);
    let (tx, rx) = unbounded();
    let _watcher = Watcher::start(&d, tx).unwrap();
    fs::write(dir.0.join("sample.db-wal"), b"wal").unwrap();
    let batch = receive_path(&rx, &db);
    assert_eq!(batch, vec![db]);
}
fn receive_path(rx: &Receiver<Vec<PathBuf>>, path: &Path) -> Vec<PathBuf> {
    let end = std::time::Instant::now() + Duration::from_secs(8);
    loop {
        let batch = rx
            .recv_timeout(end.saturating_duration_since(std::time::Instant::now()))
            .unwrap();
        if batch.iter().any(|entry| entry == path) {
            return batch;
        }
    }
}

#[test]
fn batches_writes_and_drops_events_while_paused() {
    let dir = TestDir::new();
    let d = discovery(&dir.0, &dir.0);
    let (tx, rx) = unbounded();
    let watcher = Watcher::start(&d, tx).unwrap();
    let first = dir.0.join("one.jsonl");
    let second = dir.0.join("two.jsonl");
    fs::write(&first, b"1\n").unwrap();
    OpenOptions::new()
        .append(true)
        .open(&first)
        .unwrap()
        .write_all(b"2\n")
        .unwrap();
    fs::write(&second, b"3\n").unwrap();
    let batch = receive_path(&rx, &first);
    assert!(batch.contains(&second));
    assert_eq!(batch.iter().filter(|p| *p == &first).count(), 1);
    watcher.pause();
    fs::write(&first, b"paused\n").unwrap();
    assert!(rx.recv_timeout(Duration::from_millis(900)).is_err());
    watcher.resume();
    fs::write(&first, b"resumed\n").unwrap();
    receive_path(&rx, &first);
    assert!(watcher.limited_roots().is_empty());
}

#[test]
fn missing_directory_is_discovered_when_created() {
    let dir = TestDir::new();
    let root = dir.0.join("missing").join("nested");
    let d = discovery(&dir.0, &root);
    let (tx, rx) = unbounded();
    let _watcher = Watcher::start(&d, tx).unwrap();
    fs::create_dir_all(&root).unwrap();
    let file = root.join("new.jsonl");
    fs::write(&file, b"1\n").unwrap();
    receive_path(&rx, &file);
    assert_eq!(d.match_path(&file).len(), 1);
}

#[test]
fn scan_refresh_installs_watches_on_relocated_root() {
    let dir = TestDir::new();
    let config = dir.0.join("location.json");
    for name in ["manual", "first", "second"] {
        fs::create_dir(dir.0.join(name)).unwrap();
    }
    fs::write(&config, r#"{"dir":"first"}"#).unwrap();
    let text = "[plugin]\napi_version=1\nid='fictional'\nname='Fictional'\nversion='1.0.0'\nkind='agent'\n[[root]]\njson_file='{home}/location.json'\npointer='/dir'\n[[stream]]\nid='logs'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]";
    let d = discovery_with_manifest(&dir.0, &dir.0.join("manual"), text);
    let (tx, rx) = unbounded();
    let watcher = Watcher::start(&d, tx).unwrap();
    fs::write(config, r#"{"dir":"second"}"#).unwrap();
    d.refresh().unwrap();
    watcher.sync_roots().unwrap();
    let file = dir.0.join("second/after.jsonl");
    fs::write(&file, b"{}\n").unwrap();
    assert_eq!(receive_path(&rx, &file), [file]);
}
