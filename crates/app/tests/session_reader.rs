//! 生产入口 Reader：虚构文件、临时 SQLite、不启动主程序、不创建桌面窗口。
use app::session_detail::{Event, Item, Reader, turns};
use crossbeam_channel::Receiver;
use plugin::MessageKind as K;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};
struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn file(db: &store::Connection, id: &str, p: &Path, sub: bool, s: Option<&str>) {
    db.execute("INSERT INTO files(plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at) VALUES(?1,'events',?2,?3,0,0,0,0,0,0)",(id,p.to_str().unwrap(),p.file_name().unwrap().to_str().unwrap())).unwrap();
    let f = db.last_insert_rowid();
    db.execute("INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,session,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,cost,currency)VALUES(?1,?2,CAST(?2 AS BLOB),1700000000000,'fictional-model',?3,?4,0,5,2,0,0,3,0,0,100000000,'USD')",(id,f,s,sub)).unwrap();
}
fn put(p: &Path, lines: &[Value]) {
    fs::write(
        p,
        lines.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
}
fn collect(rx: &Receiver<Event>) -> (Vec<Item>, bool) {
    let mut items = vec![];
    loop {
        match rx
            .recv_timeout(Duration::from_secs(12))
            .expect("后台详情在限定时间送出事件")
        {
            Event::Batch(b) => items.extend(b),
            Event::Replace => items.clear(),
            Event::Ready => return (items, false),
            Event::Missing => return (items, true),
            Event::Failed => panic!("虚构会话读取失败"),
        }
    }
}
fn log_manifest(root: &Path) -> String {
    let root = serde_json::to_string(root.to_str().unwrap()).unwrap();
    format!(r#"[plugin]
api_version = 1
id = "fictional-viewer"
name = "Fictional"
version = "1.0.0"
kind = "agent"

[[root]]
path = {root}
[[stream]]
id = "events"
globs = ["*.jsonl"]
format = "jsonl"
rule = []
"#)+&["user","assistant","tool_call","tool_result"].iter().map(|k| format!("\n[[transcript]]\nstream = \"events\"\nkind = \"{k}\"\nwhen = [{{path = \"/role\", eq=\"{k}\"}}]\nsession = {{path=\"/session\"}}\ntext = {{path=\"/text\"}}\ntool_id = {{path=\"/id\"}}\nfailed = {{path=\"/failed\"}}\ninjected = {{path=\"/injected\"}}\n")).collect::<String>()
}
#[test]
fn session_lookup_permission_isolation_tail_cancel_and_fallback() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let scratch = std::env::temp_dir().join(format!(
        "pikatok-session-reader-{}-{now}",
        std::process::id()
    ));
    fs::create_dir(&scratch).unwrap();
    let dir = Temp(scratch);
    let dbpath = dir.0.join("fake.sqlite");
    let logs = dir.0.join("logs");
    let builtins = dir.0.join("builtin");
    let data = dir.0.join("data");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(builtins.join("fictional-viewer")).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(
        builtins.join("fictional-viewer/plugin.toml"),
        log_manifest(&logs),
    )
    .unwrap();
    let prices = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pricing/data/prices.json");
    app::resources::init(&builtins, &prices).unwrap();
    let db = store::open(&dbpath).unwrap();
    let plugin = "fictional-viewer";
    let a = logs.join("a.jsonl");
    let b = logs.join("b.jsonl");
    let only_sub = logs.join("child.jsonl");
    let ask = "f".repeat(3210);
    put(
        &a,
        &[
            json!({"role":"user","text":ask,"session":"a"}),
            json!({"role":"user","text":"foreign-other-session","session":"other"}),
            json!({"role":"user","text":"injected-hidden","injected":true}),
            json!({"role":"tool_call","text":"one","id":"i"}),
            json!({"role":"tool_call","text":"two","id":"j"}),
            json!({"role":"tool_result","text":"done-two","id":"j","failed":true}),
            json!({"role":"tool_result","text":"done-one","id":"i"}),
            json!({"role":"assistant","text":"finish"}),
        ],
    );
    put(&b, &[json!({"role":"user","text":"foreign-child"})]);
    put(&only_sub, &[json!({"role":"user","text":"only-child"})]);
    file(&db, plugin, &a, false, Some("a"));
    file(&db, plugin, &b, true, Some("a"));
    file(&db, plugin, &only_sub, true, Some("b"));
    file(&db, plugin, &logs.join("gone.jsonl"), false, Some("gone"));
    file(
        &db,
        "without-mapping",
        &logs.join("aggregate.jsonl"),
        false,
        Some("usage"),
    );
    file(&db, plugin, &logs.join("unknown.jsonl"), false, None);
    file(
        &db,
        "without-mapping",
        &logs.join("usage-child.jsonl"),
        true,
        Some("usage"),
    );
    // 无客户端过滤的一张会话行可由多个插件贡献：主记录必须整体优先。
    file(
        &db,
        "other-sub-only",
        &logs.join("other-child.jsonl"),
        true,
        Some("usage"),
    );
    let mixed = logs.join("mixed.jsonl");
    put(
        &mixed,
        &[json!({"role":"user","text":"mixed-conversation"})],
    );
    file(&db, plugin, &mixed, false, Some("mixed"));
    let counter = logs.join("counter.jsonl");
    file(&db, plugin, &counter, false, Some("mixed"));
    db.execute(
        "UPDATE files SET stream_id='metrics' WHERE path=?1",
        [counter.to_str().unwrap()],
    )
    .unwrap();
    let open = |r: &mut Reader, s: Option<&str>| {
        r.open(dbpath.clone(), data.clone(), s.map(str::to_string), None)
    };
    let mut reader = Reader::default();
    let notify = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = notify.clone();
    let rx = reader.open_notified(
        dbpath.clone(),
        data.clone(),
        Some("a".into()),
        None,
        move || {
            flag.store(true, std::sync::atomic::Ordering::Release);
        },
    );
    let (rows, missing) = collect(&rx);
    assert!(!missing);
    assert!(notify.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(rows[0].text.len(), 1500);
    assert_eq!(rows[0].plugin_id(), plugin);
    assert!(!rows.iter().any(|r| r.text.contains("foreign")));
    let timeline = turns(&rows);
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].steps.len(), 2);
    let first = &timeline[0].steps[0];
    let last = &timeline[0].steps[1];
    assert_eq!(rows[first.result.unwrap()].text, "done-one");
    assert!(last.failed);
    assert!(!timeline[0].expanded_by_default());
    assert_eq!(
        reader
            .full(&rows[0])
            .recv_timeout(Duration::from_secs(6))
            .unwrap()
            .unwrap(),
        ask
    );
    let mut f = fs::OpenOptions::new().append(true).open(&a).unwrap();
    writeln!(f, "{}", json!({"role":"assistant","text":"appended"})).unwrap();
    drop(f);
    let (added, _) = collect(&rx);
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].text, "appended");
    // 文件纯追加后以前那条长消息仍可从真实位置取全。
    assert_eq!(
        reader
            .full(&rows[0])
            .recv_timeout(Duration::from_secs(6))
            .unwrap()
            .unwrap(),
        ask
    );
    // 更大的原地改写不能被误判成普通追加，旧偏移不得取到替代正文。
    let replacement = "new-".repeat(2400);
    put(
        &a,
        &[json!({"role":"user","text":replacement,"session":"a"})],
    );
    let (replaced, _) = collect(&rx);
    assert_eq!(replaced.len(), 1);
    assert!(replaced[0].text.starts_with("new-"));
    assert!(matches!(
        reader
            .full(&rows[0])
            .recv_timeout(Duration::from_secs(6))
            .unwrap(),
        Err(ingest::transcript::Error::Stale)
    ));
    let new = open(&mut reader, Some("b"));
    assert!(matches!(
        reader
            .full(&rows[0])
            .recv_timeout(Duration::from_secs(6))
            .unwrap(),
        Err(ingest::transcript::Error::Stale)
    ));
    let (sub, _) = collect(&new);
    assert_eq!(sub[0].text, "only-child");
    assert!(rx.recv_timeout(Duration::from_secs(2)).is_err());
    assert!(collect(&open(&mut reader, Some("gone"))).1);
    let (mixed, _) = collect(&open(&mut reader, Some("mixed")));
    assert_eq!(mixed.iter().filter(|r| r.message.is_some()).count(), 1);
    assert_eq!(
        mixed.iter().filter(|r| r.message.is_none()).count(),
        1,
        "不得再次列出有投影流的用量"
    );
    for s in [None, Some("usage")] {
        let (r, missing) = collect(&open(&mut reader, s));
        assert!(!missing);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].kind, K::Assistant);
        assert!(r[0].text.contains("10 Token") && r[0].text.contains("$0.100000"));
        assert!(r[0].message.is_none());
    }
    let only_plugin = reader.open(
        dbpath.clone(),
        data.clone(),
        Some("usage".into()),
        Some("other-sub-only".into()),
    );
    let (selected_child, _) = collect(&only_plugin);
    assert_eq!(
        selected_child.len(),
        1,
        "过滤后该插件仅有子代理，必须仍能打开"
    );
    assert_eq!(selected_child[0].plugin_id(), "other-sub-only");
    reader.release();
    drop(reader);
    drop(db);
}
