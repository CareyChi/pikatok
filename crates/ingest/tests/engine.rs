use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use ingest::{IngestError, ScanReport, UsageEngine, UsageSink};
use jiff::Timestamp;
use model::{DuplicatePolicy, FileState, QuotaWindow, UsageRecord};
use plugin::{
    BuiltinPlugin, Environment, HostInfo, LoadedPlugin, OperatingSystem, PluginStatus, load_plugins,
};
use rusqlite::Connection;

struct TestDir(PathBuf);
impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-engine-{}-{}-{}",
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
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

const JSONL: &str = r#"
[[stream]]
id = "requests"
globs = ["*.jsonl", "*.jsonl.zst"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "sample" }]
[stream.rule.emit]
timestamp = { path = "/t", time = "unix_s" }
model = { const = "fictional-orbit" }
dedup = [{ path = "/id" }]
input = { path = "/in" }
output = { delta = { path = "/total" } }
"#;

const SQLITE: &str = r#"
[[stream]]
id = "db"
globs = ["*.db"]
format = "sqlite"
query = "SELECT id, total FROM events WHERE id >= :cursor ORDER BY id"
cursor = "id"

[[stream.rule]]
[stream.rule.emit]
timestamp = { const = 1700000000, time = "unix_s" }
model = { const = "fictional-orbit" }
dedup = [{ path = "/id" }]
input = { path = "/total" }
output = { const = 1 }
"#;

const JSON_DOC: &str = r#"
[[stream]]
id = "docs"
globs = ["*.json"]
format = "json"
records = "/items"

[[stream.rule]]
[stream.rule.emit]
timestamp = { const = 1700000000, time = "unix_s" }
model = { const = "fictional-orbit" }
dedup = [{ path = "/id" }]
input = { path = "/in" }
output = { const = 1 }
"#;

fn plugins(streams: &str) -> Vec<LoadedPlugin> {
    plugins_with_root(streams, "env = \"FICTIONAL_LOG_DIR\"")
}

fn plugins_with_root(streams: &str, root: &str) -> Vec<LoadedPlugin> {
    let manifest = format!(
        "[plugin]\napi_version = 1\nid = \"fictional\"\nname = \"Fictional\"\nversion = \"1.0.0\"\n\
         kind = \"agent\"\nhomepage = \"https://example.com\"\n\n[[root]]\n{root}\n{streams}"
    );
    let plugins = load_plugins(
        &[BuiltinPlugin {
            directory: "fictional",
            manifest: &manifest,
        }],
        Path::new("unused-user-plugins"),
        &HostInfo {
            api_version: 1,
            version: "1.0.0".parse().unwrap(),
            other_ids: Vec::new(),
        },
        &[],
    )
    .unwrap();
    assert_eq!(
        plugins[0].status,
        PluginStatus::Enabled,
        "{:?}",
        plugins[0].errors
    );
    plugins
}

fn env(dir: &TestDir) -> Environment {
    Environment {
        home: dir.0.clone(),
        config: None,
        data: None,
        local_data: None,
        cache: None,
        persisted: None,
        variables: BTreeMap::from([("FICTIONAL_LOG_DIR".into(), dir.0.to_str().unwrap().into())]),
        platform: OperatingSystem::Linux,
    }
}

fn file_key(path: &Path) -> io::Result<String> {
    fs::metadata(path)?;
    Ok(path.display().to_string())
}

#[test]
fn idle_scan_skips_identity_and_replacement_resets_offset() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let dir = TestDir::new();
    let path = dir.path("identity.jsonl");
    append(&path, &line(1, 10));
    let mut runtime = UsageEngine::new(
        &plugins(JSONL),
        &env(&dir),
        &Default::default(),
        vec![],
        |_| Ok(CALLS.fetch_add(1, Ordering::Relaxed).to_string()),
    )
    .unwrap();
    let mut sink = Recorder::default();
    assert_eq!(runtime.scan_all(&mut sink).unwrap().files_read, 1);
    assert_eq!(runtime.scan_all(&mut sink).unwrap().files_read, 0);
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    fs::write(&path, line(2, 20) + &line(3, 30)).unwrap();
    let mut replaced = Recorder::default();
    assert_eq!(runtime.scan_all(&mut replaced).unwrap().files_read, 1);
    assert_eq!(CALLS.load(Ordering::Relaxed), 2);
    let batches = replaced.batches();
    assert_eq!(ids(batches[0].0), ["r2", "r3"]);
    assert_eq!(batches[0].1.file_key, "1");
    assert_eq!(batches[0].1.offset, fs::metadata(&path).unwrap().len());
}

fn engine(dir: &TestDir, streams: &str, states: Vec<FileState>) -> UsageEngine {
    UsageEngine::new(
        &plugins(streams),
        &env(dir),
        &Default::default(),
        states,
        file_key,
    )
    .unwrap()
}

#[derive(Debug)]
enum Event {
    Batch(Vec<(UsageRecord, DuplicatePolicy)>, Box<FileState>),
    Names(Vec<model::SessionInfo>),
    Reset(PathBuf),
    Done(String, String, String),
    Quota(Vec<(Vec<QuotaWindow>, Timestamp)>),
}

#[derive(Default)]
struct Recorder(Vec<Event>);

impl Recorder {
    fn batches(&self) -> Vec<(&[(UsageRecord, DuplicatePolicy)], &FileState)> {
        self.0
            .iter()
            .filter_map(|event| match event {
                Event::Batch(records, state) => Some((records.as_slice(), &**state)),
                _ => None,
            })
            .collect()
    }

    fn states(&self) -> Vec<FileState> {
        self.batches().iter().map(|(_, s)| (*s).clone()).collect()
    }

    /// 每次 `passive_quota` 调用收到的条目。
    fn quota_calls(&self) -> Vec<&[(Vec<QuotaWindow>, Timestamp)]> {
        self.0
            .iter()
            .filter_map(|event| match event {
                Event::Quota(reports) => Some(reports.as_slice()),
                _ => None,
            })
            .collect()
    }
}

impl UsageSink for Recorder {
    fn batch_with_session_info(
        &mut self,
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        session_info: Vec<model::SessionInfo>,
        file: FileState,
        _: bool,
    ) {
        self.0.push(Event::Names(session_info));
        self.batch(records, file);
    }
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        self.0.push(Event::Batch(records, Box::new(file)));
    }
    fn reset_file(&mut self, _plugin_id: &str, _stream_id: &str, path: &Path) {
        self.0.push(Event::Reset(path.to_path_buf()));
    }
    fn reread_done(&mut self, plugin_id: &str, usage_digest: &str, dedup_digest: &str) {
        self.0.push(Event::Done(
            plugin_id.to_owned(),
            usage_digest.to_owned(),
            dedup_digest.to_owned(),
        ));
    }
    fn passive_quota(&mut self, _: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>) {
        self.0.push(Event::Quota(reports));
    }
}

