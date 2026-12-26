//! 用量引擎：全量扫描、增量读取与插件重读的编排。

#[path = "sqlite_stamp.rs"]
mod sqlite_stamp;
use sqlite_stamp::SqliteStamp;

use crossbeam_channel::{Receiver, Sender, bounded};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use jiff::Timestamp;
use model::{DuplicatePolicy, FileState, QuotaWindow, RequestTiming, SessionInfo, UsageRecord};
use plugin::{
    Compression, Environment, FileInfo, LoadedPlugin, PluginStatus, ResolvedRoot, Stream,
    StreamFormat, StreamKind, UserRoot,
};
use serde_json::Map;

use crate::discovery::RereadSnapshot;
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
    /// 此写端能按原始来源次序而不是到达次序裁决跨文件重复项。
    fn accepts_ranked(&self) -> bool {
        false
    }
    /// 只有确实从空历史重建的插件可用来源排名；同次扫描的普通增量不参加。
    fn ranks_plugin(&self, _plugin_id: &str) -> bool {
        self.accepts_ranked()
    }
    fn ranked_batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        self.batch(records, file);
    }
    /// 用量、独立会话信息和游标属于同一输入批。仅消费用量的报表无需接收名称。
    fn batch_with_session_info(
        &mut self,
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        _session_info: Vec<SessionInfo>,
        file: FileState,
        ranked: bool,
    ) {
        if ranked {
            self.ranked_batch(records, file);
        } else {
            self.batch(records, file);
        }
    }
    /// 一批记录与读到该处的文件状态，在同一事务提交。
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState);
    /// 完整、稳定的独立计时文件快照；不产生用量记录。
    fn timing_batch(&mut self, _timings: Vec<RequestTiming>, _file: FileState) {}
    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path);
    fn reread_done(&mut self, plugin_id: &str, usage_digest: &str, dedup_digest: &str);
    /// 一个提交批次内的被动额度按读取顺序一次交出，在同一事务落库；批内没有额度时不调用。
    fn passive_quota(&mut self, plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>);
}

/// 全量扫描与插件重读的进度；每次开始时清零并写入总量。
#[derive(Debug, Default)]
pub struct ScanProgress {
    pub importing: AtomicBool,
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
    timing_digest: Option<String>,
}

type StateKey = (String, String, PathBuf);
type KeyedPrompts = (String, HashMap<String, String>);

