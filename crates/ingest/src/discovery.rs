use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use plugin::{
    Environment, LoadedPlugin, PluginStatus, ResolvedRoot, Root, StreamFormat, StreamKind, UserRoot,
};

use crate::IngestError;

#[derive(Clone, Debug)]
pub struct DiscoveredFile {
    pub plugin_id: String,
    pub stream_id: String,
    pub path: PathBuf,
    pub relative: PathBuf,
    pub(crate) root_order: usize,
    pub(crate) stream_order: usize,
    pub size: u64,
    pub mtime: jiff::Timestamp,
}

pub(crate) type RereadSnapshot = (Vec<DiscoveredFile>, HashMap<String, Vec<ResolvedRoot>>);

impl DiscoveredFile {
    /// 原始扫描的同插件次序：清单根顺序、按组件排序的 DFS、清单流顺序。
    pub(crate) fn serial_key(&self) -> (&str, usize, &Path, usize) {
        (
            &self.plugin_id,
            self.root_order,
            &self.path,
            self.stream_order,
        )
    }
}

#[derive(Clone)]
struct Matcher {
    id: String,
    globs: GlobSet,
    exclude: GlobSet,
    directories: GlobSet,
    roots: Option<Vec<String>>,
    timing_roots: Vec<String>,
    request_timing: bool,
    sqlite: bool,
}

