//! 离屏验收：只使用临时目录中生成的虚构会话，不读取客户端目录或启动应用。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ingest::transcript::{Error, Message, PreviewCache, Source, full_text, read, read_from};
use serde_json::json;

const MIB: usize = 1 << 20;
const SESSION: &str = "fictional-session";
const MANIFEST: &str = r#"
[plugin]
api_version = 1
id = "fictional-reader"
name = "Fictional reader"
version = "1.0.0"
kind = "agent"
homepage = "https://example.com"

[[root]]
env = "FICTIONAL_TRANSCRIPT_ROOT"

[[stream]]
id = "log"
globs = ["*.jsonl", "*.jsonl.zst"]
format = "jsonl"
[[stream.rule]]
when = [{ path = "/role", eq = "meter" }]
[stream.rule.emit]
timestamp = { const = 1700000000, time = "unix_s" }
model = { const = "fictional-model" }
dedup = [{ path = "/id" }]
input = { const = 1 }
output = { const = 1 }
"#;

fn manifest() -> Arc<plugin::Manifest> {
    let mut text = MANIFEST.to_owned();
    for kind in ["user", "assistant", "tool_call", "tool_result"] {
        text.push_str(&format!(
            "\n[[transcript]]\nstream = \"log\"\nkind = \"{kind}\"\n\
             when = [{{ path = \"/role\", eq = \"{kind}\" }}]\ntext = {{ path = \"/message\" }}\n"
        ));
    }
    Arc::new(plugin::parse_manifest(&text).expect("虚构清单可解析"))
}

struct Fixture {
    dir: PathBuf,
    file: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pikatok-session-acceptance-{}-{nonce}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let file = dir.join(name);
        Self { dir, file }
    }

    fn source(&self) -> Source {
        Source::new(manifest(), "log", &self.dir, &self.file, SESSION).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.file.is_file() {
            fs::remove_file(&self.file).expect("移除本测试的虚构文件");
        }
        fs::remove_dir(&self.dir).expect("临时目录内不留副作用");
    }
}

fn write_records(path: &Path, records: &[(&str, &str)]) {
    let mut out = BufWriter::new(File::create(path).unwrap());
    for (role, message) in records {
        serde_json::to_writer(&mut out, &json!({"role":role, "message":message})).unwrap();
        out.write_all(b"\r\n").unwrap();
    }
    out.flush().unwrap();
}

fn messages(source: &Source) -> Vec<Message> {
    let mut all = Vec::new();
    read(source, &AtomicBool::new(false), |batch| all.extend(batch)).unwrap();
    all
}

#[test]
fn preview_counts_characters_and_rereads_only_the_selected_message() {
    for compressed in [false, true] {
        let case = Fixture::new(if compressed { "a.jsonl.zst" } else { "a.jsonl" });
        let first = format!("{} FIRST-END", "甲🐟`\n\"".repeat(1100));
        let second = format!("{} SECOND-END", "乙🐦\t\\".repeat(1600));
        write_records(
            &case.file,
            &[
                ("user", "short"),
                ("tool_result", &first),
                ("assistant", &second),
            ],
        );
        if compressed {
            let bytes = fs::read(&case.file).unwrap();
            fs::write(
                &case.file,
                zstd::stream::encode_all(bytes.as_slice(), 1).unwrap(),
            )
            .unwrap();
        }
        let source = case.source();
        let all = messages(&source);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].text, "short");
        assert!(!all[0].truncated);
        for (item, expected) in [(&all[1], &first), (&all[2], &second)] {
            assert!(item.truncated);
            assert!((1000..=1501).contains(&item.text.chars().count()));
            assert!(!item.text.contains("-END"));
            assert_eq!(full_text(&source, item).unwrap(), *expected);
        }
        // 重写变短后，旧偏移绝不能读出新文件中同位置的另一段内容。
        fs::write(
            &case.file,
            b"{\"role\":\"user\",\"message\":\"fictional replacement\"}\n",
        )
        .unwrap();
        assert!(matches!(full_text(&source, &all[1]), Err(Error::Stale)));
    }
}

