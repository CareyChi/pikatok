//! 会话打开时才使用的投影；扫描器不构造此类型，也不存储任何正文。
mod cache;
mod journal;
mod mapping;
mod metadata;
mod reader;
pub use cache::PreviewCache;
use plugin::{Manifest, MessageKind, Stream, StreamFormat};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

pub const PREVIEW_CHARS: usize = 1200;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("会话读取已取消")]
    Cancelled,
    #[error("日志已变更，请重新打开")]
    Stale,
    #[error("日志文件已不存在")]
    Missing,
    #[error("未获准读取此会话来源")]
    Scope,
    #[error("读取会话失败")]
    Invalid,
    #[error("会话来源超过读取上限")]
    TooLarge,
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            Self::Missing
        } else {
            Self::Invalid
        }
    }
}
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Invalid
    }
}
impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::Invalid
    }
}

type MetadataCheckpoint = Option<(u64, Arc<metadata::Values>)>;
#[derive(Clone)]
pub struct Source {
    manifest: Arc<Manifest>,
    stream_index: usize,
    order: Vec<usize>,
    metadata: metadata::Plan,
    metadata_state: Arc<Mutex<MetadataCheckpoint>>,
    projection: [u8; 32],
    root: PathBuf,
    path: PathBuf,
    relative: PathBuf,
    session: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    size: u64,
    modified: SystemTime,
}
impl Stamp {
    fn at(path: &Path) -> Result<Self, Error> {
        let m = fs::metadata(path)?;
        Ok(Self {
            size: m.len(),
            modified: m.modified()?,
        })
    }
}