/// 第 `row` 行，累计值为 `total`。
fn line(row: u64, total: u64) -> String {
    format!(
        "{{\"kind\":\"sample\",\"id\":\"r{row}\",\"t\":1700000000,\"in\":5,\"total\":{total}}}\n"
    )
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

fn ids(records: &[(UsageRecord, DuplicatePolicy)]) -> Vec<String> {
    records
        .iter()
        .map(|(record, _)| record.dedup_parts[0].as_str().unwrap().to_owned())
        .collect()
}

fn outputs(records: &[(UsageRecord, DuplicatePolicy)]) -> Vec<u64> {
    records.iter().map(|(r, _)| r.tokens.output).collect()
}

#[test]
fn resumes_from_stored_offset_and_restores_context_after_restart() {
    let dir = TestDir::new();
    let log = dir.path("a.jsonl");
    append(&log, &(line(0, 10) + &line(1, 25)));
    let mut first = Recorder::default();
    let mut engine_one = engine(&dir, JSONL, vec![]);
    let report = engine_one.scan_all(&mut first).unwrap();
    assert_eq!((report.files_read, report.failures.len()), (1, 0));
    assert_eq!(outputs(first.batches()[0].0), [10, 15]);

    // 大小与修改时间未变：再次扫描不产生批。
    engine_one.scan_all(&mut first).unwrap();
    assert_eq!(first.batches().len(), 1);

    // 重启后只读追加的行，累计值的基准取自保存的上下文。
    append(&log, &(line(2, 40) + &line(3, 70)));
    let mut second = Recorder::default();
    let mut engine_two = engine(&dir, JSONL, first.states());
    engine_two.scan_all(&mut second).unwrap();
    let batches = second.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(ids(batches[0].0), ["r2", "r3"]);
    assert_eq!(outputs(batches[0].0), [15, 30]);
    assert_eq!(batches[0].1.offset, fs::metadata(&log).unwrap().len());
}

#[test]
fn undeclared_compression_is_decided_by_extension() {
    let dir = TestDir::new();
    append(&dir.path("a.jsonl"), &(line(0, 10) + &line(1, 25)));
    let packed = line(2, 40) + &line(3, 70);
    fs::write(
        dir.path("b.jsonl.zst"),
        zstd::stream::encode_all(packed.as_bytes(), 0).unwrap(),
    )
    .unwrap();

    let mut sink = Recorder::default();
    let report = engine(&dir, JSONL, vec![]).scan_all(&mut sink).unwrap();
    assert_eq!((report.files_read, report.failures.len()), (2, 0));
    let mut read: Vec<String> = sink
        .batches()
        .iter()
        .flat_map(|(records, _)| ids(records))
        .collect();
    read.sort();
    assert_eq!(read, ["r0", "r1", "r2", "r3"]);
}

#[test]
fn session_metadata_travels_with_its_checkpoint_for_all_four_source_forms() {
    let dir = TestDir::new();
    let mixed = r#"
[stream.rule.session_info]
session={const="fictional-same"}
title={const="fictional title"}
"#;
    let prompt_rule = r#"
[[stream.rule]]
when=[{path="/kind",eq="name"}]
[stream.rule.session_info]
session={const="fictional-same"}
prompt={path="/text"}
"#;
    let streams = format!("{JSONL}{mixed}{prompt_rule}{SQLITE}{mixed}{JSON_DOC}{mixed}");
    append(&dir.path("plain.jsonl"), &line(1, 4));
    fs::write(
        dir.path("packed.jsonl.zst"),
        zstd::stream::encode_all(line(2, 3).as_bytes(), 1).unwrap(),
    )
    .unwrap();
    fs::write(dir.path("doc.json"), r#"{"items":[{"id":"doc","in":1}]}"#).unwrap();
    let conn = Connection::open(dir.path("fictional.db")).unwrap();
    conn.execute_batch("CREATE TABLE events(id INTEGER PRIMARY KEY,total INTEGER); INSERT INTO events VALUES(1,20)").unwrap();
    drop(conn);
    let mut all = Recorder::default();
    let (mut e, mut info, mut count) = (engine(&dir, &streams, vec![]), 0, 0);
    let report = e.scan_all(&mut all).unwrap();
    assert_eq!((report.files_read, report.failures.len()), (4, 0));
    for event in &all.0 {
        match event {
            Event::Names(rows) => {
                for row in rows {
                    assert_eq!(row.session, "fictional-same");
                    assert_eq!(row.title.as_deref(), Some("fictional title"));
                }
                info += rows.len();
            }
            Event::Batch(rows, _) => count += rows.len(),
            _ => {}
        }
    }
    assert_eq!((count, info), (4, 4));
    let log = dir.path("plain.jsonl");
    append(
        &log,
        "{\"kind\":\"name\",\"text\":\"  fictional  private body\"}\n",
    );
    let mut next = Recorder::default();
    engine(&dir, &streams, all.states())
        .on_fs_events(&[log], &mut next)
        .unwrap();
    assert!(
        next.batches()
            .iter()
            .all(|(rows, state)| rows.is_empty() && state.bad_records == 0)
    );
    let names: Vec<_> = next
        .0
        .iter()
        .filter_map(|e| {
            if let Event::Names(v) = e {
                Some(v)
            } else {
                None
            }
        })
        .flatten()
        .collect();
    assert_eq!(names.len(), 1);
    assert_eq!(names[0].prompt.as_deref(), Some("fictional private body"));
    assert!(
        !serde_json::to_string(&next.batches()[0].1.context)
            .unwrap()
            .contains("private")
    );
}

#[test]
fn truncated_file_is_read_again_from_the_start_with_a_fresh_context() {
    let dir = TestDir::new();
    let log = dir.path("a.jsonl");
    append(&log, &(line(0, 100) + &line(1, 200)));
    let mut sink = Recorder::default();
    let mut engine = engine(&dir, JSONL, vec![]);
    engine.scan_all(&mut sink).unwrap();

    fs::write(&log, line(7, 30)).unwrap();
    let mut after = Recorder::default();
    engine
        .on_fs_events(std::slice::from_ref(&log), &mut after)
        .unwrap();
    let batches = after.batches();
    assert_eq!(ids(batches[0].0), ["r7"]);
    // 基准清空：输出等于新文件的累计值，不与旧文件的 200 相减。
    assert_eq!(outputs(batches[0].0), [30]);
}

#[test]
fn rejected_metadata_document_reports_source_problem_not_unrecognized_usage() {
    let dir = TestDir::new();
    fs::write(dir.path("bad.json"), "{!").unwrap();
    let streams = r#"
[[stream]]
id="labels"
globs=["*.json"]
format="json"
records=""
[[stream.rule]]
[stream.rule.session_info]
session={path="/id"}
title={path="/name"}
"#;
    let mut sink = Recorder::default();
    engine(&dir, streams, vec![]).scan_all(&mut sink).unwrap();
    assert_eq!(sink.states().len(), 1);
    assert_eq!(sink.states()[0].bad_records, 0);
    assert!(sink.states()[0].last_error.is_some());
}

#[test]
fn resuming_an_old_prompt_variable_does_not_copy_original_into_a_new_checkpoint() {
    let dir = TestDir::new();
    let log = dir.path("legacy.jsonl");
    let streams = r#"
[[stream]]
id="info"
globs=["*.jsonl"]
format="jsonl"
[[stream.rule]]
when=[{path="/kind",eq="header"}]
set={label={path="/message"}}
[[stream.rule]]
when=[{path="/kind",eq="usage"}]
[stream.rule.session_info]
session={const="fictional-legacy"}
prompt={ctx="label"}
"#;
    append(&log, "{\"kind\":\"header\",\"message\":\"temporary\"}\n");
    let mut first = Recorder::default();
    engine(&dir, streams, vec![]).scan_all(&mut first).unwrap();
    let mut states = first.states();
    let prefix = "0123456789".repeat(6);
    let preview = format!("{prefix}…");
    states[0].context.get_mut("vars").unwrap()["label"] =
        serde_json::json!(format!("{prefix} {}", "private-tail".repeat(200)));
    append(&log, "{\"kind\":\"usage\"}\n");
    let mut next = Recorder::default();
    engine(&dir, streams, states).scan_all(&mut next).unwrap();
    assert!(
        next.0
            .iter()
            .any(|e| matches!(e,Event::Names(v) if v[0].prompt.as_deref()==Some(preview.as_str())))
    );
    assert!(next.states().iter().all(|s| {
        !serde_json::to_string(&s.context)
            .unwrap()
            .contains("private-tail")
    }));
}

#[test]
fn historical_prompt_collection_keeps_only_first_previews_and_does_not_advance_ingestion() {
    let dir = TestDir::new();
    let path = dir.path("titles.jsonl");
    let prompts = r#"
[[stream.rule]]
when=[{path="/kind",eq="name"}]
[stream.rule.session_info]
session={path="/session"}
prompt={path="/text"}
"#;
    let streams = format!("{JSONL}{prompts}");
    let prefix = "甲乙丙丁戊己庚辛壬🪁".repeat(6);
    for (session, value) in [
        ("a", " ".to_owned()),
        ("a", format!("{prefix}private-tail")),
        ("a", "later text".to_owned()),
        ("b", "  first   text  ".to_owned()),
    ] {
        let row = serde_json::json!({"kind":"name","session":session,"text":value});
        append(&path, &format!("{row}\n"));
    }
    append(&path, &line(1, 2));

    let mut engine = engine(&dir, &streams, vec![]);
    let files = engine.discover_files().unwrap();
    let (key, values) = engine
        .collect_historical_prompts(&files[0])
        .unwrap()
        .unwrap();
    assert_eq!(key, file_key(&path).unwrap());
    assert_eq!(values.len(), 2);
    assert_eq!(values["a"], format!("{prefix}…"));
    assert_eq!(values["b"], "first text");
    assert_eq!(
        engine.collect_historical_prompts(&files[0]).unwrap(),
        Some((key, values))
    );

    let mut normal = Recorder::default();
    assert_eq!(engine.scan_all(&mut normal).unwrap().files_read, 1);
    assert_eq!(
        normal
            .batches()
            .iter()
            .map(|(rows, _)| rows.len())
            .sum::<usize>(),
        1
    );
}

#[test]
fn historical_prompt_collection_keeps_titles_around_bad_records_and_ignores_partial_tail() {
    let dir = TestDir::new();
    let path = dir.path("titles.jsonl");
    let streams = r#"
[[stream]]
id="titles"
globs=["*.jsonl"]
format="jsonl"
[[stream.rule]]
[stream.rule.session_info]
session={path="/session"}
prompt={path="/text"}
"#;
    append(
        &path,
        concat!(
            "{\"session\":\"before\",\"text\":\"first prompt recovered\"}\n",
            "{invalid}\n",
            "{\"session\":\"after\",\"text\":\"second title recovered\"}\n",
            "{\"session\":\"unfinished\",\"text\":\"not committed"
        ),
    );
    let db_path = dir.path("usage.db");
    let db = store::open(&db_path).unwrap();
    // 仅在临时测试库撤销 12–18 的结构，使其确实符合版本 11。
    db.execute_batch(
        "DROP TRIGGER session_hours_insert;
         DROP TRIGGER session_hours_delete;
         DROP TRIGGER session_hours_update;
         ALTER TABLE session_hours DROP COLUMN timed_first_token_ms;
         ALTER TABLE session_hours DROP COLUMN first_token_requests;
         ALTER TABLE daily_rollup DROP COLUMN timed_first_token_ms;
         ALTER TABLE daily_rollup DROP COLUMN first_token_requests;
         DROP TABLE reprice_ingest;
         DROP TABLE reprice_work;
         DROP TABLE reprice_run;
         DROP INDEX usage_events_provider_model_price;
         CREATE INDEX usage_events_provider_model_price ON usage_events(provider, model, price_model);
         DROP TABLE quota_group_visibility;
         ALTER TABLE quota_snapshots DROP COLUMN window_group;
         DROP TABLE prompt_backfill_v12;
         DROP TRIGGER model_hours_insert;
         DROP TRIGGER model_hours_delete;
         DROP TRIGGER model_hours_update;
         DROP TABLE model_hours;
         DROP TABLE request_timing_sources;
         ALTER TABLE usage_events DROP COLUMN timing_filled_mask;
         PRAGMA user_version=11;",
    )
    .unwrap();
    db.execute_batch(
        include_str!("../../store/src/migration_10.sql")
            .split_once("CREATE TRIGGER session_hours_insert")
            .map(|(_, triggers)| format!("CREATE TRIGGER session_hours_insert{triggers}"))
            .unwrap()
            .as_str(),
    )
    .unwrap();
    db.execute(
        "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
         VALUES(1,'fictional','titles',?1,?2,0,0,0,0,0,0)",
        (path.to_str().unwrap(),file_key(&path).unwrap()),
    ).unwrap();
    db.execute_batch(
        "INSERT INTO session_info_sources(file_id,plugin_id,session,prompt) VALUES
         (1,'fictional','before','first prompt…'),(1,'fictional','after','second title…'),
         (1,'fictional','unfinished','last message…');
         INSERT INTO session_info(plugin_id,session,prompt)
         SELECT plugin_id,session,prompt FROM session_info_sources;",
    )
    .unwrap();
    drop(db);

    let mut reader = engine(&dir, streams, vec![]);
    let files = reader.discover_files().unwrap();
    let mut reads = 0;
    for startup in 0..2 {
        let db = store::open(&db_path).unwrap();
        let jobs = store::pending_prompt_files(&db).unwrap();
        assert_eq!(jobs.len(), usize::from(startup == 0));
        let no_price: model::Pricer = Arc::new(|_| unreachable!("独立回填不计费"));
        let writer = store::spawn_writer(db, no_price, jiff::tz::TimeZone::UTC).unwrap();
        for job in jobs {
            let file = files.iter().find(|file| file.path == job.path).unwrap();
            let key = file_key(&file.path).unwrap();
            if job.needs_attempt(&key, file.size, &file.mtime.to_string()) {
                reads += 1;
                let (file_key, prompts) = reader.collect_historical_prompts(file).unwrap().unwrap();
                assert_eq!(prompts.len(), 2);
                writer
                    .sender
                    .send(model::WriteRequest::BackfillPrompts {
                        file_id: job.id,
                        file_key,
                        plugin_id: job.plugin_id,
                        prompts,
                    })
                    .unwrap();
            }
        }
        writer.join().unwrap();
    }
    assert_eq!(reads, 1, "第二次启动不得重新读过有坏行的来源");
    let db = store::open_read_only(&db_path).unwrap();
    for (name, expected) in [
        ("before", "first prompt recovered"),
        ("after", "second title recovered"),
        ("unfinished", "last message…"),
    ] {
        let got: String = db
            .query_row(
                "SELECT prompt FROM session_info WHERE session=?1",
                [name],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(got, expected);
    }
    drop(db);

    fs::remove_file(&path).unwrap();
    assert!(
        reader
            .collect_historical_prompts(&files[0])
            .unwrap()
            .is_none()
    );
}

#[test]
fn historical_prompt_collection_distinguishes_empty_sources_from_entire_content_failure() {
    let dir = TestDir::new();
    let empty = dir.path("empty.jsonl.zst");
    let corrupt_json = dir.path("broken.json");
    let corrupt_zstd = dir.path("broken.jsonl.zst");
    fs::write(&empty, zstd::stream::encode_all(b"" as &[u8], 1).unwrap()).unwrap();
    fs::write(&corrupt_json, b"{invalid}").unwrap();
    fs::write(&corrupt_zstd, b"not compressed data").unwrap();

    let mut engine = engine(&dir, &format!("{JSONL}{JSON_DOC}"), vec![]);
    let files = engine.discover_files().unwrap();
    assert_eq!(files.len(), 3);
    for file in files {
        let result = engine.collect_historical_prompts(&file).unwrap();
        if file.path == empty {
            assert!(result.unwrap().1.is_empty());
        } else {
            assert!(result.is_none(), "{:?}", file.path);
        }
    }
}

#[test]
fn historical_prompt_collection_does_not_accept_a_locked_sqlite_source() {
    let dir = TestDir::new();
    let path = dir.path("titles.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE events(id INTEGER PRIMARY KEY, prompt TEXT NOT NULL);
         INSERT INTO events VALUES (1, 'first'), (2, 'second'); BEGIN EXCLUSIVE;",
    )
    .unwrap();
    let streams = r#"
[[stream]]
id="titles"
globs=["*.db"]
format="sqlite"
query="SELECT id,prompt FROM events WHERE id >= :cursor ORDER BY id"
cursor="id"
[[stream.rule]]
[stream.rule.session_info]
session={const="fictional"}
prompt={path="/prompt"}
"#;
    let mut engine = engine(&dir, streams, vec![]);
    let files = engine.discover_files().unwrap();
    assert!(
        engine
            .collect_historical_prompts(&files[0])
            .unwrap()
            .is_none()
    );
    conn.execute_batch("ROLLBACK;").unwrap();
    let (_, prompts) = engine
        .collect_historical_prompts(&files[0])
        .unwrap()
        .unwrap();
    assert_eq!(prompts["fictional"], "first");
}

#[test]
fn batches_follow_the_limit_and_unfinished_states_force_a_resume() {
    let dir = TestDir::new();
    let log = dir.path("a.jsonl");
    let text: String = (0..2500).map(|row| line(row, row + 1)).collect();
    append(&log, &text);

    let mut sink = Recorder::default();
    engine(&dir, JSONL, vec![]).scan_all(&mut sink).unwrap();
    let batches = sink.batches();
    assert_eq!(
        batches.iter().map(|(r, _)| r.len()).collect::<Vec<_>>(),
        [1000, 1000, 500]
    );
    let first_end: usize = (0..1000).map(|row| line(row, row + 1).len()).sum();
    assert_eq!(batches[0].1.offset, first_end as u64);
    assert_eq!(batches[0].1.mtime, Timestamp::UNIX_EPOCH);
    assert_ne!(batches[2].1.mtime, Timestamp::UNIX_EPOCH);
    assert_eq!(batches[2].1.offset, text.len() as u64);

    // 只保存了第一个检查点就中断：下次扫描必须续读剩余部分。
    let mut resumed = Recorder::default();
    let mut engine_two = engine(&dir, JSONL, vec![sink.states().remove(0)]);
    engine_two.scan_all(&mut resumed).unwrap();
    let rest: usize = resumed.batches().iter().map(|(r, _)| r.len()).sum();
    assert_eq!(rest, 1500);
    assert_eq!(ids(resumed.batches()[0].0)[0], "r1000");

    let mut bulk = Recorder::default();
    let mut engine_three = engine(&dir, JSONL, vec![]);
    engine_three.set_bulk_import(true);
    engine_three.scan_all(&mut bulk).unwrap();
    assert_eq!(bulk.batches().len(), 1);
    assert_eq!(bulk.batches()[0].0.len(), 2500);
}

#[test]
fn first_import_is_pending_only_for_plugins_without_any_state() {
    let dir = TestDir::new();
    assert!(!engine(&dir, JSONL, vec![]).first_import_pending().unwrap());
    append(&dir.path("a.jsonl"), &line(0, 1));
    let mut sink = Recorder::default();
    let mut fresh = engine(&dir, JSONL, vec![]);
    assert!(fresh.first_import_pending().unwrap());
    fresh.scan_all(&mut sink).unwrap();
    assert!(
        !engine(&dir, JSONL, sink.states())
            .first_import_pending()
            .unwrap()
    );
}

/// 读取 `log` 后得到的真实状态，再附加两个只存在于库中的状态：已消失的文件，以及清单已不再声明的数据流的文件。
fn stored_states(dir: &TestDir) -> Vec<FileState> {
    let mut sink = Recorder::default();
    engine(dir, JSONL, vec![]).scan_all(&mut sink).unwrap();
    let mut states = sink.states();
    let template = states[0].clone();
    states.push(FileState {
        path: dir.path("gone.jsonl"),
        file_key: dir.path("gone.jsonl").display().to_string(),
        ..template.clone()
    });
    states.push(FileState {
        stream_id: "retired".into(),
        path: dir.path("b.log"),
        file_key: dir.path("b.log").display().to_string(),
        ..template
    });
    states
}

#[test]
fn reread_clears_everything_first_then_reads_from_the_start() {
    let dir = TestDir::new();
    let log = dir.path("a.jsonl");
    append(&log, &(line(0, 10) + &line(1, 25) + &line(2, 40)));
    fs::write(dir.path("b.log"), "x").unwrap();
    let states = stored_states(&dir);
    // 存下的状态与文件完全一致，普通扫描不会读取任何内容。
    assert_eq!(
        engine(&dir, JSONL, states.clone())
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read,
        0
    );
    let digests = plugins(JSONL)[0].digests.clone().unwrap();

    let mut sink = Recorder::default();
    let mut reread = ScanReport::default();
    engine(&dir, JSONL, states.clone())
        .reread_plugin("fictional", false, &mut sink, &mut reread)
        .unwrap();
    // b.log 不匹配任何数据流，只有 a.jsonl 被读取。
    assert_eq!(reread.files_read, 1);
    let kinds: Vec<_> = sink
        .0
        .iter()
        .map(|event| match event {
            Event::Reset(path) => {
                format!("reset {}", path.file_name().unwrap().to_str().unwrap())
            }
            Event::Batch(records, _) => format!("batch {}", records.len()),
            Event::Names(rows) => format!("names {}", rows.len()),
            Event::Done(..) => "done".into(),
            Event::Quota(reports) => format!("quota {}", reports.len()),
        })
        .collect();
    // 仍存在的文件（含已不属于任何数据流的）清除，已消失的保留；全部清除后才读取。
    assert_eq!(kinds, ["reset a.jsonl", "reset b.log", "batch 3", "done"]);
    let batch = sink.batches()[0];
    assert_eq!(outputs(batch.0), [10, 15, 15]);
    assert_eq!(batch.1.offset, fs::metadata(&log).unwrap().len());
    assert!(matches!(
        sink.0.last().unwrap(),
        Event::Done(id, usage, dedup)
            if id == "fictional" && *usage == digests.usage && *dedup == digests.dedup
    ));

    let mut dropped = Recorder::default();
    engine(&dir, JSONL, states)
        .reread_plugin("fictional", true, &mut dropped, &mut ScanReport::default())
        .unwrap();
    let resets = dropped
        .0
        .iter()
        .filter(|event| matches!(event, Event::Reset(..)))
        .count();
    assert_eq!(resets, 3);

    let missing = engine(&dir, JSONL, vec![]).reread_plugin(
        "absent",
        false,
        &mut Recorder::default(),
        &mut ScanReport::default(),
    );
    assert!(missing.is_err());
}

#[test]
fn reread_after_root_change_keeps_usage_from_files_left_at_the_old_location() {
    let old = TestDir::new();
    let new = TestDir::new();
    let old_file = old.path("old.jsonl");
    append(&old_file, &line(1, 10));
    let mut first = Recorder::default();
    engine(&old, JSONL, vec![]).scan_all(&mut first).unwrap();
    assert_eq!(ids(first.batches()[0].0), ["r1"]);

    append(&new.path("new.jsonl"), &line(2, 20));
    let mut second = Recorder::default();
    engine(&new, JSONL, first.states())
        .reread_plugin("fictional", false, &mut second, &mut ScanReport::default())
        .unwrap();
    assert!(old_file.is_file());
    assert!(
        !second
            .0
            .iter()
            .any(|e| matches!(e, Event::Reset(p) if p == &old_file))
    );
    assert_eq!(ids(second.batches()[0].0), ["r2"]);
}

#[test]
fn reread_through_a_new_spelling_resets_the_original_key_only_inside_the_current_root() {
    let dir = TestDir::new();
    let active = dir.path("Active");
    let retired = dir.path("retired");
    fs::create_dir(&active).unwrap();
    fs::create_dir(&retired).unwrap();
    append(&active.join("entry.jsonl"), &line(1, 10));
    append(&retired.join("old.jsonl"), &line(2, 20));
    #[cfg(windows)]
    let alias = fs::canonicalize(&active).unwrap();
    #[cfg(unix)]
    let alias = {
        let alias = dir.path("alias");
        std::os::unix::fs::symlink(&active, &alias).unwrap();
        alias
    };
    assert_ne!(active, alias);
    let old_key = alias.join("entry.jsonl");
    let mut old_env = env(&dir);
    old_env.variables.insert(
        "FICTIONAL_LOG_DIR".into(),
        alias.to_str().unwrap().to_owned(),
    );
    let mut initial = Recorder::default();
    UsageEngine::new(
        &plugins_with_root(
            JSONL,
            "env = 'FICTIONAL_LOG_DIR'\n[[root]]\npath = '{home}/retired'",
        ),
        &old_env,
        &Default::default(),
        vec![],
        file_key,
    )
    .unwrap()
    .scan_all(&mut initial)
    .unwrap();
    assert_eq!(initial.states().len(), 2);
    assert!(initial.states().iter().any(|s| s.path == old_key));

    for (root, streams) in [
        ("path = '{home}/Active'", JSONL.to_owned()),
        (
            "path = '{home}/Active/entry.jsonl'\nfile = true",
            JSONL.replace("[\"*.jsonl\", \"*.jsonl.zst\"]", "[\".\"]"),
        ),
    ] {
        let mut sink = Recorder::default();
        let mut report = ScanReport::default();
        UsageEngine::new(
            &plugins_with_root(&streams, root),
            &env(&dir),
            &Default::default(),
            initial.states(),
            file_key,
        )
        .unwrap()
        .reread_plugin("fictional", false, &mut sink, &mut report)
        .unwrap();
        let reset: Vec<_> = sink
            .0
            .iter()
            .filter_map(|event| match event {
                Event::Reset(path) => Some(path),
                _ => None,
            })
            .collect();
        assert_eq!(reset, [&old_key]);
        assert_eq!(report.files_read, 1);
        assert_eq!(ids(sink.batches()[0].0), ["r1"]);
    }
}

#[test]
fn reread_snapshot_retains_history_of_root_selected_after_discovery() {
    let dir = TestDir::new();
    for name in ["first", "second"] {
        fs::create_dir(dir.path(name)).unwrap();
    }
    let first = dir.path("first/entry.jsonl");
    let second = dir.path("second/entry.jsonl");
    append(&first, &line(1, 10));
    append(&second, &line(2, 20));
    let config = dir.path("location.json");
    fs::write(&config, r#"{"dir":"first"}"#).unwrap();
    let plugins = plugins_with_root(
        JSONL,
        "json_file = '{home}/location.json'\npointer = '/dir'",
    );
    let mut engine =
        UsageEngine::new(&plugins, &env(&dir), &Default::default(), vec![], file_key).unwrap();
    let mut initial = Recorder::default();
    engine.scan_all(&mut initial).unwrap();
    fs::write(&config, r#"{"dir":"second"}"#).unwrap();
    engine.discovery().refresh().unwrap();
    engine.scan_all(&mut initial).unwrap();
    assert_eq!(initial.states().len(), 2);

    // 模拟监听器在发现文件之后、清理记录之前切换根目录。
    fs::write(&config, r#"{"dir":"first"}"#).unwrap();
    engine.discovery().refresh().unwrap();
    let (files, roots) = engine.discover_reread_snapshot().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, first);
    fs::write(&config, r#"{"dir":"second"}"#).unwrap();
    engine.discovery().refresh().unwrap();
    assert_eq!(engine.discover_files().unwrap()[0].path, second);

    let mut reread = Recorder::default();
    engine
        .prepare_reread_with_roots("fictional", false, &roots["fictional"], &mut reread)
        .unwrap();
    let reset: Vec<_> = reread
        .0
        .iter()
        .filter_map(|event| match event {
            Event::Reset(path) => Some(path.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reset, [first]);
    assert_eq!(
        engine
            .scan_snapshot(&files, &mut reread)
            .unwrap()
            .files_read,
        1
    );
    assert_eq!(ids(reread.batches()[0].0), ["r1"]);
}

/// 与 `file_key` 相同，但 `denied.jsonl` 取不到文件标识，模拟读取失败。
fn denied_key(path: &Path) -> io::Result<String> {
    if path.ends_with("denied.jsonl") {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "拒绝访问"));
    }
    file_key(path)
}

#[test]
fn reread_keeps_the_count_of_files_read_before_a_failure() {
    let dir = TestDir::new();
    append(&dir.path("a.jsonl"), &line(0, 10));
    append(&dir.path("denied.jsonl"), &line(1, 20));
    let mut engine = UsageEngine::new(
        &plugins(JSONL),
        &env(&dir),
        &Default::default(),
        vec![],
        denied_key,
    )
    .unwrap();
    let mut reread = ScanReport::default();
    let result = engine.reread_plugin("fictional", false, &mut Recorder::default(), &mut reread);
    assert!(result.is_err());
    assert_eq!(reread.files_read, 1);
}

#[test]
fn events_read_each_matching_file_once_and_ignore_other_paths() {
    let dir = TestDir::new();
    let log = dir.path("a.jsonl");
    append(&log, &line(0, 5));
    let mut sink = Recorder::default();
    let mut engine = engine(&dir, JSONL, vec![]);
    engine
        .on_fs_events(
            &[
                log.clone(),
                log.clone(),
                dir.path("other.txt"),
                dir.path("deleted.jsonl"),
            ],
            &mut sink,
        )
        .unwrap();
    assert_eq!(sink.batches().len(), 1);
    assert_eq!(ids(sink.batches()[0].0), ["r0"]);
}

#[test]
fn sqlite_cursor_advances_and_failing_query_is_marked_inapplicable() {
    let dir = TestDir::new();
    let db = dir.path("events.db");
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE events (id INTEGER PRIMARY KEY, total INTEGER);
             INSERT INTO events VALUES (1, 10), (2, 20);",
        )
        .unwrap();
    }
    let mut sink = Recorder::default();
    let mut usage = engine(&dir, SQLITE, vec![]);
    usage.scan_all(&mut sink).unwrap();
    assert_eq!(sink.batches()[0].1.cursor, Some(2.into()));

    Connection::open(&db)
        .unwrap()
        .execute("INSERT INTO events VALUES (3, 30)", [])
        .unwrap();
    let mut after = Recorder::default();
    usage
        .on_fs_events(std::slice::from_ref(&db), &mut after)
        .unwrap();
    // 游标按 >= 绑定，边界行再次出现，由写入端按去重键丢弃。
    assert_eq!(after.batches()[0].0.len(), 2);
    assert_eq!(after.batches()[0].1.cursor, Some(3.into()));

    // 游标停在最后一行：该边界行仍会读到。
    let mut idle = Recorder::default();
    usage
        .on_fs_events(std::slice::from_ref(&db), &mut idle)
        .unwrap();
    assert_eq!(idle.batches()[0].0.len(), 1);

    let broken = TestDir::new();
    Connection::open(broken.path("events.db"))
        .unwrap()
        .execute_batch("CREATE TABLE other (id INTEGER)")
        .unwrap();
    let mut failed = Recorder::default();
    engine(&broken, SQLITE, vec![])
        .scan_all(&mut failed)
        .unwrap();
    let state = failed.batches()[0].1;
    assert!(state.inapplicable && state.last_error.is_some());
    assert!(failed.batches()[0].0.is_empty());
}

#[derive(Default)]
struct TimingRecorder {
    normal: Recorder,
    timing: Vec<(Vec<model::RequestTiming>, FileState)>,
}
impl UsageSink for TimingRecorder {
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, state: FileState) {
        self.normal.batch(records, state);
    }
    fn timing_batch(&mut self, records: Vec<model::RequestTiming>, state: FileState) {
        self.timing.push((records, state));
    }
    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path) {
        self.normal.reset_file(plugin_id, stream_id, path);
    }
    fn reread_done(&mut self, plugin_id: &str, usage: &str, dedup: &str) {
        self.normal.reread_done(plugin_id, usage, dedup);
    }
    fn passive_quota(&mut self, plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>) {
        self.normal.passive_quota(plugin_id, reports);
    }
}

#[test]
fn request_timing_snapshot_is_independent_and_replaces_earlier_steps() {
    let dir = TestDir::new();
    fs::create_dir(dir.path("usage")).unwrap();
    fs::create_dir(dir.path("timing")).unwrap();
    let db = dir.path("timing/fictional-session.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE events(id INTEGER PRIMARY KEY, duration INTEGER);
         INSERT INTO events VALUES (2, 1200);",
    )
    .unwrap();
    let roots = r#"path="{home}/usage"
[[root]]
id="timing"
path="{home}/timing""#;
    let streams = format!(
        r#"{SQLITE}
[[stream]]
id = "timing"
kind = "request_timing"
roots = ["timing"]
globs = ["*.db"]
format = "sqlite"
query = "SELECT 0 AS watermark, id, duration FROM events WHERE :cursor=0 AND :file_stem='fictional-session' ORDER BY id"
cursor = "watermark"
[[stream.rule]]
[stream.rule.request_timing]
dedup = [{{file="stem"}}, {{path="/id"}}]
duration_ms = {{path="/duration"}}
"#
    );
    let mut usage = UsageEngine::new(
        &plugins_with_root(&streams, roots),
        &env(&dir),
        &Default::default(),
        vec![],
        file_key,
    )
    .unwrap();
    let mut first = TimingRecorder::default();
    assert_eq!(usage.scan_all(&mut first).unwrap().files_read, 1);
    assert!(first.normal.0.is_empty());
    assert_eq!(first.timing.len(), 1);
    let (records, state) = &first.timing[0];
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].duration_ms, 1200);
    assert_eq!(
        records[0].dedup,
        model::dedup_key(
            "fictional",
            &[
                Some(serde_json::json!("fictional-session")),
                Some(serde_json::json!(2)),
            ]
        )
        .unwrap()
    );
    assert!(state.context.contains_key("request_timing_digest"));

    conn.execute_batch(
        "UPDATE events SET duration=1800 WHERE id=2; INSERT INTO events VALUES(1,600)",
    )
    .unwrap();
    let mut changed = TimingRecorder::default();
    usage
        .on_fs_events(std::slice::from_ref(&db), &mut changed)
        .unwrap();
    assert_eq!(changed.timing.len(), 1);
    assert_eq!(
        changed.timing[0]
            .0
            .iter()
            .map(|t| t.duration_ms)
            .collect::<Vec<_>>(),
        [600, 1800]
    );
    assert!(changed.normal.0.is_empty());

    // 查询不适用不能误送空快照；恢复后合法空结果才能撤去旧时长。
    conn.execute_batch("ALTER TABLE events RENAME TO other")
        .unwrap();
    let mut invalid = TimingRecorder::default();
    usage
        .on_fs_events(std::slice::from_ref(&db), &mut invalid)
        .unwrap();
    assert!(invalid.timing.is_empty());
    conn.execute_batch("ALTER TABLE other RENAME TO events; DELETE FROM events")
        .unwrap();
    let mut empty = TimingRecorder::default();
    usage
        .on_fs_events(std::slice::from_ref(&db), &mut empty)
        .unwrap();
    assert_eq!(empty.timing.len(), 1);
    assert!(empty.timing[0].0.is_empty());
}

