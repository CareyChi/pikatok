use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use plugin::{Environment, LoadedPlugin, PluginStatus, ResolvedRoot, Root, StreamFormat, UserRoot};
use walkdir::WalkDir;

use crate::IngestError;

#[derive(Debug)]
pub struct DiscoveredFile {
    pub plugin_id: String,
    pub stream_id: String,
    pub path: PathBuf,
    pub relative: PathBuf,
    pub size: u64,
    pub mtime: jiff::Timestamp,
}

#[derive(Clone)]
struct Matcher {
    id: String,
    globs: GlobSet,
    exclude: GlobSet,
    roots: Option<Vec<String>>,
    sqlite: bool,
}

#[derive(Clone)]
struct Source {
    id: String,
    declarations: Vec<Root>,
    user_roots: Vec<UserRoot>,
    roots: Vec<ResolvedRoot>,
    missing: Vec<ResolvedRoot>,
    streams: Vec<Matcher>,
}

struct Inner {
    sources: Vec<Source>,
    errors: Vec<IngestError>,
}

#[derive(Clone)]
pub struct Discovery {
    env: Environment,
    inner: Arc<RwLock<Inner>>,
}

fn glob_set(patterns: &[String]) -> Result<GlobSet, IngestError> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|e| IngestError::Manifest(e.to_string()))?,
        );
    }
    builder
        .build()
        .map_err(|e| IngestError::Manifest(e.to_string()))
}

fn root_error(error: &plugin::RootError) -> IngestError {
    IngestError::Manifest(error.to_string())
}

fn plugin_root_error(plugin_id: &str, error: &plugin::RootError) -> IngestError {
    IngestError::Manifest(format!("插件 {plugin_id} 根目录解析失败：{error}"))
}

impl Discovery {
    pub fn new(
        plugins: &[LoadedPlugin],
        env: &Environment,
        user_roots: &HashMap<String, Vec<UserRoot>>,
    ) -> Result<Self, IngestError> {
        let mut sources = Vec::new();
        let mut errors = Vec::new();
        for plugin in plugins {
            if plugin.status != PluginStatus::Enabled {
                continue;
            }
            let Some(manifest) = &plugin.manifest else {
                continue;
            };
            let streams = manifest
                .stream
                .iter()
                .map(|stream| {
                    Ok(Matcher {
                        id: stream.id.clone(),
                        globs: glob_set(&stream.globs)?,
                        exclude: glob_set(stream.exclude.as_deref().unwrap_or(&[]))?,
                        roots: stream.roots.clone(),
                        sqlite: matches!(stream.format, StreamFormat::Sqlite),
                    })
                })
                .collect::<Result<Vec<_>, IngestError>>()?;
            let user_roots = user_roots.get(&plugin.id).cloned().unwrap_or_default();
            let (roots, missing) = match plugin::resolve_roots(&manifest.root, &user_roots, env) {
                Ok(resolved) => {
                    for err in resolved.errors {
                        errors.push(plugin_root_error(&plugin.id, &err));
                    }
                    (resolved.roots, resolved.missing)
                }
                Err(err) => {
                    errors.push(plugin_root_error(&plugin.id, &err));
                    (Vec::new(), Vec::new())
                }
            };
            sources.push(Source {
                id: plugin.id.clone(),
                declarations: manifest.root.clone(),
                user_roots,
                roots,
                missing,
                streams,
            });
        }
        Ok(Self {
            env: env.clone(),
            inner: Arc::new(RwLock::new(Inner { sources, errors })),
        })
    }

    /// 取出最近一次初始化、刷新或列举过程中累计的根目录错误。
    pub fn take_errors(&self) -> Vec<IngestError> {
        let mut inner = self.inner.write().expect("根目录锁被破坏");
        std::mem::take(&mut inner.errors)
    }

    pub fn list_files(&self) -> Result<Vec<DiscoveredFile>, IngestError> {
        self.list_files_inner(None)
    }

    pub(crate) fn list_files_until(
        &self,
        cancel: &AtomicBool,
    ) -> Result<Vec<DiscoveredFile>, IngestError> {
        self.list_files_inner(Some(cancel))
    }

