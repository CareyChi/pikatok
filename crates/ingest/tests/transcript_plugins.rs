//! 内置会话投影的完全虚构样本；不使用已有的客户端、账户、路径或对话。
use ingest::transcript::{Source, read};
use plugin::MessageKind as K;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
#[derive(Default)]
struct Out {
    msgs: Vec<(K, String, String)>,
}
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pik-transcript-fixture-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}
fn loaded(id: &str) -> Arc<plugin::Manifest> {
    let file = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../plugins")
        .join(id)
        .join("plugin.toml");
    Arc::new(plugin::parse_manifest(&fs::read_to_string(file).unwrap()).unwrap())
}
fn parse(id: &str, stream: &str, root: &Path, path: &Path) -> Out {
    let s = Source::new(loaded(id), stream, root, path, "fictional").unwrap();
    let mut out = Out::default();
    read(&s, &AtomicBool::new(false), |v| {
        for m in v {
            if !m.text.is_empty() {
                assert_eq!(
                    ingest::transcript::full_text(&s, &m).unwrap(),
                    m.text,
                    "本样本全文应从对应的文档/行/修订位置取回"
                );
            }
            out.msgs.push((m.kind, m.text, m.tool_name));
        }
    })
    .unwrap();
    out
}
fn check(o: &Out, id: &str) {
    assert!(
        o.msgs.iter().any(|m| m.0 == K::User && m.1 == "question"),
        "{id}: missing user"
    );
    assert!(
        o.msgs
            .iter()
            .any(|m| m.0 == K::Assistant && m.1 == "answer"),
        "{id}: missing answer"
    );
    assert!(
        !o.msgs.iter().any(|m| m.1.contains("forbidden-")),
        "{id}: injected ciphertext/requests must not be rendered"
    );
}
fn jsonlines(id: &str, s: &str, path: &str, rows: &[Value]) -> Out {
    let dir = Temp::new();
    let fp = dir.0.join(path);
    fs::create_dir_all(fp.parent().unwrap()).unwrap();
    let data = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
    let data = if path.ends_with(".zst") || path.ends_with(".zstd") {
        zstd::stream::encode_all(data.as_bytes(), 1).unwrap()
    } else {
        data.into_bytes()
    };
    fs::write(&fp, data).unwrap();
    let out = parse(id, s, &dir.0, &fp);
    check(&out, id);
    if id != "gemini-cli" {
        assert!(
            out.msgs.iter().any(|m| m.0 == K::ToolCall && m.2 == "demo"),
            "{id}: 缺少声明的调用"
        );
        assert!(
            out.msgs
                .iter()
                .any(|m| m.0 == K::ToolResult && m.1 == "result"),
            "{id}: 缺少对应输出"
        );
    }
    out
}
#[test]
fn fictional_jsonl_mappings() {
    let a = [
        json!({"type":"user","message":{"role":"user","content":"question"}}),
        json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"visible-summary","signature":"forbidden-signature"},{"type":"tool_use","id":"c","name":"demo","input":{"test":true}},{"type":"text","text":"answer"}]}}),
        json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"result"}]}}),
    ];
    for id in ["claude-code", "qoder-cn"] {
        let o = jsonlines(id, "sessions", "projects/sample/fixture.jsonl", &a);
        assert!(o.msgs.iter().any(|m| m.0 == K::ToolCall && m.2 == "demo"));
    }
    let codex = [
        json!({"type":"event_msg","payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"text","text":"question"}]}}}),
        json!({"type":"response_item","payload":{"type":"reasoning","summary":[],"encrypted_content":"forbidden-cipher"}}),
        json!({"type":"response_item","payload":{"type":"function_call","name":"demo","call_id":"c","arguments":"{}"}}),
        json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"result"}}),
        json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}),
    ];
    for (s, p) in [
        ("plain", "sessions/test/rollout-sample.jsonl"),
        ("zstd", "sessions/test/rollout-sample.jsonl.zst"),
    ] {
        let o = jsonlines("codex", s, p, &codex);
        assert_eq!(o.msgs[1].1, "");
    }
    for id in ["box-agent", "raccoon-work"] {
        let o = jsonlines(
            id,
            "sessions",
            "sample.jsonl",
            &[
                json!({"event":"turn.input","data":{"content":"question"}}),
                json!({"event":"llm.request","data":{"messages":["forbidden-wire-replay"]}}),
                json!({"event":"tool.request","tool_call_id":"c","data":{"tool_name":"demo","arguments":{"name":"sample"}}}),
                json!({"event":"tool.response","tool_call_id":"c","data":{"tool_name":"demo","content":"result","success":true}}),
                json!({"event":"turn.output","data":{"content":"answer"}}),
            ],
        );
        assert_eq!(o.msgs.len(), 4);
    }
    jsonlines(
        "antigravity",
        "transcript",
        "fictional/.system_generated/logs/transcript_full.jsonl",
        &[
            json!({"type":"USER_INPUT","content":"question"}),
            json!({"type":"PLANNER_RESPONSE","tool_calls":[{"name":"demo","args":{}}]}),
            json!({"type":"GENERIC","content":"result","exit_code":0}),
            json!({"type":"PLANNER_RESPONSE","content":"answer"}),
        ],
    );
    for id in ["workbuddy", "codebuddy"] {
        let rows = [
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"question"}]}),
            json!({"type":"function_call","name":"demo","callId":"c","arguments":"{}"}),
            json!({"type":"function_call_result","callId":"c","output":[{"type":"text","text":"result"}]}),
            json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}),
        ];
        for (s, p) in [
            ("sessions", "projects/x/fictional.jsonl"),
            ("subagents", "projects/x/y/subagents/fictional.jsonl"),
        ] {
            jsonlines(id, s, p, &rows);
        }
    }
    jsonlines(
        "pi",
        "sessions",
        "x/sample.jsonl",
        &[
            json!({"type":"message","message":{"role":"user","content":[{"type":"text","text":"question"}]}}),
            json!({"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"demo","arguments":{},"id":"c"},{"type":"text","text":"answer"}]}}),
            json!({"type":"message","message":{"role":"toolResult","toolCallId":"c","content":"result"}}),
        ],
    );
    jsonlines(
        "kimi-code",
        "wire",
        "sessions/x/fictional/agents/main/wire.jsonl",
        &[
            json!({"type":"context.append_message","message":{"role":"user","content":"forbidden-wire-replay"}}),
            json!({"type":"agent.message.appended","message":{"message":{"role":"user","content":[{"type":"text","text":"question"}]}}}),
            json!({"type":"agent.message.appended","message":{"message":{"role":"assistant","content":[{"type":"text","text":"answer"}],"toolCalls":[{"id":"c","name":"demo","arguments":"{}"}]}}}),
            json!({"type":"agent.message.appended","message":{"message":{"role":"tool","toolCallId":"c","content":"result"}}}),
        ],
    );
    jsonlines(
        "deepseek-harness",
        "sessions",
        "sessions/x/y/session.v4.jsonl.zstd",
        &[
            json!({"type":"user/message","data":{"content":[{"type":"text","text":"question"}]}}),
            json!({"type":"tool/call","data":{"callId":"c","name":"demo","arguments":{}}}),
            json!({"type":"tool/result","data":{"message":{"toolCallId":"c","content":[{"type":"text","text":"result"}]}}}),
            json!({"type":"assistant/message","data":{"message":{"content":[{"type":"text","text":"answer"}]}}}),
        ],
    );
}
#[test]
fn fictional_document_and_separate_message_files() {
    let g = [
        json!({"type":"user","content":"question"}),
        json!({"type":"gemini","model":"fake","content":[{"text":"answer"}],"thoughts":[{"subject":"visible-summary"}],"toolCalls":[{"id":"c","name":"demo","args":{},"status":"success","result":[{"functionResponse":{"response":{"output":"result"}}}]}]}),
    ];
    let o = jsonlines("gemini-cli", "sessions", "tmp/x/chats/session-1.jsonl", &g);
    assert!(
        o.msgs
            .iter()
            .any(|i| i.0 == K::ToolResult && i.1 == "result")
    );
    let dir = Temp::new();
    let p = dir.0.join("tmp/x/chats/session-1.json");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, json!({"messages":g}).to_string()).unwrap();
    check(
        &parse("gemini-cli", "sessions-legacy", &dir.0, &p),
        "gemini-legacy",
    );
    let dir = Temp::new();
    let p = dir
        .0
        .join("Data/extension/history/sample/fictional/index.json");
    let parent = p.parent().unwrap();
    fs::create_dir_all(parent.join("messages")).unwrap();
    fs::write(&p, r#"{"requests":[]}"#).unwrap();
    for (name, role, text, when) in [
        ("z", "user", "question", "01"),
        ("a", "assistant", "answer", "02"),
    ] {
        fs::write(
            parent.join(format!("messages/{name}.json")),
            json!({"message":text,"role":role,"createdAt":when}).to_string(),
        )
        .unwrap();
    }
    let o = parse("codebuddy-ide", "history", &dir.0, &p);
    check(&o, "ide");
    assert_eq!(o.msgs[0].0, K::User);
}
#[test]
fn sqlite_plugins_use_session_binding_no_crosstalk() {
    let dir = Temp::new();
    let path = dir.0.join("v2/sqlite/runtime-state.sqlite");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE local_runtime_message_rows (id INTEGER PRIMARY KEY,session_id,role,turn_id,created_at_ms,data_json)").unwrap();
    for (s, k, t) in [
        ("fictional", "user", "question"),
        ("other", "user", "forbidden-other-session"),
        ("fictional", "assistant", "answer"),
    ] {
        db.execute("INSERT INTO local_runtime_message_rows(session_id,role,turn_id,created_at_ms,data_json)VALUES (?1,?2,'turn',1000,?3)",(s,k,json!({"msg_content":t}).to_string())).unwrap();
    }
    drop(db);
    check(&parse("mcode", "token-usage", &dir.0, &path), "mcode");
    let p = dir.0.join("opencode.db");
    let db = rusqlite::Connection::open(&p).unwrap();
    db.execute_batch("CREATE TABLE session_message(id INTEGER PRIMARY KEY,session_id,type,seq,time_created,data)").unwrap();
    for (s, k, seq, data) in [
        ("fictional", "user", 1, json!({"text":"question"})),
        (
            "other",
            "user",
            2,
            json!({"text":"forbidden-other-session"}),
        ),
        (
            "fictional",
            "assistant",
            3,
            json!({"content":[{"type":"text","text":"answer"}]}),
        ),
    ] {
        db.execute("INSERT INTO session_message(session_id,type,seq,time_created,data)VALUES (?1,?2,?3,1000,?4)",(s,k,seq,data.to_string())).unwrap();
    }
    drop(db);
    check(&parse("opencode", "session-messages", &p, &p), "opencode");
}

#[test]
fn versioned_messages_replace_patch_and_rewind_without_replaying_private_stale_text() {
    let rows = [
        json!({"sessionId":"fictional","projectHash":"fixture"}),
        json!({"id":"user","type":"user","content":"forbidden-old-user"}),
        json!({"id":"reply","type":"gemini","content":"forbidden-old-reply","toolCalls":[{"id":"cmd","name":"demo","args":{},"status":"success","resultDisplay":"forbidden-old-output"}]}),
        json!({"id":"reply","type":"gemini","content":"draft","toolCalls":[{"id":"cmd","name":"demo","args":{},"status":"success"}]}),
        json!({"id":"deleted","type":"user","content":"forbidden-deleted"}),
        json!({"id":"rewind","type":"user","content":"forbidden-old-branch"}),
        json!({"$rewindTo":"rewind"}),
        json!({"$set":{"summary":"forbidden-metadata"}}),
        json!({"$patch":{"id":"user","content":"question","removeIds":["deleted"],"updates":[{"id":"reply","content":"answer","toolCalls":[{"id":"cmd","result":[{"functionResponse":{"response":{"output":"result"}}}]}]}]}}),
    ];
    let o = jsonlines(
        "gemini-cli",
        "sessions",
        "tmp/x/chats/session-1.jsonl",
        &rows,
    );
    assert_eq!(o.msgs.iter().filter(|m| m.0 == K::User).count(), 1);
    assert_eq!(o.msgs.iter().filter(|m| m.0 == K::Assistant).count(), 1);
    assert!(
        o.msgs
            .iter()
            .any(|m| m.0 == K::ToolResult && m.1 == "result")
    );
}

#[test]
fn journal_snapshot_replaces_old_rows_and_explicit_order_moves_existing_records() {
    let rows = [
        json!({"sessionId":"fictional","projectHash":"fixture","messages":[{"id":"old","type":"user","content":"forbidden-old-header"}]}),
        json!({"id":"old2","type":"gemini","content":"forbidden-old-answer"}),
        json!({"$set":{"messages":[{"id":"b","type":"gemini","content":"temporary"},{"id":"a","type":"user","content":"question"}]}}),
        json!({"$patch":{"updates":[{"id":"b","content":"answer"}],"orderIds":["a","b","b","unused"]}}),
    ];
    let o = jsonlines(
        "gemini-cli",
        "sessions",
        "tmp/x/chats/session-1.jsonl",
        &rows,
    );
    assert_eq!(
        o.msgs
            .iter()
            .map(|m| (m.0, m.1.as_str()))
            .collect::<Vec<_>>(),
        [(K::User, "question"), (K::Assistant, "answer")]
    );
}

#[test]
fn uniform_metadata_and_original_line_count_survive_short_previews() {
    let manifest = r#"[plugin]
api_version=1
id="fictional-annotation"
name="Fictional"
version="1.0.0"
kind="agent"
[[root]]
path="{home}/fictional"
[[stream]]
id="records"
globs=["*.jsonl"]
format="jsonl"
rule=[]
[[transcript]]
stream="records"
kind="tool_result"
text={path="/output"}
tool_id={path="/id"}
tool_name={path="/tool"}
tool_args={path="/args"}
tool_summary={path="/summary"}
failed={path="/failure"}
exit_code={path="/exit"}
duration_ms={path="/duration"}
added={path="/added"}
removed={path="/removed"}
time={path="/time"}
model={path="/model"}
effort={path="/effort"}
injected={path="/injected"}
turn={path="/turn"}
"#;
    let dir = Temp::new();
    let path = dir.0.join("fictional.jsonl");
    let body = "synthetic\n".repeat(400);
    let row = json!({"output":body,"id":"test","tool":"sample","args":{"x":1},"summary":"fictional","failure":false,"exit":3,"duration":5,"added":7,"removed":2,"time":"fictional-time","model":"fictional-model","effort":"high","injected":true,"turn":"one"});
    fs::write(&path, format!("{row}\n")).unwrap();
    let s = Source::new(
        Arc::new(plugin::parse_manifest(manifest).unwrap()),
        "records",
        &dir.0,
        &path,
        "fictional",
    )
    .unwrap();
    let mut got = vec![];
    read(&s, &AtomicBool::new(false), |v| got.extend(v)).unwrap();
    assert_eq!(got.len(), 1);
    let m = &got[0];
    assert_eq!((m.lines, m.chars), (400, body.chars().count()));
    assert_eq!(m.text.chars().count(), ingest::transcript::PREVIEW_CHARS);
    assert!(m.failed && m.injected && m.truncated);
    assert_eq!(
        (m.exit_code, m.duration_ms, m.added, m.removed),
        (Some(3), Some(5), Some(7), Some(2))
    );
    assert_eq!(
        (&*m.tool_id, &*m.tool_name, &*m.tool_args, &*m.tool_summary),
        ("test", "sample", r#"{"x":1}"#, "fictional")
    );
    assert_eq!(
        (&*m.time, &*m.model, &*m.effort, &*m.turn),
        ("fictional-time", "fictional-model", "high", "one")
    );
    assert_eq!(ingest::transcript::full_text(&s, m).unwrap(), body);
}

#[test]
fn hot_cache_keeps_only_1200_chars_and_refuses_changed_projection_at_the_same_path() {
    use ingest::transcript::{Error, PreviewCache, full_text};
    let dir = Temp::new();
    let path = dir.0.join("fixture.jsonl");
    let short = "界".repeat(2200);
    let long = "白".repeat(4900);
    fs::write(
        &path,
        [
            json!({"old":short,"new":"altered"}),
            json!({"old":long,"new":"else"}),
        ]
        .map(|r| format!("{r}\n"))
        .concat(),
    )
    .unwrap();
    let make = |key: &str| {
        let raw = format!(
            r#"[plugin]
api_version=1
id="fictional-cache"
name="Fictional"
version="1.0.0"
kind="agent"
[[root]]
path="{{home}}/fictional"
[[stream]]
id="records"
globs=["*.jsonl"]
format="jsonl"
rule=[]
[[transcript]]
stream="records"
kind="assistant"
text={{path="/{key}"}}
"#
        );
        Source::new(
            Arc::new(plugin::parse_manifest(&raw).unwrap()),
            "records",
            &dir.0,
            &path,
            "fictional",
        )
        .unwrap()
    };
    let source = make("old");
    let mut cold = Vec::new();
    let cancel = AtomicBool::new(false);
    read(&source, &cancel, |v| cold.extend(v)).unwrap();
    assert_eq!(
        cold.iter()
            .map(|m| m.text.chars().count())
            .collect::<Vec<_>>(),
        [2200, 1500]
    );
    let mut cache = PreviewCache::default();
    cache.insert(&source, Arc::new(cold));
    let mut hot = cache.get(&source).unwrap().as_ref().clone();
    assert!(
        hot.iter()
            .all(|m| m.text.chars().count() == 1200 && m.needs_display_preview())
    );
    let changed = make("new");
    assert!(cache.get(&changed).is_none());
    assert!(matches!(full_text(&changed, &hot[0]), Err(Error::Stale)));
    for m in &mut hot {
        m.restore_display_preview(&source, &cancel).unwrap();
    }
    assert_eq!(hot[0].text, short);
    assert_eq!(hot[1].text.chars().count(), 1500);
    assert!(hot[1].truncated);
    assert_eq!(full_text(&source, &hot[1]).unwrap(), long);
}

fn turn_manifest() -> Arc<plugin::Manifest> {
    loaded("codex")
}

#[test]
fn transcript_session_only_context_isolates_messages() {
    let mut manifest = turn_manifest();
    for stream in &mut Arc::make_mut(&mut manifest).stream {
        // 虚构多会话流，每条会话头都更新当前会话。
        for rule in &mut stream.rule {
            if rule.set.as_ref().is_some_and(|s| s.contains_key("session")) {
                rule.when.as_mut().unwrap().retain(|c| c.ctx.is_none());
            }
        }
        for emit in stream.rule.iter_mut().filter_map(|r| r.emit.as_mut()) {
            emit.model = None;
            emit.effort = None;
        }
    }
    let dir = Temp::new();
    let path = dir.0.join("sessions/example/rollout-fictional.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut lines = String::new();
    for id in ["A", "B"] {
        let header = json!({"type":"session_meta","payload":{"id":id}});
        let message = json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":id}]}});
        lines.push_str(&format!("{header}\n{message}\n"));
    }
    fs::write(&path, lines).unwrap();
    let src = Source::new(manifest, "plain", &dir.0, &path, "A").unwrap();
    let mut out = vec![];
    read(&src, &AtomicBool::new(false), |v| out.extend(v)).unwrap();
    assert_eq!(out.iter().map(|m| &*m.text).collect::<Vec<_>>(), ["A"]);
}

#[test]
fn a_turn_inherits_only_its_declared_model_and_effort_and_keeps_them_on_append() {
    use ingest::transcript::{PreviewCache, read_from};
    use std::io::Write;
    let dir = Temp::new();
    let path = dir.0.join("sessions/example/rollout-fictional.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let response = |t: &str| json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":t}]}});
    let rows = [
        json!({"type":"session_meta","payload":{"id":"fictional","cwd":"irrelevant-metadata"}}),
        json!({"type":"turn_context","payload":{"model":"model-one","effort":"high"}}),
        response("first"),
        json!({"type":"turn_context","payload":{"model":"model-two","collaboration_mode":{"settings":{"reasoning_effort":"low"}}}}),
        response("second"),
    ];
    fs::write(
        &path,
        rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
    let manifest = turn_manifest();
    let new = |session| Source::new(manifest.clone(), "plain", &dir.0, &path, session).unwrap();
    let src = new("fictional");
    let stop = AtomicBool::new(false);
    let mut out = vec![];
    let offset = read_from(&src, &stop, 0, |v| out.extend(v)).unwrap();
    assert_eq!(
        out.iter()
            .map(|m| (&*m.text, &*m.model, &*m.effort))
            .collect::<Vec<_>>(),
        [
            ("first", "model-one", "high"),
            ("second", "model-two", "low")
        ]
    );
    let mut cache = PreviewCache::default();
    cache.insert(&src, Arc::new(out));
    let reopened = new("fictional");
    assert!(cache.get(&reopened).is_some());
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    for r in [
        response("continued"),
        json!({"type":"turn_context","payload":{"model":"model-three"}}),
        response("third"),
    ] {
        writeln!(file, "{r}").unwrap();
    }
    drop(file);
    let mut out = vec![];
    read_from(&reopened, &stop, offset, |v| out.extend(v)).unwrap();
    assert_eq!(
        out.iter()
            .map(|m| (&*m.model, &*m.effort))
            .collect::<Vec<_>>(),
        [("model-two", "low"), ("model-three", "")]
    );
    read(&new("different"), &stop, |_| {
        panic!("不得交付其他会话的内容")
    })
    .unwrap();
}

