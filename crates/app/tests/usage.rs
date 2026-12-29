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
        price_from: Some(date(2025, 1, 1).try_into().unwrap()),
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
            persisted: None,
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

fn arrival_seed(policy: &str) -> (TestDir, String) {
    let dir = TestDir::new();
    let m = default_manifest().replace(
        "on_duplicate = \"max\"",
        &format!("on_duplicate = \"{policy}\""),
    );
    append(&dir.log("a.jsonl"), &request("base", 5));
    append(&dir.log("z.jsonl"), &request("shared", 20));
    round(&dir, &m);
    (dir, m)
}
fn shared_winner(dir: &TestDir, leaf: &str, input: i64, model: &str) {
    let db = open_read_only(dir.db()).unwrap();
    let (file,actual,charge,name):(String,i64,i64,String)=db.query_row(
      "SELECT f.path,u.input,u.cost,u.model FROM usage_events u JOIN files f ON u.file_id=f.id WHERE u.plugin_id='fictional' AND u.input IN (20,90)",
      [],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
    assert_eq!(Path::new(&file), dir.log(leaf));
    assert_eq!((actual, charge, name.as_str()), (input, 1, model));
}
#[test]
fn new_plugin_and_existing_append_keep_incremental_duplicate_winner() {
    for (policy, leaf, expected) in [("replace", "a.jsonl", 90), ("ignore", "z.jsonl", 20)] {
        let (dir, m) = arrival_seed(policy);
        append(&dir.log("a.jsonl"), &request("shared", 90));
        append(&dir.log("new.other"), &request("new-source", 7));
        let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
        let mut cfg = config(&dir, &m, writer.sender.clone());
        cfg.builtin.push((
            "additional".into(),
            m.replace("id = \"fictional\"", "id = \"additional\"")
                .replace("*.jsonl", "*.other"),
        ));
        let usage = spawn_usage(cfg).unwrap();
        assert!(
            usage
                .ready
                .recv_timeout(WAIT)
                .unwrap()
                .scan
                .failures
                .is_empty()
        );
        usage.stop().unwrap();
        writer.join().unwrap();
        shared_winner(&dir, leaf, expected, "fictional-orbit");
        assert_eq!(
            number(
                &dir,
                "SELECT COUNT(*) FROM usage_events WHERE plugin_id='additional'"
            ),
            1
        );
    }
}
#[test]
fn usage_only_reread_keeps_vanished_history_in_duplicate_order() {
    for (policy, leaf, expected, name) in [
        ("replace", "a.jsonl", 90, "changed-orbit"),
        ("ignore", "z.jsonl", 20, "fictional-orbit"),
    ] {
        let (dir, m) = arrival_seed(policy);
        fs::remove_file(dir.log("z.jsonl")).unwrap();
        append(&dir.log("a.jsonl"), &request("shared", 90));
        round(&dir, &m.replace("fictional-orbit", "changed-orbit"));
        shared_winner(&dir, leaf, expected, name);
    }
}
#[test]
fn resumed_import_keeps_latched_ranking_and_unknown_legacy_markers_rebuild() {
    for (prefix, leaf, expected, rebuild) in [
        ("pending:ranked", "z.jsonl", 20, false),
        ("pending:ordered", "a.jsonl", 90, false),
        ("pending", "z.jsonl", 20, true),
    ] {
        let (dir, m) = arrival_seed("replace");
        let db = open(dir.db()).unwrap();
        db.execute("UPDATE plugins SET dedup_digest=?1||':'||usage_digest||':'||dedup_digest, usage_digest=NULL WHERE id='fictional'",[prefix]).unwrap();
        drop(db);
        append(&dir.log("a.jsonl"), &request("shared", 90));
        let replay = round(&dir, &m);
        assert_eq!(
            replay
                .signals
                .iter()
                .any(|s| matches!(s, ChangeSignal::FileReset { .. })),
            rebuild
        );
        shared_winner(&dir, leaf, expected, "fictional-orbit");
    }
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

#[test]
fn timing_upgrade_backfills_existing_file_without_losing_vanished_usage() {
    let dir = TestDir::new();
    let old = default_manifest()
        + "\ncache_read = { const = 9 }\ncache_write_5m = { const = 6 }\n\
           cache_write_1h = { const = 2 }\nreasoning = { const = 1 }\n\
           duration_ms = { const = 250 }\n";
    append(&dir.log("kept.jsonl"), &request("r1", 31));
    append(&dir.log("gone.jsonl"), &request("r2", 42));
    round(&dir, &old);

    let rows = || {
        let db = open_read_only(dir.db()).unwrap();
        let mut stmt = db.prepare(concat!(
            "SELECT input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost ",
            "FROM usage_events ORDER BY input"
        )).unwrap();
        stmt.query_map([], |r| {
            Ok([
                r.get::<_, i64>(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ])
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    let checkpoints = || {
        open_read_only(dir.db())
            .unwrap()
            .query_row(
                "SELECT usage_digest, dedup_digest FROM plugins WHERE id='fictional'",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .unwrap()
    };
    let before = rows();
    assert_eq!(before, [[31, 9, 6, 2, 1, 1, 1], [42, 9, 6, 2, 1, 1, 1]]);
    let prior = checkpoints();
    assert_eq!(
        number(&dir, "SELECT count(first_token_ms) FROM usage_events"),
        0
    );

    fs::remove_file(dir.log("gone.jsonl")).unwrap();
    let upgraded = old + "first_token_ms = { const = 40 }\n";
    round(&dir, &upgraded);
    let new = checkpoints();
    assert_ne!(prior.0, new.0);
    assert_eq!(prior.1, new.1);
    assert_eq!(rows(), before);
    assert_eq!(number(&dir, "SELECT sum(requests) FROM daily_rollup"), 2);
    assert_eq!(
        number(
            &dir,
            "SELECT count(*) FROM usage_events WHERE input=31 AND duration_ms=250 AND first_token_ms=40"
        ),
        1
    );
    assert_eq!(
        number(
            &dir,
            "SELECT count(*) FROM usage_events WHERE input=42 AND duration_ms=250 AND first_token_ms IS NULL"
        ),
        1
    );
}

/// 把写请求的种类转给测试，不经写线程。
fn capture() -> (Sender<WriteRequest>, Receiver<&'static str>) {
    let (sender, requests) = unbounded();
    let (labels_tx, labels) = unbounded();
    thread::spawn(move || {
        for request in requests {
            let label = match request {
                WriteRequest::ImportFence(done) => {
                    let _ = done.send(());
                    "committed"
                }
                WriteRequest::Usage { .. } | WriteRequest::UsageRanked { .. } => "usage",
                WriteRequest::PluginState { ref patch, .. }
                    if patch
                        .dedup_digest
                        .as_ref()
                        .and_then(|d| d.as_ref())
                        .is_some_and(|s| s.starts_with("pending:")) =>
                {
                    "checkpoint"
                }
                WriteRequest::ResetFile { .. } => "reset",
                WriteRequest::PluginState { .. } | WriteRequest::PluginRegistered { .. } => {
                    "plugin"
                }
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
fn stop_does_not_wait_for_a_live_writer_that_is_not_acknowledging_the_import() {
    let dir = TestDir::new();
    drop(store::open(dir.db()).unwrap());
    append(&dir.log("sample.jsonl"), &request("synthetic", 2));
    let (tx, rx) = crossbeam_channel::unbounded();
    let usage = spawn_usage(config(&dir, &default_manifest(), tx)).unwrap();
    let ready = usage.ready.clone();
    let pending = loop {
        if let WriteRequest::ImportFence(ack) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("未收到提交确认请求")
        {
            break ack;
        }
    };
    assert!(ready.try_recv().is_err());
    let (end_tx, end_rx) = crossbeam_channel::bounded(1);
    let closer = std::thread::spawn(move || {
        end_tx.send(usage.stop()).unwrap();
    });
    end_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("取消后仍在等待故意压住的写端回执")
        .unwrap();
    closer.join().unwrap();
    assert!(ready.try_recv().is_err());
    assert!(pending.send(()).is_err());
}
#[test]
fn first_import_keeps_query_indexes_and_records_its_resume_checkpoint() {
    let dir = TestDir::new();
    append(&dir.log("a.jsonl"), &request("r1", 1));
    drop(open(dir.db()).unwrap());
    let (sender, labels) = capture();
    let usage = spawn_usage(config(&dir, &default_manifest(), sender)).unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();
    usage.stop().unwrap();
    // 启用行 → 读取断点 → 记录 → 完整摘要；不会删索引或等待重建。
    assert_eq!(
        labels.iter().collect::<Vec<_>>(),
        ["plugin", "checkpoint", "usage", "plugin", "committed"]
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

#[test]
fn committed_import_checkpoint_resumes_without_resetting_completed_files() {
    let dir = TestDir::new();
    let m = default_manifest();
    append(&dir.log("a.jsonl"), &request("first", 100));
    round(&dir, &m);
    let db = open(dir.db()).unwrap();
    let (usage, dedup): (String, String) = db
        .query_row(
            "SELECT usage_digest,dedup_digest FROM plugins WHERE id='fictional'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    db.execute(
        "UPDATE plugins SET usage_digest=NULL, dedup_digest=?1 WHERE id='fictional'",
        [format!("pending:ranked:{usage}:{dedup}")],
    )
    .unwrap();
    let before: i64 = db
        .query_row("SELECT read_at FROM files", [], |r| r.get(0))
        .unwrap();
    drop(db);
    append(&dir.log("b.jsonl"), &request("second", 200));
    round(&dir, &m);
    let db = open_read_only(dir.db()).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT read_at FROM files WHERE path=?1",
            [dir.log("a.jsonl").to_str().unwrap()],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        before
    );
    assert_eq!(number(&dir, "SELECT COUNT(*) FROM usage_events"), 2);
    let completed: String = db
        .query_row(
            "SELECT dedup_digest FROM plugins WHERE id='fictional'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(completed, dedup);
}

fn assert_same_usage_rows(actual_db: &Path, serial_db: &Path) {
    let db = open_read_only(actual_db).unwrap();
    db.execute("ATTACH DATABASE ?1 AS refdb", [serial_db.to_str().unwrap()])
        .unwrap();
    let select = |schema: &str| {
        format!(
            "SELECT u.plugin_id, f.stream_id, u.dedup, u.ts, u.model, u.effort, u.provider,
                    u.service_tier, u.session, u.session_title, p.path, u.subagent, u.granularity,
                    u.input, u.cache_read, u.cache_write_5m, u.cache_write_1h, u.output,
                    u.reasoning, u.reported_cost, u.reported_currency, u.status, u.price_model,
                    u.price_from, u.tier, u.currency, u.cost
             FROM {schema}.usage_events u
             JOIN {schema}.files f ON f.id = u.file_id
             LEFT JOIN {schema}.projects p ON p.id = u.project_id"
        )
    };
    let diff = |left: &str, right: &str| -> i64 {
        db.query_row(
            &format!(
                "SELECT COUNT(*) FROM ({} EXCEPT {})",
                select(left),
                select(right)
            ),
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!((diff("main", "refdb"), diff("refdb", "main")), (0, 0));
}

fn serial_import(dir: &TestDir, builtins: &[(String, String)], rereads: &[(&str, bool)]) {
    let writer = spawn_writer(open(dir.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
    let cfg = UsageConfig {
        db_path: dir.db(),
        builtin: builtins.to_vec(),
        user_plugin_dir: dir.0.join("plugins"),
        env: Environment {
            persisted: None,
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
        sender: writer.sender.clone(),
        passive: None,
    };
    let (plugins, _) = load_usage_plugins(&cfg).unwrap();
    let states = app::usage::read_file_states(&dir.db()).unwrap();
    let mut engine = ingest::UsageEngine::new(
        &plugins,
        &cfg.env,
        &Default::default(),
        states,
        app::platform::file_key,
    )
    .unwrap();
    engine.set_workers(1);
    let mut sink = app::usage::WriterSink::new(writer.sender.clone());
    for &(plugin_id, drop_vanished) in rereads {
        engine
            .reread_plugin(
                plugin_id,
                drop_vanished,
                &mut sink,
                &mut ingest::ScanReport::default(),
            )
            .unwrap();
    }
    engine.scan_all(&mut sink).unwrap();
    drop(sink);
    drop(cfg);
    writer.join().unwrap();
}

fn set_mtime_secs(path: &Path, secs: u64) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

#[test]
fn mixed_existing_append_and_new_plugin_matches_serial_exact() {
    for policy in ["replace", "ignore", "max"] {
        let actual = TestDir::new();
        let serial = TestDir::new();
        let m_a = default_manifest().replace(
            "on_duplicate = \"max\"",
            &format!("on_duplicate = \"{policy}\""),
        );
        let m_b = m_a
            .replace("id = \"fictional\"", "id = \"novel\"")
            .replace("*.jsonl", "*.other");
        for d in [&actual, &serial] {
            append(&d.log("a.jsonl"), &request("base", 5));
            append(&d.log("z.jsonl"), &request("shared", 20));
            set_mtime_secs(&d.log("a.jsonl"), 1_700_000_200);
            set_mtime_secs(&d.log("z.jsonl"), 1_700_000_100);
        }
        round(&actual, &m_a);
        serial_import(&serial, &[("fictional".into(), m_a.clone())], &[]);

        for d in [&actual, &serial] {
            append(&d.log("a.jsonl"), &request("shared", 90));
            append(&d.log("b1.other"), &request("dup", 11));
            append(&d.log("b2.other"), &request("dup", 44));
            append(&d.log("b3.other"), &request("unique", 7));
            set_mtime_secs(&d.log("b1.other"), 1_700_000_300);
            set_mtime_secs(&d.log("b2.other"), 1_700_000_100);
            set_mtime_secs(&d.log("b3.other"), 1_700_000_200);
        }
        let builtins = vec![("fictional".into(), m_a), ("novel".into(), m_b)];
        let writer = spawn_writer(open(actual.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
        let mut cfg = config(&actual, &builtins[0].1, writer.sender.clone());
        cfg.builtin = builtins.clone();
        let usage = spawn_usage(cfg).unwrap();
        assert!(
            usage
                .ready
                .recv_timeout(WAIT)
                .unwrap()
                .scan
                .failures
                .is_empty()
        );
        usage.stop().unwrap();
        writer.join().unwrap();

        serial_import(&serial, &builtins, &[]);
        assert_same_usage_rows(&actual.db(), &serial.db());
    }
}

#[test]
fn existing_db_with_single_plugin_full_rebuild_matches_serial_exact() {
    for policy in ["replace", "ignore", "max"] {
        let actual = TestDir::new();
        let serial = TestDir::new();
        let m_a = default_manifest().replace(
            "on_duplicate = \"max\"",
            &format!("on_duplicate = \"{policy}\""),
        );
        let m_b_v1 = m_a
            .replace("id = \"fictional\"", "id = \"rebuilt\"")
            .replace("*.jsonl", "*.other");
        let m_b_v2 = m_b_v1.replace(
            r#"dedup = [{ path = "/id" }]"#,
            r#"dedup = [{ const = "v2" }, { path = "/id" }]"#,
        );
        for d in [&actual, &serial] {
            append(&d.log("a.jsonl"), &request("base", 5));
            append(&d.log("z.jsonl"), &request("shared", 20));
            append(&d.log("b0.other"), &request("vanished", 99));
            append(&d.log("b1.other"), &request("dup", 11));
            append(&d.log("b2.other"), &request("dup", 44));
        }
        let builtins_v1 = vec![
            ("fictional".into(), m_a.clone()),
            ("rebuilt".into(), m_b_v1),
        ];
        let writer = spawn_writer(open(actual.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
        let mut cfg = config(&actual, &m_a, writer.sender.clone());
        cfg.builtin = builtins_v1.clone();
        let usage = spawn_usage(cfg).unwrap();
        usage.ready.recv_timeout(WAIT).unwrap();
        usage.stop().unwrap();
        writer.join().unwrap();
        serial_import(&serial, &builtins_v1, &[]);

        for d in [&actual, &serial] {
            append(&d.log("a.jsonl"), &request("shared", 90));
            fs::remove_file(d.log("b0.other")).unwrap();
            set_mtime_secs(&d.log("b1.other"), 1_700_000_300);
            set_mtime_secs(&d.log("b2.other"), 1_700_000_100);
        }
        let builtins_v2 = vec![
            ("fictional".into(), m_a.clone()),
            ("rebuilt".into(), m_b_v2),
        ];
        let writer = spawn_writer(open(actual.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
        let mut cfg = config(&actual, &m_a, writer.sender.clone());
        cfg.builtin = builtins_v2.clone();
        let usage = spawn_usage(cfg).unwrap();
        assert!(
            usage
                .ready
                .recv_timeout(WAIT)
                .unwrap()
                .scan
                .failures
                .is_empty()
        );
        usage.stop().unwrap();
        writer.join().unwrap();

        serial_import(&serial, &builtins_v2, &[("rebuilt", true)]);
        assert_same_usage_rows(&actual.db(), &serial.db());
    }
}

#[test]
fn interrupted_import_resume_matches_serial_exact() {
    for policy in ["replace", "ignore", "max"] {
        let actual = TestDir::new();
        let serial = TestDir::new();
        let m = default_manifest().replace(
            "on_duplicate = \"max\"",
            &format!("on_duplicate = \"{policy}\""),
        );
        for d in [&actual, &serial] {
            append(&d.log("a.jsonl"), &request("dup", 15));
            append(&d.log("b.jsonl"), &request("mid", 30));
            set_mtime_secs(&d.log("a.jsonl"), 1_700_000_300);
            set_mtime_secs(&d.log("b.jsonl"), 1_700_000_200);
        }
        // 第一轮只看到 a.jsonl、b.jsonl，模拟中途落盘断点（c.jsonl 尚未导入）。
        round(&actual, &m);
        let db = open(actual.db()).unwrap();
        let (usage_d, dedup_d): (String, String) = db
            .query_row(
                "SELECT usage_digest, dedup_digest FROM plugins WHERE id='fictional'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        db.execute(
            "UPDATE plugins SET usage_digest=NULL, dedup_digest=?1 WHERE id='fictional'",
            [format!("pending:ranked:{usage_d}:{dedup_d}")],
        )
        .unwrap();
        let a_before: i64 = db
            .query_row(
                "SELECT read_at FROM files WHERE path=?1",
                [actual.log("a.jsonl").to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        drop(db);

        for d in [&actual, &serial] {
            append(&d.log("c.jsonl"), &request("dup", 55));
            set_mtime_secs(&d.log("c.jsonl"), 1_700_000_100);
        }
        round(&actual, &m);
        serial_import(&serial, &[("fictional".into(), m)], &[]);

        let a_after: i64 = open_read_only(actual.db())
            .unwrap()
            .query_row(
                "SELECT read_at FROM files WHERE path=?1",
                [actual.log("a.jsonl").to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(a_after, a_before);
        assert_same_usage_rows(&actual.db(), &serial.db());
    }
}

#[test]
fn new_source_interrupted_first_scan_resume_matches_serial_exact() {
    for policy in ["replace", "ignore", "max"] {
        let actual = TestDir::new();
        let serial = TestDir::new();
        let m = default_manifest()
            .replace(
                "on_duplicate = \"max\"",
                &format!("on_duplicate = \"{policy}\""),
            )
            .replace(
                "model = { const = \"fictional-orbit\" }",
                "model = { path = \"/m\" }",
            );

        // 首次启动时无任何日志文件：写入正式摘要，files 表为空。
        round(&actual, &m);
        assert_eq!(number(&actual, "SELECT COUNT(*) FROM files"), 0);
        let dedup_after_empty: String = open_read_only(actual.db())
            .unwrap()
            .query_row(
                "SELECT dedup_digest FROM plugins WHERE id='fictional'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!dedup_after_empty.starts_with("pending:"));

        // 再次启动仍无文件时不得发出 PluginState 写入标记。
        {
            let (tx, rx) = unbounded::<WriteRequest>();
            let consumer = thread::spawn(move || {
                let mut plugin_state_writes = 0usize;
                for req in rx {
                    match req {
                        WriteRequest::ImportFence(done) => {
                            let _ = done.send(());
                        }
                        WriteRequest::PluginState { .. } => {
                            plugin_state_writes += 1;
                        }
                        _ => {}
                    }
                }
                plugin_state_writes
            });
            let usage = spawn_usage(config(&actual, &m, tx)).unwrap();
            usage.ready.recv_timeout(WAIT).unwrap();
            usage.stop().unwrap();
            assert_eq!(consumer.join().unwrap(), 0);
        }

        // 出现日志：z.jsonl 最新（ranked 先读），中间夹一批填充文件，a.jsonl 最旧（规范次序更早）。
        let mut filler = String::new();
        for i in 0..400u64 {
            filler.push_str(&format!(
                "{{\"id\":\"fill-{i}\",\"in\":1,\"m\":\"model-mid\"}}\n"
            ));
        }
        for d in [&actual, &serial] {
            append(
                &d.log("z.jsonl"),
                "{\"id\":\"dup-eq\",\"in\":20,\"m\":\"model-z\"}\n\
                 {\"id\":\"dup-hi\",\"in\":10,\"m\":\"model-z\"}\n",
            );
            set_mtime_secs(&d.log("z.jsonl"), 1_700_000_300);
            for n in 0..40u32 {
                let p = d.log(&format!("m{n:02}.jsonl"));
                fs::write(&p, &filler).unwrap();
                set_mtime_secs(&p, 1_700_000_200);
            }
            append(
                &d.log("a.jsonl"),
                "{\"id\":\"dup-eq\",\"in\":20,\"m\":\"model-a\"}\n\
                 {\"id\":\"dup-hi\",\"in\":50,\"m\":\"model-a\"}\n",
            );
            set_mtime_secs(&d.log("a.jsonl"), 1_700_000_100);
        }

        // 首次有文件扫描：z.jsonl 落盘后立即中断，a.jsonl 尚未读取。
        let writer = spawn_writer(open(actual.db()).unwrap(), pricer(), TimeZone::UTC).unwrap();
        let (proxy_tx, proxy_rx) = unbounded::<WriteRequest>();
        let (seen_z_tx, seen_z_rx) = unbounded::<()>();
        let z_path = actual.log("z.jsonl");
        let writer_tx = writer.sender.clone();
        let relay = thread::spawn(move || {
            let mut notified = false;
            for req in proxy_rx {
                let is_z = matches!(
                    &req,
                    WriteRequest::UsageRanked { file, .. } | WriteRequest::Usage { file, .. }
                        if file.path == z_path
                );
                if writer_tx.send(req).is_err() {
                    break;
                }
                if is_z && !notified {
                    notified = true;
                    let _ = seen_z_tx.send(());
                }
            }
        });
        let usage = spawn_usage(config(&actual, &m, proxy_tx)).unwrap();
        seen_z_rx.recv_timeout(WAIT).unwrap();
        usage.stop().unwrap();
        relay.join().unwrap();
        writer.join().unwrap();

        let z_before: i64 = open_read_only(actual.db())
            .unwrap()
            .query_row(
                "SELECT read_at FROM files WHERE path=?1",
                [actual.log("z.jsonl").to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        let a_present: i64 = open_read_only(actual.db())
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE path=?1",
                [actual.log("a.jsonl").to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(a_present, 0, "a.jsonl 应在中断时尚未导入");

        // 重启续扫，与串行导入逐行比对。
        round(&actual, &m);
        let z_after: i64 = open_read_only(actual.db())
            .unwrap()
            .query_row(
                "SELECT read_at FROM files WHERE path=?1",
                [actual.log("z.jsonl").to_str().unwrap()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(z_after, z_before, "续扫不得清除或重读已完成文件");
        let dedup_final: String = open_read_only(actual.db())
            .unwrap()
            .query_row(
                "SELECT dedup_digest FROM plugins WHERE id='fictional'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dedup_final, dedup_after_empty);

        serial_import(&serial, &[("fictional".into(), m)], &[]);
        assert_same_usage_rows(&actual.db(), &serial.db());
    }
}