#[test]
fn jsonl_timing_waits_for_complete_snapshot_without_touching_usage_cursor() {
    let dir = TestDir::new();
    let path = dir.path("same.jsonl");
    let row = |id: u64, duration: u64| {
        format!(
            "{{\"kind\":\"sample\",\"id\":\"r{id}\",\"t\":1700000000,\"in\":7,\"total\":{id},\"duration\":{duration}}}\n"
        )
    };
    let streams = format!(
        r#"{JSONL}
[[stream]]
id="timing"
kind="request_timing"
globs=["*.jsonl"]
format="jsonl"
[[stream.rule]]
when=[{{path="/duration",exists=true}}]
[stream.rule.request_timing]
dedup=[{{path="/id"}}]
duration_ms={{path="/duration"}}
"#
    );
    fs::write(&path, row(1, 500)).unwrap();
    let mut engine = engine(&dir, &streams, vec![]);
    let mut first = TimingRecorder::default();
    engine.scan_all(&mut first).unwrap();
    assert_eq!(first.normal.batches()[0].0.len(), 1);
    assert_eq!(first.timing.len(), 1);
    assert_eq!(
        first.normal.batches()[0].0[0].0.dedup,
        first.timing[0].0[0].dedup
    );
    assert_ne!(
        first.normal.batches()[0].1.stream_id,
        first.timing[0].1.stream_id
    );

    // 更新途中仅普通用量可以继续接受已完成行，计时必须等尾行完成。
    let second = row(2, 900);
    append(&path, second.trim_end_matches('\n'));
    let mut partial = TimingRecorder::default();
    engine
        .on_fs_events(std::slice::from_ref(&path), &mut partial)
        .unwrap();
    assert!(partial.timing.is_empty());
    append(&path, "\n");
    let mut complete = TimingRecorder::default();
    engine
        .on_fs_events(std::slice::from_ref(&path), &mut complete)
        .unwrap();
    assert_eq!(complete.normal.batches()[0].0.len(), 1);
    assert_eq!(complete.timing.len(), 1);
    assert_eq!(
        complete.timing[0]
            .0
            .iter()
            .map(|t| t.duration_ms)
            .collect::<Vec<_>>(),
        [500, 900]
    );

    append(&path, "{broken}\n");
    let mut bad = TimingRecorder::default();
    engine
        .on_fs_events(std::slice::from_ref(&path), &mut bad)
        .unwrap();
    assert!(bad.timing.is_empty());
}