pub struct UsageEngine {
    discovery: Discovery,
    streams: HashMap<(String, String), StreamEntry>,
    /// 插件 id → （用量摘要，去重摘要）。
    digests: HashMap<String, (String, String)>,
    /// 内存中的文件读取状态，含当前清单已不再声明的数据流的文件。
    states: HashMap<StateKey, FileState>,
    file_key: FileKeyFn,
    batch_limit: usize,
    workers: usize,
    mixed: HashSet<String>,
    sqlite_stamps: HashMap<StateKey, Box<SqliteStamp>>,
    timing_cleanup_pending: bool,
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
        let mut mixed = HashSet::new();
        let mut digests = HashMap::new();
        for plugin in plugins {
            if plugin.status != PluginStatus::Enabled {
                continue;
            }
            let Some(manifest) = &plugin.manifest else {
                continue;
            };
            let mut policies = manifest
                .stream
                .iter()
                .flat_map(|s| &s.rule)
                .filter(|r| r.emit.is_some())
                .map(|r| r.on_duplicate.unwrap_or(DuplicatePolicy::Ignore));
            if let Some(first) = policies.next()
                && policies.any(|p| p != first)
            {
                mixed.insert(plugin.id.clone());
            }
            for stream in &manifest.stream {
                let runner = StreamRunner::new(&plugin.id, stream)?;
                streams.insert(
                    (plugin.id.clone(), stream.id.clone()),
                    StreamEntry {
                        stream: stream.clone(),
                        prefilter: runner.prefilter(),
                        runner,
                        timing_digest: plugin
                            .digests
                            .as_ref()
                            .and_then(|digests| digests.request_timing.get(&stream.id))
                            .cloned(),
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
            mixed,
            sqlite_stamps: Default::default(),
            timing_cleanup_pending: true,
            digests,
            states,
            file_key,
            batch_limit: BATCH_LIMIT,
            workers: std::thread::available_parallelism()
                .map_or(1, |n| n.get().saturating_sub(2).clamp(1, 8)),
            progress: Arc::default(),
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 性能对照可使用单线程；正式扫描以逻辑核数减二为准。
    pub fn set_workers(&mut self, workers: usize) {
        self.workers = workers.clamp(1, 8);
    }

    /// 对照基准可禁用预筛，逐行解析并比较完整标准记录。
    pub fn disable_prefilter(&mut self) {
        for stream in self.streams.values_mut() {
            stream.prefilter = None;
        }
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
        Ok(self.new_sources(&self.discover_files()?))
    }

    pub fn new_sources(&self, files: &[DiscoveredFile]) -> bool {
        !self.new_source_ids(files).is_empty()
    }

    pub fn new_source_ids(&self, files: &[DiscoveredFile]) -> HashSet<String> {
        let known: HashSet<&str> = self.states.keys().map(|key| key.0.as_str()).collect();
        files
            .iter()
            .filter(|f| !known.contains(f.plugin_id.as_str()))
            .map(|f| f.plugin_id.clone())
            .collect()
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
                    root_order: 0,
                    stream_order: 0,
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
        let (mut files, roots) = self.discover_reread_snapshot()?;
        self.prepare_reread_with_roots(
            plugin_id,
            drop_vanished,
            roots.get(plugin_id).map_or(&[], Vec::as_slice),
            sink,
        )?;
        files.retain(|file| file.plugin_id == plugin_id);
        let scan = self.read_files(&files, sink, true)?;
        report.files_read += scan.files_read;
        if let Some(failure) = scan.failures.into_iter().next() {
            return Err(with_path(&failure.path, failure.error));
        }
        self.finish_reread(plugin_id, sink)
    }

    /// 同一轮重读先全部清除，再共享一次发现与最近优先的读取。
    pub fn prepare_reread(
        &mut self,
        plugin_id: &str,
        drop_vanished: bool,
        sink: &mut dyn UsageSink,
    ) -> Result<(), IngestError> {
        let roots = self.discovery.plugin_roots(plugin_id);
        self.prepare_reread_with_roots(plugin_id, drop_vanished, &roots, sink)
    }

    /// 已取得文件快照时，使用当时的根目录而不是监听器可能刚刷新后的根目录。
    pub fn prepare_reread_with_roots(
        &mut self,
        plugin_id: &str,
        drop_vanished: bool,
        roots: &[ResolvedRoot],
        sink: &mut dyn UsageSink,
    ) -> Result<(), IngestError> {
        if !self.digests.contains_key(plugin_id) {
            return Err(IngestError::Manifest(format!("插件 {plugin_id} 未启用")));
        }
        // 阶段一：先发出全部清除，再读取；同一记录出现在多个文件时，旧值不会参与新读取的合并。
        // 用量规则重读不撤回独立计时快照。它有自己的签名与文件版本，
        // 即使本轮客户端数据库被锁，成功补录的旧观测也应保留。
        let timing_keys: HashSet<_> = self
            .states
            .iter()
            .filter(|(key, state)| {
                key.0 == plugin_id
                    && (state.context.contains_key("request_timing_digest")
                        || self
                            .streams
                            .get(&(key.0.clone(), key.1.clone()))
                            .is_some_and(|entry| {
                                entry.stream.kind == Some(StreamKind::RequestTiming)
                            }))
            })
            .map(|(key, _)| key.clone())
            .collect();
        let mut owned: Vec<&StateKey> = self
            .states
            .keys()
            .filter(|key| key.0 == plugin_id && !timing_keys.contains(*key))
            .collect();
        owned.sort();
        let mut physical_roots = Vec::new();
        if !drop_vanished && !owned.is_empty() {
            for root in roots {
                if let Some(actual) = existing_target(&root.path)? {
                    physical_roots.push((actual, root.file));
                }
            }
        }
        for (plugin, stream, path) in owned {
            if self.is_cancelled() {
                return Err(IngestError::Cancelled);
            }
            if drop_vanished || is_current_file(path, &physical_roots)? {
                sink.reset_file(plugin, stream, path);
            }
        }
        self.states
            .retain(|key, _| key.0 != plugin_id || timing_keys.contains(key));
        self.sqlite_stamps
            .retain(|key, _| key.0 != plugin_id || timing_keys.contains(key));
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }

        Ok(())
    }

    pub fn finish_reread(
        &self,
        plugin_id: &str,
        sink: &mut dyn UsageSink,
    ) -> Result<(), IngestError> {
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        let (usage, dedup) = self
            .digests
            .get(plugin_id)
            .ok_or_else(|| IngestError::Manifest(format!("插件 {plugin_id} 未启用")))?;
        sink.reread_done(plugin_id, usage, dedup);
        Ok(())
    }

    pub fn plugin_digests(&self, plugin_id: &str) -> Option<(&str, &str)> {
        self.digests
            .get(plugin_id)
            .map(|(usage, dedup)| (usage.as_str(), dedup.as_str()))
    }

    pub fn discover_files(&self) -> Result<Vec<DiscoveredFile>, IngestError> {
        self.discovery.list_files_until(&self.cancel)
    }

    /// 在同一发现快照中取得文件和每个插件的根目录，供重读清理使用。
    pub fn discover_reread_snapshot(&self) -> Result<RereadSnapshot, IngestError> {
        self.discovery.list_reread_files_until(&self.cancel)
    }

    /// 使用已发现的文件快照；同一导入的进度、重读与并行/串行对照共用此清单。
    pub fn scan_snapshot(
        &mut self,
        files: &[DiscoveredFile],
        sink: &mut dyn UsageSink,
    ) -> Result<ScanReport, IngestError> {
        self.read_files(files, sink, true)
    }

    /// 从文件开头收集历史短名，不使用或更新正常扫描的游标。
    pub fn collect_historical_prompts(
        &mut self,
        file: &DiscoveredFile,
    ) -> Result<Option<KeyedPrompts>, IngestError> {
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        let Some(entry) = self
            .streams
            .get(&(file.plugin_id.clone(), file.stream_id.clone()))
        else {
            return Ok(None);
        };
        let key = match (self.file_key)(&file.path) {
            Ok(key) => key,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if entry.stream.kind == Some(StreamKind::RequestTiming) {
            return Ok(Some((key, HashMap::new())));
        }
        let compressed = is_compressed(&file.path, entry.stream.compression.as_ref());
        let mut sink = HistoricalPrompts::default();
        let mut run = Run::new(
            &mut sink,
            None,
            &self.cancel,
            entry,
            file,
            compressed,
            &key,
            self.batch_limit,
            None,
        )?;
        run.read(None)?;
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        // 坏记录和末尾未写完的行由读取器跳过；整文件失败或 SQLite 未读完不能消费待办。
        if run.content_failed
            || (matches!(entry.stream.format, StreamFormat::Sqlite) && !run.sqlite_complete)
        {
            return Ok(None);
        }
        if (self.file_key)(&file.path)? != key {
            return Ok(None);
        }
        Ok(Some((key, sink.0)))
    }

    fn read_files(
        &mut self,
        files: &[DiscoveredFile],
        sink: &mut dyn UsageSink,
        track: bool,
    ) -> Result<ScanReport, IngestError> {
        // 清单在引擎生命周期内不变；全量扫描会重新确认根的状态，普通文件事件
        // 只需在尚未检查过的启动阶段检查一次，避免每条事件遍历所有历史文件。
        if track || self.timing_cleanup_pending {
            self.withdraw_retired_timing_sources(sink)?;
            self.timing_cleanup_pending = false;
        }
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
        if files.is_empty() {
            return Ok(ScanReport::default());
        }
        let mut ordered: Vec<_> = files.iter().collect();
        let canonical =
            |a: &&DiscoveredFile, b: &&DiscoveredFile| a.serial_key().cmp(&b.serial_key());
        let ranked = track && sink.accepts_ranked();
        // 监听事件按调用方的事件顺序提交。完整扫描复原清单的根/流声明次序。
        if track {
            ordered.sort_by(canonical);
        }
        let mut constrained = self.mixed.clone();
        if ranked {
            constrained.extend(
                files
                    .iter()
                    .filter(|f| !sink.ranks_plugin(&f.plugin_id))
                    .map(|f| f.plugin_id.clone()),
            );
            for pair in ordered.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                if a.plugin_id == b.plugin_id && (&a.path, &a.stream_id) > (&b.path, &b.stream_id) {
                    constrained.insert(a.plugin_id.clone());
                }
            }
        }
        if ranked {
            ordered.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| canonical(a, b)));
            // 多种重复策略不能交换顺序：仅这些插件的槽位回填其规范次序，其余仍最近优先。
            for plugin in &constrained {
                let mut group: Vec<_> = ordered
                    .iter()
                    .copied()
                    .filter(|f| &f.plugin_id == plugin)
                    .collect();
                group.sort_by(canonical);
                for (slot, file) in ordered
                    .iter_mut()
                    .filter(|f| &f.plugin_id == plugin)
                    .zip(group)
                {
                    *slot = file;
                }
            }
        }
        // zstd JSONL 为严格遵守“超限整文件拒收”需要先整体解压；大 JSON 文档需要
        // 整体构建对象树。此类任务在协调器里限一席，不让若干阻塞于互斥锁的线程占满池。
        let whole_files: HashSet<(&str, &str, &Path)> = files
            .iter()
            .filter(|f| {
                self.streams
                    .get(&(f.plugin_id.clone(), f.stream_id.clone()))
                    .is_some_and(|entry| {
                        is_compressed(&f.path, entry.stream.compression.as_ref())
                            || (matches!(entry.stream.format, StreamFormat::Json)
                                && f.size >= LARGE_FILE)
                    })
            })
            .map(|f| (f.plugin_id.as_str(), f.stream_id.as_str(), f.path.as_path()))
            .collect();
        let whole = |f: &DiscoveredFile| {
            whole_files.contains(&(f.plugin_id.as_str(), f.stream_id.as_str(), f.path.as_path()))
        };
        let worker = Reader {
            streams: &self.streams,
            sqlite_stamps: &self.sqlite_stamps,
            file_key: self.file_key,
            batch_limit: self.batch_limit,
            cancel: &self.cancel,
            progress: track.then_some(&*progress),
        };
        let workers = self.workers.min(ordered.len());
        let mut report = ScanReport::default();
        // 文件独立解析。每个活跃文件至多预读一批；只按同一串行参考顺序向单一写端提交。
        // 前面的文件尚未读完时，其余线程已在处理后续文件，单个大文件不会阻止首批提交。
        let mut stamp_updates = Vec::new();
        let completed = std::thread::scope(|scope| -> Result<(), IngestError> {
            let (jobs, queue) = bounded::<Job<'_>>(workers);
            for _ in 0..workers {
                let queue = queue.clone();
                let reader = &worker;
                scope.spawn(move || {
                    for (file, prev, tx) in queue {
                        let mut out = FilePipe(tx);
                        let result = reader.read_one(file, prev.as_ref(), &mut out);
                        let _ = out.0.send(Piece::Done(result));
                    }
                });
            }
            drop(queue);
            let mut work: VecDeque<_> = ordered.into();
            let mut pending = VecDeque::<(&DiscoveredFile, Receiver<Piece>)>::new();
            loop {
                while pending.len() < workers {
                    let busy_big = pending
                        .iter()
                        .filter(|(f, _)| f.size >= LARGE_FILE || whole(f))
                        .count();
                    let busy_whole = pending.iter().any(|(f, _)| whole(f));
                    let Some(file) = next_pending_file(
                        &mut work,
                        &constrained,
                        ranked,
                        workers,
                        busy_big,
                        busy_whole,
                        whole,
                    ) else {
                        break;
                    };
                    let prev = self
                        .states
                        .get(&(
                            file.plugin_id.clone(),
                            file.stream_id.clone(),
                            file.path.clone(),
                        ))
                        .cloned();
                    let (tx, rx) = bounded(1);
                    jobs.send((file, prev, tx)).expect("读取线程仍在运行");
                    pending.push_back((file, rx));
                }
                if pending.is_empty() {
                    break;
                }
                let multiplex = ranked;
                let ix = if multiplex {
                    // 同一混合策略插件中只有规范次序最前的活跃文件可提交；其他插件不受它阻塞。
                    let mut ready = crossbeam_channel::Select::new_biased();
                    let mut slots = Vec::with_capacity(pending.len());
                    for (i, (f, rx)) in pending.iter().enumerate() {
                        if !constrained.contains(&f.plugin_id)
                            || !pending.iter().any(|(before, _)| {
                                before.plugin_id == f.plugin_id && canonical(before, f).is_lt()
                            })
                        {
                            ready.recv(rx);
                            slots.push(i);
                        }
                    }
                    slots[ready.ready()]
                } else {
                    0
                };
                let (file, rx) = pending.remove(ix).expect("已注册的读取槽");
                let mut complete = false;
                if self.cancel.load(Ordering::Relaxed) {
                    return Err(IngestError::Cancelled);
                }
                match rx.recv().expect("文件读取线程必须报告完成") {
                    Piece::Batch(records, session_info, state) => {
                        let state = *state;
                        self.states.insert(
                            (
                                state.plugin_id.clone(),
                                state.stream_id.clone(),
                                state.path.clone(),
                            ),
                            state.clone(),
                        );
                        let ranked = ranked && !constrained.contains(&file.plugin_id);
                        if !session_info.is_empty() {
                            sink.batch_with_session_info(records, session_info, state, ranked);
                        } else if ranked {
                            sink.ranked_batch(records, state);
                        } else {
                            sink.batch(records, state);
                        }
                    }
                    Piece::Quota(reports) => sink.passive_quota(&file.plugin_id, reports),
                    Piece::Timing(timings, state) => {
                        let state = *state;
                        self.states.insert(
                            (
                                state.plugin_id.clone(),
                                state.stream_id.clone(),
                                state.path.clone(),
                            ),
                            state.clone(),
                        );
                        sink.timing_batch(timings, state);
                    }
                    Piece::Done(result) => {
                        complete = true;
                        match result {
                            Ok(ReadOutcome::Skipped) => {}
                            Ok(ReadOutcome::Read) => report.files_read += 1,
                            Ok(ReadOutcome::Database(stamp)) => {
                                report.files_read += 1;
                                stamp_updates.push((
                                    (
                                        file.plugin_id.clone(),
                                        file.stream_id.clone(),
                                        file.path.clone(),
                                    ),
                                    stamp,
                                ));
                            }
                            Err(IngestError::Cancelled) => return Err(IngestError::Cancelled),
                            Err(error) => {
                                stamp_updates.push((
                                    (
                                        file.plugin_id.clone(),
                                        file.stream_id.clone(),
                                        file.path.clone(),
                                    ),
                                    None,
                                ));
                                report.failures.push(FileFailure {
                                    plugin_id: file.plugin_id.clone(),
                                    stream_id: file.stream_id.clone(),
                                    path: file.path.clone(),
                                    error,
                                });
                            }
                        }
                    }
                }
                if complete {
                    if track {
                        progress.files_done.fetch_add(1, Ordering::Relaxed);
                    }
                } else if multiplex {
                    pending.push_back((file, rx));
                } else {
                    pending.push_front((file, rx));
                }
            }
            Ok(())
        });
        if let Err(error) = completed {
            self.sqlite_stamps.clear();
            return Err(error);
        }
        // FIFO 中最后一个 FileState 已交给写端、整个读取批未取消后才发布。进程重启必重查。
        for (key, stamp) in stamp_updates {
            match stamp {
                Some(stamp) => {
                    self.sqlite_stamps.insert(key, stamp);
                }
                None => {
                    self.sqlite_stamps.remove(&key);
                }
            }
        }
        Ok(report)
    }

    fn withdraw_retired_timing_sources(
        &mut self,
        sink: &mut dyn UsageSink,
    ) -> Result<(), IngestError> {
        if self.is_cancelled() {
            return Err(IngestError::Cancelled);
        }
        let mut retired: Vec<_> = self
            .states
            .iter()
            .filter(|(key, state)| {
                // 禁用、失效或未授权的插件不能撤回历史计时。
                if !state.context.contains_key("request_timing_digest")
                    || !self.digests.contains_key(&key.0)
                {
                    return false;
                }
                match self.streams.get(&(key.0.clone(), key.1.clone())) {
                    None => true,
                    Some(entry) if entry.stream.kind != Some(StreamKind::RequestTiming) => true,
                    Some(entry) => {
                        !same_timing_digest(Some(state), entry)
                            && self.discovery.timing_scope_excludes(&key.0, &key.1, &key.2)
                    }
                }
            })
            .map(|(key, _)| key.clone())
            .collect();
        retired.sort();
        for key in retired {
            if self.is_cancelled() {
                return Err(IngestError::Cancelled);
            }
            sink.reset_file(&key.0, &key.1, &key.2);
            self.states.remove(&key);
            self.sqlite_stamps.remove(&key);
        }
        Ok(())
    }
}

const LARGE_FILE: u64 = 8 * 1024 * 1024;
/// 有多个读线程时，大文件最多占到倒数第二席，只要还有可运行的小文件。等待队列内
/// 同一混合策略插件的早文件不可越过；所有小文件跑完后释放保留席给其余大文件。
fn next_pending_file<'a>(
    queue: &mut VecDeque<&'a DiscoveredFile>,
    constrained: &HashSet<String>,
    ranked: bool,
    workers: usize,
    busy_big: usize,
    busy_whole: bool,
    whole: impl Fn(&DiscoveredFile) -> bool,
) -> Option<&'a DiscoveredFile> {
    let first = *queue.front()?;
    let block_whole = busy_whole && whole(first);
    if !ranked {
        return if block_whole { None } else { queue.pop_front() };
    }
    let reserve =
        workers > 1 && busy_big >= workers - 1 && (first.size >= LARGE_FILE || whole(first));
    if !block_whole && !reserve {
        return queue.pop_front();
    }
    let mut seen = HashSet::new();
    let mut fallback = None;
    let preferred = queue.iter().enumerate().find_map(|(index, f)| {
        let allowed_order =
            !constrained.contains(&f.plugin_id) || seen.insert(f.plugin_id.as_str());
        if !allowed_order || (busy_whole && whole(f)) {
            return None;
        }
        if reserve && (f.size >= LARGE_FILE || whole(f)) {
            fallback.get_or_insert(index);
            return None;
        }
        Some(index)
    });
    preferred.or(fallback).and_then(|index| queue.remove(index))
}