#[test]
fn only_the_selected_stream_and_declared_root_are_read() {
    let root = Fixture::new("inside.jsonl");
    let other = Fixture::new("outside.jsonl");
    let wrong_glob = Fixture::new("unrelated.bin");
    for path in [&root.file, &other.file, &wrong_glob.file] {
        write_records(path, &[("user", "fictional")]);
    }
    for (stream, dir, file) in [
        ("log", &root.dir, &other.file),
        ("log", &wrong_glob.dir, &wrong_glob.file),
        ("unknown", &root.dir, &root.file),
    ] {
        if let Ok(source) = Source::new(manifest(), stream, dir, file, SESSION) {
            let result = read(&source, &AtomicBool::new(false), |_| {
                panic!("不属于该根目录或数据流的记录不能交给界面")
            });
            assert!(result.is_err());
        }
    }
}

#[test]
fn appending_completes_the_partial_utf8_line_once_and_keeps_the_previous_rows() {
    let case = Fixture::new("growing.jsonl");
    let first = b"{\"role\":\"user\",\"message\":\"opening\"}\r\n";
    let second = "{\"role\":\"assistant\",\"message\":\"继续🐦\"}\r\n".as_bytes();
    let split = second.iter().position(|byte| *byte == 0xf0).unwrap() + 2;
    fs::write(&case.file, [first.as_slice(), &second[..split]].concat()).unwrap();
    let source = case.source();
    let cancel = AtomicBool::new(false);
    let mut rows = Vec::new();
    let cursor = read_from(&source, &cancel, 0, |batch| rows.extend(batch)).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].text, "opening");
    assert_eq!(cursor, first.len() as u64);
    File::options()
        .append(true)
        .open(&case.file)
        .unwrap()
        .write_all(&second[split..])
        .unwrap();
    let next = read_from(&source, &cancel, cursor, |batch| rows.extend(batch)).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].text, "继续🐦");
    assert_eq!(next, fs::metadata(&case.file).unwrap().len());
    assert_eq!(
        read_from(&source, &cancel, next, |_| panic!("无变化不可重复交付")).unwrap(),
        next
    );
}

#[test]
fn sqlite_session_binding_keeps_sessions_separate_and_the_source_unchanged() {
    let case = Fixture::new("fictional.db");
    {
        let db = rusqlite::Connection::open(&case.file).unwrap();
        db.execute_batch(
            "CREATE TABLE fictional_messages(
                id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, message TEXT NOT NULL
             );",
        )
        .unwrap();
        let mut add = db
            .prepare("INSERT INTO fictional_messages VALUES (?1, ?2, ?3)")
            .unwrap();
        for (id, session, body) in [
            (1, SESSION, "opening-fictional"),
            (2, "other-fixture", "belongs-only-to-other"),
            (3, SESSION, "closing-fictional"),
        ] {
            add.execute(rusqlite::params![id, session, body]).unwrap();
        }
    }
    let text = format!(
        "{}\n[[stream]]\nid = \"db\"\nformat = \"sqlite\"\nglobs = [\"*.db\"]\n\
         query = \"SELECT id FROM fictional_messages WHERE id > :cursor ORDER BY id\"\ncursor = \"id\"\n\
         [[stream.rule]]\n[stream.rule.emit]\ntimestamp = {{ const = 1700000000, time = \"unix_s\" }}\n\
         model = {{ const = \"fictional-model\" }}\ndedup = [{{ path = \"/id\" }}]\n\
         input = {{ const = 1 }}\noutput = {{ const = 1 }}\n\
         [[transcript]]\nstream = \"db\"\nkind = \"user\"\ntext = {{ path = \"/message\" }}\n\
         query = \"SELECT message FROM fictional_messages WHERE session_id = :session ORDER BY id\"\n",
        MANIFEST.split("[[stream]]").next().unwrap()
    );
    let m = Arc::new(plugin::parse_manifest(&text).unwrap());
    let before = fs::read(&case.file).unwrap();
    let selected = Source::new(m.clone(), "db", &case.dir, &case.file, SESSION).unwrap();
    let other = Source::new(m, "db", &case.dir, &case.file, "other-fixture").unwrap();
    let selected_rows = messages(&selected);
    let other_rows = messages(&other);
    assert_eq!(
        selected_rows
            .iter()
            .map(|item| item.text.as_str())
            .collect::<Vec<_>>(),
        ["opening-fictional", "closing-fictional"],
    );
    assert_eq!(other_rows.len(), 1);
    assert_eq!(other_rows[0].text, "belongs-only-to-other");
    assert_eq!(
        full_text(&selected, &selected_rows[1]).unwrap(),
        "closing-fictional"
    );
    assert!(matches!(
        full_text(&other, &selected_rows[1]),
        Err(Error::Stale)
    ));
    // 同一个数据库文件的 size/mtime 一样，迟到的旧会话不能污染新会话的缓存。
    let mut cache = PreviewCache::default();
    cache.insert(&other, Arc::new(selected_rows));
    assert!(cache.get(&other).is_none());
    assert_eq!(fs::read(&case.file).unwrap(), before);
}

