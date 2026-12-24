use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use notify::{Event, RecursiveMode};
use plugin::ResolvedRoot;

use crate::{Discovery, IngestError};

const DEBOUNCE: Duration = Duration::from_millis(500);

enum Message {
    Event(u64, notify::Result<Event>),
    Refreshed(u64, bool, bool, Result<Vec<PathBuf>, IngestError>),
    SyncRoots(Sender<()>),
    Pause,
    Resume,
    Stop,
}

pub struct Watcher {
    control: Sender<Message>,
    paused: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    limited: Arc<Mutex<BTreeSet<PathBuf>>>,
    thread: Option<JoinHandle<()>>,
}

impl Watcher {
    pub fn start(discovery: &Discovery, tx: Sender<Vec<PathBuf>>) -> Result<Self, IngestError> {
        Self::start_inner(discovery, tx, None)
    }

    pub fn start_with_errors(
        discovery: &Discovery,
        tx: Sender<Vec<PathBuf>>,
        errors: Sender<IngestError>,
    ) -> Result<Self, IngestError> {
        Self::start_inner(discovery, tx, Some(errors))
    }

    fn start_inner(
        discovery: &Discovery,
        tx: Sender<Vec<PathBuf>>,
        errors: Option<Sender<IngestError>>,
    ) -> Result<Self, IngestError> {
        let (control, rx) = unbounded();
        let paused = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let limited = Arc::new(Mutex::new(BTreeSet::new()));
        let event_tx = control.clone();
        let event_paused = Arc::clone(&paused);
        let event_generation = Arc::clone(&generation);
        let mut watcher = notify::recommended_watcher(move |event| {
            if !event_paused.load(Ordering::SeqCst) {
                let _ = event_tx.send(Message::Event(
                    event_generation.load(Ordering::SeqCst),
                    event,
                ));
            }
        })
        .map_err(|e| watch_error(&BTreeSet::new(), "初始化", &e))?;
        let roots = discovery.watch_roots();
        let mut watches = Registrations::default();
        for error in watches.sync(&mut watcher, roots, &limited, true).1 {
            report_error(&errors, error);
        }
        let discovery = discovery.clone();
        let thread_limited = Arc::clone(&limited);
        let thread_paused = Arc::clone(&paused);
        let thread_generation = Arc::clone(&generation);
        let refresh_tx = control.clone();
        let thread = thread::spawn(move || {
            let (request_tx, request_rx) = unbounded::<(u64, bool, bool)>();
            let resolver = discovery.clone();
            let resolver_thread = thread::spawn(move || {
                while let Ok((generation, emit, resolve)) = request_rx.recv() {
                    let result =
                        (if resolve { resolver.refresh() } else { Ok(()) }).and_then(|()| {
                            resolver
                                .list_files()
                                .map(|files| files.into_iter().map(|file| file.path).collect())
                        });
                    if refresh_tx
                        .send(Message::Refreshed(generation, emit, resolve, result))
                        .is_err()
                    {
                        break;
                    }
                }
            });
            run(
                &mut watcher,
                &discovery,
                &tx,
                &errors,
                &rx,
                &request_tx,
                &mut watches,
                &thread_limited,
                &thread_paused,
                &thread_generation,
            );
            drop(request_tx);
            let _ = resolver_thread.join();
        });
        Ok(Self {
            control,
            paused,
            generation,
            limited,
            thread: Some(thread),
        })
    }

    /// 手动或定时重扫重新解析根后，同步安装新的监听，再开始枚举以免漏掉新文件。
    pub fn sync_roots(&self) -> Result<(), IngestError> {
        let (done, wait) = crossbeam_channel::bounded(1);
        let stopped = || IngestError::Watch("监听线程已停止".into());
        self.control
            .send(Message::SyncRoots(done))
            .map_err(|_| stopped())?;
        wait.recv().map_err(|_| stopped())
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.control.send(Message::Pause);
    }

    pub fn resume(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        let _ = self.control.send(Message::Resume);
    }