#[test]
fn timing_same_size_and_mtime_replacement_rechecks_physical_identity() {
    static GENERATION: AtomicU64 = AtomicU64::new(0);
    fn identity(path: &Path) -> io::Result<String> {
        fs::metadata(path)?;
        Ok(GENERATION.load(Ordering::Relaxed).to_string())
    }
    let dir = TestDir::new();
    let path = dir.path("source.jsonl");
    let timing = r#"
[[stream]]
id="timing"
kind="request_timing"
globs=["*.jsonl"]
format="jsonl"
[[stream.rule]]
[stream.rule.request_timing]
dedup=[{path="/id"}]
duration_ms={path="/duration"}
"#;
    fs::write(&path, "{\"id\":1,\"duration\":1000}\n").unwrap();
    let mut runtime = UsageEngine::new(
        &plugins(timing),
        &env(&dir),
        &Default::default(),
        vec![],
        identity,
    )
    .unwrap();
    let mut first = TimingRecorder::default();
    runtime.scan_all(&mut first).unwrap();
    assert_eq!(first.timing[0].0[0].duration_ms, 1000);
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    fs::rename(&path, dir.path("source.old")).unwrap();
    fs::write(&path, "{\"id\":1,\"duration\":1500}\n").unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
    // 同时模拟平台文件标识变化，避免对测试机 inode/文件索引号的具体分配规律作假设。
    GENERATION.fetch_add(1, Ordering::Relaxed);
    let mut second = TimingRecorder::default();
    runtime.scan_all(&mut second).unwrap();
    assert_eq!(second.timing.len(), 1);
    assert_eq!(second.timing[0].0[0].duration_ms, 1500);
    assert_ne!(first.timing[0].1.file_key, second.timing[0].1.file_key);
}