#[test]
fn recent_session_cache_is_bounded_and_releases_or_invalidates_old_previews() {
    let a = Fixture::new("a.jsonl");
    let b = Fixture::new("b.jsonl");
    let c = Fixture::new("c.jsonl");
    for fixture in [&a, &b, &c] {
        write_records(&fixture.file, &[("user", "fictional-a")]);
    }
    let (sa, sb, sc) = (a.source(), b.source(), c.source());
    let (ma, mb, mc) = (
        Arc::new(messages(&sa)),
        Arc::new(messages(&sb)),
        Arc::new(messages(&sc)),
    );
    let mut tiny = PreviewCache::new(1, 10);
    tiny.insert(&sa, ma.clone());
    assert!(tiny.get(&sa).is_none());
    let mut cache = PreviewCache::new(MIB, 2);
    cache.insert(&sa, ma.clone());
    cache.insert(&sb, mb);
    assert!(Arc::ptr_eq(&cache.get(&sa).unwrap(), &ma));
    cache.insert(&sc, mc.clone());
    assert!(cache.get(&sb).is_none(), "应淘汰最久未查看的会话");
    assert!(cache.get(&sc).is_some());
    let old_stamp = fs::metadata(&a.file).unwrap().modified().unwrap();
    write_records(&a.file, &[("user", "fictional-b")]); // 长度完全相同
    File::options()
        .write(true)
        .open(&a.file)
        .unwrap()
        .set_modified(old_stamp + Duration::from_secs(4))
        .unwrap();
    assert!(cache.get(&sa).is_none());
    cache.insert(&sa, ma);
    assert!(cache.get(&sa).is_none(), "时间变化后不能重新插入旧批次");
    let grown = Arc::new(messages(&sa));
    cache.insert(&sa, grown);
    assert!(cache.get(&sa).is_some());
    File::options()
        .append(true)
        .open(&a.file)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    assert!(cache.get(&sa).is_none());
    let weak = Arc::downgrade(&mc);
    drop(mc);
    assert!(weak.upgrade().is_some());
    cache.clear();
    assert!(weak.upgrade().is_none(), "关闭窗口后不应继续持有正文预览");
}

