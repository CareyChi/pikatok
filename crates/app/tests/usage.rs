use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use app::usage::{StartupReport, UsageConfig, load_usage_plugins, spawn_usage};
use app::{
    accounts::split_account_signals,
    quota_service::{QuotaIo, QuotaServiceConfig, spawn_quota_service},
    settings::Settings,
};
use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{civil::date, tz::TimeZone};
use model::{Currency, Money, Priced, Pricer, PricingStatus, WriteRequest};
use plugin::{Environment, OperatingSystem};
use store::{ChangeSignal, open, open_read_only, spawn_writer};

const WAIT: Duration = Duration::from_secs(20);

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-usage-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("logs")).unwrap();
        Self(path)
    }
    fn db(&self) -> PathBuf {
        self.0.join("pikatok.db")
    }
    fn log(&self, name: &str) -> PathBuf {
        self.0.join("logs").join(name)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn pricer() -> Pricer {
    Arc::new(|_| Priced {
        status: PricingStatus::Priced,
        price_model: Some("fictional-price".into()),
        price_from: Some(date(2025, 1, 1)),
        tier: Some(0),
        cost: Some(Money {
            nano: 1,
            currency: Currency::Usd,
        }),
    })
}

/// 清单：`streams` 为（数据流 id，文件名模式）；各数据流共用同一条规则。
fn manifest(streams: &[(&str, &str)], model: &str, input: &str, dedup: &str) -> String {
    let mut text = "[plugin]\napi_version = 1\nid = \"fictional\"\nname = \"Fictional\"\n\
                    version = \"1.0.0\"\nkind = \"agent\"\nhomepage = \"https://example.com\"\n\n\
                    [[root]]\nenv = \"FICTIONAL_LOG_DIR\"\n"
        .to_owned();
    for (id, glob) in streams {
        text.push_str(&format!(
            r#"
[[stream]]
id = "{id}"
globs = ["{glob}"]
format = "jsonl"

[[stream.rule]]
on_duplicate = "max"
[stream.rule.emit]
timestamp = {{ const = 1700000000, time = "unix_s" }}
model = {{ const = "{model}" }}
dedup = [{dedup}]
input = {input}
output = {{ const = 1 }}
"#
        ));
    }
    text
}

fn default_manifest() -> String {
    manifest(
        &[("requests", "*.jsonl")],
        "fictional-orbit",
        r#"{ path = "/in" }"#,
        r#"{ path = "/id" }"#,
    )
}

fn config(dir: &TestDir, manifest: &str, sender: Sender<WriteRequest>) -> UsageConfig {
    UsageConfig {
        db_path: dir.db(),
        builtin: vec![("fictional".into(), manifest.into())],
        user_plugin_dir: dir.0.join("plugins"),
        env: Environment {
            home: dir.0.clone(),
            config: None,
            data: None,
            local_data: None,
            cache: None,
            variables: BTreeMap::from([(
                "FICTIONAL_LOG_DIR".into(),
                dir.0.join("logs").to_str().unwrap().into(),
            )]),
            platform: OperatingSystem::Linux,
        },
        sender,
        passive: None,
    }
}

#[test]
fn plugin_loading_reads_database_and_reports_missing_database() {
    let dir = TestDir::new();
    let (sender, _) = unbounded();
    let config = config(&dir, &default_manifest(), sender);
    assert!(load_usage_plugins(&config).is_err());
    drop(open(dir.db()).unwrap());
    let (plugins, rows) = load_usage_plugins(&config).unwrap();
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].id, "fictional");
    assert!(rows.is_empty());
}