#[test]
fn retired_timing_source_is_withdrawn_but_disappeared_log_is_not() {
    let dir = TestDir::new();
    let path = dir.path("source.jsonl");
    let timing = r#"
[[stream]]
id="timing"
kind="request_timing"
globs=["*.jsonl"]
format="jsonl"
[[stream.rule]]
when=[{path="/duration",exists=true}]
[stream.rule.request_timing]
dedup=[{path="/id"}]
duration_ms={path="/duration"}
"#;
    let old = format!("{JSONL}{timing}");
    fs::write(&path, "{\"kind\":\"sample\",\"id\":\"r1\",\"t\":1700000000,\"in\":5,\"total\":1,\"duration\":1000}\n").unwrap();
    let mut runtime = engine(&dir, &old, vec![]);
    let mut first = TimingRecorder::default();
    runtime.scan_all(&mut first).unwrap();
    let mut states = first.normal.states();
    states.push(first.timing[0].1.clone());
    let resets = |sink: &TimingRecorder| {
        sink.normal
            .0
            .iter()
            .filter(|e| matches!(e, Event::Reset(_)))
            .count()
    };

    let mut removed = TimingRecorder::default();
    engine(&dir, JSONL, states.clone())
        .scan_all(&mut removed)
        .unwrap();
    assert_eq!(resets(&removed), 1);
    assert!(removed.timing.is_empty());

    let renamed = old.replace("id=\"timing\"", "id=\"timing-v2\"").replace(
        "duration_ms={path=\"/duration\"}",
        "duration_ms={const=1500}",
    );
    let mut replacement = TimingRecorder::default();
    engine(&dir, &renamed, states.clone())
        .scan_all(&mut replacement)
        .unwrap();
    assert_eq!(resets(&replacement), 1);
    assert_eq!(replacement.timing[0].0[0].duration_ms, 1500);
    assert_eq!(replacement.timing[0].1.stream_id, "timing-v2");

    let narrowed = old.replace("globs=[\"*.jsonl\"]", "globs=[\"new.jsonl\"]");
    let mut scope_changed = TimingRecorder::default();
    engine(&dir, &narrowed, states.clone())
        .scan_all(&mut scope_changed)
        .unwrap();
    assert_eq!(resets(&scope_changed), 1);
    assert!(scope_changed.timing.is_empty());

    fs::remove_file(&path).unwrap();
    let mut disappeared = TimingRecorder::default();
    engine(&dir, &old, states)
        .scan_all(&mut disappeared)
        .unwrap();
    assert_eq!(resets(&disappeared), 0);
    assert!(disappeared.timing.is_empty());
}