#[test]
fn built_in_turn_effort_comes_from_the_actual_assistant_request() {
    let check =
        |plugin: &str, stream: &str, rel: &str, rows: Vec<Value>, expected: &[(&str, &str)]| {
            let dir = Temp::new();
            let path = dir.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                &path,
                rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
            )
            .unwrap();
            let source = Source::new(loaded(plugin), stream, &dir.0, &path, "fictional").unwrap();
            let mut result = Vec::new();
            read(&source, &AtomicBool::new(false), |batch| {
                result.extend(batch.into_iter().filter(|m| m.kind == K::Assistant));
            })
            .unwrap();
            assert_eq!(
                result
                    .iter()
                    .map(|m| (m.model.as_str(), m.effort.as_str()))
                    .collect::<Vec<_>>(),
                expected,
                "{plugin}"
            );
        };
    check(
        "antigravity",
        "transcript",
        "fictional/.system_generated/logs/transcript_full.jsonl",
        vec![
            json!({"type":"PLANNER_RESPONSE","content":"one","model":"gemini-helium-medium"}),
            json!({"type":"PLANNER_RESPONSE","content":"two","model":"fictional-model"}),
            json!({"type":"PLANNER_RESPONSE","content":"three","model":"gemini-helium-high"}),
        ],
        &[
            ("gemini-helium", "medium"),
            ("fictional-model", ""),
            ("gemini-helium", "high"),
        ],
    );

    let kimi = |text: &str, model: &str| {
        json!({"type":"agent.message.appended","message":{
        "message":{"role":"assistant","content":[{"type":"text","text":text}]},
        "meta":{"model":{"model":model}}}})
    };
    check(
        "kimi-code",
        "wire",
        "sessions/project/fictional/agents/main/wire.jsonl",
        vec![
            json!({"type":"profile.bind","thinkingEffort":"medium"}),
            json!({"type":"llm.request","model":"model-one","thinkingEffort":"high"}),
            kimi("first", "model-one"),
            json!({"type":"llm.request","model":"model-two"}),
            kimi("second", "model-two"),
            json!({"type":"profile.bind"}),
            json!({"type":"llm.request","model":"model-three"}),
            kimi("third", "model-three"),
        ],
        &[
            ("model-one", "high"),
            ("model-two", "medium"),
            ("model-three", ""),
        ],
    );

    let deep = |text: &str, model: &str| {
        json!({"type":"assistant/message","data":{"message":{
        "source":{"model":model},"content":[{"type":"text","text":text}]}}})
    };
    check(
        "deepseek-harness",
        "sessions",
        "sessions/project/fictional/session.v4.jsonl",
        vec![
            json!({"type":"request/header","data":{"header":{"config":{"reasoningEffort":"medium"}}}}),
            deep("first", "model-one"),
            json!({"type":"model/selection","data":{"reasoningEffort":"high"}}),
            deep("second", "model-two"),
            json!({"type":"model/selection","data":{}}),
            deep("third", "model-three"),
        ],
        &[
            ("model-one", "medium"),
            ("model-two", "high"),
            ("model-three", "medium"),
        ],
    );

    let pi = |text: &str, effort: Option<&str>| {
        json!({"type":"message","message":{
        "role":"assistant","model":"fictional-model","thinkingLevel":effort,
        "content":[{"type":"text","text":text}]}})
    };
    check(
        "pi",
        "sessions",
        "project/fictional.jsonl",
        vec![
            json!({"type":"thinking_level_change","thinkingLevel":"high"}),
            pi("inherited", None),
            pi("direct", Some("low")),
        ],
        &[("fictional-model", "high"), ("fictional-model", "low")],
    );
}

