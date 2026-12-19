use super::*;
use std::collections::VecDeque;

#[derive(PartialEq, Eq)]
struct Key {
    projection: [u8; 32],
    plugin: String,
    stream: String,
    session: String,
    files: Vec<(PathBuf, Stamp, Option<Stamp>)>,
}
struct Entry {
    key: Key,
    bytes: usize,
    items: Arc<Vec<Message>>,
    metadata: MetadataCheckpoint,
}
/// 只属于一个主窗口；按实际内存和会话数双重限制，关闭窗口即丢弃。
pub struct PreviewCache {
    max_bytes: usize,
    max_entries: usize,
    bytes: usize,
    entries: VecDeque<Entry>,
}
impl Default for PreviewCache {
    fn default() -> Self {
        Self::new(16 * 1024 * 1024, 4)
    }
}
impl PreviewCache {
    pub fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
            bytes: 0,
            entries: VecDeque::new(),
        }
    }
    fn key(source: &Source) -> Result<Key, Error> {
        let mut paths = vec![source.path.clone()];
        if source.siblings().is_some() {
            paths.extend(reader::sibling_paths(source)?);
        }
        let files = paths
            .iter()
            .map(|path| {
                let o = source.origin(path)?;
                Ok((path.clone(), o.stamp.clone(), o.wal.clone()))
            })
            .collect::<Result<_, Error>>()?;
        Ok(Key {
            projection: source.projection,
            plugin: source.manifest.plugin.id.clone(),
            stream: source.stream().id.clone(),
            session: source.session.clone(),
            files,
        })
    }
    pub fn get(&mut self, source: &Source) -> Option<Arc<Vec<Message>>> {
        let key = Self::key(source).ok()?;
        let index = self.entries.iter().position(|e| e.key == key)?;
        let e = self.entries.remove(index)?;
        let items = e.items.clone();
        if let Ok(mut m) = source.metadata_state.lock() {
            *m = e.metadata.clone();
        }
        self.entries.push_front(e);
        Some(items)
    }
    pub fn insert(&mut self, source: &Source, mut items: Arc<Vec<Message>>) {
        if items.is_empty() {
            return;
        }
        let Ok(key) = Self::key(source) else {
            return;
        };
        let stamps: std::collections::HashMap<_, _> = key
            .files
            .iter()
            .map(|(p, stamp, wal)| (p, (stamp, wal)))
            .collect();
        if items.iter().any(|m| {
            let o = &m.pointer.origin;
            o.projection != key.projection
                || o.plugin != key.plugin
                || o.session != key.session
                || o.stream != key.stream
                || stamps.get(&o.path) != Some(&(&o.stamp, &o.wal))
        }) {
            return;
        }
        if items.iter().any(|m| {
            matches!(m.kind, MessageKind::User | MessageKind::Assistant)
                && m.text.len() > PREVIEW_CHARS
                && m.text.chars().count() > PREVIEW_CHARS
        }) {
            for m in Arc::make_mut(&mut items) {
                m.compact_for_cache();
            }
        }
        self.entries.retain(|e| {
            !(e.key.plugin == key.plugin
                && e.key.stream == key.stream
                && e.key.session == key.session
                && e.key.files.first().map(|f| &f.0) == key.files.first().map(|f| &f.0))
        });
        self.bytes = self.entries.iter().map(|e| e.bytes).sum();
        let metadata = source.metadata_state.lock().ok().and_then(|m| m.clone());
        let bytes = items.iter().map(Message::resident_bytes).sum::<usize>()
            + (items.capacity() - items.len()) * std::mem::size_of::<Message>()
            + metadata.as_ref().map_or(0, |(_, v)| metadata::bytes(v))
            + std::mem::size_of::<Entry>()
            + key.plugin.capacity()
            + key.session.capacity()
            + key.stream.capacity()
            + key
                .files
                .iter()
                .map(|f| std::mem::size_of_val(f) + f.0.as_os_str().len())
                .sum::<usize>();
        if bytes > self.max_bytes || self.max_entries == 0 {
            return;
        }
        self.bytes += bytes;
        self.entries.push_front(Entry {
            key,
            bytes,
            items,
            metadata,
        });
        while self.entries.len() > self.max_entries || self.bytes > self.max_bytes {
            if let Some(e) = self.entries.pop_back() {
                self.bytes -= e.bytes;
            }
        }
    }
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}
