//! 用量线程：启动时比对插件状态并重读、首次导入，之后按文件事件增量读取，记录送入写线程。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, select_biased, unbounded};
use ingest::{IngestError, ScanProgress, ScanReport, UsageEngine, UsageSink, Watcher};
use jiff::Timestamp;
use model::{
    DuplicatePolicy, ExtraRoot, FileState, PluginPatch, QuotaWindow, UsageRecord, WriteRequest,
};
use plugin::{
    BuiltinPlugin, Environment, HostInfo, LoadedPlugin, PluginSource, PluginStateRow, PluginStatus,
    RereadAction, UserRoot, compare_digests, load_plugins,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use store::StoreError;

use crate::platform;
use crate::quota_service::QuotaControl;

/// 本体支持的插件接口版本（[plugin-spec.md](../../../docs/plugin-spec.md) §11）。
pub const PLUGIN_API_VERSION: i64 = 1;
/// 写线程队列中允许等待的用量批数；超过时用量线程等待，使首次导入不把整份历史攒在内存里。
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
    passive: Option<QuotaControl>,
}

impl WriterSink {
    pub fn new(sender: Sender<WriteRequest>) -> Self {
        Self {
            sender,
            closed: false,
            passive: None,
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
}

impl UsageSink for WriterSink {
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        // 写线程退出后队列被丢弃，长度归零，等待随之结束。
        while !self.closed && self.sender.len() >= MAX_QUEUED_BATCHES {
            thread::sleep(Duration::from_millis(1));
        }
        self.request(WriteRequest::Usage { records, file });
    }

    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path) {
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

    fn passive_quota(&mut self, plugin_id: &str, windows: Vec<QuotaWindow>, at: Timestamp) {
        if let Some(control) = &self.passive {
            let _ = control.passive_quota(plugin_id, windows, at);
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
                approved_access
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
            )| {
                let roots: Vec<StoredRoot> = serde_json::from_str(&extra_roots)?;
                Ok(PluginStateRow {
                    id,
                    enabled,
                    approved_digest,
                    approved_access,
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
    let rows = read_plugin_rows(&config.db_path)?;
    let builtin: Vec<_> = config
        .builtin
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
    let plugins = load_plugins(&builtin, &config.user_plugin_dir, &host, &rows)?;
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
    thread: JoinHandle<Result<(), UsageError>>,
}

#[derive(Clone)]
pub struct UsageControl(Sender<Command>);

enum Command {
    Pause,
    Resume,
    ScanNow,
    ReloadPlugins,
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

    fn send(&self, command: Command) -> Result<(), UsageError> {
        self.0.send(command).map_err(|_| UsageError::Closed)
    }
}

impl UsageThread {
    /// 停止监听并等待线程退出，返回线程的失败原因。
    pub fn stop(self) -> Result<(), UsageError> {
        // 若线程已经退出，直接取回退出原因。
        let _ = self.control.send(Command::Stop);
        self.thread.join().map_err(|_| UsageError::Panicked)?
    }
}

pub fn spawn_usage(config: UsageConfig) -> Result<UsageThread, UsageError> {
    let progress = Arc::new(ScanProgress::default());
    let (ready_tx, ready) = unbounded();
    let (errors_tx, errors) = unbounded();
    let (control, commands) = unbounded();
    let thread_progress = Arc::clone(&progress);
    let thread = thread::Builder::new()
        .name("pikatok-usage".into())
        .spawn(move || run(&config, &thread_progress, &ready_tx, &errors_tx, &commands))
        .map_err(UsageError::Spawn)?;
    Ok(UsageThread {
        progress,
        ready,
        errors,
        control: UsageControl(control),
        thread,
    })
}

fn run(
    config: &UsageConfig,
    progress: &Arc<ScanProgress>,
    ready: &Sender<StartupReport>,
    errors: &Sender<IngestError>,
    commands: &Receiver<Command>,
) -> Result<(), UsageError> {
    let (plugins, rows) = load_usage_plugins(config)?;
    let mut sink = WriterSink::new(config.sender.clone());
    sink.passive = config.passive.clone();
    // 内置插件首次出现时写入启用的行，须先于重读写入摘要的请求。
    for plugin in &plugins {
        if plugin.source == PluginSource::Builtin
            && plugin.status == PluginStatus::Enabled
            && !rows.iter().any(|row| row.id == plugin.id)
        {
            sink.request(WriteRequest::PluginState {
                id: plugin.id.clone(),
                patch: PluginPatch {
                    enabled: Some(true),
                    approved_digest: None,
                    approved_access: None,
                    extra_roots: None,
                    usage_digest: None,
                    dedup_digest: None,
                },
            });
        }
    }
    let rereads = compare_digests(&plugins, &rows);
    let mut engine = UsageEngine::new(
        &plugins,
        &config.env,
        &plugin_user_roots(&plugins),
        read_file_states(&config.db_path)?,
        platform::file_key,
    )?;
    engine.set_progress(Arc::clone(progress));

    // 先开始监听再读取：读取期间产生的写入照常进入事件队列，读完后处理。
    let (events_tx, events) = unbounded();
    let mut watcher = Watcher::start(engine.discovery(), events_tx.clone())?;
    let report = import(&mut engine, &mut sink, &rereads);
    if sink.closed() {
        return Err(UsageError::WriterClosed);
    }
    // 接收方已丢弃表示调用方不再关心启动结果。
    let _ = ready.send(report?);

    let mut paused = false;
    let mut pending_rereads = Vec::new();
    loop {
        select_biased! {
            recv(commands) -> message => match message {
                Ok(Command::Pause) if !paused => {
                    watcher.pause();
                    paused = true;
                }
                Ok(Command::Resume) if paused => {
                    for _ in events.try_iter() {}
                    watcher.resume();
                    paused = false;
                    if pending_rereads.is_empty() {
                        scan_now(&mut engine, &mut sink, errors);
                    } else {
                        report_reload(import(&mut engine, &mut sink, &pending_rereads)?, errors);
                        pending_rereads.clear();
                    }
                }
                Ok(Command::ScanNow) => scan_now(&mut engine, &mut sink, errors),
                Ok(Command::ReloadPlugins) => {
                    drop(watcher);
                    for _ in events.try_iter() {}
                    let (plugins, rows) = load_usage_plugins(config)?;
                    engine = UsageEngine::new(
                        &plugins,
                        &config.env,
                        &plugin_user_roots(&plugins),
                        read_file_states(&config.db_path)?,
                        platform::file_key,
                    )?;
                    engine.set_progress(Arc::clone(progress));
                    watcher = Watcher::start(engine.discovery(), events_tx.clone())?;
                    pending_rereads = compare_digests(&plugins, &rows);
                    if let Some(quota) = &config.passive
                        && let Err(error) = quota.reload_plugins(plugins)
                    {
                        eprintln!("向额度服务下发插件失败：{error}");
                    }
                    if paused {
                        watcher.pause();
                    } else {
                        report_reload(import(&mut engine, &mut sink, &pending_rereads)?, errors);
                        pending_rereads.clear();
                    }
                }
                Ok(Command::Pause | Command::Resume) => {}
                Ok(Command::Stop) | Err(_) => break,
            },
            recv(events) -> message => {
                let Ok(paths) = message else { break };
                if !paused && let Err(error) = engine.on_fs_events(&paths, &mut sink) {
                    let _ = errors.send(error);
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

fn report_reload(report: StartupReport, errors: &Sender<IngestError>) {
    for failure in report.scan.failures {
        let _ = errors.send(failure.error);
    }
    for (_, error) in report.reread_failures {
        let _ = errors.send(error);
    }
}

fn scan_now(engine: &mut UsageEngine, sink: &mut WriterSink, errors: &Sender<IngestError>) {
    let report = engine
        .discovery()
        .refresh()
        .and_then(|()| engine.scan_all(sink));
    match report {
        Ok(report) => {
            for failure in report.failures {
                let _ = errors.send(failure.error);
            }
        }
        Err(error) => {
            let _ = errors.send(error);
        }
    }
}

/// 重读与全量扫描；首次导入或重读时先删二级索引，结束后重建。
fn import(
    engine: &mut UsageEngine,
    sink: &mut WriterSink,
    rereads: &[RereadAction],
) -> Result<StartupReport, UsageError> {
    let bulk = !rereads.is_empty() || engine.first_import_pending()?;
    if bulk {
        sink.request(WriteRequest::DropIndexes);
        engine.set_bulk_import(true);
    }
    let report = read_all(engine, sink, rereads);
    if bulk {
        engine.set_bulk_import(false);
        sink.request(WriteRequest::EnsureIndexes);
    }
    report
}

fn read_all(
    engine: &mut UsageEngine,
    sink: &mut WriterSink,
    rereads: &[RereadAction],
) -> Result<StartupReport, UsageError> {
    let mut reread_failures = Vec::new();
    // 重读读过的文件，扫描时已是最新状态，不会再计入扫描的读取数，须单独累计。
    let mut reread = ScanReport::default();
    for action in rereads {
        if let Err(error) =
            engine.reread_plugin(&action.id, action.drop_vanished, sink, &mut reread)
        {
            reread_failures.push((action.id.clone(), error));
        }
    }
    let mut scan = engine.scan_all(sink)?;
    scan.files_read += reread.files_read;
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
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    /// 全新库导入三个日志文件：首次导入经重读读取，读取数须计入启动报告。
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
        let prices = Arc::new(pricing::builtin_price_table().unwrap());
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
}