#[test]
fn antigravity_fictional_generation_metadata_matches_timing_manifest() {
    const MANIFEST: &str = include_str!("../../../plugins/antigravity/plugin.toml");
    const INITIAL: &str =
        include_str!("../../../plugins/antigravity/fixtures/request_timing/session.sql");
    const LATE: &str =
        include_str!("../../../plugins/antigravity/fixtures/request_timing/session-late.sql");
    const EXPECTED: &str =
        include_str!("../../../plugins/antigravity/fixtures/request_timing/expected.json");
    let dir = TestDir::new();
    let path = dir.path(".gemini/antigravity-cli/conversations/fixture-river.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(INITIAL).unwrap();
    let mut loaded = load_plugins(
        &[BuiltinPlugin {
            directory: "antigravity",
            manifest: MANIFEST,
        }],
        &dir.path("empty-plugins"),
        &HostInfo {
            api_version: 1,
            version: "1.0.0".parse().unwrap(),
            other_ids: vec![],
        },
        &[],
    )
    .unwrap();
    plugin::enable_explicit_builtins(&mut loaded, &[]);
    assert_eq!(
        loaded[0].status,
        PluginStatus::Enabled,
        "{:?}",
        loaded[0].errors
    );
    let mut engine =
        UsageEngine::new(&loaded, &env(&dir), &Default::default(), vec![], file_key).unwrap();
    let expected: serde_json::Value = serde_json::from_str(EXPECTED).unwrap();
    let compare = |state: &TimingRecorder, stage: &str| {
        assert!(state.normal.0.is_empty());
        assert_eq!(state.timing.len(), 1);
        let records = &state.timing[0].0;
        let rows = expected[stage].as_array().unwrap();
        assert_eq!(records.len(), rows.len());
        for (record, row) in records.iter().zip(rows) {
            let dedup = model::dedup_key(
                "antigravity",
                &[
                    Some(serde_json::json!("fixture-river")),
                    Some(row[0].clone()),
                ],
            )
            .unwrap();
            assert_eq!(record.dedup, dedup);
            assert_eq!(record.duration_ms, row[1].as_u64().unwrap());
            assert_eq!(record.first_token_ms, row[2].as_u64());
        }
    };
    let mut initial = TimingRecorder::default();
    engine.scan_all(&mut initial).unwrap();
    compare(&initial, "initial");
    conn.execute_batch(LATE).unwrap();
    let mut late = TimingRecorder::default();
    engine
        .on_fs_events(std::slice::from_ref(&path), &mut late)
        .unwrap();
    compare(&late, "after_late");
}

#[test]
fn sqlite_usage_and_timing_can_share_physical_source() {
    let dir = TestDir::new();
    let path = dir.path("shared.db");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE events(id INTEGER PRIMARY KEY,total INTEGER);
         INSERT INTO events VALUES(1,1234);",
    )
    .unwrap();
    let streams = format!(
        r#"{SQLITE}
[[stream]]
id="timing"
kind="request_timing"
globs=["*.db"]
format="sqlite"
query="SELECT 0 AS watermark,id,total FROM events WHERE :cursor=0 ORDER BY id"
cursor="watermark"
[[stream.rule]]
[stream.rule.request_timing]
dedup=[{{path="/id"}}]
duration_ms={{path="/total"}}
"#
    );
    let mut runtime = engine(&dir, &streams, vec![]);
    let mut output = TimingRecorder::default();
    runtime.scan_all(&mut output).unwrap();
    let batch = output.normal.batches()[0];
    assert_eq!(batch.0.len(), 1);
    assert_eq!(output.timing.len(), 1);
    assert_eq!(output.timing[0].0.len(), 1);
    assert_eq!(batch.0[0].0.dedup, output.timing[0].0[0].dedup);
    assert_eq!(batch.1.path, output.timing[0].1.path);
    assert_ne!(batch.1.stream_id, output.timing[0].1.stream_id);
    assert_eq!(batch.1.cursor, Some(1.into()));
    assert_eq!(output.timing[0].1.cursor, Some(0.into()));
    let mut reread = TimingRecorder::default();
    runtime
        .prepare_reread("fictional", false, &mut reread)
        .unwrap();
    assert_eq!(reread.normal.0.len(), 1);
    assert!(matches!(reread.normal.0[0], Event::Reset(_)));
    assert!(reread.timing.is_empty());
}

#[test]
fn rollback_database_tracks_main_file_and_sidecars() {
    let dir = TestDir::new();
    let path = dir.path("events.db");
    let client = Connection::open(&path).unwrap();
    client.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE events(id INTEGER PRIMARY KEY,total INTEGER); INSERT INTO events VALUES(1,10)").unwrap();
    let mut runtime = engine(&dir, SQLITE, vec![]);
    let mut scan = || {
        runtime
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read
    };
    assert_eq!(scan(), 1);
    assert_eq!(scan(), 0);
    client.execute("UPDATE events SET total=11", []).unwrap();
    assert_eq!(scan(), 1);
    assert_eq!(scan(), 0);
    let journal = dir.path("events.db-journal");
    fs::write(&journal, []).unwrap();
    assert_eq!(scan(), 1);
    fs::remove_file(journal).unwrap();
    scan();
    assert_eq!(scan(), 0);
}