#[derive(Clone)]
struct Source {
    id: String,
    declarations: Vec<Root>,
    user_roots: Vec<UserRoot>,
    roots: Vec<ResolvedRoot>,
    missing: Vec<ResolvedRoot>,
    roots_resolved: bool,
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

/// 只下探可能是匹配文件祖先的目录；含斜杠的分组或转义不能按组件拆分，保守放行。
fn directory_globs(patterns: &[String]) -> Result<GlobSet, IngestError> {
    let mut dirs = Vec::new();
    for pattern in patterns {
        if pattern.contains(['{', '}', '[', ']', '\\']) {
            dirs.push("**".into());
            continue;
        }
        if pattern.rsplit('/').next() == Some("**") {
            dirs.push(pattern.to_owned());
        }
        for (end, _) in pattern.match_indices('/') {
            let prefix = &pattern[..end];
            dirs.push(prefix.to_owned());
            if prefix.rsplit('/').next() == Some("**") {
                break;
            }
        }
    }
    glob_set(&dirs)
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
            let timing_roots: Vec<_> = manifest
                .root
                .iter()
                .filter_map(|root| root.id.as_ref())
                .filter(|id| manifest.is_timing_root(id))
                .cloned()
                .collect();
            let streams = manifest
                .stream
                .iter()
                .map(|stream| {
                    Ok(Matcher {
                        id: stream.id.clone(),
                        globs: glob_set(&stream.globs)?,
                        exclude: glob_set(stream.exclude.as_deref().unwrap_or(&[]))?,
                        directories: directory_globs(&stream.globs)?,
                        roots: stream.roots.clone(),
                        timing_roots: timing_roots.clone(),
                        request_timing: stream.kind == Some(StreamKind::RequestTiming),
                        sqlite: matches!(stream.format, StreamFormat::Sqlite),
                    })
                })
                .collect::<Result<Vec<_>, IngestError>>()?;
            let user_roots = user_roots.get(&plugin.id).cloned().unwrap_or_default();
            let (roots, missing, roots_resolved) =
                match plugin::resolve_roots(&manifest.root, &user_roots, env) {
                    Ok(resolved) => {
                        let complete = resolved.errors.is_empty();
                        for err in resolved.errors {
                            errors.push(plugin_root_error(&plugin.id, &err));
                        }
                        (resolved.roots, resolved.missing, complete)
                    }
                    Err(err) => {
                        errors.push(plugin_root_error(&plugin.id, &err));
                        (Vec::new(), Vec::new(), false)
                    }
                };
            sources.push(Source {
                id: plugin.id.clone(),
                declarations: manifest.root.clone(),
                user_roots,
                roots,
                missing,
                roots_resolved,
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

    /// 安装标志之外的新用量活动探测。复用正常发现的根解析、glob 和排除规则，
    /// 只返回有限范围内的候选文件；超限或失败不构成安装/卸载证据。
    pub(crate) fn usage_probe_files(
        &self,
        usage_streams: &[&str],
        deadline: std::time::Instant,
    ) -> Vec<DiscoveredFile> {
        const ENTRY_LIMIT: usize = 4096;
        let inner = self.inner.read().expect("根目录锁被破坏");
        let mut files = Vec::new();
        let mut remaining = ENTRY_LIMIT;
        for source in &inner.sources {
            let is_usage = |matcher: &Matcher| usage_streams.contains(&matcher.id.as_str());
            for root in &source.roots {
                if remaining == 0 || std::time::Instant::now() >= deadline {
                    return files;
                }
                if !source
                    .streams
                    .iter()
                    .any(|s| is_usage(s) && root_applies(s, root))
                {
                    continue;
                }
                let Ok(canonical) = std::fs::canonicalize(&root.path) else {
                    continue;
                };
                if root.file {
                    remaining -= 1;
                    let _ = add_file(
                        &mut files,
                        source,
                        root,
                        &canonical,
                        &root.path,
                        Path::new("."),
                        None,
                    );
                    continue;
                }
                let mut stack = vec![canonical.clone()];
                while let Some(dir) = stack.pop() {
                    let Ok(entries) = std::fs::read_dir(dir) else {
                        continue;
                    };
                    for entry in entries {
                        if remaining == 0 || std::time::Instant::now() >= deadline {
                            return files;
                        }
                        remaining -= 1;
                        let Ok(entry) = entry else { continue };
                        let Ok(ty) = entry.file_type() else { continue };
                        let path = entry.path();
                        let Ok(relative) = path.strip_prefix(&canonical) else {
                            continue;
                        };
                        if ty.is_dir() && !ty.is_symlink() {
                            if source.streams.iter().any(|s| {
                                is_usage(s)
                                    && root_applies(s, root)
                                    && s.directories.is_match(relative)
                            }) && std::fs::canonicalize(&path).is_ok_and(|actual| actual == path)
                            {
                                stack.push(path.clone());
                            }
                        } else if (ty.is_file() || ty.is_symlink())
                            && source
                                .streams
                                .iter()
                                .any(|s| is_usage(s) && applies(s, root, relative))
                        {
                            let _ = add_file(
                                &mut files,
                                source,
                                root,
                                &canonical,
                                &root.path.join(relative),
                                relative,
                                Some(&entry),
                            );
                        }
                    }
                }
            }
        }
        files
    }

    pub fn list_files(&self) -> Result<Vec<DiscoveredFile>, IngestError> {
        self.list_files_inner(None, None)
    }

    pub(crate) fn list_files_until(
        &self,
        cancel: &AtomicBool,
    ) -> Result<Vec<DiscoveredFile>, IngestError> {
        self.list_files_inner(Some(cancel), None)
    }

    /// 枚举与清理使用同一组已解析根目录；刷新不能在二者之间更换清理范围。
    pub(crate) fn list_reread_files_until(
        &self,
        cancel: &AtomicBool,
    ) -> Result<RereadSnapshot, IngestError> {
        let mut roots = HashMap::new();
        let files = self.list_files_inner(Some(cancel), Some(&mut roots))?;
        Ok((files, roots))
    }

    fn list_files_inner(
        &self,
        cancel: Option<&AtomicBool>,
        root_snapshot: Option<&mut HashMap<String, Vec<ResolvedRoot>>>,
    ) -> Result<Vec<DiscoveredFile>, IngestError> {
        let mut files = Vec::new();
        let mut list_errors = Vec::new();
        {
            let inner = self.inner.read().expect("根目录锁被破坏");
            if let Some(snapshot) = root_snapshot {
                snapshot.extend(
                    inner
                        .sources
                        .iter()
                        .map(|s| (s.id.clone(), s.roots.clone())),
                );
            }
            let mut roots = BTreeMap::<PathBuf, Vec<(&Source, &ResolvedRoot)>>::new();
            for source in &inner.sources {
                for root in &source.roots {
                    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                        return Err(IngestError::Cancelled);
                    }
                    if !source
                        .streams
                        .iter()
                        .any(|stream| root_applies(stream, root))
                    {
                        continue;
                    }
                    let canonical = match std::fs::canonicalize(&root.path) {
                        Ok(path) => path,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                        Err(e) => {
                            list_errors.push(e.into());
                            continue;
                        }
                    };
                    if root.file {
                        if let Err(err) = add_file(
                            &mut files,
                            source,
                            root,
                            &canonical,
                            &root.path,
                            Path::new("."),
                            None,
                        ) {
                            list_errors.push(err);
                        }
                    } else {
                        roots.entry(canonical).or_default().push((source, root));
                    }
                }
            }
            // 相同或嵌套的根共用一次目录枚举，目录符号链接不跟随。显式嵌套根按自身的规范路径识别。
            let tops: Vec<_> = roots
                .keys()
                .filter(|p| !p.ancestors().skip(1).any(|a| roots.contains_key(a)))
                .cloned()
                .collect();
            // 每个物理顶层各分配一次；相同/嵌套的根仍在同一遍遍历内。保留逐文件
            // canonicalize 越界检查，利用并发而不是省略文件/链接的安全检查来缩短发现时间。
            let workers = std::thread::available_parallelism()
                .map_or(1, usize::from)
                .saturating_sub(2)
                .clamp(1, 8)
                .min(tops.len());
            let queue = std::sync::Mutex::new(tops.into_iter());
            std::thread::scope(|scope| -> Result<(), IngestError> {
                let mut joins = Vec::new();
                for _ in 0..workers {
                    joins.push(scope.spawn(|| -> Result<_, IngestError> {
                        let mut files = Vec::new();
                        let mut list_errors = Vec::new();
                        loop {
                            let Some(top) = queue.lock().expect("发现任务队列已损坏").next()
                            else {
                                break;
                            };
                            let family: Vec<_> = roots
                                .iter()
                                .filter(|(base, _)| base.starts_with(&top))
                                .collect();
                            let mut stack = vec![top];
                            while let Some(dir) = stack.pop() {
                                if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                                    return Err(IngestError::Cancelled);
                                }
                                let relevant: Vec<_> = family
                                    .iter()
                                    .copied()
                                    .filter(|(base, _)| {
                                        base.starts_with(&dir) || dir.starts_with(base)
                                    })
                                    .collect();
                                let entries = match std::fs::read_dir(&dir) {
                                    Ok(entries) => entries,
                                    Err(e) => {
                                        list_errors.push(e.into());
                                        continue;
                                    }
                                };
                                for entry in entries {
                                    let entry = match entry {
                                        Ok(entry) => entry,
                                        Err(e) => {
                                            list_errors.push(e.into());
                                            continue;
                                        }
                                    };
                                    let ty = match entry.file_type() {
                                        Ok(ty) => ty,
                                        Err(e) => {
                                            list_errors.push(e.into());
                                            continue;
                                        }
                                    };
                                    let path = entry.path();
                                    if ty.is_dir() && !ty.is_symlink() {
                                        let descend = relevant.iter().any(|(base, group)| {
                                            base.starts_with(&path)
                                                || path.strip_prefix(base).is_ok_and(|rel| {
                                                    group.iter().any(|(source, root)| {
                                                        source.streams.iter().any(|s| {
                                                            root_applies(s, root)
                                                                && s.directories.is_match(rel)
                                                        })
                                                    })
                                                })
                                        });
                                        if descend {
                                            stack.push(path);
                                        }
                                    } else if ty.is_file() || ty.is_symlink() {
                                        for (base, group) in &relevant {
                                            let Ok(relative) = path.strip_prefix(base) else {
                                                continue;
                                            };
                                            for (source, root) in *group {
                                                if let Err(e) = add_file(
                                                    &mut files,
                                                    source,
                                                    root,
                                                    base,
                                                    &root.path.join(relative),
                                                    relative,
                                                    Some(&entry),
                                                ) {
                                                    list_errors.push(e);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok((files, list_errors))
                    }));
                }
                for job in joins {
                    let (found, errs) = job.join().expect("发现线程意外停止")?;
                    files.extend(found);
                    list_errors.extend(errs);
                }
                Ok(())
            })?;
        }
        files.sort_by(|a, b| {
            (&a.plugin_id, &a.path, &a.stream_id, a.root_order).cmp(&(
                &b.plugin_id,
                &b.path,
                &b.stream_id,
                b.root_order,
            ))
        });
        files.dedup_by(|a, b| {
            a.plugin_id == b.plugin_id && a.path == b.path && a.stream_id == b.stream_id
        });
        files.sort_by(|a, b| a.serial_key().cmp(&b.serial_key()));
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
                    source.roots_resolved = resolved.errors.is_empty();
                    for err in resolved.errors {
                        errors.push(plugin_root_error(&source.id, &err));
                    }
                    source.roots = resolved.roots;
                    source.missing = resolved.missing;
                }
                Err(err) => {
                    source.roots_resolved = false;
                    errors.push(plugin_root_error(&source.id, &err));
                    source.roots.clear();
                    source.missing.clear();
                }
            }
        }
        Ok(())
    }

    /// 规则确有变化时，只有旧物理文件仍在、所有适用根均成功解析且当前规则
    /// 肯定不再覆盖该文件，才能撤回旧计时来源；日志自然消失或根解析失败时保留历史。
    pub(crate) fn timing_scope_excludes(
        &self,
        plugin_id: &str,
        stream_id: &str,
        path: &Path,
    ) -> bool {
        let inner = self.inner.read().expect("根目录锁被破坏");
        let Some(source) = inner.sources.iter().find(|s| s.id == plugin_id) else {
            return false;
        };
        let Some(stream) = source
            .streams
            .iter()
            .find(|s| s.id == stream_id && s.request_timing)
        else {
            return false;
        };
        if !source.roots_resolved || !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let expected = source
            .declarations
            .iter()
            .filter(|r| root_id_applies(stream, r.id.as_deref()))
            .count()
            + source
                .user_roots
                .iter()
                .filter(|r| root_id_applies(stream, r.id.as_deref()))
                .count();
        let current: Vec<_> = source
            .roots
            .iter()
            .filter(|r| root_applies(stream, r))
            .collect();
        // 不存在、环境变量未展开、独占候选被过滤等情况不能证明已取消覆盖。
        if current.len() != expected || source.missing.iter().any(|r| root_applies(stream, r)) {
            return false;
        }
        let Ok(physical) = std::fs::canonicalize(path) else {
            return false;
        };
        for root in current {
            let Ok(base) = std::fs::canonicalize(&root.path) else {
                return false;
            };
            if root.file {
                if physical == base && applies(stream, root, Path::new(".")) {
                    return false;
                }
            } else {
                // 同时保留原始和规范相对路径可能匹配的情况，避免别名或大小写差异误撤回。
                if path
                    .strip_prefix(&root.path)
                    .is_ok_and(|rel| applies(stream, root, rel))
                    || physical
                        .strip_prefix(&base)
                        .is_ok_and(|rel| applies(stream, root, rel))
                {
                    return false;
                }
            }
        }
        true
    }

    /// 和 list_files 一样保留候选的原始路径形式；规范路径仅用于检查越界。
    pub(crate) fn plugin_roots(&self, id: &str) -> Vec<ResolvedRoot> {
        let inner = self.inner.read().expect("根目录锁被破坏");
        inner
            .sources
            .iter()
            .find(|source| source.id == id)
            .map(|source| source.roots.clone())
            .unwrap_or_default()
    }

    pub(crate) fn watch_roots(&self) -> Vec<(String, ResolvedRoot)> {
        let inner = self.inner.read().expect("根目录锁被破坏");
        inner
            .sources
            .iter()
            .flat_map(|s| {
                s.roots
                    .iter()
                    .chain(&s.missing)
                    .map(|root| (s.id.clone(), root.clone()))
            })
            .collect()
    }
}

fn root_applies(stream: &Matcher, root: &ResolvedRoot) -> bool {
    root_id_applies(stream, root.id.as_deref())
}

fn root_id_applies(stream: &Matcher, id: Option<&str>) -> bool {
    let timing_root = id.is_some_and(|id| stream.timing_roots.iter().any(|item| item == id));
    if timing_root != (stream.request_timing && stream.roots.is_some()) {
        return false;
    }
    stream
        .roots
        .as_ref()
        .is_none_or(|ids| id.is_some_and(|id| ids.iter().any(|item| item == id)))
}

fn applies(stream: &Matcher, root: &ResolvedRoot, relative: &Path) -> bool {
    root_applies(stream, root)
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
    canonical_root: &Path,
    path: &Path,
    relative: &Path,
    entry: Option<&std::fs::DirEntry>,
) -> Result<(), IngestError> {
    let matched: Vec<_> = source
        .streams
        .iter()
        .enumerate()
        .filter(|(_, stream)| {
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
        // 遍历过程只下探非符号链接的子目录；普通文件已在规范化根目录内，
        // 仅符号链接或无目录项信息时才需再次 canonicalize 校验是否越界。
        let needs_canonical_check = match entry {
            Some(e) => {
                let ty = e.file_type()?;
                !ty.is_file() || ty.is_symlink()
            }
            None => true,
        };
        if needs_canonical_check {
            match std::fs::canonicalize(path) {
                Ok(actual) if actual.starts_with(canonical_root) => {}
                Ok(_) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }
    let metadata = match entry {
        Some(e) if e.file_type()?.is_file() => e.metadata(),
        _ => std::fs::metadata(path),
    };
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_file() {
        return Ok(());
    }
    let mtime = jiff::Timestamp::try_from(metadata.modified()?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let root_order = source
        .roots
        .iter()
        .position(|candidate| std::ptr::eq(candidate, root))
        .expect("已解析的根");
    for (stream_order, stream) in matched {
        files.push(DiscoveredFile {
            plugin_id: source.id.clone(),
            stream_id: stream.id.clone(),
            path: path.to_path_buf(),
            relative: relative.to_path_buf(),
            root_order,
            stream_order,
            size: metadata.len(),
            mtime,
        });
    }
    Ok(())
}