#[test]
fn builtin_discovery_follows_relocated_client_storage() {
    let tmp = Temp::new();
    let home = &tmp.0;
    let fixture = |name: &str, bytes: &[u8]| {
        let path = home.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::canonicalize(path).unwrap()
    };
    fixture(
        ".claude/settings.json",
        br#"{"env":{"CLAUDE_CONFIG_DIR":"~/archive"}}"#,
    );
    fixture("agent/config.toml", b"sqlite_home = 'db'\n");
    fixture("pi-profile/settings.json", br#"{"sessionDir":"~/pi-log"}"#);
    fixture(".claude/projects/p/old.jsonl", b"");
    let expected = [
        ("claude-code", fixture("archive/projects/p/new.jsonl", b"")),
        ("codex", fixture("agent/db/state_9.sqlite", b"")),
        ("codex", fixture("agent/sessions/p/rollout-demo.jsonl", b"")),
        ("pi", fixture("pi-log/p/new.jsonl", b"")),
    ];
    // pi 的设置优先于该配置目录自己的 sessions。
    fixture("pi-profile/sessions/p/skipped.jsonl", b"");

    let manifests = [
        (
            "claude-code",
            include_str!("../../../plugins/claude-code/plugin.toml"),
        ),
        ("codex", include_str!("../../../plugins/codex/plugin.toml")),
        ("pi", include_str!("../../../plugins/pi/plugin.toml")),
    ];
    let builtins = manifests.map(|(directory, manifest)| plugin::BuiltinPlugin {
        directory,
        manifest,
    });
    let mut plugins = plugin::load_plugins(
        &builtins,
        &home.join("plugins"),
        &plugin::HostInfo {
            api_version: 1,
            version: "0.1.0".parse().unwrap(),
            other_ids: vec![],
        },
        &[],
    )
    .unwrap();
    plugin::enable_explicit_builtins(&mut plugins, &[]);
    let env = plugin::Environment {
        home: home.clone(),
        config: None,
        data: None,
        local_data: None,
        cache: None,
        platform: plugin::OperatingSystem::Windows,
        variables: [
            (
                "CODEX_HOME".into(),
                home.join("agent").to_str().unwrap().into(),
            ),
            (
                "PI_CODING_AGENT_DIR".into(),
                home.join("pi-profile").to_str().unwrap().into(),
            ),
        ]
        .into(),
        persisted: None,
    };
    let discovery = ingest::Discovery::new(&plugins, &env, &Default::default()).unwrap();
    let mut observed: Vec<_> = discovery
        .list_files()
        .unwrap()
        .into_iter()
        .map(|f| (f.plugin_id, fs::canonicalize(f.path).unwrap()))
        .collect();
    assert!(discovery.take_errors().is_empty());
    observed.sort();
    let mut expected = expected.map(|(id, path)| (id.to_string(), path));
    expected.sort();
    assert_eq!(observed, expected);
}