#[test]
fn idle_wal_skips_query_and_new_commits_are_read() {
    let dir = TestDir::new();
    let path = dir.path("events.db");
    let client = Connection::open(&path).unwrap();
    client.execute_batch("PRAGMA journal_mode=WAL;CREATE TABLE events(id INTEGER PRIMARY KEY,total INTEGER);INSERT INTO events VALUES(1,10);PRAGMA wal_checkpoint(TRUNCATE);INSERT INTO events VALUES(2,20);").unwrap();
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let mut runtime = UsageEngine::new(
        &plugins(SQLITE),
        &env(&dir),
        &Default::default(),
        vec![],
        |path| {
            CALLS.fetch_add(1, Ordering::Relaxed);
            file_key(path)
        },
    )
    .unwrap();
    let mut sink = Recorder::default();
    assert_eq!(runtime.scan_all(&mut sink).unwrap().files_read, 1);
    let mut idle = Recorder::default();
    assert_eq!(runtime.scan_all(&mut idle).unwrap().files_read, 0);
    assert!(idle.0.is_empty());
    assert_eq!(CALLS.load(Ordering::Relaxed), 1);
    idle = Recorder::default();
    let before = fs::metadata(&path).unwrap().len();
    client
        .execute("INSERT INTO events VALUES(3,30)", [])
        .unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), before);
    assert_eq!(runtime.scan_all(&mut idle).unwrap().files_read, 1);
    assert_eq!(idle.batches()[0].1.cursor, Some(3.into()));
    let wal = dir.path("events.db-wal");
    let version = |path: &Path| {
        let meta = fs::metadata(path).unwrap();
        (
            meta.len(),
            meta.modified().unwrap(),
            fs::read(path).unwrap(),
        )
    };
    let original = version(&wal);
    client
        .execute_batch("PRAGMA wal_checkpoint(PASSIVE)")
        .unwrap();
    assert_eq!(version(&wal), original);
    assert_eq!(
        runtime
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read,
        1
    );
    let main = version(&path);
    client
        .execute("UPDATE events SET total=76 WHERE id=3", [])
        .unwrap();
    // 模拟时间戳精度不足，只有 WAL 头能区分两代快照。
    OpenOptions::new()
        .write(true)
        .open(&wal)
        .unwrap()
        .set_modified(original.1)
        .unwrap();
    let rewritten = version(&wal);
    assert_eq!(version(&path), main);
    assert_eq!((rewritten.0, rewritten.1), (original.0, original.1));
    assert_ne!(&rewritten.2[12..24], &original.2[12..24]);
    let mut updated = Recorder::default();
    let calls = CALLS.load(Ordering::Relaxed);
    let report = runtime.scan_all(&mut updated).unwrap();
    assert!(report.failures.is_empty(), "{report:?}");
    assert_eq!(CALLS.load(Ordering::Relaxed), calls + 1, "{report:?}");
    assert_eq!(report.files_read, 1);
    let batches = updated.batches();
    assert_eq!(batches[0].0[0].0.tokens.input, 76);
    client
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    assert_eq!(fs::metadata(&wal).unwrap().len(), 0);
    // WAL 截断和移除分别改变文件版本。
    assert_eq!(
        runtime
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read,
        1
    );
    // 不完整的 WAL 头不能缓存。
    assert_eq!(
        runtime
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read,
        1
    );
    drop(client);
    assert_eq!(
        runtime
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read,
        1
    );
    assert_eq!(
        runtime
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read,
        0
    );
    assert!(!wal.exists());
    let main = version(&path);
    let reopened = Connection::open(&path).unwrap();
    reopened
        .execute("UPDATE events SET total=77 WHERE id=3", [])
        .unwrap();
    assert!(wal.exists());
    assert_eq!(version(&path), main);
    let mut appeared = Recorder::default();
    assert_eq!(runtime.scan_all(&mut appeared).unwrap().files_read, 1);
    assert_eq!(appeared.batches()[0].0[0].0.tokens.input, 77);
    drop(reopened);
    // 重启时即使有已保存的文件游标，也不得从空代次缓存推知“无需读取”。
    let mut restarted = engine(&dir, SQLITE, vec![batches[0].1.clone()]);
    assert_eq!(
        restarted
            .scan_all(&mut Recorder::default())
            .unwrap()
            .files_read,
        1
    );
}
#[test]
fn unparsable_document_is_recorded_in_the_file_state() {
    let dir = TestDir::new();
    fs::write(
        dir.path("a.json"),
        r#"{"items":[{"id":"d1","in":3},{"id":"d2","in":4}]}"#,
    )
    .unwrap();
    fs::write(dir.path("bad.json"), "{ not json").unwrap();
    let mut sink = Recorder::default();
    let report = engine(&dir, JSON_DOC, vec![]).scan_all(&mut sink).unwrap();
    assert!(report.failures.is_empty());
    let batches = sink.batches();
    assert_eq!(batches.len(), 2);
    let good = batches.iter().find(|(r, _)| !r.is_empty()).unwrap();
    assert_eq!(ids(good.0), ["d1", "d2"]);
    assert_eq!(good.1.offset, 0);
    let bad = batches.iter().find(|(r, _)| r.is_empty()).unwrap();
    assert_eq!(bad.1.bad_records, 1);
    assert!(bad.1.last_error.is_some());
}

#[test]
fn oversized_compressed_jsonl_counts_as_one_parse_failure_without_importing() {
    let dir = TestDir::new();
    let valid_line = line(1, 10);
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
    // 超过 512 MiB 的压缩 jsonl：开头写入合法记录，验证不会被截断导入。
    encoder.write_all(valid_line.as_bytes()).unwrap();
    let chunk = vec![b' '; 1024 * 1024];
    for _ in 0..512 {
        encoder.write_all(&chunk).unwrap();
    }
    encoder.write_all(b"\n").unwrap();
    fs::write(dir.path("huge.jsonl.zst"), encoder.finish().unwrap()).unwrap();
    append(&dir.path("small.jsonl"), &line(2, 20));

    let mut sink = Recorder::default();
    let report = engine(&dir, JSONL, vec![]).scan_all(&mut sink).unwrap();
    assert!(report.failures.is_empty());
    let batches = sink.batches();
    assert_eq!(batches.len(), 2);

    let huge = batches
        .iter()
        .find(|(_, s)| s.path.ends_with("huge.jsonl.zst"))
        .unwrap();
    assert!(huge.0.is_empty());
    assert_eq!(huge.1.bad_records, 1);
    assert!(huge.1.last_error.is_some());

    let small = batches
        .iter()
        .find(|(_, s)| s.path.ends_with("small.jsonl"))
        .unwrap();
    assert_eq!(ids(small.0), ["r2"]);
}

#[test]
fn truncate_between_discovery_and_open_resets_context_and_bad_records_before_first_record() {
    const CTX_JSONL: &str = r#"
[[stream]]
id = "requests"
globs = ["*.jsonl"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "model" }]
set = { model = { path = "/name" } }

[[stream.rule]]
when = [{ path = "/kind", eq = "sample" }]
[stream.rule.emit]
timestamp = { path = "/t", time = "unix_s" }
model = { first = [{ ctx = "model" }, { const = "default-model" }] }
dedup = [{ path = "/id" }]
input = { path = "/in" }
output = { delta = { path = "/total" } }
"#;

    let dir = TestDir::new();
    let log = dir.path("session.jsonl");
    let initial = format!(
        "{{not-json \"sample\"\n{{\"kind\":\"model\",\"name\":\"stale-model\"}}\n{}",
        line(1, 100)
    );
    fs::write(&log, &initial).unwrap();

    let mut first = Recorder::default();
    engine(&dir, CTX_JSONL, vec![])
        .scan_all(&mut first)
        .unwrap();
    let prev_state = first.states().pop().unwrap();
    assert_eq!(prev_state.bad_records, 1);
    assert_eq!(prev_state.offset, initial.len() as u64);
    assert_eq!(first.batches()[0].0[0].0.model, "stale-model");
    assert_eq!(first.batches()[0].0[0].0.tokens.output, 100);

    // 发现阶段先看到比上次偏移更大的文件，使引擎以为可以续读；随后在打开前截断为更短的新内容。
    append(&log, "                                        \n");
    let truncated_content = line(2, 50);
    assert!((truncated_content.len() as u64) < prev_state.offset);

    static HOOK: Mutex<Option<(PathBuf, String)>> = Mutex::new(None);
    *HOOK.lock().unwrap() = Some((log.clone(), truncated_content.clone()));
    fn truncating_key(path: &Path) -> io::Result<String> {
        if let Some((target, replacement)) = HOOK.lock().unwrap().take()
            && target == path
        {
            fs::write(path, replacement)?;
        }
        file_key(path)
    }

    let mut second = Recorder::default();
    let mut engine_two = UsageEngine::new(
        &plugins(CTX_JSONL),
        &env(&dir),
        &Default::default(),
        vec![prev_state],
        truncating_key,
    )
    .unwrap();
    engine_two.scan_all(&mut second).unwrap();

    let batches = second.batches();
    assert_eq!(batches.len(), 1);
    let (records, state) = batches[0];
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].0.model, "default-model");
    assert_eq!(records[0].0.tokens.output, 50);
    assert_eq!(state.bad_records, 0);
    assert!(state.last_error.is_none());
    assert_eq!(state.offset, truncated_content.len() as u64);
}

struct CancellingSink {
    inner: Recorder,
    cancel: Arc<AtomicBool>,
    cancel_after_batches: usize,
    batches_seen: AtomicUsize,
}

impl UsageSink for CancellingSink {
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        self.inner.batch(records, file);
        if self.batches_seen.fetch_add(1, Ordering::Relaxed) + 1 >= self.cancel_after_batches {
            self.cancel.store(true, Ordering::Release);
        }
    }

    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path) {
        self.inner.reset_file(plugin_id, stream_id, path);
    }

    fn reread_done(&mut self, plugin_id: &str, usage_digest: &str, dedup_digest: &str) {
        self.inner
            .reread_done(plugin_id, usage_digest, dedup_digest);
    }

    fn passive_quota(&mut self, plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>) {
        self.inner.passive_quota(plugin_id, reports);
    }
}

const LIMIT_RULE: &str = r#"
[[stream.rule]]
when = [{ path = "/kind", eq = "limit" }]
quota_time = { path = "/t", time = "unix_s" }
quota = [{ id = "primary", used_percent = { path = "/used" } }]
"#;

#[test]
fn passive_quota_is_handed_over_once_per_batch_in_read_order() {
    let dir = TestDir::new();
    let log = dir.path("a.jsonl");
    let limit = |t: i64, used: u32| format!("{{\"kind\":\"limit\",\"t\":{t},\"used\":{used}}}\n");
    // 时间乱序且含重复项：引擎原样交出。
    append(
        &log,
        &(limit(1700000200, 20) + &line(0, 10) + &limit(1700000100, 10) + &limit(1700000100, 10)),
    );
    let mut sink = Recorder::default();
    let mut engine_one = engine(&dir, &format!("{JSONL}{LIMIT_RULE}"), vec![]);
    engine_one.scan_all(&mut sink).unwrap();
    let calls = sink.quota_calls();
    assert_eq!(calls.len(), 1);
    let read: Vec<(i64, u32)> = calls[0]
        .iter()
        .map(|(windows, at)| (at.as_second(), windows[0].used_ppm))
        .collect();
    assert_eq!(
        read,
        [
            (1700000200, 200_000),
            (1700000100, 100_000),
            (1700000100, 100_000)
        ]
    );

    // 批内没有额度时不调用。
    append(&log, &line(1, 25));
    engine_one.scan_all(&mut sink).unwrap();
    assert_eq!(sink.batches().len(), 2);
    assert_eq!(sink.quota_calls().len(), 1);
}