    pub fn limited_roots(&self) -> Vec<PathBuf> {
        self.limited
            .lock()
            .expect("监听状态锁被破坏")
            .iter()
            .cloned()
            .collect()
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        let _ = self.control.send(Message::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Clone)]
struct WatchSpec {
    mode: RecursiveMode,
    affected: BTreeSet<PathBuf>,
    plugins: BTreeSet<String>,
}

type Watches = HashMap<PathBuf, WatchSpec>;
type OwnedRoot = (String, ResolvedRoot);

#[derive(Default)]
struct Registrations {
    installed: Watches,
    last: Vec<OwnedRoot>,
    retry: BTreeSet<PathBuf>,
}

fn desired(roots: &[OwnedRoot]) -> Watches {
    let mut watches: Watches = HashMap::new();
    for (plugin, root) in roots {
        let (path, mode) = if root.exists && !root.file {
            (Some(root.path.clone()), RecursiveMode::Recursive)
        } else if root.exists {
            (
                root.path.parent().map(Path::to_path_buf),
                RecursiveMode::NonRecursive,
            )
        } else {
            (root.watch_anchor.clone(), RecursiveMode::NonRecursive)
        };
        if let Some(path) = path {
            let entry = watches.entry(path).or_insert_with(|| WatchSpec {
                mode,
                affected: BTreeSet::new(),
                plugins: BTreeSet::new(),
            });
            if mode == RecursiveMode::Recursive {
                entry.mode = mode;
            }
            entry.affected.insert(root.path.clone());
            entry.plugins.insert(plugin.clone());
        }
    }
    watches
}

fn report_error(errors: &Option<Sender<IngestError>>, error: IngestError) {
    if let Some(tx) = errors {
        let _ = tx.send(error);
    } else {
        eprintln!("{error}");
    }
}

// 不格式化 notify::Error、Generic 文本、io::Error 或其路径列表。
fn watch_error(plugins: &BTreeSet<String>, op: &str, error: &notify::Error) -> IngestError {
    use notify::ErrorKind::*;
    let kind = match &error.kind {
        Generic(_) => "Generic",
        Io(e) => &format!("Io({:?})", e.kind()),
        PathNotFound => "PathNotFound",
        WatchNotFound => "WatchNotFound",
        InvalidConfig(_) => "InvalidConfig",
        MaxFilesWatch => "MaxFilesWatch",
        WatchStartFailed => "WatchStartFailed",
        _ => "Other",
    };
    let ids = plugins
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    IngestError::Watch(format!("[{ids}] {op}: {kind}"))
}

impl Registrations {
    fn sync(
        &mut self,
        watcher: &mut impl notify::Watcher,
        roots: Vec<OwnedRoot>,
        limited: &Mutex<BTreeSet<PathBuf>>,
        refresh: bool,
    ) -> (bool, Vec<IngestError>) {
        let retry_only = !refresh && self.last == roots;
        if retry_only && self.retry.is_empty() {
            return (false, Vec::new());
        }
        let mut errors = Vec::new();
        let mut changed = false;
        let wanted = desired(&roots);
        self.last = roots;
        let retry = std::mem::take(&mut self.retry);
        for (path, spec) in &wanted {
            if retry_only && !retry.contains(path) {
                continue;
            }
            if let Some(old) = self.installed.get_mut(path) {
                if old.mode == spec.mode {
                    old.clone_from(spec);
                    continue;
                }
                if let Err(error) = watcher.unwatch(path) {
                    errors.push(watch_error(&old.plugins, "撤销监听", &error));
                }
                self.installed.remove(path);
            }
            changed = true;
            match watcher.watch(path, spec.mode) {
                Ok(()) => {
                    self.installed.insert(path.clone(), spec.clone());
                }
                Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
                    limited
                        .lock()
                        .expect("监听状态锁被破坏")
                        .extend(spec.affected.iter().cloned());
                }
                Err(error) => {
                    errors.push(watch_error(&spec.plugins, "安装监听", &error));
                    self.retry.insert(path.clone());
                }
            }
        }
        self.installed.retain(|path, old| {
            if wanted.contains_key(path) {
                return true;
            }
            if let Err(error) = watcher.unwatch(path) {
                errors.push(watch_error(&old.plugins, "撤销监听", &error));
            }
            false
        });
        (changed, errors)
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    watcher: &mut notify::RecommendedWatcher,
    discovery: &Discovery,
    tx: &Sender<Vec<PathBuf>>,
    errors: &Option<Sender<IngestError>>,
    rx: &Receiver<Message>,
    refresh: &Sender<(u64, bool, bool)>,
    watches: &mut Registrations,
    limited: &Mutex<BTreeSet<PathBuf>>,
    paused: &AtomicBool,
    generation: &AtomicU64,
) {
    let mut pending = BTreeSet::new();
    let mut deadline: Option<Instant> = None;
    let mut refreshing = false;
    let mut refresh_again = false;
    let mut refresh_emit = false;
    loop {
        let timeout = deadline.map_or(Duration::from_secs(3600), |end| {
            end.saturating_duration_since(Instant::now())
        });
        match rx.recv_timeout(timeout) {
            Ok(Message::Stop) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            Ok(Message::SyncRoots(done)) => {
                let roots = discovery.watch_roots();
                for error in watches.sync(watcher, roots, limited, false).1 {
                    report_error(errors, error);
                }
                let _ = done.send(());
            }
            Ok(Message::Pause) => {
                pending.clear();
                deadline = None;
            }
            Ok(Message::Resume) => {
                if refreshing {
                    refresh_again = true;
                } else if refresh
                    .send((generation.load(Ordering::SeqCst), false, true))
                    .is_ok()
                {
                    refreshing = true;
                }
            }
            Ok(Message::Event(event_generation, event)) => {
                if paused.load(Ordering::SeqCst)
                    || event_generation != generation.load(Ordering::SeqCst)
                {
                    continue;
                }
                match event {
                    Ok(event) => {
                        let roots = discovery.watch_roots();
                        if event.paths.iter().any(|path| {
                            roots.iter().any(|(_, root)| {
                                !root.exists
                                    && (root.path.starts_with(path) || path.starts_with(&root.path))
                            })
                        }) {
                            if refreshing {
                                refresh_again = true;
                                refresh_emit = true;
                            } else if refresh.send((event_generation, true, true)).is_ok() {
                                refreshing = true;
                            }
                        }
                        for path in event.paths {
                            for (_, _, _, matched) in discovery.match_paths(&path) {
                                pending.insert(matched);
                            }
                        }
                        if !pending.is_empty() {
                            deadline = Some(Instant::now() + DEBOUNCE);
                        }
                    }
                    Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
                        let mut limited = limited.lock().expect("监听状态锁被破坏");
                        for path in &error.paths {
                            for (watch, spec) in &watches.installed {
                                if path.starts_with(watch) || watch.starts_with(path) {
                                    limited.extend(spec.affected.iter().cloned());
                                }
                            }
                        }
                    }
                    Err(error) => {
                        let plugins = watches
                            .installed
                            .iter()
                            .filter(|(path, _)| {
                                error
                                    .paths
                                    .iter()
                                    .any(|p| p.starts_with(path) || path.starts_with(p))
                            })
                            .flat_map(|(_, spec)| spec.plugins.iter().cloned())
                            .collect();
                        report_error(errors, watch_error(&plugins, "监听事件", &error));
                    }
                }
            }
            Ok(Message::Refreshed(refresh_generation, emit, resolved, result)) => {
                refreshing = false;
                for error in discovery.take_errors() {
                    report_error(errors, error);
                }
                match result {
                    Ok(paths) => {
                        let roots = discovery.watch_roots();
                        let (changed, diagnostics) = watches.sync(watcher, roots, limited, true);
                        for error in diagnostics {
                            report_error(errors, error);
                        }
                        if emit
                            && refresh_generation == generation.load(Ordering::SeqCst)
                            && !paused.load(Ordering::SeqCst)
                        {
                            pending.extend(paths);
                            if !pending.is_empty() {
                                deadline = Some(Instant::now() + DEBOUNCE);
                            }
                        }
                        if resolved
                            && changed
                            && emit
                            && refresh_generation == generation.load(Ordering::SeqCst)
                            && !paused.load(Ordering::SeqCst)
                            && refresh.send((refresh_generation, true, false)).is_ok()
                        {
                            refreshing = true;
                        }
                    }
                    Err(error) => report_error(errors, error),
                }
                if refresh_again && !refreshing && !paused.load(Ordering::SeqCst) {
                    refresh_again = false;
                    if refresh
                        .send((generation.load(Ordering::SeqCst), refresh_emit, true))
                        .is_ok()
                    {
                        refreshing = true;
                    }
                    refresh_emit = false;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                if !pending.is_empty()
                    && !paused.load(Ordering::SeqCst)
                    && tx
                        .send(std::mem::take(&mut pending).into_iter().collect())
                        .is_err()
                {
                    break;
                }
                pending.clear();
                deadline = None;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    const PRIVATE: &str = "synthetic-private-location-271";
    #[derive(Default)]
    struct FakeWatcher {
        failures: HashMap<PathBuf, notify::Error>,
        unwatch_failure: Option<notify::Error>,
        attempts: HashMap<PathBuf, usize>,
    }
    impl notify::Watcher for FakeWatcher {
        fn new<F: notify::EventHandler>(_: F, _: notify::Config) -> notify::Result<Self> {
            Ok(Self::default())
        }
        fn kind() -> notify::WatcherKind {
            notify::WatcherKind::NullWatcher
        }
        fn watch(&mut self, path: &Path, _: RecursiveMode) -> notify::Result<()> {
            *self.attempts.entry(path.to_owned()).or_default() += 1;
            self.failures.remove(path).map_or(Ok(()), Err)
        }
        fn unwatch(&mut self, _: &Path) -> notify::Result<()> {
            self.unwatch_failure.take().map_or(Ok(()), Err)
        }
    }
    fn root(plugin: &str, path: &str) -> OwnedRoot {
        (
            plugin.to_owned(),
            ResolvedRoot {
                id: Some("logs".into()),
                path: path.into(),
                exists: true,
                file: false,
                watch_anchor: None,
            },
        )
    }
    #[test]
    fn watch_and_unwatch_diagnostics_report_owners_not_private_paths() {
        let roots = vec![root("source-a", PRIVATE), root("source-b", PRIVATE)];
        let mut watcher = FakeWatcher::default();
        watcher.failures.insert(
            PRIVATE.into(),
            notify::Error::generic(PRIVATE).add_path(PRIVATE.into()),
        );
        let mut regs = Registrations::default();
        let limited = Mutex::default();
        let (_, errors) = regs.sync(&mut watcher, roots.clone(), &limited, true);
        let check = |errors: &[IngestError], op: &str, kind: &str| {
            assert_eq!(errors.len(), 1);
            let text = errors[0].to_string();
            for expected in ["source-a", "source-b", op, kind] {
                assert!(text.contains(expected), "{text}");
            }
            assert!(!text.contains(PRIVATE), "{text}");
        };
        check(&errors, "安装监听", "Generic");
        assert!(regs.sync(&mut watcher, roots, &limited, false).1.is_empty());
        watcher.unwatch_failure = Some(
            notify::Error::io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                PRIVATE,
            ))
            .add_path(PRIVATE.into()),
        );
        check(
            &regs.sync(&mut watcher, vec![], &limited, false).1,
            "撤销监听",
            "PermissionDenied",
        );
    }
    #[test]
    fn ordinary_scan_reinstalls_only_transiently_failed_watches() {
        let roots = vec![
            root("plugin-a", "healthy"),
            root("plugin-b", "temporary"),
            root("plugin-c", "limit"),
        ];
        let mut watcher = FakeWatcher::default();
        watcher.failures.insert(
            "temporary".into(),
            notify::Error::new(notify::ErrorKind::WatchStartFailed),
        );
        watcher.failures.insert(
            "limit".into(),
            notify::Error::new(notify::ErrorKind::MaxFilesWatch),
        );
        let mut regs = Registrations::default();
        let limited = Mutex::default();
        assert_eq!(
            regs.sync(&mut watcher, roots.clone(), &limited, true)
                .1
                .len(),
            1
        );
        assert!(limited.lock().unwrap().contains(Path::new("limit")));
        assert!(
            regs.sync(&mut watcher, roots.clone(), &limited, false)
                .1
                .is_empty()
        );
        assert!(regs.installed.contains_key(Path::new("temporary")));
        assert!(regs.sync(&mut watcher, roots, &limited, false).1.is_empty());
        assert_eq!(watcher.attempts[Path::new("temporary")], 2);
        assert_eq!(watcher.attempts[Path::new("healthy")], 1);
        assert_eq!(watcher.attempts[Path::new("limit")], 1);
    }
}