#[derive(Clone, Debug)]
struct Origin {
    path: PathBuf,
    stamp: Stamp,
    wal: Option<Stamp>,
    session: String,
    stream: String,
    plugin: String,
    projection: [u8; 32],
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Position {
    Line(u64, [u8; 32]),
    Journal(Arc<journal::Entry>, [u8; 32]),
    Document(usize),
    Row(usize, [u8; 32]),
    Sibling,
}
#[derive(Clone, Debug)]
struct Pointer {
    origin: Arc<Origin>,
    position: Position,
    rule: usize,
    item: usize,
    context: Option<Arc<metadata::Values>>,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub kind: MessageKind,
    pub text: String,
    pub truncated: bool,
    pub chars: usize,
    /// 原始文本行数，不必为了显示计数恢复完整输出。
    pub lines: usize,
    pub tool_id: String,
    pub tool_name: String,
    pub tool_args: String,
    pub tool_summary: String,
    pub failed: bool,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
    pub added: Option<i64>,
    pub removed: Option<i64>,
    pub time: String,
    pub model: String,
    pub effort: String,
    pub injected: bool,
    pub turn: String,
    pointer: Pointer,
}
impl Message {
    /// 窗口缓存与在读页面不同：即使正在显示 1500/3000 字，切走后缓存仅保留统一短预览。
    pub fn compact_for_cache(&mut self) {
        if matches!(self.kind, MessageKind::User | MessageKind::Assistant) {
            mapping::clip(&mut self.text, PREVIEW_CHARS);
        }
    }
    pub fn needs_display_preview(&self) -> bool {
        matches!(self.kind, MessageKind::User | MessageKind::Assistant)
            && self.chars > PREVIEW_CHARS
            && self.text.chars().count() < self.display_len()
    }
    fn display_len(&self) -> usize {
        if self.chars > 3000 { 1500 } else { self.chars }
    }
    pub fn restore_display_preview(
        &mut self,
        source: &Source,
        cancel: &AtomicBool,
    ) -> Result<(), Error> {
        if self.needs_display_preview() {
            let mut text = full_text_cancelled(source, self, cancel)?;
            mapping::clip(&mut text, self.display_len());
            self.text = text;
        }
        Ok(())
    }
    pub fn resident_bytes(&self) -> usize {
        let o = &self.pointer.origin;
        // 保守地逐项计入共享位置；可能少缓存几条，但不会遗漏大型修订日志的补丁索引。
        let position = match &self.pointer.position {
            Position::Journal(e, _) => e.bytes(),
            _ => 0,
        };
        std::mem::size_of::<Self>()
            + std::mem::size_of::<Origin>()
            + o.path.as_os_str().len()
            + o.plugin.capacity()
            + o.session.capacity()
            + o.stream.capacity()
            + position
            + self.pointer.context.as_deref().map_or(0, metadata::bytes)
            + [
                &self.text,
                &self.tool_id,
                &self.tool_name,
                &self.tool_args,
                &self.tool_summary,
                &self.time,
                &self.model,
                &self.effort,
                &self.turn,
            ]
            .iter()
            .map(|s| s.capacity())
            .sum::<usize>()
    }
}

fn glob(pat: &str) -> Result<globset::GlobMatcher, Error> {
    Ok(globset::GlobBuilder::new(pat)
        .literal_separator(true)
        .build()
        .map_err(|_| Error::Scope)?
        .compile_matcher())
}
impl Source {
    /// root 必须是这个启用、已授权插件已解析的根目录。另核对流、完整 glob、排除规则与规范化后的实际路径。
    pub fn new(
        manifest: Arc<Manifest>,
        stream_id: &str,
        root: &Path,
        path: &Path,
        session: &str,
    ) -> Result<Self, Error> {
        let stream_index = manifest
            .stream
            .iter()
            .position(|s| s.id == stream_id)
            .ok_or(Error::Scope)?;
        let stream = &manifest.stream[stream_index];
        if !manifest.transcript.iter().any(|t| t.stream == stream_id) {
            return Err(Error::Scope);
        }
        let root = root.canonicalize()?;
        let path = path.canonicalize()?;
        let relative = if path == root {
            PathBuf::from(".")
        } else {
            path.strip_prefix(&root)
                .map_err(|_| Error::Scope)?
                .to_owned()
        };
        if !path.is_file()
            || !stream
                .globs
                .iter()
                .any(|g| glob(g).is_ok_and(|g| g.is_match(&relative)))
            || stream
                .exclude
                .iter()
                .flatten()
                .any(|g| glob(g).is_ok_and(|g| g.is_match(&relative)))
        {
            return Err(Error::Scope);
        }
        let priority = |k| match k {
            MessageKind::User => 0,
            MessageKind::Thinking => 1,
            MessageKind::ToolCall => 2,
            MessageKind::ToolResult => 3,
            MessageKind::Assistant => 4,
            MessageKind::Event => 5,
        };
        let order = manifest
            .transcript
            .iter()
            .map(|r| {
                if let Some(each) = &r.each {
                    manifest
                        .transcript
                        .iter()
                        .filter(|v| {
                            v.stream == r.stream
                                && v.each.as_ref().is_some_and(|e| e.path == each.path)
                        })
                        .map(|v| priority(v.kind))
                        .min()
                        .unwrap_or(priority(r.kind))
                } else {
                    priority(r.kind)
                }
            })
            .collect();
        // 只作为本进程内的识别值，不持久化；清单规则改了，即使文件版本没变也不能复用旧字段。
        use sha2::{Digest, Sha256};
        let metadata = metadata::Plan::new(stream, &manifest.transcript);
        let projection =
            Sha256::digest(format!("{:?}:{:?}", manifest.transcript, stream.rule).as_bytes())
                .into();
        Ok(Self {
            metadata,
            metadata_state: Arc::default(),
            projection,
            manifest,
            stream_index,
            order,
            root,
            path,
            relative,
            session: session.into(),
        })
    }
    fn stream(&self) -> &Stream {
        &self.manifest.stream[self.stream_index]
    }
    pub fn plugin_id(&self) -> &str {
        &self.manifest.plugin.id
    }
    pub fn session(&self) -> &str {
        &self.session
    }
    fn check(&self, path: &Path) -> Result<(), Error> {
        let actual = path.canonicalize()?;
        if actual != path || !actual.starts_with(&self.root) {
            return Err(Error::Scope);
        }
        Ok(())
    }
    fn rules(&self) -> impl Iterator<Item = (usize, &plugin::Transcript)> {
        self.manifest
            .transcript
            .iter()
            .enumerate()
            .filter(|(_, t)| t.stream == self.stream().id)
    }
    fn journal(&self) -> Option<&plugin::Journal> {
        self.rules().find_map(|(_, r)| r.journal.as_ref())
    }
    fn siblings(&self) -> Option<&str> {
        self.rules().find_map(|(_, r)| r.siblings.as_deref())
    }
    fn origin(&self, path: &Path) -> Result<Arc<Origin>, Error> {
        self.check(path)?;
        let wal = if matches!(self.stream().format, StreamFormat::Sqlite) {
            let mut p = path.as_os_str().to_owned();
            p.push("-wal");
            match Stamp::at(Path::new(&p)) {
                Ok(v) => Some(v),
                Err(Error::Missing) => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        Ok(Arc::new(Origin {
            path: path.to_path_buf(),
            stamp: Stamp::at(path)?,
            wal,
            session: self.session.clone(),
            stream: self.stream().id.clone(),
            plugin: self.manifest.plugin.id.clone(),
            projection: self.projection,
        }))
    }
    fn compressed(&self) -> bool {
        self.stream().compression.is_some()
            || self
                .path
                .extension()
                .is_some_and(|ext| ext == "zst" || ext == "zstd")
    }
    pub fn can_tail(&self) -> bool {
        matches!(self.stream().format, StreamFormat::Jsonl)
            && !self.compressed()
            && self.siblings().is_none()
            && self.journal().is_none()
    }
    /// 只采集文件元数据，检测追加、改写与 SQLite WAL。
    pub fn revision(&self) -> Result<Vec<(PathBuf, u64, SystemTime)>, Error> {
        let mut paths = vec![self.path.clone()];
        if self.siblings().is_some() {
            paths.extend(reader::sibling_paths(self)?);
        }
        let mut revision = Vec::new();
        for p in paths {
            let o = self.origin(&p)?;
            revision.push((p.clone(), o.stamp.size, o.stamp.modified));
            if let Some(w) = &o.wal {
                let mut wpath = p.as_os_str().to_owned();
                wpath.push("-wal");
                revision.push((wpath.into(), w.size, w.modified));
            }
        }
        Ok(revision)
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
}
fn check(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Acquire) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

/// 流式交付第一屏及后续批次；调用方在工作线程运行，通过有界通道交给 UI。
pub fn read(
    source: &Source,
    cancel: &AtomicBool,
    deliver: impl FnMut(Vec<Message>),
) -> Result<(), Error> {
    read_from(source, cancel, 0, deliver).map(|_| ())
}
/// 明文 JSONL 续读从上一批完整行的下一字节开始；截断、改写由调用方失效缓存并替换列表。
pub fn read_from(
    source: &Source,
    cancel: &AtomicBool,
    start: u64,
    mut deliver: impl FnMut(Vec<Message>),
) -> Result<u64, Error> {
    check(cancel)?;
    let mut batch = Vec::new();
    let mut delivered = false;
    let mut last = std::time::Instant::now();
    let active = source.metadata.active();
    let mut meta = if active && start > 0 {
        source
            .metadata_state
            .lock()
            .map_err(|_| Error::Invalid)?
            .as_ref()
            .filter(|(offset, _)| *offset == start)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    } else {
        Arc::default()
    };
    let end = reader::visit(source, cancel, start, None, &mut |value, origin, pos| {
        check(cancel)?;
        if active {
            source.metadata.observe(source, value, &mut meta);
            if source
                .metadata
                .session
                .as_ref()
                .and_then(|k| meta.get(k))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|s| s != source.session)
            {
                return Ok(());
            }
        }
        let mut projected = Vec::new();
        for (index, rule) in source.rules() {
            mapping::map(
                source,
                rule,
                value,
                active.then_some(meta.as_ref()),
                |item, scope| {
                    let pointer = Pointer {
                        origin: origin.clone(),
                        position: pos.clone(),
                        rule: index,
                        item,
                        context: active.then(|| meta.clone()),
                    };
                    if let Some(mut message) = mapping::project(rule, &scope, pointer, false) {
                        if active {
                            source.metadata.apply(&meta, &source.session, &mut message);
                        }
                        projected.push(((source.order[index], item, index), message));
                    }
                    Ok(())
                },
            )?;
        }
        // 同一原始消息的内容块保持数组原顺序；分字段来源按输入、过程、结果、最终回复显示。
        projected.sort_by_key(|p| p.0);
        for (_, message) in projected {
            batch.push(message);
            if !delivered || batch.len() >= 64 || last.elapsed().as_millis() >= 35 {
                deliver(std::mem::take(&mut batch));
                delivered = true;
                last = std::time::Instant::now();
                check(cancel)?;
            }
        }
        Ok(())
    })?;
    check(cancel)?;
    if active && source.can_tail() {
        *source.metadata_state.lock().map_err(|_| Error::Invalid)? = Some((end, meta));
    }
    if !batch.is_empty() {
        deliver(batch);
        check(cancel)?;
    }
    Ok(end)
}

/// 重新验证权限和文件版本。普通 JSONL 直接 seek；压缩文件定位到解压后偏移。
pub fn full_text(source: &Source, msg: &Message) -> Result<String, Error> {
    full_text_cancelled(source, msg, &AtomicBool::new(false))
}
pub fn full_text_cancelled(
    source: &Source,
    msg: &Message,
    cancel: &AtomicBool,
) -> Result<String, Error> {
    check(cancel)?;
    let pointer = &msg.pointer;
    let origin = &pointer.origin;
    if origin.session != source.session
        || origin.stream != source.stream().id
        || origin.plugin != source.manifest.plugin.id
        || origin.projection != source.projection
    {
        return Err(Error::Stale);
    }
    if source.siblings().is_none() && source.path != origin.path {
        return Err(Error::Stale);
    }
    let now = source.origin(&origin.path)?;
    let changed = now.stamp != origin.stamp || now.wal != origin.wal;
    if changed {
        // 追加不应使历史消息的展开按钮失效；重读后必须核对目标位置与内容指纹完全匹配。
        let allowed = match pointer.position {
            Position::Line(..) => now.stamp.size > origin.stamp.size && now.wal == origin.wal,
            Position::Journal(..) => now.stamp.size > origin.stamp.size && now.wal == origin.wal,
            Position::Row(..) => true,
            Position::Document(_) | Position::Sibling => false,
        };
        if !allowed {
            return Err(Error::Stale);
        }
    }
    let rule = source
        .manifest
        .transcript
        .get(pointer.rule)
        .filter(|r| r.stream == origin.stream)
        .ok_or(Error::Stale)?;
    let mut found = None;
    reader::visit(source, cancel, 0, Some(pointer), &mut |value, _, actual| {
        if actual != pointer.position {
            return Err(Error::Stale);
        }
        mapping::map(
            source,
            rule,
            value,
            pointer.context.as_deref(),
            |item, scope| {
                if item == pointer.item
                    && let Some(v) = mapping::project(rule, &scope, pointer.clone(), true)
                {
                    found = Some(if v.text.is_empty() {
                        v.tool_args
                    } else {
                        v.text
                    });
                }
                Ok(())
            },
        )
    })?;
    found.ok_or(Error::Stale)
}

#[cfg(test)]
mod full_text_active_tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::sync::atomic::AtomicUsize;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "pikatok-transcript-{tag}-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn journal_manifest() -> Arc<Manifest> {
        let toml = r#"
[plugin]
api_version = 1
id = "fictional-journal"
name = "Fictional Journal"
version = "1.0.0"
kind = "agent"

[[root]]
env = "FICTIONAL_JOURNAL_ROOT"

[[stream]]
id = "sessions"
globs = ["*.jsonl"]
format = "jsonl"
rule = []

[[transcript]]
stream = "sessions"
kind = "user"
when = [{ path = "/role", eq = "user" }]
text = { path = "/content" }
[transcript.journal]
key = "id"
patch = "patch"
updates = "updates"
remove = "remove"
rewind = "rewind"
fields = ["content"]

[[transcript]]
stream = "sessions"
kind = "assistant"
when = [{ path = "/role", eq = "assistant" }]
text = { path = "/content" }
"#;
        Arc::new(plugin::parse_manifest(toml).unwrap())
    }