#[test]
fn passive_quota_is_submitted_and_closed_service_does_not_stop_usage() {
    const MANIFEST: &str = r#"
[plugin]
api_version = 1
id = "fictional"
name = "Fictional"
version = "1.0.0"
kind = "service"

[[root]]
env = "FICTIONAL_LOG_DIR"

[[stream]]
id = "events"
globs = ["*.jsonl"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "limit" }]
quota_time = { path = "/at", time = "rfc3339" }
quota = [{ id = "primary", used_percent = { path = "/used" } }]
"#;
    for close_first in [false, true] {
        let dir = TestDir::new();
        fs::write(
            dir.log("events.jsonl"),
            format!(
                "{{\"kind\":\"limit\",\"at\":\"{}\",\"used\":25}}\n",
                jiff::Timestamp::now()
            ),
        )
        .unwrap();
        let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
        let (_signals, changes) = split_account_signals(writer.signals.clone()).unwrap();
        let mut usage_config = config(&dir, MANIFEST, writer.sender.clone());
        let (plugins, _) = load_usage_plugins(&usage_config).unwrap();
        let service = spawn_quota_service(QuotaServiceConfig {
            db_path: dir.db(),
            writer: writer.sender.clone(),
            account_changes: changes,
            plugins,
            env: usage_config.env.clone(),
            settings: Settings::default(),
            io: QuotaIo::system(),
            on_started: Box::new(|_| {}),
            on_attempt: Arc::new(|_| {}),
        })
        .unwrap();
        usage_config.passive = Some(service.control.clone());
        let mut service = Some(service);
        if close_first {
            service.take().unwrap().stop().unwrap();
        }
        let usage = spawn_usage(usage_config).unwrap();
        let report = usage.ready.recv_timeout(WAIT).unwrap();
        assert!(report.reread_failures.is_empty());
        assert!(report.scan.failures.is_empty());
        usage.stop().unwrap();
        if let Some(service) = service {
            service.stop().unwrap();
        }
        writer.join().unwrap();
        let connection = open_read_only(dir.db()).unwrap();
        let accounts = store::query_accounts(&connection).unwrap();
        if close_first {
            assert!(accounts.is_empty());
        } else {
            assert_eq!(accounts.len(), 1);
            assert!(
                !store::query_quota_snapshots(&connection, accounts[0].id)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

struct Round {
    report: StartupReport,
    signals: Vec<ChangeSignal>,
}

impl Round {
    fn reset_files(&self) -> usize {
        self.signals
            .iter()
            .filter(|signal| matches!(signal, ChangeSignal::FileReset { .. }))
            .count()
    }

    fn wrote_usage(&self) -> bool {
        self.signals
            .iter()
            .any(|signal| matches!(signal, ChangeSignal::Usage { .. }))
    }
}

/// 以真实写线程完成一次启动：重读与扫描结束、写线程处理完全部请求后返回。
fn round(dir: &TestDir, manifest: &str) -> Round {
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
    let signals = writer.signals.clone();
    let usage = spawn_usage(config(dir, manifest, writer.sender.clone())).unwrap();
    let report = usage.ready.recv_timeout(WAIT).unwrap();
    usage.stop().unwrap();
    writer.join().unwrap();
    Round {
        report,
        signals: signals.try_iter().collect(),
    }
}

fn number(dir: &TestDir, sql: &str) -> i64 {
    open_read_only(dir.db())
        .unwrap()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn append(path: &Path, text: &str) {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

fn request(id: &str, input: u64) -> String {
    format!("{{\"id\":\"{id}\",\"in\":{input}}}\n")
}

#[test]
fn restart_with_unchanged_plugin_neither_rereads_nor_duplicates() {
    let dir = TestDir::new();
    append(
        &dir.log("a.jsonl"),
        &(request("r1", 1) + &request("r2", 2) + &request("r3", 3)),
    );
    let first = round(&dir, &default_manifest());
    assert!(first.wrote_usage());
    assert!(first.report.reread_failures.is_empty() && first.report.scan.failures.is_empty());
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 3);
    // 内置插件首次出现：写入启用的行，并在重读完成后记下两个摘要。
    assert_eq!(
        number(
            &dir,
            "SELECT enabled FROM plugins WHERE id = 'fictional' AND usage_digest IS NOT NULL
             AND dedup_digest IS NOT NULL"
        ),
        1
    );

    append(&dir.log("a.jsonl"), &request("r4", 4));
    let second = round(&dir, &default_manifest());
    assert_eq!(second.reset_files(), 0);
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 4);
    assert_eq!(number(&dir, "SELECT count(*) FROM plugins"), 1);
}

#[test]
fn reread_after_a_rule_change_starts_over_without_duplicates() {
    let dir = TestDir::new();
    append(
        &dir.log("a.jsonl"),
        &(request("r1", 1) + &request("r2", 2) + &request("r3", 3)),
    );
    round(&dir, &default_manifest());

    let changed = manifest(
        &[("requests", "*.jsonl")],
        "changed-orbit",
        r#"{ path = "/in" }"#,
        r#"{ path = "/id" }"#,
    );
    let reread = round(&dir, &changed);
    assert_eq!(reread.reset_files(), 1);
    // 偏移不沿用：三条记录都按新规则重新产出，没有重复。
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 3);
    assert_eq!(
        number(
            &dir,
            "SELECT count(*) FROM usage_events WHERE model = 'changed-orbit'"
        ),
        3
    );
    assert_eq!(number(&dir, "SELECT sum(requests) FROM daily_rollup"), 3);
}

#[test]
fn reread_does_not_merge_with_values_from_the_old_rules() {
    let dir = TestDir::new();
    // 同一请求出现在两个文件，策略为 max：合并为较大值。
    append(&dir.log("a.jsonl"), &request("shared", 100));
    append(&dir.log("b.jsonl"), &request("shared", 300));
    round(&dir, &default_manifest());
    assert_eq!(number(&dir, "SELECT input FROM usage_events"), 300);

    let changed = manifest(
        &[("requests", "*.jsonl")],
        "fictional-orbit",
        "{ const = 50 }",
        r#"{ path = "/id" }"#,
    );
    round(&dir, &changed);
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 1);
    assert_eq!(number(&dir, "SELECT input FROM usage_events"), 50);
}

#[test]
fn files_of_a_removed_stream_are_cleared_and_not_read_again() {
    let dir = TestDir::new();
    append(&dir.log("a.jsonl"), &request("r1", 1));
    append(&dir.log("x.log"), &request("r2", 2));
    let both = manifest(
        &[("requests", "*.jsonl"), ("extra", "*.log")],
        "fictional-orbit",
        r#"{ path = "/in" }"#,
        r#"{ path = "/id" }"#,
    );
    round(&dir, &both);
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 2);

    round(&dir, &default_manifest());
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 1);
    assert_eq!(number(&dir, "SELECT count(*) FROM files"), 1);
    assert_eq!(
        number(&dir, "SELECT count(*) FROM files WHERE stream_id = 'extra'"),
        0
    );
}

