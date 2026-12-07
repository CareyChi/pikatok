use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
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

#[derive(Clone)]
pub struct Discovery {
    env: Environment,
    sources: Arc<RwLock<Vec<Source>>>,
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

impl Discovery {
    pub fn new(
        plugins: &[LoadedPlugin],
        env: &Environment,
        user_roots: &HashMap<String, Vec<UserRoot>>,
    ) -> Result<Self, IngestError> {
        let mut sources = Vec::new();
        for plugin in plugins {
            if plugin.status != PluginStatus::Enabled {
                continue;
            }
            let Some(manifest) = &plugin.manifest else {
                continue;
            };
            let user_roots = user_roots.get(&plugin.id).cloned().unwrap_or_default();
            let resolved = plugin::resolve_roots(&manifest.root, &user_roots, env)
                .map_err(|e| root_error(&e))?;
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
            sources.push(Source {
                id: plugin.id.clone(),
                declarations: manifest.root.clone(),
                user_roots,
                roots: resolved.roots,
                missing: resolved.missing,
                streams,
            });
        }
        Ok(Self {
            env: env.clone(),
            sources: Arc::new(RwLock::new(sources)),
        })
    }

    pub fn list_files(&self) -> Result<Vec<DiscoveredFile>, IngestError> {
        let sources = self.sources.read().expect("根目录锁被破坏");
        let mut files = Vec::new();
        for source in sources.iter() {
            for root in &source.roots {
                if !root.path.exists() {
                    continue;
                }
                if root.file {
                    add_file(&mut files, source, root, &root.path, Path::new("."))?;
                } else {
                    // 同一目录内按文件名排序，使扫描与输出顺序不依赖操作系统的目录遍历顺序。
                    for entry in WalkDir::new(&root.path)
                        .follow_links(false)
                        .sort_by_file_name()
                    {
                        let entry = entry.map_err(|e| {
                            IngestError::Io(
                                e.into_io_error()
                                    .unwrap_or_else(|| io::Error::other("遍历目录失败")),
                            )
                        })?;
                        if entry.file_type().is_file() || entry.file_type().is_symlink() {
                            let relative = entry
                                .path()
                                .strip_prefix(&root.path)
                                .expect("遍历路径在根目录内");
                            add_file(&mut files, source, root, entry.path(), relative)?;
                        }
                    }
                }
            }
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
        let sources = self.sources.read().expect("根目录锁被破坏");
        let mut matches = Vec::new();
        for source in sources.iter() {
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
        let mut sources = self.sources.write().expect("根目录锁被破坏");
        for source in sources.iter_mut() {
            let resolved =
                plugin::resolve_roots(&source.declarations, &source.user_roots, &self.env)
                    .map_err(|e| root_error(&e))?;
            source.roots = resolved.roots;
            source.missing = resolved.missing;
        }
        Ok(())
    }

    pub(crate) fn watch_roots(&self) -> Vec<ResolvedRoot> {
        let sources = self.sources.read().expect("根目录锁被破坏");
        sources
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
