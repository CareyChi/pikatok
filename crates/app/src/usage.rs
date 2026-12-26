//! 用量线程：启动时比对插件状态并重读、首次导入，之后按文件事件增量读取，记录送入写线程。

use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, at, never, select_biased, unbounded};
use ingest::{
    DiscoveredFile, IngestError, ScanProgress, ScanReport, UsageEngine, UsageSink, Watcher,
};
use jiff::Timestamp;
use model::{
    DuplicatePolicy, ExtraRoot, FileState, PluginPatch, QuotaWindow, RequestTiming, SessionInfo,
    UsageRecord, WriteRequest,
};
use plugin::{
    BuiltinPlugin, Environment, HostInfo, LoadedPlugin, PluginSource, PluginStateRow, PluginStatus,
    RereadAction, UserRoot, compare_digests, load_plugins, resolve_roots,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use store::StoreError;

mod installations;
pub use installations::{InstallationBaseline, initialize_installations};

use crate::platform;
use crate::quota_service::QuotaControl;

/// 本体支持的插件接口版本（[plugin-spec.md](../../../docs/plugin-spec.md) §11）。
pub const PLUGIN_API_VERSION: i64 = 1;
/// 写队列达到此长度时，用量批与文件清除先等待，使首次导入不把整份历史攒在内存里，也不在退出时留下大量积压。
const MAX_QUEUED_BATCHES: usize = 1;

#[derive(Debug, thiserror::Error)]
pub enum UsageError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Registry(#[from] plugin::RegistryError),
    #[error(transparent)]
    Ingest(#[from] IngestError),
    #[error("数据库中的 {0} 无效")]
    InvalidStored(&'static str),
    #[error("时间转换失败: {0}")]
    Time(#[from] jiff::Error),
    #[error("数据库中的 JSON 无效: {0}")]
    Json(#[from] serde_json::Error),
    #[error("写线程已关闭")]
    WriterClosed,
    #[error("用量线程已关闭")]
    Closed,
    #[error("无法启动用量线程: {0}")]
    Spawn(#[source] io::Error),
    #[error("用量线程发生 panic")]
    Panicked,
}

/// 把引擎的输出转为写请求。
pub struct WriterSink {
    sender: Sender<WriteRequest>,
    closed: bool,
    ranked: bool,
    ranked_plugins: std::collections::HashSet<String>,
    passive: Option<QuotaControl>,
    /// 用量线程的停止标志。
    stop: Arc<AtomicBool>,
}

impl WriterSink {
    pub fn new(sender: Sender<WriteRequest>) -> Self {
        Self {
            sender,
            closed: false,
            ranked: false,
            ranked_plugins: Default::default(),
            passive: None,
            stop: Arc::default(),
        }
    }

    pub fn request(&mut self, request: WriteRequest) {
        if !self.closed {
            // 发送失败表示写线程已退出，原因由其 `join()` 返回。
            self.closed = self.sender.send(request).is_err();
        }
    }

    pub fn closed(&self) -> bool {
        self.closed
    }

    /// 等待写队列空出。停止标志置位后不再等待，调用方仍须发出请求：引擎在返回后推进内存状态。
    fn wait_for_queue(&self) {
        // 写线程退出后队列被丢弃，长度归零，等待随之结束。
        while !self.closed
            && !self.stop.load(Ordering::Acquire)
            && self.sender.len() >= if self.ranked { 64 } else { MAX_QUEUED_BATCHES }
        {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

impl UsageSink for WriterSink {
    fn accepts_ranked(&self) -> bool {
        self.ranked
    }
    fn ranks_plugin(&self, plugin_id: &str) -> bool {
        self.ranked && self.ranked_plugins.contains(plugin_id)
    }
    fn ranked_batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        self.wait_for_queue();
        self.request(WriteRequest::UsageRanked { records, file });
    }
    fn batch_with_session_info(
        &mut self,
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        session_info: Vec<SessionInfo>,
        file: FileState,
        ranked: bool,
    ) {
        self.wait_for_queue();
        self.request(WriteRequest::UsageWithSessionInfo {
            records,
            file,
            session_info,
            ranked,
        });
    }
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        self.wait_for_queue();
        self.request(WriteRequest::Usage { records, file });
    }
    fn timing_batch(&mut self, timings: Vec<RequestTiming>, file: FileState) {
        self.wait_for_queue();
        self.request(WriteRequest::RequestTiming { timings, file });
    }

    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path) {
        self.wait_for_queue();
        self.request(WriteRequest::ResetFile {
            plugin_id: plugin_id.to_owned(),
            stream_id: stream_id.to_owned(),
            path: path.to_path_buf(),
        });
    }

    fn reread_done(&mut self, plugin_id: &str, usage_digest: &str, dedup_digest: &str) {
        self.request(WriteRequest::PluginState {
            id: plugin_id.to_owned(),
            patch: PluginPatch {
                enabled: None,
                approved_digest: None,
                approved_access: None,
                extra_roots: None,
                usage_digest: Some(Some(usage_digest.to_owned())),
                dedup_digest: Some(Some(dedup_digest.to_owned())),
            },
        });
    }

    fn passive_quota(&mut self, plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>) {
        if let Some(control) = &self.passive {
            let _ = control.passive_quota(plugin_id, reports);
        }
    }
}

fn sql<T, E: Into<StoreError>>(result: Result<T, E>) -> Result<T, UsageError> {
    result.map_err(|error| UsageError::Store(error.into()))
}

#[derive(Deserialize)]
struct StoredRoot {
    id: Option<String>,
    path: PathBuf,
}

/// 读取 `plugins` 表。
pub fn read_plugin_rows(db_path: &Path) -> Result<Vec<PluginStateRow>, UsageError> {
    let db = store::open_read_only(db_path)?;
    let mut statement = sql(db.prepare(
        "SELECT id, enabled, approved_digest, extra_roots, usage_digest, dedup_digest,
                approved_access, last_detected
         FROM plugins ORDER BY id",
    ))?;
    let rows = sql(statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, bool>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, Option<bool>>(7)?,
        ))
    }))?;
    let rows = sql(rows.collect::<Result<Vec<_>, _>>())?;
    rows.into_iter()
        .map(
            |(
                id,
                enabled,
                approved_digest,
                extra_roots,
                usage_digest,
                dedup_digest,
                approved_access,
                last_detected,
            )| {
                let roots: Vec<StoredRoot> = serde_json::from_str(&extra_roots)?;
                Ok(PluginStateRow {
                    id,
                    enabled,
                    approved_digest,
                    approved_access,
                    last_detected,
                    extra_roots: roots
                        .into_iter()
                        .map(|root| ExtraRoot {
                            id: root.id,
                            path: root.path,
                        })
                        .collect(),
                    usage_digest,
                    dedup_digest,
                })
            },
        )
        .collect()
}

struct RawFile {
    plugin_id: String,
    stream_id: String,
    path: String,
    file_key: String,
    size: i64,
    mtime: i64,
    offset: i64,
    cursor: Option<String>,
    context: Option<String>,
    bad_records: i64,
    last_error: Option<String>,
    inapplicable: bool,
    read_at: i64,
}

fn unsigned(value: i64, column: &'static str) -> Result<u64, UsageError> {
    u64::try_from(value).map_err(|_| UsageError::InvalidStored(column))
}

/// 读取 `files` 表。
pub fn read_file_states(db_path: &Path) -> Result<Vec<FileState>, UsageError> {
    let db = store::open_read_only(db_path)?;
    let mut statement = sql(db.prepare(
        "SELECT plugin_id, stream_id, path, file_key, size, mtime, offset, cursor, context,
                bad_records, last_error, inapplicable, read_at
         FROM files",
    ))?;
    let rows = sql(statement.query_map([], |row| {
        Ok(RawFile {
            plugin_id: row.get(0)?,
            stream_id: row.get(1)?,
            path: row.get(2)?,
            file_key: row.get(3)?,
            size: row.get(4)?,
            mtime: row.get(5)?,
            offset: row.get(6)?,
            cursor: row.get(7)?,
            context: row.get(8)?,
            bad_records: row.get(9)?,
            last_error: row.get(10)?,
            inapplicable: row.get(11)?,
            read_at: row.get(12)?,
        })
    }))?;
    let rows = sql(rows.collect::<Result<Vec<_>, _>>())?;
    rows.into_iter()
        .map(|raw| {
            Ok(FileState {
                plugin_id: raw.plugin_id,
                stream_id: raw.stream_id,
                path: PathBuf::from(raw.path),
                file_key: raw.file_key,
                size: unsigned(raw.size, "files.size")?,
                mtime: Timestamp::from_millisecond(raw.mtime)?,
                offset: unsigned(raw.offset, "files.offset")?,
                cursor: raw
                    .cursor
                    .as_deref()
                    .map(serde_json::from_str::<Value>)
                    .transpose()?,
                context: match raw.context.as_deref() {
                    Some(text) => serde_json::from_str::<Map<String, Value>>(text)?,
                    None => Map::new(),
                },
                bad_records: unsigned(raw.bad_records, "files.bad_records")?,
                last_error: raw.last_error,
                inapplicable: raw.inapplicable,
                read_at: Timestamp::from_millisecond(raw.read_at)?,
            })
        })
        .collect()
}

pub struct UsageConfig {
    /// 已迁移的数据库文件。
    pub db_path: PathBuf,
    /// 内置插件（目录名，清单文本）。
    pub builtin: Vec<(String, String)>,
    pub user_plugin_dir: PathBuf,
    pub env: Environment,
    pub sender: Sender<WriteRequest>,
    pub passive: Option<QuotaControl>,
}

/// 读取插件状态并加载内置与用户插件。
pub fn load_usage_plugins(
    config: &UsageConfig,
) -> Result<(Vec<LoadedPlugin>, Vec<PluginStateRow>), UsageError> {
    let builtin: Vec<_> = config
        .builtin
        .iter()
        .map(|(directory, manifest)| (directory.as_str(), manifest.as_str()))
        .collect();
    load_plugin_registry(&config.db_path, &builtin, &config.user_plugin_dir)
}

/// 按数据库中的启用与授权状态加载插件清单。
pub fn load_plugin_registry(
    db_path: &Path,
    manifests: &[(&str, &str)],
    user_plugin_dir: &Path,
) -> Result<(Vec<LoadedPlugin>, Vec<PluginStateRow>), UsageError> {
    let rows = read_plugin_rows(db_path)?;
    let builtin: Vec<_> = manifests
        .iter()
        .map(|(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect();
    let host = HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: env!("CARGO_PKG_VERSION")
            .parse()
            .expect("包版本号是合法的语义化版本"),
        other_ids: Vec::new(),
    };
    let plugins = load_plugins(&builtin, user_plugin_dir, &host, &rows)?;
    Ok((plugins, rows))
}

/// 启动阶段（插件重读与全量扫描）的结果。
#[derive(Debug)]
pub struct StartupReport {
    /// `files_read` 合计重读与扫描读取的文件数；`failures` 只含扫描的失败。
    pub scan: ScanReport,
    /// 重读失败的插件；其余插件与扫描不受影响。
    pub reread_failures: Vec<(String, IngestError)>,
}

pub struct UsageThread {
    pub progress: Arc<ScanProgress>,
    /// 启动阶段结束后收到一条。
    pub ready: Receiver<StartupReport>,
    /// 运行中增量读取失败的原因。
    pub errors: Receiver<IngestError>,
    pub control: UsageControl,
    stop: Arc<AtomicBool>,
    thread: JoinHandle<Result<(), UsageError>>,
}

#[derive(Clone)]
pub struct UsageControl(Sender<Command>);

enum Command {
    Pause,
    Resume,
    ScanNow,
    ReloadPlugins,
    RefreshInterval(Duration),
    Stop,
}

impl UsageControl {
    pub fn pause(&self) -> Result<(), UsageError> {
        self.send(Command::Pause)
    }

    pub fn resume(&self) -> Result<(), UsageError> {
        self.send(Command::Resume)
    }

    pub fn scan_now(&self) -> Result<(), UsageError> {
        self.send(Command::ScanNow)
    }

    pub fn reload_plugins(&self) -> Result<(), UsageError> {
        self.send(Command::ReloadPlugins)
    }

    /// 设置定时重扫间隔，自上一次扫描结束起计，扫描方式同 [`scan_now`](Self::scan_now)；
    /// 暂停期间不扫。设置前没有定时重扫。
    pub fn set_refresh_interval(&self, interval: Duration) -> Result<(), UsageError> {
        self.send(Command::RefreshInterval(interval))
    }

    fn send(&self, command: Command) -> Result<(), UsageError> {
        self.0.send(command).map_err(|_| UsageError::Closed)
    }
}

impl UsageThread {
    /// 停止监听并等待线程退出，返回线程的失败原因。
    pub fn stop(self) -> Result<(), UsageError> {
        // 先置位再发命令：排在 `Stop` 之前的命令引发的读取同样取消。
        self.stop.store(true, Ordering::Release);
        // 若线程已经退出，直接取回退出原因。
        let _ = self.control.send(Command::Stop);
        self.thread.join().map_err(|_| UsageError::Panicked)?
    }
}

pub fn spawn_usage(config: UsageConfig) -> Result<UsageThread, UsageError> {
    spawn_usage_after_installation_check(config, InstallationBaseline::default())
}

pub fn spawn_usage_after_installation_check(
    config: UsageConfig,
    baseline: InstallationBaseline,
) -> Result<UsageThread, UsageError> {
    spawn_usage_inner(config, Some(baseline))
}

/// 显式选定清单的离线报表不依赖本机安装情况，也不启动安装轮询。
pub fn spawn_report_usage(config: UsageConfig) -> Result<UsageThread, UsageError> {
    spawn_usage_inner(config, None)
}

fn spawn_usage_inner(
    config: UsageConfig,
    baseline: Option<InstallationBaseline>,
) -> Result<UsageThread, UsageError> {
    let progress = Arc::new(ScanProgress::default());
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready) = unbounded();
    let (errors_tx, errors) = unbounded();
    let (control, commands) = unbounded();
    let thread_progress = Arc::clone(&progress);
    let thread_stop = Arc::clone(&stop);
    let thread = thread::Builder::new()
        .name("pikatok-usage".into())
        .spawn(move || {
            run(
                &config,
                baseline,
                &thread_progress,
                &thread_stop,
                &ready_tx,
                &errors_tx,
                &commands,
            )
        })
        .map_err(UsageError::Spawn)?;
    Ok(UsageThread {
        progress,
        ready,
        errors,
        control: UsageControl(control),
        stop,
        thread,
    })
}

fn drain_discovery_errors(discovery: &ingest::Discovery, errors: &Sender<IngestError>) {
    for error in discovery.take_errors() {
        let _ = errors.send(error);
    }
}

fn start_watcher(
    discovery: &ingest::Discovery,
    events_tx: Sender<Vec<PathBuf>>,
    errors: &Sender<IngestError>,
) -> Option<Watcher> {
    match Watcher::start_with_errors(discovery, events_tx, errors.clone()) {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            let _ = errors.send(error);
            None
        }
    }
}

fn run(
    config: &UsageConfig,
    baseline: Option<InstallationBaseline>,
    progress: &Arc<ScanProgress>,
    cancel: &Arc<AtomicBool>,
    ready: &Sender<StartupReport>,
    errors: &Sender<IngestError>,
    commands: &Receiver<Command>,
) -> Result<(), UsageError> {
    let generation = platform::user_env::generation();
    let (mut plugins, rows) = load_usage_plugins(config)?;
    let monitor = if let Some(baseline) = baseline {
        Some(installations::Monitor::start(
            config.env.clone(),
            config.sender.clone(),
            config.db_path.clone(),
            &plugins,
            &rows,
            baseline,
        )?)
    } else {
        plugin::enable_explicit_builtins(&mut plugins, &rows);
        None
    };
    ensure_user_env(&plugins, &config.env, generation);
    let mut sink = WriterSink::new(config.sender.clone());
    sink.passive = config.passive.clone();
    sink.stop = Arc::clone(cancel);
    // 内置插件首次出现时写入启用的行，须先于重读写入摘要的请求。
    for plugin in &plugins {
        if plugin.source == PluginSource::Builtin
            && plugin.status == PluginStatus::Enabled
            && !rows.iter().any(|row| row.id == plugin.id)
        {
            sink.request(WriteRequest::PluginRegistered {
                id: plugin.id.clone(),
                installed: None,
            });
        }
    }
    let rereads = reread_plan(&plugins, &rows);
    let mut engine = UsageEngine::new(
        &plugins,
        &config.env,
        &plugin_user_roots(&plugins),
        read_file_states(&config.db_path)?,
        platform::file_key,
    )?;
    engine.set_progress(Arc::clone(progress));
    engine.set_cancel(Arc::clone(cancel));
    drain_discovery_errors(engine.discovery(), errors);

    // 先开始监听再读取：读取期间产生的写入照常进入事件队列，读完后处理。
    let (events_tx, events) = unbounded();
    let mut watcher = start_watcher(engine.discovery(), events_tx.clone(), errors);
    let report = import(&mut engine, &mut sink, &rereads, cancel);
    drain_discovery_errors(engine.discovery(), errors);
    if sink.closed() {
        return Err(UsageError::WriterClosed);
    }
    match report {
        Ok(report) => {
            // 接收方已丢弃表示调用方不再关心启动结果。
            let _ = ready.send(report);
        }
        Err(UsageError::Ingest(IngestError::Cancelled)) => return Ok(()),
        Err(UsageError::Ingest(error)) => {
            let _ = errors.send(error);
            let _ = ready.send(StartupReport {
                scan: ScanReport::default(),
                reread_failures: Vec::new(),
            });
        }
        Err(error) => return Err(error),
    }
    if cancel.load(Ordering::Acquire) {
        return Ok(());
    }

    // 待办只在迁移时生成。首次读取和回填写入后更新快照，空快照无需周期查库。
    let mut title_targets: Option<Vec<store::PromptBackfillFile>> = None;
    let mut title_backfill_pending = true;
    let mut title_jobs = VecDeque::new();
    let mut title_writes_pending = false;
    let mut paused = false;
    let mut pending_rereads = Vec::new();
    let mut interval: Option<Duration> = None;
    let mut last_scan = Instant::now();
    loop {
        let backfill =
            title_backfill_tick(paused, title_backfill_pending || !title_jobs.is_empty());
        // 下一次定时重扫自上一次扫描结束起计，慢扫描不会堆积。
        let timer = interval
            .filter(|_| !paused)
            .map_or_else(never, |interval| at(last_scan + interval));
        select_biased! {
            recv(commands) -> message => match message {
                Ok(Command::Pause) if !paused => {
                    if let Some(monitor) = &monitor {
                        monitor.set_usage_paused(true);
                    }
                    if let Some(watcher) = &watcher {
                        watcher.pause();
                    }
                    paused = true;
                }
                Ok(Command::Resume) if paused => {
                    if let Some(monitor) = &monitor {
                        monitor.set_usage_paused(false);
                    }
                    for _ in events.try_iter() {}
                    if let Some(watcher) = &watcher {
                        watcher.resume();
                    }
                    paused = false;
                    if pending_rereads.is_empty() {
                        scan_now(&mut engine, watcher.as_ref(), &mut sink, errors);
                    } else {
                        let result = refresh_for_scan(engine.discovery(), watcher.as_ref())
                            .map_err(UsageError::from)
                            .and_then(|()| import(&mut engine, &mut sink, &pending_rereads, cancel));
                        drain_discovery_errors(engine.discovery(), errors);
                        match result {
                            Ok(report) => {
                                report_reload(report, errors);
                                pending_rereads.clear();
                            }
                            Err(UsageError::Ingest(IngestError::Cancelled)) => break,
                            Err(UsageError::Ingest(error)) => {
                                let _ = errors.send(error);
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    last_scan = Instant::now();
                }
                Ok(Command::ScanNow) => {
                    scan_now(&mut engine, watcher.as_ref(), &mut sink, errors);
                    title_backfill_pending = title_targets.as_ref().is_none_or(|jobs| !jobs.is_empty());
                    last_scan = Instant::now();
                }
                Ok(Command::RefreshInterval(next)) => interval = Some(next),
                Ok(Command::ReloadPlugins) => {
                    drop(watcher.take());
                    for _ in events.try_iter() {}
                    let generation = platform::user_env::generation();
                    let (mut plugins, rows) = load_usage_plugins(config)?;
                    if let Some(monitor) = &monitor {
                        monitor.reload(&plugins, &rows)?;
                    } else {
                        plugin::enable_explicit_builtins(&mut plugins, &rows);
                    }
                    ensure_user_env(&plugins, &config.env, generation);
                    match UsageEngine::new(
                        &plugins,
                        &config.env,
                        &plugin_user_roots(&plugins),
                        read_file_states(&config.db_path)?,
                        platform::file_key,
                    ) {
                        Ok(next) => {
                            engine = next;
                            engine.set_progress(Arc::clone(progress));
                            engine.set_cancel(Arc::clone(cancel));
                            drain_discovery_errors(engine.discovery(), errors);
                            watcher = start_watcher(engine.discovery(), events_tx.clone(), errors);
                            pending_rereads = reread_plan(&plugins, &rows);
                            title_targets = None;
                            title_backfill_pending = true;
                            title_jobs.clear();
                            if let Some(quota) = &config.passive
                                && let Err(error) = quota.reload_plugins(plugins)
                            {
                                eprintln!("向额度服务下发插件失败：{error}");
                            }
                            if paused {
                                if let Some(watcher) = &watcher {
                                    watcher.pause();
                                }
                            } else {
                                let result =
                                    import(&mut engine, &mut sink, &pending_rereads, cancel);
                                drain_discovery_errors(engine.discovery(), errors);
                                match result {
                                    Ok(report) => {
                                        report_reload(report, errors);
                                        pending_rereads.clear();
                                    }
                                    Err(UsageError::Ingest(IngestError::Cancelled)) => break,
                                    Err(UsageError::Ingest(error)) => {
                                        let _ = errors.send(error);
                                    }
                                    Err(error) => return Err(error),
                                }
                                last_scan = Instant::now();
                            }
                        }
                        Err(error) => {
                            let _ = errors.send(error);
                            watcher = start_watcher(engine.discovery(), events_tx.clone(), errors);
                            if paused && let Some(watcher) = &watcher {
                                watcher.pause();
                            }
                        }
                    }
                }
                Ok(Command::Pause | Command::Resume) => {}
                Ok(Command::Stop) | Err(_) => break,
            },
            // 排在文件事件之前，持续的事件不会推迟到期的重扫。
            recv(timer) -> _ => {
                scan_now(&mut engine, watcher.as_ref(), &mut sink, errors);
                title_backfill_pending = title_targets.as_ref().is_none_or(|jobs| !jobs.is_empty());
                last_scan = Instant::now();
            }
            recv(events) -> message => {
                let Ok(paths) = message else { break };
                if !paused {
                    match engine.on_fs_events(&paths, &mut sink) {
                        Ok(()) => {}
                        Err(IngestError::Cancelled) => break,
                        Err(error) => {
                            let _ = errors.send(error);
                        }
                    }
                }
            },
            // 已排队的命令、正常定时扫描与文件事件都优先于下一个独立回填步骤。
            recv(backfill) -> _ => {
                if cancel.load(Ordering::Acquire) { break; }
                if let Some((file, target)) = title_jobs.pop_front() {
                    title_writes_pending |= backfill_title_file(&mut engine, file, target, &mut sink, cancel, errors);
                } else if std::mem::take(&mut title_backfill_pending) {
                    if std::mem::take(&mut title_writes_pending) {
                        if !fence_title_writes(&mut sink, cancel)? {break;}
                        title_targets = None;
                    }
                    title_jobs = load_title_jobs(&engine, &config.db_path, errors, &mut title_targets);
                }
            }
        }
        if sink.closed() {
            return Err(UsageError::WriterClosed);
        }
    }
    Ok(())
}

/// 各插件的用户根目录，按插件 id 索引。
fn plugin_user_roots(plugins: &[LoadedPlugin]) -> HashMap<String, Vec<UserRoot>> {
    plugins
        .iter()
        .map(|plugin| {
            let roots = plugin
                .extra_roots
                .iter()
                .map(|root| UserRoot {
                    id: root.id.clone(),
                    path: root.path.clone(),
                })
                .collect();
            (plugin.id.clone(), roots)
        })
        .collect()
}

/// 启用且任一根目录存在的插件，其声明的用户级环境变量交给后台线程设置（plugin-spec.md §3.5）。
/// `generation` 须在读取插件状态之前取得：此后用户手动关闭插件时，删除优先于这次的设置。
fn ensure_user_env(plugins: &[LoadedPlugin], env: &Environment, generation: u64) {
    let user_roots = plugin_user_roots(plugins);
    for plugin in plugins {
        let Some(manifest) = &plugin.manifest else {
            continue;
        };
        if plugin.status != PluginStatus::Enabled || manifest.user_env.is_empty() {
            continue;
        }
        // 解析失败的原因由用量引擎上报。
        let found = resolve_roots(&manifest.root, &user_roots[&plugin.id], env)
            .is_ok_and(|resolution| !resolution.roots.is_empty());
        if found {
            for var in &manifest.user_env {
                platform::user_env::ensure(&var.name, &var.value, generation);
            }
        }
    }
}

fn report_reload(report: StartupReport, errors: &Sender<IngestError>) {
    for failure in report.scan.failures {
        let _ = errors.send(failure.error);
    }
    for (_, error) in report.reread_failures {
        let _ = errors.send(error);
    }
}

fn title_backfill_tick(paused: bool, has_work: bool) -> Receiver<Instant> {
    if paused || !has_work {
        never()
    } else {
        at(Instant::now())
    }
}

// 复用已获准的来源发现；专用读端从文件开头读，但不改普通用量引擎的游标和状态。
fn load_title_jobs(
    reader: &UsageEngine,
    db_path: &Path,
    errors: &Sender<IngestError>,
    cache: &mut Option<Vec<store::PromptBackfillFile>>,
) -> VecDeque<(DiscoveredFile, store::PromptBackfillFile)> {
    let targets = if let Some(targets) = cache {
        targets
    } else {
        match store::open_read_only(db_path).and_then(|db| store::pending_prompt_files(&db)) {
            Ok(targets) => cache.insert(targets),
            Err(error) => {
                eprintln!("读取旧短名待办失败：{error}");
                return VecDeque::new();
            }
        }
    };
    let mut targets: HashMap<_, _> = targets
        .iter()
        .filter(|t| {
            if t.failed_stamp.is_none() {
                return true;
            }
            // 历史路径不授予读取权限；先按当前来源匹配，再检查失败版本。
            if !reader
                .discovery()
                .match_path(&t.path)
                .iter()
                .any(|(p, s, _)| p == &t.plugin_id && s == &t.stream_id)
            {
                return false;
            }
            match title_metadata(&t.path) {
                Ok((size, mtime)) => t.needs_attempt(&t.file_key, size, &mtime.to_string()),
                Err(e) => e.kind() != io::ErrorKind::NotFound,
            }
        })
        .cloned()
        .map(|t| {
            (
                (t.plugin_id.clone(), t.stream_id.clone(), t.path.clone()),
                t,
            )
        })
        .collect();
    if targets.is_empty() {
        return VecDeque::new();
    }
    match reader.discover_files() {
        Ok(files) => files
            .into_iter()
            .filter_map(|file| {
                let target = targets.remove(&(
                    file.plugin_id.clone(),
                    file.stream_id.clone(),
                    file.path.clone(),
                ))?;
                Some((file, target))
            })
            .collect(),
        Err(err) => {
            let _ = errors.send(err);
            VecDeque::new()
        }
    }
}

// 重新发现前只等待此前回填写入提交，避免读到旧待办而重试同一失败版本。
fn fence_title_writes(sink: &mut WriterSink, cancel: &AtomicBool) -> Result<bool, UsageError> {
    let (done, receipt) = std::sync::mpsc::channel();
    sink.request(WriteRequest::ImportFence(done));
    while !cancel.load(Ordering::Acquire) {
        match receipt.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => return Ok(true),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(UsageError::WriterClosed);
            }
        }
    }
    Ok(false)
}

fn title_metadata(path: &Path) -> io::Result<(u64, Timestamp)> {
    std::fs::metadata(path).and_then(|metadata| {
        let mtime = Timestamp::try_from(metadata.modified()?)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok((metadata.len(), mtime))
    })
}

fn backfill_title_file(
    reader: &mut UsageEngine,
    mut file: DiscoveredFile,
    target: store::PromptBackfillFile,
    sink: &mut WriterSink,
    cancel: &AtomicBool,
    errors: &Sender<IngestError>,
) -> bool {
    // 队列可能经历暂停；用实际开始这一次读取时的版本，不能沿用较早的发现快照。
    match title_metadata(&file.path) {
        Ok((size, mtime)) => {
            file.size = size;
            file.mtime = mtime;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(error) => {
            if target.needs_attempt(&target.file_key, file.size, &file.mtime.to_string()) {
                let _ = errors.send(error.into());
            }
        }
    }
    let mtime = file.mtime.to_string();
    let stamp = |file_key| WriteRequest::BackfillPromptFailed {
        file_id: target.id,
        file_key,
        plugin_id: file.plugin_id.clone(),
        size: file.size,
        mtime: mtime.clone(),
    };
    let request = match platform::file_key(&file.path) {
        Ok(key) if target.needs_attempt(&key, file.size, &mtime) => {
            match reader.collect_historical_prompts(&file) {
                Ok(Some((read_key, prompts))) if key == read_key => WriteRequest::BackfillPrompts {
                    file_id: target.id,
                    file_key: key,
                    plugin_id: file.plugin_id.clone(),
                    prompts,
                },
                Err(IngestError::Cancelled) => return false,
                Err(error) => {
                    let _ = errors.send(error);
                    stamp(key)
                }
                _ => stamp(key),
            }
        }
        // Windows 权限/独占可同时阻止读取文件标识；用待办原标识与刚发现的大小、时间记失败。
        Err(err) if target.needs_attempt(&target.file_key, file.size, &mtime) => {
            let _ = errors.send(err.into());
            stamp(target.file_key)
        }
        _ => return false,
    };
    sink.wait_for_queue();
    if !cancel.load(Ordering::Acquire) && !sink.closed() {
        sink.request(request);
        !sink.closed()
    } else {
        false
    }
}

fn refresh_for_scan(
    discovery: &ingest::Discovery,
    watcher: Option<&Watcher>,
) -> Result<(), IngestError> {
    discovery.refresh()?;
    if let Some(watcher) = watcher {
        watcher.sync_roots()?;
    }
    Ok(())
}

fn scan_now(
    engine: &mut UsageEngine,
    watcher: Option<&Watcher>,
    sink: &mut WriterSink,
    errors: &Sender<IngestError>,
) {
    let report = refresh_for_scan(engine.discovery(), watcher).and_then(|()| engine.scan_all(sink));
    drain_discovery_errors(engine.discovery(), errors);
    match report {
        Ok(report) => {
            for failure in report.failures {
                let _ = errors.send(failure.error);
            }
        }
        Err(IngestError::Cancelled) => {}
        Err(error) => {
            let _ = errors.send(error);
        }
    }
}

/// 已经完成旧数据清除的摘要标记与新的文件偏移按同一写入队列先后提交。
/// 中途退出可继续读取，不再把已完成文件清空重来。
struct Reread {
    action: RereadAction,
    resume: bool,
    ranked: bool,
    pending: String,
}
fn reread_plan(plugins: &[LoadedPlugin], rows: &[PluginStateRow]) -> Vec<Reread> {
    compare_digests(plugins, rows)
        .into_iter()
        .map(|mut action| {
            let suffix = format!(":{}:{}", action.usage_digest, action.dedup_digest);
            let ranked_marker = format!("pending:ranked{suffix}");
            let ordered_marker = format!("pending:ordered{suffix}");
            let old = rows
                .iter()
                .find(|r| r.id == action.id)
                .and_then(|r| r.dedup_digest.as_deref());
            let resume =
                old == Some(ranked_marker.as_str()) || old == Some(ordered_marker.as_str());
            // 旧版/另一规则版本的断点不能擅自假定可按来源排名，重新按规范次序读取，
            // 去重契约未改变时仍不清除已消失文件留下的历史。
            if old.is_some_and(|s| {
                s.starts_with("pending:") && s.rsplit(':').next() == Some(&action.dedup_digest)
            }) {
                action.drop_vanished = false;
            }
            let ranked = if resume {
                old == Some(ranked_marker.as_str())
            } else {
                action.drop_vanished
            };
            let pending = if ranked {
                ranked_marker
            } else {
                ordered_marker
            };
            Reread {
                action,
                resume,
                ranked,
                pending,
            }
        })
        .collect()
}

fn import(
    engine: &mut UsageEngine,
    sink: &mut WriterSink,
    rereads: &[Reread],
    cancel: &AtomicBool,
) -> Result<StartupReport, UsageError> {
    struct Active(Arc<ScanProgress>);
    impl Drop for Active {
        fn drop(&mut self) {
            self.0.importing.store(false, Ordering::Release);
        }
    }
    let active = Active(engine.progress());
    active.0.importing.store(true, Ordering::Release);
    let mut reread_failures = Vec::new();
    let (mut files, roots) = engine.discover_reread_snapshot()?;
    // 清理前取集合，不能把刚清除的普通 usage-only 重读误判为全新空库。
    let mut ranked_plugins = engine.new_source_ids(&files);
    let mut new_ranked: Vec<(String, String)> = ranked_plugins
        .iter()
        .filter(|id| !rereads.iter().any(|plan| plan.action.id == **id))
        .filter_map(|id| {
            let (usage, dedup) = engine.plugin_digests(id)?;
            Some((id.clone(), format!("pending:ranked:{usage}:{dedup}")))
        })
        .collect();
    new_ranked.sort();
    for plan in rereads {
        if plan.ranked {
            ranked_plugins.insert(plan.action.id.clone());
        } else {
            ranked_plugins.remove(&plan.action.id);
        }
        if cancel.load(Ordering::Acquire) {
            return Err(IngestError::Cancelled.into());
        }
        let a = &plan.action;
        if !plan.resume {
            if let Err(error) = engine.prepare_reread_with_roots(
                &a.id,
                a.drop_vanished,
                roots.get(&a.id).map_or(&[], Vec::as_slice),
                sink,
            ) {
                if matches!(error, IngestError::Cancelled) {
                    return Err(error.into());
                }
                files.retain(|f| f.plugin_id != a.id);
                reread_failures.push((a.id.clone(), error));
                continue;
            }
            sink.request(WriteRequest::PluginState {
                id: a.id.clone(),
                patch: PluginPatch {
                    enabled: None,
                    approved_digest: None,
                    approved_access: None,
                    extra_roots: None,
                    usage_digest: None,
                    dedup_digest: Some(Some(plan.pending.clone())),
                },
            });
        }
    }
    for (id, pending) in &new_ranked {
        if cancel.load(Ordering::Acquire) {
            return Err(IngestError::Cancelled.into());
        }
        sink.request(WriteRequest::PluginState {
            id: id.clone(),
            patch: PluginPatch {
                enabled: None,
                approved_digest: None,
                approved_access: None,
                extra_roots: None,
                usage_digest: None,
                dedup_digest: Some(Some(pending.clone())),
            },
        });
    }
    // 读数与查询索引在整个导入中可见。小批次提供首屏和断点，写端独立合并日汇总增量。
    sink.ranked = !rereads.is_empty() || !ranked_plugins.is_empty();
    sink.ranked_plugins = ranked_plugins;
    let result = engine.scan_snapshot(&files, sink);
    sink.ranked = false;
    sink.ranked_plugins.clear();
    let scan = result?;
    for plan in rereads {
        if !reread_failures.iter().any(|(id, _)| id == &plan.action.id)
            && !scan.failures.iter().any(|f| f.plugin_id == plan.action.id)
        {
            engine.finish_reread(&plan.action.id, sink)?;
        }
    }
    for (id, _) in &new_ranked {
        if !scan.failures.iter().any(|f| f.plugin_id == *id) {
            engine.finish_reread(id, sink)?;
        }
    }
    if scan.files_read > 0 || !rereads.is_empty() || !new_ranked.is_empty() {
        let (tx, rx) = std::sync::mpsc::channel();
        sink.request(WriteRequest::ImportFence(tx));
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(IngestError::Cancelled.into());
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(()) => break,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(UsageError::WriterClosed);
                }
            }
        }
    }
    Ok(StartupReport {
        scan,
        reread_failures,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use jiff::tz::TimeZone;

    use super::*;

    const MANIFEST: &str = include_str!("../../ingest/tests/fixtures/synthetic/plugin.toml");

    #[test]
    fn queued_pause_gates_first_and_next_backfill_files() {
        let (send, commands) = unbounded();
        let mut unread = VecDeque::from(["a", "b"]);
        let mut read = Vec::new();
        let mut paused = false;
        let mut step = |command| {
            if let Some(command) = command {
                send.send(command).unwrap();
            }
            let tick = title_backfill_tick(paused, !unread.is_empty());
            select_biased! {
                recv(commands) -> command => paused = command.unwrap(),
                recv(tick) -> _ => read.push(unread.pop_front().unwrap()),
                default => {}
            }
            read.clone()
        };
        assert!(step(Some(true)).is_empty()); // 启动时已有暂停
        assert!(step(None).is_empty());
        assert!(step(Some(false)).is_empty());
        assert_eq!(step(None), ["a"]);
        assert_eq!(step(Some(true)), ["a"]); // 第一份后到达暂停
        assert_eq!(step(None), ["a"]);
        assert_eq!(step(Some(false)), ["a"]);
        assert_eq!(step(None), ["a", "b"]);
        assert_eq!(step(None), ["a", "b"]);
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "pikatok-usage-unit-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let cleanup = fs::remove_dir_all(&self.0);
            if !std::thread::panicking() {
                cleanup.unwrap();
            }
        }
    }

    /// 全新库导入三个日志文件：首次导入经重读读取，读取数须计入启动报告。
    #[test]
    fn title_cache_filters_failed_versions_and_reload_reads_new_jobs() {
        let dir = TestDir::new();
        let logs = dir.0.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let path = logs.join("synthetic.jsonl");
        fs::write(&path, "{").unwrap();
        let db_path = dir.0.join("pikatok.db");
        let db = store::open(&db_path).unwrap();
        let mut env = Environment::current().unwrap();
        env.variables.clear();
        env.variables.insert(
            "PIKATOK_SYNTHETIC_LOG_DIR".into(),
            logs.to_str().unwrap().into(),
        );
        let (sender, requests) = unbounded();
        let config = UsageConfig {
            db_path: db_path.clone(),
            builtin: vec![(
                "paper-observatory".into(),
                MANIFEST.replace(
                    "format = \"jsonl\"",
                    "format = \"json\"\nrecords = \"/items\"",
                ),
            )],
            user_plugin_dir: dir.0.join("plugins"),
            env,
            sender,
            passive: None,
        };
        let (plugins, _) = load_usage_plugins(&config).unwrap();
        let reader = UsageEngine::new(
            &plugins,
            &config.env,
            &Default::default(),
            vec![],
            platform::file_key,
        )
        .unwrap();
        let (errors, _) = unbounded();
        let mut cache = None;
        let jobs = |cache: &mut Option<Vec<store::PromptBackfillFile>>| {
            load_title_jobs(&reader, &db_path, &errors, cache)
        };
        assert!(jobs(&mut cache).is_empty());
        assert!(cache.as_ref().unwrap().is_empty());
        db.execute(
            "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
             VALUES(1,'paper-observatory','requests',?1,?2,0,0,0,0,0,0)",
            (path.to_str().unwrap(), platform::file_key(&path).unwrap()),
        ).unwrap();
        db.execute_batch(
            "INSERT INTO session_info_sources(file_id,plugin_id,session,prompt)
                          VALUES(1,'paper-observatory','sample','abcdefghijkl…')",
        )
        .unwrap();
        let enqueue = || {
            db.execute_batch("INSERT INTO prompt_backfill_v12(source_seq,file_key,old_prompt)
            SELECT s.seq,f.file_key,s.prompt FROM session_info_sources s JOIN files f ON f.id=s.file_id").unwrap();
        };
        enqueue();
        // 即使库里已有新行，空缓存也不会重新查库。
        assert!(jobs(&mut cache).is_empty());
        assert_eq!(jobs(&mut None).len(), 1);

        let (tx, writes) = unbounded();
        let (ack, fenced) = unbounded();
        let writer_db = store::open(&db_path).unwrap();
        let consumer = thread::spawn(move || {
            let mut pending = false;
            for request in requests {
                match request {
                    WriteRequest::ImportFence(done) => {
                        done.send(()).unwrap();
                        if std::mem::take(&mut pending) {
                            ack.send(()).unwrap();
                        }
                    }
                    WriteRequest::BackfillPromptFailed {
                        file_id,
                        size,
                        mtime,
                        ..
                    } => {
                        assert_eq!(file_id, 1);
                        writer_db
                            .execute(
                                "UPDATE prompt_backfill_v12 SET failed_size=?1,failed_mtime=?2",
                                (size, mtime),
                            )
                            .unwrap();
                        pending = true;
                        tx.send(false).unwrap();
                    }
                    WriteRequest::BackfillPrompts { file_id, .. } => {
                        assert_eq!(file_id, 1);
                        writer_db
                            .execute_batch("DELETE FROM prompt_backfill_v12")
                            .unwrap();
                        pending = true;
                        tx.send(true).unwrap();
                    }
                    _ => {}
                }
            }
        });
        let usage = spawn_usage(config).unwrap();
        let wait = Duration::from_secs(5);
        let quiet = Duration::from_millis(300);
        usage.ready.recv_timeout(wait).unwrap();
        assert!(!writes.recv_timeout(wait).unwrap());
        usage.control.scan_now().unwrap();
        fenced.recv_timeout(wait).unwrap();
        cache = None;
        assert!(jobs(&mut cache).is_empty());
        let (size, time) = title_metadata(&path).unwrap();
        assert_eq!(
            cache.as_ref().unwrap()[0].failed_stamp,
            Some((size, time.to_string()))
        );
        assert!(writes.recv_timeout(quiet).is_err());
        fs::write(&path, r#"{"items":[]}"#).unwrap();
        assert_eq!(jobs(&mut cache).len(), 1);
        usage.control.scan_now().unwrap();
        assert!(writes.recv_timeout(wait).unwrap());
        usage.control.scan_now().unwrap();
        fenced.recv_timeout(wait).unwrap();
        assert!(writes.recv_timeout(quiet).is_err());
        enqueue();
        usage.control.scan_now().unwrap();
        assert!(writes.recv_timeout(quiet).is_err());
        usage.control.reload_plugins().unwrap();
        assert!(writes.recv_timeout(wait).unwrap());
        usage.stop().unwrap();
        consumer.join().unwrap();
    }

    #[test]
    fn first_import_counts_every_file_read_by_reread() {
        let dir = TestDir::new();
        let logs = dir.0.join("logs");
        fs::create_dir_all(&logs).unwrap();
        for name in ["a", "b", "c"] {
            let line = format!(
                r#"{{"kind":"sample","request":"{name}","finished":1767225600,"engine":"paper-kite","project":"/synthetic/project-01","incoming":1,"outgoing_total":2}}"#
            );
            fs::write(logs.join(format!("{name}.jsonl")), line + "\n").unwrap();
        }
        let db = dir.0.join("pikatok.db");
        crate::resources::init_from_repository();
        let prices = Arc::new(crate::resources::builtin_prices().clone());
        let writer = store::spawn_writer(
            store::open(&db).unwrap(),
            pricing::make_pricer(prices),
            TimeZone::UTC,
        )
        .unwrap();
        let mut env = Environment::current().unwrap();
        env.variables.clear();
        env.variables.insert(
            "PIKATOK_SYNTHETIC_LOG_DIR".into(),
            logs.to_str().unwrap().into(),
        );
        let usage = spawn_usage(UsageConfig {
            db_path: db,
            builtin: vec![(
                "paper-observatory".into(),
                MANIFEST.replace("synthetic.jsonl", "*.jsonl"),
            )],
            user_plugin_dir: dir.0.join("plugins"),
            env,
            sender: writer.sender.clone(),
            passive: None,
        })
        .unwrap();
        let startup = usage.ready.recv().unwrap();
        usage.stop().unwrap();
        writer.join().unwrap();
        assert!(startup.reread_failures.is_empty() && startup.scan.failures.is_empty());
        assert_eq!(startup.scan.files_read, 3);
    }

    /// 某个插件根目录解析失败时，用量线程不得退出，错误经 errors 通道上报，其余插件照常导入；ReloadPlugins 同理。
    #[test]
    fn broken_root_does_not_exit_usage_thread_on_startup_or_reload() {
        let dir = TestDir::new();
        let logs = dir.0.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let line = r#"{"kind":"sample","request":"ok1","finished":1767225600,"engine":"paper-kite","project":"/synthetic/project-01","incoming":1,"outgoing_total":2}"#;
        fs::write(logs.join("a.jsonl"), format!("{line}\n")).unwrap();
        let bad_json = dir.0.join("broken.json");
        fs::write(&bad_json, "{").unwrap();

        let broken_manifest = format!(
            "[plugin]\napi_version = 1\nid = \"broken-root\"\nname = \"Broken\"\nversion = \"1.0.0\"\nkind = \"agent\"\n\
             [[root]]\njson_file = \"{}\"\npointer = \"/dir\"\n\
             [[stream]]\nid = \"logs\"\nglobs = [\"*.jsonl\"]\nformat = \"jsonl\"\nrule = []\n",
            bad_json.to_str().unwrap().replace('\\', "/")
        );

        let db = dir.0.join("pikatok.db");
        crate::resources::init_from_repository();
        let prices = Arc::new(crate::resources::builtin_prices().clone());
        let writer = store::spawn_writer(
            store::open(&db).unwrap(),
            pricing::make_pricer(prices),
            TimeZone::UTC,
        )
        .unwrap();
        let mut env = Environment::current().unwrap();
        env.variables.clear();
        env.variables.insert(
            "PIKATOK_SYNTHETIC_LOG_DIR".into(),
            logs.to_str().unwrap().into(),
        );
        let usage = spawn_usage(UsageConfig {
            db_path: db,
            builtin: vec![
                ("broken-root".into(), broken_manifest),
                (
                    "paper-observatory".into(),
                    MANIFEST.replace("synthetic.jsonl", "*.jsonl"),
                ),
            ],
            user_plugin_dir: dir.0.join("plugins"),
            env,
            sender: writer.sender.clone(),
            passive: None,
        })
        .unwrap();

        let startup = usage.ready.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(startup.scan.files_read, 1);
        let first_err = usage.errors.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(first_err.to_string().contains("broken-root"));

        usage.control.reload_plugins().unwrap();
        let reload_err = usage.errors.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(reload_err.to_string().contains("broken-root"));

        usage.stop().unwrap();
        writer.join().unwrap();
    }

    /// 定时重扫按间隔进行、暂停时停止、新间隔立即生效，未变化的文件不重读。
    #[test]
    fn periodic_rescan_follows_interval_and_pause() {
        let dir = TestDir::new();
        let logs = dir.0.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let line = r#"{"kind":"sample","request":"ok1","finished":1767225600,"engine":"paper-kite","project":"/synthetic/project-01","incoming":1,"outgoing_total":2}"#;
        fs::write(logs.join("a.jsonl"), format!("{line}\n")).unwrap();
        // 根目录解析失败的插件使每次重扫都上报一条错误，用来观察扫描次数。
        let bad_json = dir.0.join("broken.json");
        fs::write(&bad_json, "{").unwrap();
        let broken_manifest = format!(
            "[plugin]\napi_version = 1\nid = \"broken-root\"\nname = \"Broken\"\nversion = \"1.0.0\"\nkind = \"agent\"\n\
             [[root]]\njson_file = \"{}\"\npointer = \"/dir\"\n\
             [[stream]]\nid = \"logs\"\nglobs = [\"*.jsonl\"]\nformat = \"jsonl\"\nrule = []\n",
            bad_json.to_str().unwrap().replace('\\', "/")
        );
        let db = dir.0.join("pikatok.db");
        drop(store::open(&db).unwrap());
        let (tx, rx) = unbounded::<WriteRequest>();
        let (batch_tx, batches) = unbounded();
        let consumer = thread::spawn(move || {
            for request in rx {
                if let WriteRequest::ImportFence(done) = request {
                    let _ = done.send(());
                    continue;
                }
                if matches!(
                    request,
                    WriteRequest::Usage { .. } | WriteRequest::UsageRanked { .. }
                ) {
                    let _ = batch_tx.send(());
                }
            }
        });
        let mut env = Environment::current().unwrap();
        env.variables.clear();
        env.variables.insert(
            "PIKATOK_SYNTHETIC_LOG_DIR".into(),
            logs.to_str().unwrap().into(),
        );
        let usage = spawn_usage(UsageConfig {
            db_path: db,
            builtin: vec![
                ("broken-root".into(), broken_manifest),
                (
                    "paper-observatory".into(),
                    MANIFEST.replace("synthetic.jsonl", "*.jsonl"),
                ),
            ],
            user_plugin_dir: dir.0.join("plugins"),
            env,
            sender: tx,
            passive: None,
        })
        .unwrap();
        let wait = Duration::from_secs(5);
        let quiet = Duration::from_millis(300);
        usage.ready.recv_timeout(wait).unwrap();
        usage.errors.recv_timeout(wait).unwrap();
        batches.recv_timeout(wait).unwrap();
        // 没有设置间隔时不重扫。
        assert!(usage.errors.recv_timeout(quiet).is_err());

        let short = Duration::from_millis(20);
        usage.control.set_refresh_interval(short).unwrap();
        usage.errors.recv_timeout(wait).unwrap();
        usage.errors.recv_timeout(wait).unwrap();

        // 暂停后至多还有一次已在进行的扫描。
        let settle = || {
            thread::sleep(quiet);
            for _ in usage.errors.try_iter() {}
        };
        usage.control.pause().unwrap();
        settle();
        assert!(usage.errors.recv_timeout(quiet).is_err());
        usage.control.resume().unwrap();
        usage.errors.recv_timeout(wait).unwrap();
        usage.errors.recv_timeout(wait).unwrap();

        usage
            .control
            .set_refresh_interval(Duration::from_secs(60))
            .unwrap();
        settle();
        assert!(usage.errors.recv_timeout(quiet).is_err());
        // 改回短间隔时不必等原来的 60 秒。
        usage.control.set_refresh_interval(short).unwrap();
        usage.errors.recv_timeout(wait).unwrap();

        usage.stop().unwrap();
        consumer.join().unwrap();
        assert!(batches.try_recv().is_err(), "未变化的文件被重读");
    }

    /// 导入期间调用 stop() 时，用量线程应在当前批之后尽快退出，且中途取消重读不发 reread_done。
    #[test]
    fn stop_interrupts_in_progress_import_without_reread_done() {
        let dir = TestDir::new();
        let logs = dir.0.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let mut content = String::new();
        for i in 0..2000u64 {
            content.push_str(&format!(
                "{{\"kind\":\"sample\",\"request\":\"r{i}\",\"finished\":1767225600,\"engine\":\"paper-kite\",\"project\":\"/synthetic/project-01\",\"incoming\":1,\"outgoing_total\":2}}\n"
            ));
        }
        // 写入多个文件，确保首次重读有多个批次可被中途取消。
        for n in 0..50 {
            fs::write(logs.join(format!("f{n:02}.jsonl")), &content).unwrap();
        }
        let db = dir.0.join("pikatok.db");
        drop(store::open(&db).unwrap());

        let (tx, rx) = unbounded::<WriteRequest>();
        let (first_batch_tx, first_batch_rx) = unbounded::<()>();
        let consumer = thread::spawn(move || {
            let mut reread_done_sent = false;
            let mut usage_batches = 0usize;
            for req in rx {
                match req {
                    WriteRequest::ImportFence(done) => {
                        let _ = done.send(());
                    }
                    WriteRequest::Usage { .. } | WriteRequest::UsageRanked { .. } => {
                        usage_batches += 1;
                        if usage_batches == 1 {
                            let _ = first_batch_tx.send(());
                        }
                    }
                    WriteRequest::PluginState { patch, .. } if patch.usage_digest.is_some() => {
                        reread_done_sent = true;
                    }
                    _ => {}
                }
            }
            (usage_batches, reread_done_sent)
        });

        let mut env = Environment::current().unwrap();
        env.variables.clear();
        env.variables.insert(
            "PIKATOK_SYNTHETIC_LOG_DIR".into(),
            logs.to_str().unwrap().into(),
        );
        let usage = spawn_usage(UsageConfig {
            db_path: db,
            builtin: vec![(
                "paper-observatory".into(),
                MANIFEST.replace("synthetic.jsonl", "*.jsonl"),
            )],
            user_plugin_dir: dir.0.join("plugins"),
            env,
            sender: tx,
            passive: None,
        })
        .unwrap();

        first_batch_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        usage.stop().unwrap();
        let (usage_batches, reread_done_sent) = consumer.join().unwrap();
        assert!(usage_batches >= 1);
        assert!(usage_batches < 50);
        assert!(!reread_done_sent);
    }

    /// 停止标志已置位时，即使队列已满且无人消费，`batch` 也直接发出本批并返回。
    #[test]
    fn batch_sends_without_waiting_once_stopped() {
        let (tx, rx) = unbounded::<WriteRequest>();
        let mut sink = WriterSink::new(tx);
        sink.stop = Arc::new(AtomicBool::new(true));
        for _ in 0..MAX_QUEUED_BATCHES {
            sink.request(WriteRequest::DropIndexes);
        }
        let file = FileState {
            plugin_id: "paper-observatory".into(),
            stream_id: "logs".into(),
            path: PathBuf::from("synthetic.jsonl"),
            file_key: "synthetic-key".into(),
            size: 0,
            mtime: Timestamp::UNIX_EPOCH,
            offset: 0,
            cursor: None,
            context: Map::new(),
            bad_records: 0,
            last_error: None,
            inapplicable: false,
            read_at: Timestamp::UNIX_EPOCH,
        };

        // 在另一线程调用，仍在等待时由超时判为失败。
        let (done_tx, done_rx) = unbounded();
        thread::spawn(move || {
            sink.batch(Vec::new(), file);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("batch 仍在等待写队列");

        let queued: Vec<_> = rx.try_iter().collect();
        assert_eq!(queued.len(), MAX_QUEUED_BATCHES + 1);
        assert!(matches!(queued.last(), Some(WriteRequest::Usage { .. })));
    }

    /// 未停止且队列已满时，`reset_file` 等待消费后才发出。
    #[test]
    fn reset_file_waits_for_a_full_queue() {
        let (tx, rx) = unbounded::<WriteRequest>();
        let mut sink = WriterSink::new(tx);
        for _ in 0..MAX_QUEUED_BATCHES {
            sink.request(WriteRequest::DropIndexes);
        }

        let (done_tx, done_rx) = unbounded();
        thread::spawn(move || {
            sink.reset_file("paper-observatory", "logs", Path::new("synthetic.jsonl"));
            let _ = done_tx.send(());
        });
        assert!(
            done_rx
                .recv_timeout(Duration::from_millis(200))
                .is_err_and(|error| error.is_timeout()),
            "reset_file 未等待写队列"
        );

        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("队列消费后 reset_file 仍未返回");
        assert!(matches!(rx.try_recv(), Ok(WriteRequest::ResetFile { .. })));
    }

    /// 线程空闲时先排入扫描命令再调用 stop()，随后的扫描应被取消。
    #[test]
    fn stop_cancels_a_scan_queued_while_idle() {
        let dir = TestDir::new();
        let logs = dir.0.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let db = dir.0.join("pikatok.db");
        drop(store::open(&db).unwrap());

        let (tx, rx) = unbounded::<WriteRequest>();
        let consumer = thread::spawn(move || {
            let mut batches = 0;
            for request in rx {
                match request {
                    WriteRequest::Usage { .. } => batches += 1,
                    WriteRequest::ImportFence(done) => {
                        let _ = done.send(());
                    }
                    _ => {}
                }
            }
            batches
        });

        let mut env = Environment::current().unwrap();
        env.variables.clear();
        env.variables.insert(
            "PIKATOK_SYNTHETIC_LOG_DIR".into(),
            logs.to_str().unwrap().into(),
        );
        let usage = spawn_usage(UsageConfig {
            db_path: db,
            builtin: vec![(
                "paper-observatory".into(),
                MANIFEST.replace("synthetic.jsonl", "*.jsonl"),
            )],
            user_plugin_dir: dir.0.join("plugins"),
            env,
            sender: tx,
            passive: None,
        })
        .unwrap();
        usage.ready.recv_timeout(Duration::from_secs(5)).unwrap();

        // 暂停监听后写入日志，只有扫描命令会读到它们。
        usage.control.pause().unwrap();
        let mut content = String::new();
        for i in 0..2000u64 {
            content.push_str(&format!(
                "{{\"kind\":\"sample\",\"request\":\"r{i}\",\"finished\":1767225600,\"engine\":\"paper-kite\",\"project\":\"/synthetic/project-01\",\"incoming\":1,\"outgoing_total\":2}}\n"
            ));
        }
        for n in 0..50 {
            fs::write(logs.join(format!("f{n:02}.jsonl")), &content).unwrap();
        }
        // 等线程处理完启动阶段与暂停命令，回到空闲。
        thread::sleep(Duration::from_millis(200));

        usage.control.scan_now().unwrap();
        usage.stop().unwrap();
        let usage_batches = consumer.join().unwrap();
        assert!(usage_batches < 50, "扫描未被取消：{usage_batches} 批");
    }
}
