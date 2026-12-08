//! 用量引擎：全量扫描、增量读取与插件重读的编排。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use jiff::Timestamp;
use model::{DuplicatePolicy, FileState, QuotaWindow, UsageRecord};
use plugin::{
    Compression, Environment, FileInfo, LoadedPlugin, PluginStatus, Stream, StreamFormat, UserRoot,
};
use serde_json::Map;

use crate::jsonl::{JsonlEvent, read_jsonl_inner};
use crate::{
    DiscoveredFile, Discovery, FileContext, FileStamp, IngestError, Item, Output, Prefilter,
    ReadStatus, StreamRunner, load_json_document, read_sqlite, select_records,
};

const BATCH_LIMIT: usize = 1000;
const BULK_BATCH_LIMIT: usize = 64_000;

/// 取得文件标识（Windows 文件索引号 / Unix inode），由 app 的 `platform/` 提供。
pub type FileKeyFn = fn(&Path) -> io::Result<String>;

/// 引擎的输出端，由 app 实现，各方法转为写请求依次送入写线程。
pub trait UsageSink {
    /// 一批记录与读到该处的文件状态，在同一事务提交。
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState);
    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path);
    fn reread_done(&mut self, plugin_id: &str, usage_digest: &str, dedup_digest: &str);
    /// 一个提交批次内的被动额度按读取顺序一次交出，在同一事务落库；批内没有额度时不调用。
    fn passive_quota(&mut self, plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>);
}

/// 全量扫描与插件重读的进度；每次开始时清零并写入总量。
#[derive(Debug, Default)]
pub struct ScanProgress {
    pub files_total: AtomicU64,
    pub files_done: AtomicU64,
    pub bytes_total: AtomicU64,
    pub bytes_done: AtomicU64,
}

/// 单个文件读取失败。其余文件照常处理，失败的文件下次扫描或变化时重试。
#[derive(Debug)]
pub struct FileFailure {
    pub plugin_id: String,
    pub stream_id: String,
    pub path: PathBuf,
    pub error: IngestError,
}

#[derive(Debug, Default)]
pub struct ScanReport {
    /// 实际读取了内容的文件数；大小与修改时间未变的文件不计。
    pub files_read: usize,
    pub failures: Vec<FileFailure>,
}

struct StreamEntry {
    stream: Stream,
    runner: StreamRunner,
    prefilter: Option<Prefilter>,
}

type StateKey = (String, String, PathBuf);

pub struct UsageEngine {
    discovery: Discovery,
    streams: HashMap<(String, String), StreamEntry>,
    /// 插件 id → （用量摘要，去重摘要）。
    digests: HashMap<String, (String, String)>,
    /// 内存中的文件读取状态，含当前清单已不再声明的数据流的文件。
    states: HashMap<StateKey, FileState>,
    file_key: FileKeyFn,
    batch_limit: usize,
    progress: Arc<ScanProgress>,
    cancel: Arc<AtomicBool>,
}