    fn list_files_inner(
        &self,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<DiscoveredFile>, IngestError> {
        let mut files = Vec::new();
        let mut list_errors = Vec::new();
        {
            let inner = self.inner.read().expect("根目录锁被破坏");
            for source in &inner.sources {
                for root in &source.roots {
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return Err(IngestError::Cancelled);
                    }
                    if !root.path.exists() {
                        continue;
                    }
                    if root.file {
                        if let Err(err) =
                            add_file(&mut files, source, root, &root.path, Path::new("."))
                        {
                            list_errors.push(err);
                        }
                    } else {
                        // 同一目录内按文件名排序，使扫描与输出顺序不依赖操作系统的目录遍历顺序。
                        for entry in WalkDir::new(&root.path)
                            .follow_links(false)
                            .sort_by_file_name()
                        {
                            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                                return Err(IngestError::Cancelled);
                            }
                            let entry = match entry {
                                Ok(entry) => entry,
                                Err(err) => {
                                    list_errors.push(IngestError::Io(
                                        err.into_io_error()
                                            .unwrap_or_else(|| io::Error::other("遍历目录失败")),
                                    ));
                                    continue;
                                }
                            };
                            if entry.file_type().is_file() || entry.file_type().is_symlink() {
                                let relative = entry
                                    .path()
                                    .strip_prefix(&root.path)
                                    .expect("遍历路径在根目录内");
                                if let Err(err) =
                                    add_file(&mut files, source, root, entry.path(), relative)
                                {
                                    list_errors.push(err);
                                }
                            }
                        }
                    }
                }
            }
        }
        if !list_errors.is_empty() {
            let mut inner = self.inner.write().expect("根目录锁被破坏");
            inner.errors.extend(list_errors);
        }
        Ok(files)
    }

    pub fn match_path(&self, path: &Path) -> Vec<(String, String, PathBuf)> {
        self.match_paths(path)
            .into_iter()
            .map(|(p, s, r, _)| (p, s, r))
            .collect()
    }

    pub(crate) fn match_paths(&self, path: &Path) -> Vec<(String, String, PathBuf, PathBuf)> {
        let inner = self.inner.read().expect("根目录锁被破坏");
        let mut matches = Vec::new();
        for source in &inner.sources {
            for root in &source.roots {
                for stream in &source.streams {
                    let (candidate, wal) = if stream.sqlite {
                        match strip_suffix(path, "-wal") {
                            Some(main) => (main, true),
                            None => (path.to_path_buf(), false),
                        }
                    } else {
                        (path.to_path_buf(), false)
                    };
                    let relative = if root.file {
                        if candidate != root.path {
                            continue;
                        }
                        PathBuf::from(".")
                    } else {
                        let Ok(relative) = candidate.strip_prefix(&root.path) else {
                            continue;
                        };
                        relative.to_path_buf()
                    };
                    if stream.sqlite
                        && !wal
                        && (strip_suffix(&candidate, "-wal").is_some()
                            || strip_suffix(&candidate, "-shm").is_some())
                    {
                        continue;
                    }
                    if applies(stream, root, &relative) && safe_event(root, &relative) {
                        matches.push((source.id.clone(), stream.id.clone(), relative, candidate));
                    }
                }
            }
        }
        matches
    }

    /// 恢复采集时重新解析根目录。
    pub fn refresh(&self) -> Result<(), IngestError> {
        let mut inner = self.inner.write().expect("根目录锁被破坏");
        let Inner { sources, errors } = &mut *inner;
        for source in sources.iter_mut() {
            match plugin::resolve_roots(&source.declarations, &source.user_roots, &self.env) {
                Ok(resolved) => {
                    for err in resolved.errors {
                        errors.push(plugin_root_error(&source.id, &err));
                    }
                    source.roots = resolved.roots;
                    source.missing = resolved.missing;
                }
                Err(err) => {
                    errors.push(plugin_root_error(&source.id, &err));
                    source.roots.clear();
                    source.missing.clear();
                }
            }
        }
        Ok(())
    }

    pub(crate) fn watch_roots(&self) -> Vec<ResolvedRoot> {
        let inner = self.inner.read().expect("根目录锁被破坏");
        inner
            .sources
            .iter()
            .flat_map(|s| s.roots.iter().chain(&s.missing))
            .cloned()
            .collect()
    }
}

fn applies(stream: &Matcher, root: &ResolvedRoot, relative: &Path) -> bool {
    stream
        .roots
        .as_ref()
        .is_none_or(|ids| root.id.as_ref().is_some_and(|id| ids.contains(id)))
        && stream.globs.is_match(relative)
        && !stream.exclude.is_match(relative)
}

fn strip_suffix(path: &Path, suffix: &str) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?.strip_suffix(suffix)?;
    Some(path.with_file_name(name))
}

fn safe_event(root: &ResolvedRoot, relative: &Path) -> bool {
    if root.file {
        return true;
    }
    let mut existing = relative;
    loop {
        match plugin::safe_join(&root.path, existing) {
            Ok(_) => return true,
            Err(plugin::RootError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound =>
            {
                if existing == Path::new(".") {
                    return false;
                }
                let Some(parent) = existing.parent() else {
                    return false;
                };
                existing = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
            }
            Err(_) => return false,
        }
    }
}

fn add_file(
    files: &mut Vec<DiscoveredFile>,
    source: &Source,
    root: &ResolvedRoot,
    path: &Path,
    relative: &Path,
) -> Result<(), IngestError> {
    let matched: Vec<_> = source
        .streams
        .iter()
        .filter(|stream| {
            applies(stream, root, relative)
                && !(stream.sqlite
                    && (strip_suffix(path, "-wal").is_some()
                        || strip_suffix(path, "-shm").is_some()))
        })
        .collect();
    if matched.is_empty() {
        return Ok(());
    }
    if !root.file {
        match plugin::safe_join(&root.path, relative) {
            Ok(_) => {}
            Err(plugin::RootError::EscapesRoot(_)) => return Ok(()),
            Err(plugin::RootError::Io { source, .. })
                if source.kind() == io::ErrorKind::NotFound =>
            {
                return Ok(());
            }
            Err(error) => return Err(root_error(&error)),
        }
    }
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        return Ok(());
    }
    let mtime = jiff::Timestamp::try_from(metadata.modified()?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    for stream in matched {
        files.push(DiscoveredFile {
            plugin_id: source.id.clone(),
            stream_id: stream.id.clone(),
            path: path.to_path_buf(),
            relative: relative.to_path_buf(),
            size: metadata.len(),
            mtime,
        });
    }
    Ok(())
}