type Job<'a> = (&'a DiscoveredFile, Option<FileState>, Sender<Piece>);
type Reports = Vec<(Vec<QuotaWindow>, Timestamp)>;
enum ReadOutcome {
    Skipped,
    Read,
    Database(Option<Box<SqliteStamp>>),
}
enum Piece {
    Batch(
        Vec<(UsageRecord, DuplicatePolicy)>,
        Vec<SessionInfo>,
        Box<FileState>,
    ),
    Quota(Reports),
    Timing(Vec<RequestTiming>, Box<FileState>),
    Done(Result<ReadOutcome, IngestError>),
}
struct FilePipe(Sender<Piece>);

trait BatchSink {
    fn batch(
        &mut self,
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        session_info: Vec<SessionInfo>,
        file: FileState,
    );
    fn passive_quota(&mut self, reports: Reports);
    fn timing_batch(&mut self, _timings: Vec<RequestTiming>, _file: FileState) {}
}
impl BatchSink for FilePipe {
    fn batch(
        &mut self,
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        session_info: Vec<SessionInfo>,
        file: FileState,
    ) {
        let _ = self
            .0
            .send(Piece::Batch(records, session_info, Box::new(file)));
    }
    fn passive_quota(&mut self, reports: Reports) {
        let _ = self.0.send(Piece::Quota(reports));
    }
    fn timing_batch(&mut self, timings: Vec<RequestTiming>, file: FileState) {
        let _ = self.0.send(Piece::Timing(timings, Box::new(file)));
    }
}
#[derive(Default)]
struct HistoricalPrompts(HashMap<String, String>);