#[test]
fn dedup_change_drops_records_of_vanished_files_but_other_changes_keep_them() {
    let dir = TestDir::new();
    append(&dir.log("a.jsonl"), &request("r1", 1));
    append(&dir.log("b.jsonl"), &request("r2", 2));
    round(&dir, &default_manifest());
    fs::remove_file(dir.log("b.jsonl")).unwrap();

    // 只改模型：已消失文件的历史记录保留。
    let model_only = manifest(
        &[("requests", "*.jsonl")],
        "changed-orbit",
        r#"{ path = "/in" }"#,
        r#"{ path = "/id" }"#,
    );
    round(&dir, &model_only);
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 2);

    // 去重键的组成变了：旧记录的键无法重算，已消失文件的记录删除。
    let new_dedup = manifest(
        &[("requests", "*.jsonl")],
        "changed-orbit",
        r#"{ path = "/in" }"#,
        r#"{ path = "/id" }, { const = "v2" }"#,
    );
    round(&dir, &new_dedup);
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 1);
    assert_eq!(number(&dir, "SELECT sum(requests) FROM daily_rollup"), 1);
}

/// 把写请求的种类转给测试，不经写线程。
fn capture() -> (Sender<WriteRequest>, Receiver<&'static str>) {
    let (sender, requests) = unbounded();
    let (labels_tx, labels) = unbounded();
    thread::spawn(move || {
        for request in requests {
            let label = match request {
                WriteRequest::Usage { .. } => "usage",
                WriteRequest::ResetFile { .. } => "reset",
                WriteRequest::PluginState { .. } => "plugin",
                WriteRequest::DropIndexes => "drop",
                WriteRequest::EnsureIndexes => "ensure",
                _ => "other",
            };
            labels_tx.send(label).unwrap();
        }
    });
    (sender, labels)
}

#[test]
fn first_import_is_bracketed_by_index_requests_and_incremental_writes_are_not() {
    let dir = TestDir::new();
    append(&dir.log("a.jsonl"), &request("r1", 1));
    drop(open(dir.db()).unwrap());
    let (sender, labels) = capture();
    let usage = spawn_usage(config(&dir, &default_manifest(), sender)).unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();
    usage.stop().unwrap();
    // 启用行 → 删索引 → 记录 → 重读完成的摘要 → 重建索引。
    assert_eq!(
        labels.iter().collect::<Vec<_>>(),
        ["plugin", "drop", "usage", "plugin", "ensure"]
    );

    // 摘要已记录的库：新增写入只产生用量请求，不删索引。
    round(&dir, &default_manifest());
    let (sender, labels) = capture();
    let usage = spawn_usage(config(&dir, &default_manifest(), sender)).unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();
    append(&dir.log("a.jsonl"), &request("r2", 2));
    assert_eq!(labels.recv_timeout(WAIT).unwrap(), "usage");
    usage.stop().unwrap();
    assert_eq!(labels.iter().count(), 0);
}

