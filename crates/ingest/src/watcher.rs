use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use notify::{Event, RecursiveMode, Watcher as _};
use plugin::ResolvedRoot;

use crate::{Discovery, IngestError};

const DEBOUNCE: Duration = Duration::from_millis(500);

enum Message {
    Event(u64, notify::Result<Event>),
    Refreshed(u64, bool, bool, Result<Vec<PathBuf>, IngestError>),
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
        .map_err(|e| IngestError::Watch(e.to_string()))?;
        let roots = discovery.watch_roots();
        let mut watches = HashMap::new();
        for error in install(&mut watcher, &roots, &mut watches, &limited) {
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

type Watches = HashMap<PathBuf, (RecursiveMode, Vec<PathBuf>)>;

fn desired(roots: &[ResolvedRoot]) -> Watches {
    let mut watches: Watches = HashMap::new();
    for root in roots {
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
            let entry = watches.entry(path).or_insert((mode, Vec::new()));
            if mode == RecursiveMode::Recursive {
                entry.0 = mode;
            }
            if !entry.1.contains(&root.path) {
                entry.1.push(root.path.clone());
            }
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

fn install(
    watcher: &mut notify::RecommendedWatcher,
    roots: &[ResolvedRoot],
    watches: &mut Watches,
    limited: &Mutex<BTreeSet<PathBuf>>,
) -> Vec<IngestError> {
    let mut errors = Vec::new();
    let wanted = desired(roots);
    for (path, (mode, affected)) in &wanted {
        if watches.get(path).is_some_and(|(old, _)| old == mode) {
            continue;
        }
        if watches.contains_key(path) {
            if let Err(error) = watcher.unwatch(path) {
                errors.push(IngestError::Watch(format!("{}：{error}", path.display())));
            }
            watches.remove(path);
        }
        match watcher.watch(path, *mode) {
            Ok(()) => {
                watches.insert(path.clone(), (*mode, affected.clone()));
            }
            Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
                limited
                    .lock()
                    .expect("监听状态锁被破坏")
                    .extend(affected.iter().cloned());
            }
            Err(error) => {
                errors.push(IngestError::Watch(format!("{}：{error}", path.display())));
            }
        }
    }
    let obsolete: Vec<_> = watches
        .keys()
        .filter(|path| !wanted.contains_key(*path))
        .cloned()
        .collect();
    for path in obsolete {
        if let Err(error) = watcher.unwatch(&path) {
            errors.push(IngestError::Watch(format!("{}：{error}", path.display())));
        }
        watches.remove(&path);
    }
    for (path, (_, affected)) in &wanted {
        if let Some(entry) = watches.get_mut(path) {
            entry.1.clone_from(affected);
        }
    }
    errors
}

#[allow(clippy::too_many_arguments)]
fn run(
    watcher: &mut notify::RecommendedWatcher,
    discovery: &Discovery,
    tx: &Sender<Vec<PathBuf>>,
    errors: &Option<Sender<IngestError>>,
    rx: &Receiver<Message>,
    refresh: &Sender<(u64, bool, bool)>,
    watches: &mut Watches,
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
                            roots.iter().any(|root| {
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
                            for (watch, (_, roots)) in watches.iter() {
                                if path.starts_with(watch) || watch.starts_with(path) {
                                    limited.extend(roots.iter().cloned());
                                }
                            }
                        }
                    }
                    Err(error) => report_error(errors, IngestError::Watch(error.to_string())),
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
                        let changed = desired(&roots).iter().any(|(path, (mode, _))| {
                            !watches.get(path).is_some_and(|(old, _)| old == mode)
                        });
                        for error in install(watcher, &roots, watches, limited) {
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