    fn sqlite_manifest() -> Arc<Manifest> {
        let toml = r#"
[plugin]
api_version = 1
id = "fictional-sqlite"
name = "Fictional Sqlite"
version = "1.0.0"
kind = "agent"

[[root]]
env = "FICTIONAL_SQLITE_ROOT"

[[stream]]
id = "db"
globs = ["*.sqlite"]
format = "sqlite"
rule = []

[[transcript]]
stream = "db"
kind = "user"
query = "SELECT id, role, content FROM rows WHERE session_id = :session ORDER BY id"
when = [{ path = "/role", eq = "user" }]
text = { path = "/content" }

[[transcript]]
stream = "db"
kind = "assistant"
when = [{ path = "/role", eq = "assistant" }]
text = { path = "/content" }
"#;
        Arc::new(plugin::parse_manifest(toml).unwrap())
    }

    fn read_all(source: &Source) -> Vec<Message> {
        let mut out = Vec::new();
        read(source, &AtomicBool::new(false), |batch| out.extend(batch)).unwrap();
        out
    }

    #[test]
    fn journal_full_text_survives_unrelated_append_and_rejects_mutations() {
        let long_text = format!("{}M1-END", "alpha ".repeat(600));
        let line1 = format!(
            "{}\n",
            json!({"id": "m1", "role": "assistant", "content": long_text})
        );
        let line2 = format!(
            "{}\n",
            json!({"id": "m2", "role": "user", "content": "beta"})
        );
        let manifest = journal_manifest();

        // 1. 追加无关记录与对其他消息的补丁后仍能展开旧消息。
        {
            let dir = TempDir::new("journal-append");
            let file = dir.0.join("s.jsonl");
            fs::write(&file, format!("{line1}{line2}")).unwrap();
            let source = Source::new(manifest.clone(), "sessions", &dir.0, &file, "s1").unwrap();
            let msgs = read_all(&source);
            assert!(msgs[0].truncated);
            assert_eq!(full_text(&source, &msgs[0]).unwrap(), long_text);

            let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(
                f,
                "{}",
                json!({"id": "m3", "role": "user", "content": "gamma"})
            )
            .unwrap();
            writeln!(f, "{}", json!({"patch": {"id": "m2", "content": "beta-2"}})).unwrap();
            f.flush().unwrap();
            assert_eq!(full_text(&source, &msgs[0]).unwrap(), long_text);

            // 目标记录被追加补丁改写时返回 Stale。
            writeln!(
                f,
                "{}",
                json!({"patch": {"id": "m1", "content": "tampered"}})
            )
            .unwrap();
            f.flush().unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }

        // 2. 目标记录被 remove 补丁删除时返回 Stale。
        {
            let dir = TempDir::new("journal-remove");
            let file = dir.0.join("s.jsonl");
            fs::write(&file, format!("{line1}{line2}")).unwrap();
            let source = Source::new(manifest.clone(), "sessions", &dir.0, &file, "s1").unwrap();
            let msgs = read_all(&source);
            let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "{}", json!({"patch": {"remove": ["m1"]}})).unwrap();
            f.flush().unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }

