//! 打开窗口后才启动的只读会话任务；正文不进入日志、网络或用量写入通道。
mod fold;
use crossbeam_channel::{Receiver, SendTimeoutError, Sender, bounded};
pub use fold::{Step, Turn, turns};
use ingest::transcript::{self, Error, Message, PreviewCache, Source};
use plugin::{Environment, MessageKind, PluginStatus, UserRoot};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Clone)]
pub struct Item {
    pub kind: MessageKind,
    pub text: String,
    pub time: String,
    pub model: String,
    /// 来源位置及工具元数据；正文只存放在 text，不在 UI 模型内复制两遍。
    pub message: Option<Message>,
    source: Option<Arc<Source>>,
    plugin_id: String,
    generation: u64,
}
impl Item {
    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }
    pub fn fictional(kind: MessageKind, text: impl Into<String>) -> Self {
        Self {
            kind,
            text: text.into(),
            time: String::new(),
            model: String::new(),
            message: None,
            source: None,
            plugin_id: String::new(),
            generation: 0,
        }
    }
    fn from_message(s: &Arc<Source>, mut m: Message, generation: u64) -> Self {
        Self {
            kind: m.kind,
            text: std::mem::take(&mut m.text),
            time: m.time.clone(),
            model: m.model.clone(),
            message: Some(m),
            source: Some(s.clone()),
            plugin_id: s.plugin_id().to_owned(),
            generation,
        }
    }
}
pub enum Event {
    Batch(Vec<Item>),
    Replace,
    Ready,
    Missing,
    Failed,
}
#[derive(Default)]
pub struct Reader {
    generation: u64,
    cancel: Option<Arc<AtomicBool>>,
    cache: Arc<Mutex<PreviewCache>>,
}
impl Drop for Reader {
    fn drop(&mut self) {
        self.close();
    }
}
impl Reader {
    pub fn open(
        &mut self,
        db_path: PathBuf,
        data_dir: PathBuf,
        session: Option<String>,
        plugin: Option<String>,
    ) -> Receiver<Event> {
        self.open_notified(db_path, data_dir, session, plugin, || {})
    }
    pub fn open_notified(
        &mut self,
        db_path: PathBuf,
        data_dir: PathBuf,
        session: Option<String>,
        plugin: Option<String>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Receiver<Event> {
        self.close();
        self.generation = self.generation.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        let (tx, rx) = bounded(8);
        let job = Job {
            db: db_path,
            data_dir,
            session,
            plugin,
            cancel,
            tx,
            cache: self.cache.clone(),
            notify: Box::new(notify),
            generation: self.generation,
        };
        std::thread::spawn(move || match job.run() {
            Ok(()) | Err(Error::Cancelled) => (),
            Err(e) => {
                let _ = job.send(if matches!(e, Error::Missing) {
                    Event::Missing
                } else {
                    Event::Failed
                });
            }
        });
        rx
    }
    pub fn close(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Release);
        }
    }
    pub fn release(&mut self) {
        self.close();
        self.cache = Arc::new(Mutex::new(PreviewCache::default()));
    }
    pub fn full(&self, item: &Item) -> Receiver<Result<String, Error>> {
        let (tx, rx) = bounded(1);
        if item.generation != self.generation || self.cancel.is_none() {
            let _ = tx.send(Err(Error::Stale));
            return rx;
        }
        let c = self.cancel.clone();
        let item = item.clone();
        std::thread::spawn(move || {
            let Some(c) = c else {
                return;
            };
            if c.load(Ordering::Acquire) {
                return;
            }
            let val = if let (Some(s), Some(m)) = (&item.source, &item.message) {
                transcript::full_text_cancelled(s, m, &c)
            } else {
                Ok(item.text)
            };
            if !c.load(Ordering::Acquire) {
                let _ = tx.send(val);
            }
        });
        rx
    }
}
struct Job {
    db: PathBuf,
    data_dir: PathBuf,
    session: Option<String>,
    plugin: Option<String>,
    cancel: Arc<AtomicBool>,
    tx: Sender<Event>,
    cache: Arc<Mutex<PreviewCache>>,
    notify: Box<dyn Fn() + Send + Sync>,
    generation: u64,
}
type FileRow = (String, String, PathBuf, bool, i64);
fn file_rows(
    c: &store::Connection,
    session: Option<&str>,
    plugin: Option<&str>,
) -> Result<Vec<FileRow>, Error> {
    let mut q=c.prepare("SELECT f.plugin_id,f.stream_id,f.path,MIN(u.subagent),f.id FROM usage_events u JOIN files f ON f.id=u.file_id WHERE u.session IS ?1 AND (?2 IS NULL OR u.plugin_id=?2) GROUP BY f.id ORDER BY MIN(u.ts), f.id")?;
    let rows = q.query_map((session, plugin), |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            PathBuf::from(r.get::<_, String>(2)?),
            r.get(3)?,
            r.get(4)?,
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
impl Job {
    fn check(&self) -> Result<(), Error> {
        if self.cancel.load(Ordering::Acquire) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
    fn send(&self, mut e: Event) -> Result<(), Error> {
        loop {
            self.check()?;
            match self.tx.send_timeout(e, Duration::from_millis(35)) {
                Ok(()) => {
                    (self.notify)();
                    return Ok(());
                }
                Err(SendTimeoutError::Timeout(v)) => e = v,
                Err(SendTimeoutError::Disconnected(_)) => return Err(Error::Cancelled),
            }
        }
    }
    fn run(&self) -> Result<(), Error> {
        let conn = store::open_read_only(&self.db).map_err(|_| Error::Invalid)?;
        self.check()?;
        if self.session.is_none() {
            self.fallback(&conn, None)?;
            return self.send(Event::Ready);
        }
        let rows = file_rows(&conn, self.session.as_deref(), self.plugin.as_deref())?;
        let has_main = rows.iter().any(|r| !r.3);
        let (plugins, _) = crate::usage::load_plugin_registry(
            &self.db,
            crate::resources::builtin_plugins(),
            &self.data_dir.join("plugins"),
        )
        .map_err(|_| Error::Invalid)?;
        let env = Environment::current().map_err(|_| Error::Invalid)?;
        let mut sources = Vec::new();
        let mut fallback = BTreeSet::new();
        let mut missing = false;
        for (id, stream, path, sub, file_id) in rows {
            self.check()?;
            if sub && has_main {
                continue;
            }
            let Some(p) = plugins
                .iter()
                .find(|p| p.id == id && p.status == PluginStatus::Enabled)
            else {
                fallback.insert(file_id);
                continue;
            };
            let Some(m) = &p.manifest else {
                fallback.insert(file_id);
                continue;
            };
            if !m.transcript.iter().any(|t| t.stream == stream) {
                fallback.insert(file_id);
                continue;
            }
            let st = m
                .stream
                .iter()
                .find(|s| s.id == stream)
                .ok_or(Error::Scope)?;
            let extras: Vec<_> = p
                .extra_roots
                .iter()
                .map(|r| UserRoot {
                    id: r.id.clone(),
                    path: r.path.clone(),
                })
                .collect();
            let roots = plugin::resolve_roots(&m.root, &extras, &env).map_err(|_| Error::Scope)?;
            if !path.try_exists()? {
                missing = true;
                continue;
            }
            let manifest = Arc::new(m.clone());
            let mut selected = None;
            for root in roots.roots {
                if st
                    .roots
                    .as_ref()
                    .is_some_and(|ids| !root.id.as_ref().is_some_and(|r| ids.contains(r)))
                {
                    continue;
                }
                match Source::new(
                    manifest.clone(),
                    &stream,
                    &root.path,
                    &path,
                    self.session.as_deref().unwrap_or_default(),
                ) {
                    Ok(s) => {
                        selected = Some(s);
                        break;
                    }
                    Err(Error::Scope) => (),
                    Err(e) => return Err(e),
                }
            }
            sources.push(Arc::new(selected.ok_or(Error::Scope)?));
        }
        if !fallback.is_empty() {
            self.fallback(&conn, Some(&fallback))?;
        }
        drop(conn);
        let mut offsets = Vec::new();
        let mut revisions = Vec::new();
        let mut tail_mark = None;
        for s in &sources {
            revisions.push(s.revision()?);
            let hit = self
                .cache
                .lock()
                .map_err(|_| Error::Invalid)?
                .get(s)
                .filter(|rows| s.can_tail() || !rows.iter().any(Message::needs_display_preview));
            let offset = if let Some(messages) = hit {
                for batch in messages.chunks(64) {
                    let mut display = batch.to_vec();
                    for m in &mut display {
                        m.restore_display_preview(s, &self.cancel)?;
                    }
                    self.deliver(s, display.into_iter())?;
                }
                if s.can_tail() {
                    complete_end(s.path())?
                } else {
                    0
                }
            } else {
                self.load(s, 0, true)?
            };
            if sources.len() == 1 && s.can_tail() {
                tail_mark = Some(tail_checkpoint(s.path(), offset)?);
            }
            offsets.push(offset);
        }
        if missing && sources.is_empty() && fallback.is_empty() {
            return Err(Error::Missing);
        }
        self.send(Event::Ready)?;
        while !sources.is_empty() {
            for _ in 0..12 {
                std::thread::sleep(Duration::from_millis(50));
                self.check()?;
            }
            let current = sources
                .iter()
                .map(|s| s.revision())
                .collect::<Result<Vec<_>, _>>()?;
            if current == revisions {
                continue;
            }
            if sources.len() == 1
                && sources[0].can_tail()
                && current[0][0].1 > revisions[0][0].1
                && tail_mark.as_ref() == Some(&tail_checkpoint(sources[0].path(), offsets[0])?)
            {
                offsets[0] = self.load(&sources[0], offsets[0], false)?;
            } else {
                self.send(Event::Replace)?;
                for (i, s) in sources.iter().enumerate() {
                    offsets[i] = self.load(s, 0, true)?;
                }
                if !fallback.is_empty() {
                    let conn = store::open_read_only(&self.db).map_err(|_| Error::Invalid)?;
                    self.fallback(&conn, Some(&fallback))?;
                }
            }
            if sources.len() == 1 && sources[0].can_tail() {
                tail_mark = Some(tail_checkpoint(sources[0].path(), offsets[0])?);
            }
            revisions = current;
            self.send(Event::Ready)?;
        }
        Ok(())
    }
    fn deliver(&self, s: &Arc<Source>, iter: impl Iterator<Item = Message>) -> Result<(), Error> {
        self.send(Event::Batch(
            iter.map(|m| Item::from_message(s, m, self.generation))
                .collect(),
        ))
    }
    fn load(&self, s: &Arc<Source>, offset: u64, cache: bool) -> Result<u64, Error> {
        let mut bytes = 0;
        let mut keep = cache;
        let mut saved = Vec::new();
        let end = transcript::read_from(s, &self.cancel, offset, |batch| {
            if keep {
                for m in &batch {
                    let mut preview = m.clone();
                    preview.compact_for_cache();
                    bytes += preview.resident_bytes();
                    if bytes > 16 * 1024 * 1024 {
                        saved = Vec::new();
                        keep = false;
                        break;
                    }
                    saved.push(preview);
                }
            }
            if self.deliver(s, batch.into_iter()).is_err() {
                self.cancel.store(true, Ordering::Release);
            }
        })?;
        if keep {
            self.check()?;
            self.cache
                .lock()
                .map_err(|_| Error::Invalid)?
                .insert(s, Arc::new(saved));
        }
        Ok(end)
    }
    fn fallback(
        &self,
        c: &store::Connection,
        file_ids: Option<&BTreeSet<i64>>,
    ) -> Result<(), Error> {
        use crate::bridge::main_window::ledger::format::{
            format_nano_money_six, format_u64_commas, pricing_status_phrase,
        };
        use model::{Currency, PricingStatus as P};
        let mut q=c.prepare("SELECT ts,model,input+cache_read+cache_write_5m+cache_write_1h+output,status,cost,currency,plugin_id FROM usage_events WHERE session IS ?1 AND (?2 IS NULL OR plugin_id=?2) AND (?3 IS NULL OR file_id IN (SELECT value FROM json_each(?3))) ORDER BY ts,id")?;
        let ids = file_ids.map(serde_json::to_string).transpose()?;
        let mut rows = q.query((
            self.session.as_deref(),
            self.plugin.as_deref(),
            ids.as_deref(),
        ))?;
        let mut batch = Vec::new();
        while let Some(r) = rows.next()? {
            self.check()?;
            let ts: i64 = r.get(0)?;
            let m: String = r.get(1)?;
            let n: u64 = r.get(2)?;
            let status: i32 = r.get(3)?;
            let cost: Option<i64> = r.get(4)?;
            let currency: Option<String> = r.get(5)?;
            let amount = match (status, cost, currency.as_deref()) {
                (0, Some(v), Some("USD")) => format_nano_money_six(v, Currency::Usd),
                (0, Some(v), Some("CNY")) => format_nano_money_six(v, Currency::Cny),
                (1, ..) => pricing_status_phrase(P::UnpricedModel),
                (2, ..) => pricing_status_phrase(P::UnpricedVariant),
                (3, ..) => pricing_status_phrase(P::UnpricedComponent),
                (4, ..) => pricing_status_phrase(P::TierUnmatched),
                (5, ..) => pricing_status_phrase(P::TierUnknown),
                (6, ..) => pricing_status_phrase(P::NoEffectivePrice),
                _ => "—".into(),
            };
            let time = jiff::Timestamp::from_millisecond(ts)
                .map_err(|_| Error::Invalid)?
                .to_string();
            batch.push(Item {
                kind: MessageKind::Assistant,
                text: format!("{m} · {} Token · {amount}", format_u64_commas(n)),
                time,
                model: m,
                message: None,
                source: None,
                plugin_id: r.get(6)?,
                generation: self.generation,
            });
            if batch.len() == 64 {
                self.send(Event::Batch(std::mem::take(&mut batch)))?;
            }
        }
        if !batch.is_empty() {
            self.send(Event::Batch(batch))?;
        }
        Ok(())
    }
}
/// 不对每次追加重新读取 150 MiB 前缀。文件标识、头部与最近已提交边界的字节共同排除常见的轮转/原地覆盖。
fn tail_checkpoint(path: &Path, end: u64) -> Result<(String, Vec<u8>, Vec<u8>), Error> {
    use std::io::{Read, Seek, SeekFrom};
    let key = crate::platform::file_key(path)?;
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() < end {
        return Err(Error::Stale);
    }
    let n = end.min(256) as usize;
    let mut head = vec![0; n];
    let mut tail = vec![0; n];
    file.read_exact(&mut head)?;
    file.seek(SeekFrom::Start(end - n as u64))?;
    file.read_exact(&mut tail)?;
    Ok((key, head, tail))
}
fn complete_end(path: &Path) -> Result<u64, Error> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let mut at = f.metadata()?.len();
    let mut buf = [0; 4096];
    while at > 0 {
        let n = at.min(buf.len() as u64) as usize;
        at -= n as u64;
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut buf[..n])?;
        if let Some(i) = buf[..n].iter().rposition(|b| *b == b'\n') {
            return Ok(at + i as u64 + 1);
        }
    }
    Ok(0)
}