fn index_count(dir: &TestDir) -> i64 {
    number(
        dir,
        "SELECT count(*) FROM pragma_index_list('usage_events')",
    )
}

#[test]
fn interrupted_import_is_completed_by_the_next_start_with_all_indexes_restored() {
    let dir = TestDir::new();
    let full = {
        round(&dir, &default_manifest());
        index_count(&dir)
    };
    // 首次导入删了索引、尚未重建就退出。
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
    writer.sender.send(WriteRequest::DropIndexes).unwrap();
    writer.join().unwrap();
    assert!(index_count(&dir) < full);

    append(&dir.log("a.jsonl"), &(request("r1", 1) + &request("r2", 2)));
    round(&dir, &default_manifest());
    assert_eq!(index_count(&dir), full);
    assert_eq!(number(&dir, "SELECT count(*) FROM usage_events"), 2);
}

#[test]
fn appended_line_reaches_the_database_within_two_seconds() {
    let dir = TestDir::new();
    append(&dir.log("a.jsonl"), &request("r1", 1));
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
    let usage = spawn_usage(config(&dir, &default_manifest(), writer.sender.clone())).unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();

    let db = open_read_only(dir.db()).unwrap();
    let count = || -> i64 {
        db.query_row("SELECT count(*) FROM usage_events", [], |row| row.get(0))
            .unwrap()
    };
    let start = Instant::now();
    append(&dir.log("a.jsonl"), &request("r2", 2));
    while count() < 2 {
        assert!(start.elapsed() < WAIT, "增量写入超过 {WAIT:?} 仍未入库");
        thread::sleep(Duration::from_millis(10));
    }
    let latency = start.elapsed();
    println!("增量写入延迟 {latency:?}");
    assert!(latency <= Duration::from_secs(2), "{latency:?}");

    usage.stop().unwrap();
    writer.join().unwrap();
}

#[test]
fn pause_stops_processing_watcher_events() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
    let usage = spawn_usage(config(&dir, &default_manifest(), writer.sender.clone())).unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();

    usage.control.pause().unwrap();
    append(&dir.log("a.jsonl"), &request("r1", 1));
    let deadline = Instant::now() + Duration::from_secs(1);
    while let Ok(signal) = writer.signals.recv_deadline(deadline) {
        assert!(!matches!(signal, ChangeSignal::Usage { .. }));
    }

    usage.stop().unwrap();
    writer.join().unwrap();
    assert_eq!(number(&dir, "SELECT COUNT(*) FROM usage_events"), 0);
}

#[test]
fn resume_backfills_a_root_created_while_paused() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
    let mut config = config(&dir, &default_manifest(), writer.sender.clone());
    let late_root = dir.0.join("late");
    config.env.variables.insert(
        "FICTIONAL_LOG_DIR".into(),
        late_root.to_str().unwrap().into(),
    );
    let usage = spawn_usage(config).unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();

    usage.control.pause().unwrap();
    fs::create_dir(&late_root).unwrap();
    append(&late_root.join("a.jsonl"), &request("r1", 1));
    usage.control.resume().unwrap();

    let deadline = Instant::now() + WAIT;
    while !matches!(
        writer.signals.recv_deadline(deadline).unwrap(),
        ChangeSignal::Usage { .. }
    ) {}
    usage.stop().unwrap();
    writer.join().unwrap();
    assert_eq!(number(&dir, "SELECT COUNT(*) FROM usage_events"), 1);
}

#[test]
fn scan_now_reads_files_without_resuming_watcher_events() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
    let usage = spawn_usage(config(&dir, &default_manifest(), writer.sender.clone())).unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();
    usage.control.pause().unwrap();
    append(&dir.log("a.jsonl"), &request("r1", 1));
    usage.control.scan_now().unwrap();

    let deadline = Instant::now() + WAIT;
    while !matches!(
        writer.signals.recv_deadline(deadline).unwrap(),
        ChangeSignal::Usage { .. }
    ) {}
    append(&dir.log("a.jsonl"), &request("r2", 2));
    usage.stop().unwrap();
    writer.join().unwrap();
    assert_eq!(number(&dir, "SELECT COUNT(*) FROM usage_events"), 1);
}