        // 3. 目标记录被 rewind 删除时返回 Stale。
        {
            let dir = TempDir::new("journal-rewind");
            let file = dir.0.join("s.jsonl");
            fs::write(&file, format!("{line1}{line2}")).unwrap();
            let source = Source::new(manifest.clone(), "sessions", &dir.0, &file, "s1").unwrap();
            let msgs = read_all(&source);
            let mut f = fs::OpenOptions::new().append(true).open(&file).unwrap();
            writeln!(f, "{}", json!({"rewind": "m1"})).unwrap();
            f.flush().unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }

        // 4. 目标记录被原地改写（文件变长）时返回 Stale。
        {
            let dir = TempDir::new("journal-rewrite");
            let file = dir.0.join("s.jsonl");
            fs::write(&file, format!("{line1}{line2}")).unwrap();
            let source = Source::new(manifest.clone(), "sessions", &dir.0, &file, "s1").unwrap();
            let msgs = read_all(&source);
            let tampered = format!("{}TAMPERED", "omega ".repeat(400));
            let new_line1 = format!(
                "{}\n",
                json!({"id": "m1", "role": "assistant", "content": tampered})
            );
            fs::write(&file, format!("{new_line1}{line2}")).unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }

        // 5. 前面插入行时返回 Stale 而不是错误内容。
        {
            let dir = TempDir::new("journal-prepend");
            let file = dir.0.join("s.jsonl");
            fs::write(&file, format!("{line1}{line2}")).unwrap();
            let source = Source::new(manifest, "sessions", &dir.0, &file, "s1").unwrap();
            let msgs = read_all(&source);
            let line0 = format!(
                "{}\n",
                json!({"id": "m0", "role": "user", "content": "prepended"})
            );
            fs::write(&file, format!("{line0}{line1}{line2}")).unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }
    }