#[test]
fn cancel_during_scan_preserves_batch_offset_consistency() {
    let dir = TestDir::new();
    let log = dir.path("many.jsonl");
    let mut content = String::new();
    let mut offset_after_1000 = 0u64;
    for i in 0..2500u64 {
        content.push_str(&line(i, i + 1));
        if i == 999 {
            offset_after_1000 = content.len() as u64;
        }
    }
    fs::write(&log, &content).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let mut engine_one = engine(&dir, JSONL, vec![]);
    engine_one.set_cancel(Arc::clone(&cancel));
    let mut sink = CancellingSink {
        inner: Recorder::default(),
        cancel: Arc::clone(&cancel),
        cancel_after_batches: 1,
        batches_seen: AtomicUsize::new(0),
    };
    let result = engine_one.scan_all(&mut sink);
    assert!(matches!(result, Err(IngestError::Cancelled)));

    let batches = sink.inner.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].0.len(), 1000);
    assert_eq!(batches[0].1.offset, offset_after_1000);

    // 从已提交状态继续扫描，其余 1500 条无缝续读。
    let committed_state = batches[0].1.clone();
    let mut resumed = Recorder::default();
    engine(&dir, JSONL, vec![committed_state])
        .scan_all(&mut resumed)
        .unwrap();
    let remaining: usize = resumed.batches().iter().map(|(r, _)| r.len()).sum();
    assert_eq!(remaining, 1500);
    assert_eq!(
        resumed.batches().last().unwrap().1.offset,
        content.len() as u64
    );
}

#[test]
fn cancel_during_reread_does_not_emit_reread_done() {
    let dir = TestDir::new();
    append(&dir.path("a.jsonl"), &line(1, 10));
    append(&dir.path("b.jsonl"), &line(2, 20));

    let mut initial = Recorder::default();
    engine(&dir, JSONL, vec![]).scan_all(&mut initial).unwrap();

    let cancel = Arc::new(AtomicBool::new(false));
    let mut engine_reread = engine(&dir, JSONL, initial.states());
    engine_reread.set_cancel(Arc::clone(&cancel));
    let mut sink = CancellingSink {
        inner: Recorder::default(),
        cancel: Arc::clone(&cancel),
        cancel_after_batches: 1,
        batches_seen: AtomicUsize::new(0),
    };
    let mut report = ScanReport::default();
    let result = engine_reread.reread_plugin("fictional", false, &mut sink, &mut report);
    assert!(matches!(result, Err(IngestError::Cancelled)));
    assert!(
        sink.inner
            .0
            .iter()
            .any(|event| matches!(event, Event::Reset(_)))
    );
    assert!(
        !sink
            .inner
            .0
            .iter()
            .any(|event| matches!(event, Event::Done(_, _, _)))
    );
}

#[test]
fn keyed_elapsed_survives_incremental_scan_restart() {
    const KEYED_JSONL: &str = r#"
[[stream]]
id = "requests"
globs = ["*.jsonl"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "start" }]
set = { start_ts = { path = "/ts" } }

[[stream.rule]]
when = [{ path = "/kind", eq = "usage" }]
[stream.rule.emit]
timestamp = { path = "/ts", time = "rfc3339" }
model = { const = "fictional-orbit" }
dedup = [{ path = "/id" }]
input = { delta = { path = "/total_in" } }
output = { const = 1 }
duration_ms = { elapsed = [{ ctx = "start_ts", time = "rfc3339" }, { path = "/ts", time = "rfc3339" }], key = { path = "/req_id" } }
"#;

    let dir = TestDir::new();
    let log = dir.path("a.jsonl");
    append(
        &log,
        concat!(
            "{\"kind\":\"start\",\"ts\":\"2026-01-01T10:00:00Z\"}\n",
            "{\"kind\":\"usage\",\"id\":\"r1\",\"req_id\":\"A\",\"ts\":\"2026-01-01T10:00:01Z\",\"total_in\":10}\n",
            "{\"kind\":\"start\",\"ts\":\"2026-01-01T10:00:02Z\"}\n",
        ),
    );

    let mut first = Recorder::default();
    engine(&dir, KEYED_JSONL, vec![])
        .scan_all(&mut first)
        .unwrap();
    assert_eq!(first.batches().len(), 1);
    assert_eq!(first.batches()[0].0[0].0.tokens.input, 10);
    assert_eq!(first.batches()[0].0[0].0.duration_ms, Some(1000));

    // 追加后续记录并用已保存的 FileState 重启引擎续读
    append(
        &log,
        concat!(
            "{\"kind\":\"usage\",\"id\":\"r2\",\"req_id\":\"A\",\"ts\":\"2026-01-01T10:00:03Z\",\"total_in\":15}\n",
            "{\"kind\":\"usage\",\"id\":\"r3\",\"req_id\":\"B\",\"ts\":\"2026-01-01T10:00:05Z\",\"total_in\":22}\n",
            "{\"kind\":\"usage\",\"id\":\"r4\",\"req_id\":\"C\",\"ts\":\"2026-01-01T10:00:08Z\",\"total_in\":30}\n",
            "{\"kind\":\"usage\",\"id\":\"r5\",\"req_id\":\"D\",\"ts\":\"2026-01-01T10:00:10Z\",\"total_in\":35}\n",
        ),
    );

    let mut second = Recorder::default();
    engine(&dir, KEYED_JSONL, first.states())
        .scan_all(&mut second)
        .unwrap();
    let batches = second.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(
        batches[0]
            .0
            .iter()
            .map(|(r, _)| (r.tokens.input, r.duration_ms))
            .collect::<Vec<_>>(),
        vec![(5, Some(3000)), (7, Some(3000)), (8, None), (5, None),]
    );
}

/// 对内置清单的真实扫描入口运行虚构标题样本：元数据错误不增加 bad_records，
/// 因而还须检查持久化后插件状态实际使用的 last_error。
#[test]
fn builtin_title_samples_have_no_persisted_find_errors() {
    use std::collections::{BTreeSet, HashMap};

    let builtin = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
    let temp = TestDir::new();
    let mut db = store::open(temp.path("test.db")).unwrap();
    let mut count = 0;
    for entry in fs::read_dir(builtin).unwrap() {
        let dir = entry.unwrap().path();
        if !dir.join("plugin.toml").is_file() {
            continue;
        }
        let text = fs::read_to_string(dir.join("plugin.toml")).unwrap();
        let manifest = plugin::parse_manifest(&text).unwrap();
        let targets: BTreeSet<_> = manifest
            .stream
            .iter()
            .filter(|s| {
                s.rule.iter().any(|r| {
                    r.session_info
                        .as_ref()
                        .and_then(|info| info.prompt.as_ref())
                        .is_some_and(|prompt| prompt.find.is_some())
                })
            })
            .map(|s| s.id.clone())
            .collect();
        if targets.is_empty() {
            continue;
        }
        let id = manifest.plugin.id;
        let mut loaded = load_plugins(
            &[BuiltinPlugin {
                directory: &id,
                manifest: &text,
            }],
            &temp.path("empty-plugins"),
            &HostInfo {
                api_version: 1,
                version: "1.0.0".parse().unwrap(),
                other_ids: vec![],
            },
            &[],
        )
        .unwrap();
        plugin::enable_explicit_builtins(&mut loaded, &[]);
        assert_eq!(loaded[0].status, PluginStatus::Enabled, "{id}");
        // 在独立根目录扫描，避免 SQLite 客户端向仓库中的样本生成 sidecar。
        let source = dir.join("fixtures/usage/titles/root");
        let sample = temp.path(&id);
        for entry in walkdir::WalkDir::new(&source) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                let target = sample.join(entry.path().strip_prefix(&source).unwrap());
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::copy(entry.path(), target).unwrap();
            }
        }
        let roots = HashMap::from([(
            id.clone(),
            vec![plugin::UserRoot {
                id: None,
                path: sample,
            }],
        )]);
        let mut capture = Recorder::default();
        let report = UsageEngine::new(&loaded, &env(&temp), &roots, vec![], file_key)
            .unwrap()
            .scan_all(&mut capture)
            .unwrap();
        assert!(report.failures.is_empty(), "{id}: {:?}", report.failures);
        store::register_plugin(&db, &id, None).unwrap();
        let pricer: model::Pricer = Arc::new(|_| panic!("标题样本不应触发计价"));
        for (rows, state) in capture.batches() {
            if targets.contains(&state.stream_id) {
                store::write_usage(
                    &mut db,
                    rows,
                    store::UsageFile::State(state),
                    &pricer,
                    &jiff::tz::TimeZone::UTC,
                )
                .unwrap();
            }
        }
        let stats = store::query_stream_stats(&db, Some(&id)).unwrap();
        assert_eq!(
            stats
                .iter()
                .map(|x| x.stream_id.clone())
                .collect::<BTreeSet<_>>(),
            targets,
            "{id}: 未覆盖全部 find 数据流"
        );
        for stat in stats {
            assert_eq!(stat.last_error, None, "{id}/{}", stat.stream_id);
        }
        count += 1;
    }
    assert!(count > 0, "应有含 find 的内置标题清单");
}