// 每轮四个长度不同、标识不同的虚构项目恰占 16 KiB；保留长工具输出和短提示的差异。
fn write_sized(path: &Path, mib: usize) -> usize {
    let mut out = BufWriter::new(File::create(path).unwrap());
    let mut line = Vec::new();
    let mut index = 0;
    for _ in 0..(mib * MIB / (16 * 1024)) {
        for (role, length) in [
            ("user", 320),
            ("tool_call", 1504),
            ("tool_result", 7392),
            ("assistant", 7168),
        ] {
            line.clear();
            write!(line, "{{\"role\":\"{role}\",\"message\":\"sample {index}: ").unwrap();
            let tail = format!(" end {index}\"}}\n");
            line.resize(length - tail.len(), b'x');
            line.extend_from_slice(tail.as_bytes());
            out.write_all(&line).unwrap();
            index += 1;
        }
    }
    out.flush().unwrap();
    assert_eq!(fs::metadata(path).unwrap().len(), (mib * MIB) as u64);
    index
}

#[test]
fn cancellation_before_read_and_after_first_batch_stops_delivery() {
    let case = Fixture::new("cancel.jsonl");
    let total = write_sized(&case.file, 4);
    let source = case.source();
    let flag = AtomicBool::new(true);
    assert!(matches!(
        read(&source, &flag, |_| panic!("已取消的请求不应交付任何批次")),
        Err(Error::Cancelled)
    ));
    flag.store(false, Ordering::Release);
    let mut batches = 0;
    let result = read(&source, &flag, |batch| {
        batches += 1;
        assert!(!batch.is_empty() && batch.len() < total);
        flag.store(true, Ordering::Release);
    });
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(batches, 1, "切换或关闭后不能继续交付旧批次");
}

// 手动 release 验收：每个规模单独启动同一测试可执行文件，避免前个规模污染进程峰值。
// 计时在 Source 构造之前开始；模拟界面持有所有预览，并核实条数和最后一条的全文。
fn measure(mib: usize) {
    let case = Fixture::new("performance.jsonl");
    let count = write_sized(&case.file, mib);
    let manifest = manifest();
    let mut all = Vec::new();
    let mut first = None;
    let mut first_screen = None;
    let mut batches = 0;
    let started = Instant::now();
    let source = Source::new(manifest, "log", &case.dir, &case.file, SESSION).unwrap();
    read(&source, &AtomicBool::new(false), |mut batch| {
        if !batch.is_empty() {
            first.get_or_insert_with(|| started.elapsed());
            batches += 1;
            all.append(&mut batch);
            // 八项含两轮长短混排，避免把“只交付第一条”误算成首屏已齐。
            if all.len() >= 8 && first_screen.is_none() {
                first_screen = Some(started.elapsed());
            }
        }
    })
    .unwrap();
    let elapsed = started.elapsed();
    assert_eq!(all.len(), count);
    assert!(batches > 1);
    let last = all.last().unwrap();
    assert!(last.truncated);
    assert!(
        full_text(&source, last)
            .unwrap()
            .ends_with(&format!("end {}", count - 1))
    );
    println!(
        "SESSION_MEASURE size_mib={mib} messages={count} batches={batches} first_item_ms={:.3} first_screen_ms={:.3} complete_ms={:.3}",
        first.unwrap().as_secs_f64() * 1000.0,
        first_screen.unwrap().as_secs_f64() * 1000.0,
        elapsed.as_secs_f64() * 1000.0,
    );
    // 允许系统监测端在进程仍持有预览时读取内核登记的峰值，再放行退出；不计入性能数据。
    if std::env::var_os("PIKATOK_SESSION_MEASURE_SAMPLE").is_some() {
        std::io::stdout().flush().unwrap();
        let mut ack = String::new();
        std::io::stdin().read_line(&mut ack).unwrap();
    }
    std::hint::black_box(all);
}

#[test]
#[ignore = "独立的 release 性能测量"]
fn synthetic_1_mib() {
    measure(1);
}

#[test]
#[ignore = "独立的 release 性能测量"]
fn synthetic_20_mib() {
    measure(20);
}

#[test]
#[ignore = "独立的 release 性能测量"]
fn synthetic_150_mib() {
    measure(150);
}