impl BatchSink for HistoricalPrompts {
    fn batch(
        &mut self,
        _: Vec<(UsageRecord, DuplicatePolicy)>,
        session_info: Vec<SessionInfo>,
        _: FileState,
    ) {
        for info in session_info {
            if let Some(prompt) = info.prompt.filter(|prompt| !prompt.is_empty()) {
                self.0.entry(info.session).or_insert(prompt);
            }
        }
    }

    fn passive_quota(&mut self, _: Reports) {}
}

struct Reader<'a> {
    sqlite_stamps: &'a HashMap<StateKey, Box<SqliteStamp>>,
    streams: &'a HashMap<(String, String), StreamEntry>,
    file_key: FileKeyFn,
    batch_limit: usize,
    cancel: &'a AtomicBool,
    progress: Option<&'a ScanProgress>,
}
impl Reader<'_> {
    fn read_one(
        &self,
        file: &DiscoveredFile,
        prev: Option<&FileState>,
        sink: &mut dyn BatchSink,
    ) -> Result<ReadOutcome, IngestError> {
        let progress = self.progress;
        let Some(entry) = self
            .streams
            .get(&(file.plugin_id.clone(), file.stream_id.clone()))
        else {
            return Ok(ReadOutcome::Skipped);
        };
        let format = &entry.stream.format;
        let request_timing = entry.stream.kind == Some(StreamKind::RequestTiming);
        let compressed = is_compressed(&file.path, entry.stream.compression.as_ref());
        let sqlite = matches!(format, StreamFormat::Sqlite);
        // SQLite 普通元数据不反映 WAL 事务；周期扫描同时比较主库与 WAL。
        // watch 事件始终重查游标；锁住、写入中或不能可靠识别日志格式均保守重查。
        let db_key = sqlite.then(|| {
            (
                file.plugin_id.clone(),
                file.stream_id.clone(),
                file.path.clone(),
            )
        });
        let stamp = sqlite
            .then(|| {
                if request_timing {
                    SqliteStamp::read_timing(&file.path)
                } else {
                    SqliteStamp::read(&file.path)
                }
            })
            .flatten();
        let stable_db = self.progress.is_some()
            && prev.is_some()
            && (!request_timing || same_timing_digest(prev, entry))
            && db_key
                .as_ref()
                .zip(stamp.as_ref())
                .is_some_and(|(k, s)| self.sqlite_stamps.get(k).map(Box::as_ref) == Some(s));
        let unchanged = !sqlite
            && prev.is_some_and(|p| {
                p.size == file.size
                    && if request_timing {
                        p.mtime == file.mtime && same_timing_digest(prev, entry)
                    } else {
                        p.mtime.as_millisecond() == file.mtime.as_millisecond()
                    }
            });
        // 计时快路径也必须核实物理文件身份；同路径替换可以保留大小与精确修改时间。
        // 原用量的快路径保持不变。
        let timing_key = if request_timing {
            match (self.file_key)(&file.path) {
                Ok(key) => Some(key),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(ReadOutcome::Skipped);
                }
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        if (unchanged || stable_db)
            && (!request_timing
                || prev.is_some_and(|state| timing_key.as_ref() == Some(&state.file_key)))
        {
            if let Some(progress) = progress {
                progress.bytes_done.fetch_add(file.size, Ordering::Relaxed);
            }
            return Ok(ReadOutcome::Skipped);
        }
        let key = if let Some(key) = timing_key {
            key
        } else {
            match (self.file_key)(&file.path) {
                Ok(key) => key,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(ReadOutcome::Skipped);
                }
                Err(error) => return Err(error.into()),
            }
        };
        if request_timing {
            let result = match format {
                StreamFormat::Sqlite => self.read_timing_snapshot(file, entry, &key, stamp, sink),
                StreamFormat::Jsonl if !compressed => {
                    self.read_timing_jsonl(file, entry, &key, sink)
                }
                _ => Err(IngestError::Manifest(
                    "计时数据流仅支持 SQLite 和未压缩 JSONL".into(),
                )),
            };
            if let Some(progress) = progress {
                progress.bytes_done.fetch_add(file.size, Ordering::Relaxed);
            }
            return result;
        }
        // jsonl 是否从头重读由打开文件时的实际大小决定（read_jsonl_inner 在处理首条记录前通知重置）。
        let resume = match format {
            StreamFormat::Jsonl => prev.filter(|p| !compressed && p.file_key == key),
            StreamFormat::Json => None,
            StreamFormat::Sqlite => prev.filter(|p| p.file_key == key),
        };
        let mut run = Run::new(
            sink,
            progress,
            self.cancel,
            entry,
            file,
            compressed,
            &key,
            self.batch_limit,
            resume,
        )?;
        let result = run.read(prev);
        if let Some(progress) = progress {
            progress
                .bytes_done
                .fetch_add(file.size.saturating_sub(run.reported), Ordering::Relaxed);
        }
        result?;
        Ok(if sqlite {
            let stable = stamp.filter(|s| {
                run.sqlite_complete && SqliteStamp::read(&file.path).as_ref() == Some(s)
            });
            ReadOutcome::Database(stable.map(Box::new))
        } else {
            ReadOutcome::Read
        })
    }

    /// 计时补充记录没有单调新增保证：较早的步骤也可能迟到或改写，
    /// 因此每次变化完整读取。锁住、失败、中断或 DB 仍在变化时不推进游标，
    /// 也不把上一份成功数据误清空。
    fn read_timing_snapshot(
        &self,
        file: &DiscoveredFile,
        entry: &StreamEntry,
        key: &str,
        before: Option<SqliteStamp>,
        sink: &mut dyn BatchSink,
    ) -> Result<ReadOutcome, IngestError> {
        let stream = &entry.stream;
        let signature = entry
            .timing_digest
            .as_ref()
            .ok_or_else(|| IngestError::Manifest("计时数据流缺少摘要".into()))?;
        let query = stream
            .query
            .as_deref()
            .ok_or_else(|| IngestError::Manifest("sqlite 数据流缺少 query".into()))?;
        let cursor = stream
            .cursor
            .as_deref()
            .ok_or_else(|| IngestError::Manifest("sqlite 数据流缺少 cursor".into()))?;
        let mut output = Output::default();
        let mut context = FileContext::default();
        let result = read_sqlite(
            &file.path,
            query,
            cursor,
            stream.json_columns.as_deref().unwrap_or(&[]),
            None,
            &mut |item| {
                if self.cancel.load(Ordering::Relaxed) {
                    return Err(IngestError::Cancelled);
                }
                entry.runner.process(
                    &item,
                    FileInfo {
                        path: &file.path,
                        relative: &file.relative,
                    },
                    &mut context,
                    &mut output,
                );
                Ok(())
            },
        )?;
        if self.cancel.load(Ordering::Relaxed) {
            return Err(IngestError::Cancelled);
        }
        if !matches!(result.status, ReadStatus::Done) {
            return Ok(ReadOutcome::Database(None));
        }
        if result.bad_lines != 0 || output.last_error.is_some() || result.last_error.is_some() {
            return Ok(ReadOutcome::Database(None));
        }
        let Some(stable) =
            before.filter(|old| SqliteStamp::read_timing(&file.path).as_ref() == Some(old))
        else {
            return Ok(ReadOutcome::Database(None));
        };
        if (self.file_key)(&file.path)? != key {
            return Ok(ReadOutcome::Database(None));
        }
        commit_timing_snapshot(sink, file, key, signature, output.request_timing, result);
        Ok(ReadOutcome::Database(Some(Box::new(stable))))
    }

    fn read_timing_jsonl(
        &self,
        file: &DiscoveredFile,
        entry: &StreamEntry,
        key: &str,
        sink: &mut dyn BatchSink,
    ) -> Result<ReadOutcome, IngestError> {
        let signature = entry
            .timing_digest
            .as_ref()
            .ok_or_else(|| IngestError::Manifest("计时数据流缺少摘要".into()))?;
        let before = fs::metadata(&file.path)?;
        let mut output = Output::default();
        let mut context = FileContext::default();
        let result = read_jsonl_inner(
            &file.path,
            false,
            None,
            key,
            Some(self.cancel),
            None,
            &|_| true,
            &mut |event| {
                if let JsonlEvent::Item(item) = event {
                    entry.runner.process(
                        &item,
                        FileInfo {
                            path: &file.path,
                            relative: &file.relative,
                        },
                        &mut context,
                        &mut output,
                    );
                }
                Ok(())
            },
        )?;
        if self.cancel.load(Ordering::Relaxed) {
            return Err(IngestError::Cancelled);
        }
        let after = fs::metadata(&file.path)?;
        // JSONL 只产出换行结束的行。未写完的尾行、坏行、规则错误或版本变化都不撤回上一份快照。
        if !matches!(result.status, ReadStatus::Done)
            || result.bad_lines != 0
            || result.last_error.is_some()
            || output.last_error.is_some()
            || result.offset != result.size
            || result.size != before.len()
            || before.len() != after.len()
            || before.modified()? != after.modified()?
            || (self.file_key)(&file.path)? != key
        {
            return Ok(ReadOutcome::Read);
        }
        commit_timing_snapshot(sink, file, key, signature, output.request_timing, result);
        Ok(ReadOutcome::Read)
    }
}