    #[test]
    fn sqlite_full_text_survives_unrelated_append_and_rejects_mutations() {
        let long_text = format!("{}R10-END", "alpha ".repeat(600));
        let manifest = sqlite_manifest();

        let setup = |tag: &str| {
            let dir = TempDir::new(tag);
            let file = dir.0.join("state.sqlite");
            let db = rusqlite::Connection::open(&file).unwrap();
            db.execute_batch(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE rows (id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT);",
            )
            .unwrap();
            db.execute(
                "INSERT INTO rows (id, session_id, role, content) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![10i64, "s1", "assistant", &long_text],
            )
            .unwrap();
            db.execute(
                "INSERT INTO rows (id, session_id, role, content) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![20i64, "s1", "user", "beta"],
            )
            .unwrap();
            let source = Source::new(manifest.clone(), "db", &dir.0, &file, "s1").unwrap();
            let msgs = read_all(&source);
            assert!(msgs[0].truncated);
            assert_eq!(full_text(&source, &msgs[0]).unwrap(), long_text);
            (dir, db, source, msgs)
        };

        // 1. WAL 追加无关记录与 checkpoint 后仍能展开旧消息；改写目标行后返回 Stale。
        {
            let (_dir, db, source, msgs) = setup("sqlite-append");
            db.execute(
                "INSERT INTO rows (id, session_id, role, content) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![30i64, "s1", "user", "gamma"],
            )
            .unwrap();
            assert_eq!(full_text(&source, &msgs[0]).unwrap(), long_text);

            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
            assert_eq!(full_text(&source, &msgs[0]).unwrap(), long_text);

            db.execute("UPDATE rows SET content = 'tampered' WHERE id = 10", [])
                .unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }

        // 2. 删除目标行后返回 Stale。
        {
            let (_dir, db, source, msgs) = setup("sqlite-delete");
            db.execute("DELETE FROM rows WHERE id = 10", []).unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }

        // 3. 前面插入行导致序号偏移时返回 Stale 而不是返回新插入行内容。
        {
            let (_dir, db, source, msgs) = setup("sqlite-prepend");
            db.execute(
                "INSERT INTO rows (id, session_id, role, content) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![5i64, "s1", "user", "prepended"],
            )
            .unwrap();
            assert!(matches!(full_text(&source, &msgs[0]), Err(Error::Stale)));
        }
    }
}