impl UsageEngine {
    /// `states` 取自 `files` 表。只处理已启用的插件。
    pub fn new(
        plugins: &[LoadedPlugin],
        env: &Environment,
        user_roots: &HashMap<String, Vec<UserRoot>>,
        states: Vec<FileState>,
        file_key: FileKeyFn,
    ) -> Result<Self, IngestError> {
        let discovery = Discovery::new(plugins, env, user_roots)?;
        let mut streams = HashMap::new();
        let mut digests = HashMap::new();
        for plugin in plugins {
            if plugin.status != PluginStatus::Enabled {
                continue;
            }
            let Some(manifest) = &plugin.manifest else {
                continue;
            };
            for stream in &manifest.stream {
                let runner = StreamRunner::new(&plugin.id, stream)?;
                streams.insert(
                    (plugin.id.clone(), stream.id.clone()),
                    StreamEntry {
                        stream: stream.clone(),
                        prefilter: runner.prefilter(),
                        runner,
                    },
                );
            }
            if let Some(digests_of) = &plugin.digests {
                digests.insert(
                    plugin.id.clone(),
                    (digests_of.usage.clone(), digests_of.dedup.clone()),
                );
            }
        }
        let states = states
            .into_iter()
            .map(|state| {
                (
                    (
                        state.plugin_id.clone(),
                        state.stream_id.clone(),
                        state.path.clone(),
                    ),
                    state,
                )
            })
            .collect();
        Ok(Self {
            discovery,
            streams,
            digests,
            states,
            file_key,
            batch_limit: BATCH_LIMIT,
            progress: Arc::default(),
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 供 `Watcher::start` 使用。
    pub fn discovery(&self) -> &Discovery {
        &self.discovery
    }

    pub fn progress(&self) -> Arc<ScanProgress> {
        Arc::clone(&self.progress)
    }

    /// 改用调用方持有的进度对象，使引擎创建之前就能读取进度。
    pub fn set_progress(&mut self, progress: Arc<ScanProgress>) {
        self.progress = progress;
    }

    /// 设置取消标志；置为 `true` 后，扫描、重读与事件读取会尽快中止并返回 `IngestError::Cancelled`。
    pub fn set_cancel(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = cancel;
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// 批量导入模式：每批上限 64000 条（写线程须已进入批量导入模式），否则 1000 条。
    pub fn set_bulk_import(&mut self, on: bool) {
        self.batch_limit = if on { BULK_BATCH_LIMIT } else { BATCH_LIMIT };
    }

    /// 是否存在尚无任何读取状态、却已发现文件的插件，即下一次 `scan_all` 将首次导入其数据。
    pub fn first_import_pending(&self) -> Result<bool, IngestError> {
        let known: HashSet<&str> = self.states.keys().map(|key| key.0.as_str()).collect();
        Ok(self
            .discovery
            .list_files_until(&self.cancel)?
            .iter()
            .any(|file| !known.contains(file.plugin_id.as_str())))
    }

    pub fn scan_all(&mut self, sink: &mut dyn UsageSink) -> Result<ScanReport, IngestError> {
        let files = self.discovery.list_files_until(&self.cancel)?;
        self.read_files(&files, sink, true)
    }

    pub fn on_fs_events(
        &mut self,
        paths: &[PathBuf],
        sink: &mut dyn UsageSink,
    ) -> Result<(), IngestError> {
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for path in paths {
            for (plugin_id, stream_id, relative, candidate) in self.discovery.match_paths(path) {
                if !seen.insert((plugin_id.clone(), stream_id.clone(), candidate.clone())) {
                    continue;
                }
                let metadata = match fs::metadata(&candidate) {
                    Ok(metadata) => metadata,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(with_path(&candidate, error.into())),
                };
                if !metadata.is_file() {
                    continue;
                }
                files.push(DiscoveredFile {
                    plugin_id,
                    stream_id,
                    mtime: modified(&metadata).map_err(|e| with_path(&candidate, e.into()))?,
                    size: metadata.len(),
                    path: candidate,
                    relative,
                });
            }
        }
        let report = self.read_files(&files, sink, false)?;
        report
            .failures
            .into_iter()
            .next()
            .map_or(Ok(()), |failure| {
                Err(with_path(&failure.path, failure.error))
            })
    }

    /// 清除该插件的全部读取状态与已有记录后，按当前清单从头读取。读取了内容的文件数累计到 `report.files_read`；
    /// 某个文件读取失败时，已读文件的计数仍保留，返回第一个失败。中途取消时返回 `IngestError::Cancelled` 且不发 `reread_done`。
    pub fn reread_plugin(
        &mut self,
        plugin_id: &str,
        drop_vanished: bool,
        sink: &mut dyn UsageSink,
        report: &mut ScanReport,
    ) -> Result<(), IngestError> {
        let (usage, dedup) = self
            .digests
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| IngestError::Manifest(format!("插件 {plugin_id} 未启用")))?;

        // 阶段一：先发出全部清除，再读取；同一记录出现在多个文件时，旧值不会参与新读取的合并。
        let mut owned: Vec<&StateKey> = self.states.keys().filter(|k| k.0 == plugin_id).collect();
        owned.sort();
        for (plugin, stream, path) in owned {
            if self.is_cancelled() {
                return Err(IngestError::Cancelled);
            }
            let exists = match fs::metadata(path) {
                Ok(_) => true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(with_path(path, error.into())),
            };
            if exists || drop_vanished {
                sink.reset_file(plugin, stream, path);
            }
        }
        self.states.retain(|key, _| key.0 != plugin_id);
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }

        // 阶段二：按当前清单的根目录与数据流重新发现并读取。
        let files: Vec<_> = self
            .discovery
            .list_files_until(&self.cancel)?
            .into_iter()
            .filter(|file| file.plugin_id == plugin_id)
            .collect();
        let scan = self.read_files(&files, sink, true)?;
        report.files_read += scan.files_read;
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        sink.reread_done(plugin_id, &usage, &dedup);
        scan.failures.into_iter().next().map_or(Ok(()), |failure| {
            Err(with_path(&failure.path, failure.error))
        })
    }

    fn read_files(
        &mut self,
        files: &[DiscoveredFile],
        sink: &mut dyn UsageSink,
        track: bool,
    ) -> Result<ScanReport, IngestError> {
        let progress = Arc::clone(&self.progress);
        if track {
            progress
                .files_total
                .store(files.len() as u64, Ordering::Relaxed);
            progress.files_done.store(0, Ordering::Relaxed);
            progress
                .bytes_total
                .store(files.iter().map(|f| f.size).sum(), Ordering::Relaxed);
            progress.bytes_done.store(0, Ordering::Relaxed);
        }
        let mut report = ScanReport::default();
        for file in files {
            if self.is_cancelled() {
                return Err(IngestError::Cancelled);
            }
            match self.read_one(file, sink, track.then_some(&*progress)) {
                Ok(read) => report.files_read += usize::from(read),
                Err(IngestError::Cancelled) => return Err(IngestError::Cancelled),
                Err(error) => report.failures.push(FileFailure {
                    plugin_id: file.plugin_id.clone(),
                    stream_id: file.stream_id.clone(),
                    path: file.path.clone(),
                    error,
                }),
            }
            if track {
                progress.files_done.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(report)
    }

    /// 返回是否读取了内容。
    fn read_one(
        &mut self,
        file: &DiscoveredFile,
        sink: &mut dyn UsageSink,
        progress: Option<&ScanProgress>,
    ) -> Result<bool, IngestError> {
        let Some(entry) = self
            .streams
            .get(&(file.plugin_id.clone(), file.stream_id.clone()))
        else {
            return Ok(false);
        };
        let key = match (self.file_key)(&file.path) {
            Ok(key) => key,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let state_key = (
            file.plugin_id.clone(),
            file.stream_id.clone(),
            file.path.clone(),
        );
        let prev = self.states.get(&state_key).cloned();
        let format = &entry.stream.format;
        let compressed = is_compressed(&file.path, entry.stream.compression.as_ref());
        let sqlite = matches!(format, StreamFormat::Sqlite);
        // SQLite 的变化可能只落在 -wal 文件中，总是按游标查询。
        let unchanged = !sqlite
            && prev.as_ref().is_some_and(|p| {
                p.file_key == key
                    && p.size == file.size
                    && p.mtime.as_millisecond() == file.mtime.as_millisecond()
            });
        if unchanged {
            if let Some(progress) = progress {
                progress.bytes_done.fetch_add(file.size, Ordering::Relaxed);
            }
            return Ok(false);
        }
        // jsonl 是否从头重读由打开文件时的实际大小决定（read_jsonl_inner 在处理首条记录前通知重置）。
        let resume = match format {
            StreamFormat::Jsonl => prev.as_ref().filter(|p| !compressed && p.file_key == key),
            StreamFormat::Json => None,
            StreamFormat::Sqlite => prev.as_ref().filter(|p| p.file_key == key),
        };
        let mut run = Run::new(
            sink,
            &mut self.states,
            progress,
            &self.cancel,
            entry,
            file,
            compressed,
            &key,
            self.batch_limit,
            resume,
        )?;
        let result = run.read(prev.as_ref());
        if let Some(progress) = progress {
            progress
                .bytes_done
                .fetch_add(file.size.saturating_sub(run.reported), Ordering::Relaxed);
        }
        result.map(|()| true)
    }
}

fn modified(metadata: &fs::Metadata) -> io::Result<Timestamp> {
    Timestamp::try_from(metadata.modified()?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn with_path(path: &Path, error: IngestError) -> IngestError {
    match error {
        IngestError::Io(error) => IngestError::Io(io::Error::new(
            error.kind(),
            format!("{}：{error}", path.display()),
        )),
        other => other,
    }
}

/// 文件是否为 zstd 压缩：清单声明时按声明，未声明时按扩展名（规范 §4.1）。
fn is_compressed(path: &Path, declared: Option<&Compression>) -> bool {
    match declared {
        Some(Compression::Zstd) => true,
        None => matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("zst" | "zstd")
        ),
    }
}

/// 下一次读取是否会得到相同的结果；`read_at` 不参与比较。
fn unchanged_state(prev: &FileState, next: &FileState, sqlite: bool) -> bool {
    prev.file_key == next.file_key
        && (sqlite
            || (prev.size == next.size
                && prev.mtime.as_millisecond() == next.mtime.as_millisecond()))
        && prev.offset == next.offset
        && prev.cursor == next.cursor
        && prev.context == next.context
        && prev.bad_records == next.bad_records
        && prev.last_error == next.last_error
        && prev.inapplicable == next.inapplicable
}

/// 一个文件的一次读取：累积记录，按批送出并推进文件状态。
struct Run<'a> {
    sink: &'a mut dyn UsageSink,
    states: &'a mut HashMap<StateKey, FileState>,
    progress: Option<&'a ScanProgress>,
    cancel: &'a AtomicBool,
    entry: &'a StreamEntry,
    file: &'a DiscoveredFile,
    compressed: bool,
    limit: usize,
    ctx: FileContext,
    out: Output,
    records: Vec<(UsageRecord, DuplicatePolicy)>,
    quota: Vec<(Vec<QuotaWindow>, Timestamp)>,
    items: usize,
    /// 最近一次送出的状态；读完前的状态以 `UNIX_EPOCH` 作修改时间，使中断后的扫描必定续读。
    committed: FileState,
    /// 本次读取之前已累计的失败数（续读时取自上次状态）。
    base_bad: u64,
    bad: u64,
    last_error: Option<String>,
    /// 已计入进度的字节数。
    reported: u64,
}

impl<'a> Run<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        sink: &'a mut dyn UsageSink,
        states: &'a mut HashMap<StateKey, FileState>,
        progress: Option<&'a ScanProgress>,
        cancel: &'a AtomicBool,
        entry: &'a StreamEntry,
        file: &'a DiscoveredFile,
        compressed: bool,
        file_key: &str,
        limit: usize,
        resume: Option<&FileState>,
    ) -> Result<Self, IngestError> {
        let ctx = match resume {
            Some(prev) => FileContext::from_state(&prev.context)?,
            None => FileContext::default(),
        };
        let committed = FileState {
            plugin_id: file.plugin_id.clone(),
            stream_id: file.stream_id.clone(),
            path: file.path.clone(),
            file_key: file_key.to_owned(),
            size: file.size,
            mtime: Timestamp::UNIX_EPOCH,
            offset: resume.map_or(0, |prev| prev.offset),
            cursor: resume.and_then(|prev| prev.cursor.clone()),
            context: resume.map_or_else(Map::new, |prev| prev.context.clone()),
            bad_records: resume.map_or(0, |prev| prev.bad_records),
            last_error: resume.and_then(|prev| prev.last_error.clone()),
            inapplicable: false,
            read_at: Timestamp::now(),
        };
        Ok(Self {
            sink,
            states,
            progress,
            cancel,
            entry,
            file,
            compressed,
            limit,
            ctx,
            out: Output::default(),
            records: Vec::new(),
            quota: Vec::new(),
            items: 0,
            last_error: committed.last_error.clone(),
            base_bad: committed.bad_records,
            committed,
            bad: 0,
            reported: 0,
        })
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// 实际发生从头重读时清空上下文、错误计数与偏移，须在处理第一条记录前调用。
    fn reset_state(&mut self) {
        self.ctx = FileContext::default();
        self.base_bad = 0;
        self.bad = 0;
        self.last_error = None;
        self.committed.offset = 0;
        self.committed.cursor = None;
        self.committed.context.clear();
        self.committed.bad_records = 0;
        self.committed.last_error = None;
        self.reported = 0;
    }

    fn read(&mut self, prev: Option<&FileState>) -> Result<(), IngestError> {
        match self.entry.stream.format {
            StreamFormat::Jsonl => self.read_jsonl(prev),
            StreamFormat::Json => self.read_json(prev),
            StreamFormat::Sqlite => self.read_sqlite(prev),
        }
    }

    fn read_jsonl(&mut self, prev: Option<&FileState>) -> Result<(), IngestError> {
        let (file, entry) = (self.file, self.entry);
        let stamp = prev.map(|prev| FileStamp {
            file_key: prev.file_key.clone(),
            size: prev.size,
            mtime: prev.mtime,
            offset: prev.offset,
        });
        let key = self.committed.file_key.clone();
        let prefilter = entry.prefilter.as_ref();
        let cancel = self.cancel;
        let result = read_jsonl_inner(
            &file.path,
            self.compressed,
            stamp.as_ref(),
            &key,
            Some(cancel),
            &|raw| prefilter.is_none_or(|filter| filter.accepts(raw)),
            &mut |event| match event {
                JsonlEvent::Reset => {
                    self.reset_state();
                    Ok(())
                }
                JsonlEvent::Item(item) => {
                    if self.is_cancelled() {
                        return Err(IngestError::Cancelled);
                    }
                    self.item(&item);
                    if self.is_cancelled() {
                        return Err(IngestError::Cancelled);
                    }
                    Ok(())
                }
            },
        );
        let result = match result {
            Ok(result) => result,
            Err(error) => return self.content_error(error, prev, false),
        };
        let mut state = self.snapshot();
        state.size = result.size;
        state.mtime = result.mtime;
        state.offset = result.offset;
        state.bad_records += result.bad_lines;
        if result.last_error.is_some() {
            state.last_error = result.last_error;
        }
        self.finish(state, prev, false);
        Ok(())
    }

    fn read_json(&mut self, prev: Option<&FileState>) -> Result<(), IngestError> {
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        let (file, entry) = (self.file, self.entry);
        let info = FileInfo {
            path: &file.path,
            relative: &file.relative,
        };
        let pointer = entry.stream.records.as_deref().unwrap_or("");
        let doc = match load_json_document(&file.path, self.compressed) {
            Ok(doc) => doc,
            Err(error) => return self.content_error(error, prev, false),
        };
        let records = match select_records(&doc, pointer) {
            Ok(records) => records,
            Err(error) => return self.content_error(error, prev, false),
        };
        entry.runner.document_context(&doc, &mut self.ctx, info)?;
        for value in records {
            if self.is_cancelled() {
                return Err(IngestError::Cancelled);
            }
            self.item(&Item {
                value,
                raw: None,
                end_offset: 0,
                cursor: None,
            });
            if self.is_cancelled() {
                return Err(IngestError::Cancelled);
            }
        }
        let mut state = self.snapshot();
        state.size = file.size;
        state.mtime = file.mtime;
        self.finish(state, prev, false);
        Ok(())
    }

    fn read_sqlite(&mut self, prev: Option<&FileState>) -> Result<(), IngestError> {
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        let (file, entry) = (self.file, self.entry);
        let stream = &entry.stream;
        let query = stream
            .query
            .as_deref()
            .ok_or_else(|| IngestError::Manifest("sqlite 数据流缺少 query".into()))?;
        let cursor_column = stream
            .cursor
            .as_deref()
            .ok_or_else(|| IngestError::Manifest("sqlite 数据流缺少 cursor".into()))?;
        let cursor = self.committed.cursor.clone();
        let result = read_sqlite(
            &file.path,
            query,
            cursor_column,
            stream.json_columns.as_deref().unwrap_or(&[]),
            cursor.as_ref(),
            &mut |item| {
                if self.is_cancelled() {
                    return Err(IngestError::Cancelled);
                }
                self.item(&item);
                if self.is_cancelled() {
                    return Err(IngestError::Cancelled);
                }
                Ok(())
            },
        )?;
        let mut state = self.snapshot();
        state.size = result.size;
        state.mtime = result.mtime;
        state.cursor = result.cursor;
        state.bad_records += result.bad_lines;
        if result.last_error.is_some() {
            state.last_error = result.last_error;
        }
        match result.status {
            ReadStatus::Done => {}
            // 被锁：没有新内容时保持原状态，等下次变化。
            ReadStatus::Locked if self.records.is_empty() => return Ok(()),
            ReadStatus::Locked => {}
            ReadStatus::Inapplicable(reason) => {
                state.inapplicable = true;
                state.last_error = Some(reason);
            }
        }
        self.finish(state, prev, true);
        Ok(())
    }

    /// 内容本身无法解析（非法 JSON、压缩数据损坏、超过大小上限）：记入文件状态，文件变化后再读。
    fn content_error(
        &mut self,
        error: IngestError,
        prev: Option<&FileState>,
        sqlite: bool,
    ) -> Result<(), IngestError> {
        if !matches!(
            error,
            IngestError::Json(_)
                | IngestError::Zstd(_)
                | IngestError::RecordPointer { .. }
                | IngestError::TooLarge { .. }
        ) {
            return Err(error);
        }
        self.ctx = FileContext::default();
        self.base_bad = 0;
        self.bad = 1;
        self.last_error = Some(error.to_string());
        let mut state = self.snapshot();
        state.size = self.file.size;
        state.mtime = self.file.mtime;
        state.offset = 0;
        self.finish(state, prev, sqlite);
        Ok(())
    }

    fn item(&mut self, item: &Item<'_>) {
        let (file, entry) = (self.file, self.entry);
        entry.runner.process(
            item,
            FileInfo {
                path: &file.path,
                relative: &file.relative,
            },
            &mut self.ctx,
            &mut self.out,
        );
        self.items += 1;
        self.records.append(&mut self.out.records);
        self.quota.append(&mut self.out.quota);
        self.bad += std::mem::take(&mut self.out.bad_records);
        if let Some(error) = self.out.last_error.take() {
            self.last_error = Some(error);
        }
        if self.items >= self.limit || self.records.len() >= self.limit {
            let mut state = self.snapshot();
            state.offset = item.end_offset;
            if let Some(cursor) = item.cursor {
                state.cursor = Some(cursor.clone());
            }
            self.send(state);
            if let Some(progress) = self.progress
                && item.end_offset > self.reported
            {
                progress
                    .bytes_done
                    .fetch_add(item.end_offset - self.reported, Ordering::Relaxed);
                self.reported = item.end_offset;
            }
        }
    }

    /// 以当前上下文与计数构造状态；其余字段沿用最近一次送出的状态，由调用方覆盖。
    fn snapshot(&self) -> FileState {
        FileState {
            context: self.ctx.to_state(),
            bad_records: self.base_bad + self.bad,
            last_error: self.last_error.clone(),
            read_at: Timestamp::now(),
            ..self.committed.clone()
        }
    }

    fn finish(&mut self, state: FileState, prev: Option<&FileState>, sqlite: bool) {
        let nothing_new = self.records.is_empty() && self.quota.is_empty();
        if nothing_new && prev.is_some_and(|prev| unchanged_state(prev, &state, sqlite)) {
            return;
        }
        self.send(state);
    }

    /// 送出累积的记录与状态。记录超过批上限时，前面的批沿用上一次的状态，只有最后一批推进状态。
    fn send(&mut self, state: FileState) {
        let mut records = std::mem::take(&mut self.records);
        self.items = 0;
        while records.len() > self.limit {
            let rest = records.split_off(self.limit);
            self.sink.batch(records, self.committed.clone());
            records = rest;
        }
        self.sink.batch(records, state.clone());
        if !self.quota.is_empty() {
            let reports = std::mem::take(&mut self.quota);
            self.sink.passive_quota(&state.plugin_id, reports);
        }
        self.states.insert(
            (
                state.plugin_id.clone(),
                state.stream_id.clone(),
                state.path.clone(),
            ),
            state.clone(),
        );
        self.committed = state;
    }
}