fn same_timing_digest(prev: Option<&FileState>, entry: &StreamEntry) -> bool {
    prev.and_then(|p| p.context.get("request_timing_digest"))
        .and_then(serde_json::Value::as_str)
        == entry.timing_digest.as_deref()
}

fn commit_timing_snapshot(
    sink: &mut dyn BatchSink,
    file: &DiscoveredFile,
    key: &str,
    signature: &str,
    timings: Vec<RequestTiming>,
    result: crate::ReadResult,
) {
    let mut context = Map::new();
    context.insert(
        "request_timing_digest".into(),
        serde_json::Value::String(signature.into()),
    );
    sink.timing_batch(
        timings,
        FileState {
            plugin_id: file.plugin_id.clone(),
            stream_id: file.stream_id.clone(),
            path: file.path.clone(),
            file_key: key.into(),
            size: result.size,
            mtime: result.mtime,
            offset: result.offset,
            cursor: result.cursor,
            context,
            bad_records: 0,
            last_error: None,
            inapplicable: false,
            read_at: Timestamp::now(),
        },
    );
}

fn existing_target(path: &Path) -> Result<Option<PathBuf>, IngestError> {
    match fs::canonicalize(path) {
        Ok(actual) => Ok(Some(actual)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(with_path(path, e.into())),
    }
}

/// 根与文件都按真实路径比较；即使原数据流已移除，清除时仍须使用账本中的原始路径。
fn is_current_file(path: &Path, roots: &[(PathBuf, bool)]) -> Result<bool, IngestError> {
    if roots.is_empty() {
        return Ok(false);
    }
    let Some(actual) = existing_target(path)? else {
        return Ok(false);
    };
    if !roots.iter().any(|(root, file)| {
        if *file {
            actual == *root
        } else {
            actual.starts_with(root)
        }
    }) {
        return Ok(false);
    }
    match fs::metadata(&actual) {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(with_path(path, e.into())),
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
    sqlite_complete: bool,
    content_failed: bool,
    sink: &'a mut dyn BatchSink,
    progress: Option<&'a ScanProgress>,
    cancel: &'a AtomicBool,
    entry: &'a StreamEntry,
    file: &'a DiscoveredFile,
    compressed: bool,
    limit: usize,
    ctx: FileContext,
    out: Output,
    records: Vec<(UsageRecord, DuplicatePolicy)>,
    session_info: Vec<SessionInfo>,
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
        sink: &'a mut dyn BatchSink,
        progress: Option<&'a ScanProgress>,
        cancel: &'a AtomicBool,
        entry: &'a StreamEntry,
        file: &'a DiscoveredFile,
        compressed: bool,
        file_key: &str,
        limit: usize,
        resume: Option<&FileState>,
    ) -> Result<Self, IngestError> {
        let mut checkpoint = resume.map_or_else(Map::new, |prev| prev.context.clone());
        let ctx = match resume {
            Some(_) => entry.runner.restore_checkpoint(&mut checkpoint)?,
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
            context: checkpoint,
            bad_records: resume.map_or(0, |prev| prev.bad_records),
            last_error: resume.and_then(|prev| prev.last_error.clone()),
            inapplicable: false,
            read_at: Timestamp::now(),
        };
        Ok(Self {
            sqlite_complete: false,
            content_failed: false,
            sink,
            progress,
            cancel,
            entry,
            file,
            compressed,
            limit,
            ctx,
            out: Output::default(),
            records: Vec::new(),
            session_info: Vec::new(),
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
        let ready = std::cell::Cell::new(prefilter.is_none_or(|p| p.ready(&self.ctx)));
        let result = read_jsonl_inner(
            &file.path,
            self.compressed,
            stamp.as_ref(),
            &key,
            Some(cancel),
            Some((file.size, file.mtime)),
            &|raw| !ready.get() || prefilter.is_none_or(|filter| filter.accepts(raw)),
            &mut |event| match event {
                JsonlEvent::Reset => {
                    self.reset_state();
                    ready.set(prefilter.is_none_or(|p| p.ready(&self.ctx)));
                    Ok(())
                }
                JsonlEvent::Item(item) => {
                    if self.is_cancelled() {
                        return Err(IngestError::Cancelled);
                    }
                    self.item(&item);
                    if !ready.get() {
                        ready.set(prefilter.is_none_or(|p| p.ready(&self.ctx)));
                    }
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
        if !entry.runner.metadata_only() {
            state.bad_records += result.bad_lines;
        }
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
        if !entry.runner.metadata_only() {
            state.bad_records += result.bad_lines;
        }
        if result.last_error.is_some() {
            state.last_error = result.last_error;
        }
        match result.status {
            ReadStatus::Done => {
                self.sqlite_complete = true;
            }
            // 被锁：没有新内容时保持原状态，等下次变化。
            ReadStatus::Locked if self.records.is_empty() && self.session_info.is_empty() => {
                return Ok(());
            }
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
        self.bad = u64::from(!self.entry.runner.metadata_only());
        self.content_failed = true;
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
        self.session_info.append(&mut self.out.session_info);
        self.quota.append(&mut self.out.quota);
        let bad = std::mem::take(&mut self.out.bad_records);
        if !entry.runner.metadata_only() {
            self.bad += bad;
        }
        if let Some(error) = self.out.last_error.take() {
            self.last_error = Some(error);
        }
        if self.items >= self.limit || self.records.len() + self.session_info.len() >= self.limit {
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
        let nothing_new =
            self.records.is_empty() && self.quota.is_empty() && self.session_info.is_empty();
        if nothing_new && prev.is_some_and(|prev| unchanged_state(prev, &state, sqlite)) {
            return;
        }
        self.send(state);
    }

    /// 送出累积的记录与状态。记录超过批上限时，前面的批沿用上一次的状态，只有最后一批推进状态。
    fn send(&mut self, state: FileState) {
        let mut records = std::mem::take(&mut self.records).into_iter();
        let mut info = std::mem::take(&mut self.session_info).into_iter();
        self.items = 0;
        while records.len().saturating_add(info.len()) > self.limit {
            let batch: Vec<_> = records.by_ref().take(self.limit).collect();
            let entries = info.by_ref().take(self.limit - batch.len()).collect();
            self.sink.batch(batch, entries, self.committed.clone());
        }
        self.sink
            .batch(records.collect(), info.collect(), state.clone());
        if !self.quota.is_empty() {
            let reports = std::mem::take(&mut self.quota);
            self.sink.passive_quota(reports);
        }
        self.committed = state;
    }
}

#[cfg(test)]
mod scheduler_tests {
    use super::*;
    #[test]
    fn small_file_has_a_reserved_lane_without_reordering_a_mixed_plugin() {
        let file = |id: &str, size: u64| DiscoveredFile {
            plugin_id: id.into(),
            stream_id: "s".into(),
            path: "file".into(),
            relative: "file".into(),
            size,
            mtime: Timestamp::UNIX_EPOCH,
            root_order: 0,
            stream_order: 0,
        };
        let a = file("mixed", LARGE_FILE);
        let b = file("mixed", 2);
        let c = file("other", LARGE_FILE);
        let d = file("tiny", 1);
        let z1 = file("compressed-a", 1);
        let z2 = file("compressed-b", 2);
        let expensive = |f: &DiscoveredFile| f.plugin_id.starts_with("compressed");
        let mut high_mem = VecDeque::from([&z1, &z2, &d]);
        assert_eq!(
            next_pending_file(&mut high_mem, &HashSet::new(), true, 8, 0, false, expensive)
                .unwrap()
                .plugin_id,
            "compressed-a"
        );
        assert_eq!(
            next_pending_file(&mut high_mem, &HashSet::new(), true, 8, 1, true, expensive)
                .unwrap()
                .plugin_id,
            "tiny"
        );
        assert!(
            next_pending_file(&mut high_mem, &HashSet::new(), true, 8, 1, true, expensive)
                .is_none()
        );
        assert_eq!(
            next_pending_file(&mut high_mem, &HashSet::new(), true, 8, 0, false, expensive)
                .unwrap()
                .plugin_id,
            "compressed-b"
        );
        let constrained = HashSet::from([String::from("mixed")]);
        let mut q = VecDeque::from([&a, &b, &c, &d]);
        assert_eq!(
            next_pending_file(&mut q, &constrained, true, 8, 7, false, |_| false)
                .unwrap()
                .plugin_id,
            "tiny"
        );
        assert_eq!(
            next_pending_file(&mut q, &constrained, true, 8, 7, false, |_| false)
                .unwrap()
                .plugin_id,
            "mixed"
        );
        assert_eq!(
            next_pending_file(&mut q, &constrained, true, 8, 7, false, |_| false)
                .unwrap()
                .size,
            2
        );
        assert_eq!(
            next_pending_file(&mut q, &constrained, true, 8, 7, false, |_| false)
                .unwrap()
                .plugin_id,
            "other"
        );
    }
}
