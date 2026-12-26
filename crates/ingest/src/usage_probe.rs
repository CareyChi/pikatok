//! 对无安装标志的内置客户端，只读探测新鲜且可解析的用量活动。
//! 不持久保存日志正文、不向账本提交数据、不变更安装标志或游标。
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use jiff::{SignedDuration, Timestamp};
use plugin::{
    Environment, FileInfo, LoadedPlugin, PluginSource, PluginStatus, ResolvedRoot, Stream,
    StreamFormat, UserRoot,
};

use crate::sqlite_reader::read_sqlite_until;
use crate::{
    DiscoveredFile, Discovery, FileContext, FileKeyFn, IngestError, Item, Output, ReadStatus,
    StreamRunner, read_decompressed_limited, select_records,
};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_FILES: usize = 8;
const MAX_RECORDS: usize = 8192;
const BUDGET: Duration = Duration::from_millis(500);
const CACHE_LIMIT: usize = 128;
const CACHE_TTL: Duration = Duration::from_secs(120);

#[derive(Debug, PartialEq, Eq)]
struct CacheScope {
    plugin: String,
    access_digest: String,
    usage_digest: String,
    dedup_digest: String,
    roots: Vec<ResolvedRoot>,
    since: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    identity: String,
    length: u64,
    modified: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Signature {
    canonical: PathBuf,
    declared: PathBuf,
    relative: PathBuf,
    stream: String,
    main: Stamp,
    wal: Option<Stamp>,
    shm: Option<Stamp>,
}

impl Signature {
    fn same_source(&self, other: &Self) -> bool {
        self.canonical == other.canonical
            && self.declared == other.declared
            && self.relative == other.relative
            && self.stream == other.stream
    }
}

/// 每个自动停用插件单独持有，随监控退出释放。只记确定无新有效记录的文件签名。
#[derive(Debug, Default)]
pub struct UsageProbeCache {
    scope: Option<CacheScope>,
    entries: VecDeque<(Signature, Instant)>,
}

impl UsageProbeCache {
    fn scope(&mut self, next: Option<CacheScope>) -> bool {
        if self.scope != next || next.is_none() {
            self.entries.clear();
            self.scope = next;
        }
        self.scope.is_some()
    }

    fn contains(&mut self, signature: &Signature, now: Instant) -> bool {
        self.entries.retain(|(_, expires)| *expires > now);
        self.entries.iter().any(|(stored, _)| stored == signature)
    }

    fn remember(&mut self, signature: Signature, now: Instant) {
        self.entries
            .retain(|(old, expires)| *expires > now && !old.same_source(&signature));
        if self.entries.len() == CACHE_LIMIT {
            self.entries.pop_front();
        }
        self.entries.push_back((signature, now + CACHE_TTL));
    }
}

/// 只针对调用时已确认授权的内置清单；独立标题、计时、额度之类的流不构成证据。
pub fn has_recent_usage(
    plugin: &LoadedPlugin,
    env: &Environment,
    roots: &HashMap<String, Vec<UserRoot>>,
    since: Timestamp,
    file_key: FileKeyFn,
    cache: &mut UsageProbeCache,
) -> bool {
    if plugin.source != PluginSource::Builtin || plugin.status != PluginStatus::Enabled {
        return false;
    }
    let Some(manifest) = &plugin.manifest else {
        return false;
    };
    let streams: Vec<_> = manifest
        .stream
        .iter()
        .filter(|s| s.rule.iter().any(|r| r.emit.is_some()))
        .map(|s| s.id.as_str())
        .collect();
    if streams.is_empty() {
        return false;
    }
    let deadline = Instant::now() + BUDGET;
    let Ok(discovery) = Discovery::new(std::slice::from_ref(plugin), env, roots) else {
        return false;
    };
    let complete_roots = discovery.take_errors().is_empty();
    let use_cache = cache.scope(plugin.digests.as_ref().filter(|_| complete_roots).map(
        |digests| CacheScope {
            plugin: plugin.id.clone(),
            access_digest: digests.access.clone(),
            usage_digest: digests.usage.clone(),
            dedup_digest: digests.dedup.clone(),
            roots: discovery.plugin_roots(&plugin.id),
            since,
        },
    ));
    let now = Timestamp::now();
    // 文件系统 mtime 可能只有秒/双秒精度，宽限只用于候选；真实请求完成时间仍严格大于 since。
    let modified_since = since
        .checked_sub(SignedDuration::from_secs(2))
        .unwrap_or(since);
    let mut candidates = Vec::new();
    let discovery_deadline = Instant::now() + Duration::from_millis(150);
    for file in discovery.usage_probe_files(&streams, discovery_deadline.min(deadline)) {
        if Instant::now() >= deadline {
            break;
        }
        let Some(stream) = manifest
            .stream
            .iter()
            .find(|s| s.id == file.stream_id && streams.contains(&s.id.as_str()))
        else {
            continue;
        };
        if let Some(when) = changed_at(&file, stream)
            && when >= modified_since
        {
            candidates.push((when, file, stream));
        }
    }
    candidates
        .sort_by(|a, b| (b.0, &b.1.path, &b.1.stream_id).cmp(&(a.0, &a.1.path, &a.1.stream_id)));
    candidates.dedup_by(|a, b| a.1.path == b.1.path && a.1.stream_id == b.1.stream_id);
    let mut reads = 0;
    for (_, file, stream) in candidates {
        if reads == MAX_FILES || Instant::now() >= deadline {
            break;
        }
        // decompressor 允许忽略残缺的末帧，不能确定压缩内容已完整检查，因此不负缓存。
        let before = if use_cache && stream.compression.is_none() {
            signature(&file, stream, file_key)
        } else {
            None
        };
        if before
            .as_ref()
            .is_some_and(|sig| cache.contains(sig, Instant::now()))
        {
            continue;
        }
        if Instant::now() >= deadline {
            break;
        }
        reads += 1;
        match probe_file(&file, stream, since, now, deadline) {
            ProbeResult::Found => return true,
            ProbeResult::NoMatch => {
                if let Some(before) = before
                    && Instant::now() < deadline
                    && signature(&file, stream, file_key).as_ref() == Some(&before)
                    && Instant::now() < deadline
                {
                    cache.remember(before, Instant::now());
                }
            }
            ProbeResult::Incomplete => {}
        }
    }
    false
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// 先依据文件近期写入缩小探测范围，绝不把 mtime 当作请求的完成时刻。
fn changed_at(file: &DiscoveredFile, stream: &Stream) -> Option<Timestamp> {
    if file.size > MAX_BYTES as u64 || file.size == 0 {
        return None;
    }
    let mut latest = file.mtime;
    if matches!(stream.format, StreamFormat::Sqlite) {
        let mut size = file.size;
        for suffix in ["-wal", "-shm"] {
            let path = sidecar(&file.path, suffix);
            match std::fs::symlink_metadata(path) {
                Ok(m) if m.is_file() && !m.file_type().is_symlink() => {
                    size = size.checked_add(m.len())?;
                    if size > MAX_BYTES as u64 {
                        return None;
                    }
                    latest = latest.max(Timestamp::try_from(m.modified().ok()?).ok()?);
                }
                Ok(_) => return None,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
    }
    Some(latest)
}

/// 区分文件替换与原地更新；符号链接、元数据失败或读取中变化均不给出签名。
fn stamp(path: &Path, file_key: FileKeyFn) -> Option<Stamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return None;
    }
    let identity = file_key(path).ok()?;
    let length = meta.len();
    let modified = meta.modified().ok()?;
    let after = std::fs::symlink_metadata(path).ok()?;
    if !after.is_file()
        || after.file_type().is_symlink()
        || after.len() != length
        || after.modified().ok()? != modified
    {
        return None;
    }
    Some(Stamp {
        identity,
        length,
        modified,
    })
}

/// 外层 Option 表示能否可靠取样；内层 None 表示确实不存在该附件。
fn sidecar_stamp(path: &Path, file_key: FileKeyFn) -> Option<Option<Stamp>> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Some(Some(stamp(path, file_key)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

fn signature(file: &DiscoveredFile, stream: &Stream, file_key: FileKeyFn) -> Option<Signature> {
    let main = stamp(&file.path, file_key)?;
    let (wal, shm) = if matches!(stream.format, StreamFormat::Sqlite) {
        match std::fs::symlink_metadata(sidecar(&file.path, "-journal")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            // 活跃 rollback journal 或访问失败，无法保证完整快照，不负缓存。
            _ => return None,
        }
        (
            sidecar_stamp(&sidecar(&file.path, "-wal"), file_key)?,
            sidecar_stamp(&sidecar(&file.path, "-shm"), file_key)?,
        )
    } else {
        (None, None)
    };
    let sizes = [&wal, &shm]
        .into_iter()
        .flatten()
        .try_fold(main.length, |n, s| n.checked_add(s.length))?;
    if sizes > MAX_BYTES as u64 {
        return None;
    }
    Some(Signature {
        canonical: std::fs::canonicalize(&file.path).ok()?,
        declared: file.path.clone(),
        relative: file.relative.clone(),
        stream: file.stream_id.clone(),
        main,
        wal,
        shm,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeResult {
    Found,
    NoMatch,
    Incomplete,
}

fn probe_file(
    file: &DiscoveredFile,
    stream: &Stream,
    since: Timestamp,
    now: Timestamp,
    deadline: Instant,
) -> ProbeResult {
    let Ok(runner) = StreamRunner::new(&file.plugin_id, stream) else {
        return ProbeResult::Incomplete;
    };
    let info = FileInfo {
        path: &file.path,
        relative: &file.relative,
    };
    let mut ctx = FileContext::default();
    let sqlite = matches!(stream.format, StreamFormat::Sqlite);
    let bytes = if sqlite {
        Vec::new()
    } else {
        let Ok(bytes) =
            read_decompressed_limited(&file.path, stream.compression.is_some(), MAX_BYTES)
        else {
            return ProbeResult::Incomplete;
        };
        bytes
    };
    let doc = if matches!(stream.format, StreamFormat::Json) {
        let Ok(doc) = serde_json::from_slice(&bytes) else {
            return ProbeResult::Incomplete;
        };
        if runner.document_context(&doc, &mut ctx, info).is_err() {
            return ProbeResult::Incomplete;
        }
        Some(doc)
    } else {
        None
    };
    let mut count = 0;
    let mut found = false;
    let mut rule_failed = false;
    let mut future = false;
    let mut visit = |item: Item<'_>| -> Result<(), IngestError> {
        if Instant::now() >= deadline || count >= MAX_RECORDS {
            return Err(IngestError::Cancelled);
        }
        count += 1;
        let mut out = Output::default();
        runner.process(&item, info, &mut ctx, &mut out);
        if out.bad_records != 0 || out.last_error.is_some() {
            rule_failed = true;
        }
        if Instant::now() < deadline && out.bad_records == 0 {
            for (record, _) in out.records {
                let t = &record.tokens;
                let eligible = record.ts > since
                    && !record.model.trim().is_empty()
                    && (t.input > 0
                        || t.output > 0
                        || t.cache_read > 0
                        || t.cache_write_5m > 0
                        || t.cache_write_1h > 0);
                if eligible && record.ts <= now {
                    found = true;
                    return Err(IngestError::Cancelled);
                }
                if eligible {
                    future = true;
                }
            }
        }
        Ok(())
    };
    let mut complete = true;
    if sqlite {
        complete = if let (Some(query), Some(cursor)) = (&stream.query, &stream.cursor) {
            read_sqlite_until(
                &file.path,
                query,
                cursor,
                stream.json_columns.as_deref().unwrap_or(&[]),
                None,
                Some(deadline),
                &mut visit,
            )
            .is_ok_and(|r| {
                matches!(r.status, ReadStatus::Done) && r.bad_lines == 0 && r.last_error.is_none()
            })
        } else {
            false
        };
    } else if let Some(doc) = doc.as_ref() {
        let Ok(records) = select_records(doc, stream.records.as_deref().unwrap_or("")) else {
            return ProbeResult::Incomplete;
        };
        for value in records {
            if visit(Item {
                value,
                raw: None,
                end_offset: 0,
                cursor: None,
            })
            .is_err()
            {
                complete = false;
                break;
            }
        }
    } else {
        for (index, line) in bytes.split_inclusive(|b| *b == b'\n').enumerate() {
            if Instant::now() >= deadline || index >= MAX_RECORDS {
                complete = false;
                break;
            }
            let Some(line) = line.strip_suffix(b"\n") else {
                complete = false;
                break;
            };
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_slice(line) else {
                complete = false;
                continue;
            };
            if visit(Item {
                value: &value,
                raw: Some(line),
                end_offset: 0,
                cursor: None,
            })
            .is_err()
            {
                complete = false;
                break;
            }
        }
    }
    if found {
        ProbeResult::Found
    } else if complete && !rule_failed && !future && Instant::now() < deadline {
        ProbeResult::NoMatch
    } else {
        ProbeResult::Incomplete
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_signature(id: usize) -> Signature {
        Signature {
            canonical: PathBuf::from(format!("file-{id}")),
            declared: PathBuf::from(format!("file-{id}")),
            relative: PathBuf::from(format!("file-{id}")),
            stream: "calls".into(),
            main: Stamp {
                identity: id.to_string(),
                length: 10,
                modified: SystemTime::UNIX_EPOCH,
            },
            wal: None,
            shm: None,
        }
    }

    fn fixture_scope() -> CacheScope {
        CacheScope {
            plugin: "example".into(),
            access_digest: "access".into(),
            usage_digest: "usage".into(),
            dedup_digest: "dedup".into(),
            roots: vec![ResolvedRoot {
                id: None,
                path: PathBuf::from("root"),
                exists: true,
                watch_anchor: None,
                file: false,
            }],
            since: Timestamp::UNIX_EPOCH,
        }
    }

    #[test]
    fn cache_scope_changes_clear_previous_results() {
        let mut cache = UsageProbeCache::default();
        let now = Instant::now();
        let original = fixture_signature(0);
        assert!(cache.scope(Some(fixture_scope())));
        cache.remember(original.clone(), now);
        assert!(cache.scope(Some(fixture_scope())));
        assert!(cache.contains(&original, now));
        let mut scope = fixture_scope();
        scope.roots[0].path = PathBuf::from("other-root");
        assert!(cache.scope(Some(scope)));
        assert!(!cache.contains(&original, now));
        cache.remember(original.clone(), now);
        let mut scope = fixture_scope();
        scope.access_digest = "changed".into();
        assert!(cache.scope(Some(scope)));
        assert!(!cache.contains(&original, now));
        cache.remember(original.clone(), now);
        let mut scope = fixture_scope();
        scope.since = Timestamp::now();
        assert!(cache.scope(Some(scope)));
        assert!(!cache.contains(&original, now));
        cache.remember(original.clone(), now);
        assert!(!cache.scope(None));
        assert!(!cache.contains(&original, now));
    }

    #[test]
    fn incomplete_or_future_records_are_not_definite_negative() {
        let manifest = plugin::parse_manifest(
            r#"
[plugin]
api_version=1
id="example"
name="Example"
version="1.0.0"
kind="agent"
[[root]]
path="{home}/logs"
[[stream]]
id="calls"
globs=["*.jsonl"]
format="jsonl"
[[stream.rule]]
when=[{path="/kind",eq="usage"}]
emit.timestamp={path="/time",time="rfc3339"}
emit.dedup=[{path="/id"}]
emit.model={path="/model"}
emit.input={path="/input"}
emit.output={path="/output"}
"#,
        )
        .unwrap();
        // 虚构内容只在合成测试的专有临时文件中写入。
        let path = std::env::temp_dir().join(format!(
            "pikatok-probe-{}-{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        struct RemoveFile(PathBuf);
        impl Drop for RemoveFile {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _cleanup = RemoveFile(path.clone());
        let file = DiscoveredFile {
            plugin_id: "example".into(),
            stream_id: "calls".into(),
            path,
            relative: "calls.jsonl".into(),
            root_order: 0,
            stream_order: 0,
            size: 0,
            mtime: Timestamp::UNIX_EPOCH,
        };
        let since = "2024-01-02T00:00:00Z".parse().unwrap();
        let now = "2024-01-03T00:00:00Z".parse().unwrap();
        let check = |content: &str, expected| {
            std::fs::write(&file.path, content).unwrap();
            assert_eq!(
                probe_file(
                    &file,
                    &manifest.stream[0],
                    since,
                    now,
                    Instant::now() + Duration::from_secs(5)
                ),
                expected
            );
        };
        check("{\"kind\":\"note\"}\n", ProbeResult::NoMatch);
        check("{\"kind\":\"note\"}", ProbeResult::Incomplete);
        check("not-json\n", ProbeResult::Incomplete);
        check(
            "{\"kind\":\"usage\",\"time\":\"2024-01-01T00:00:00Z\",\"id\":\"old\",\"model\":\"fake\",\"input\":1,\"output\":1}\n",
            ProbeResult::NoMatch,
        );
        check(
            "{\"kind\":\"usage\",\"time\":\"2024-01-04T00:00:00Z\",\"id\":\"future\",\"model\":\"fake\",\"input\":1,\"output\":1}\n",
            ProbeResult::Incomplete,
        );
        check(
            "{\"kind\":\"usage\",\"time\":\"2024-01-02T01:00:00Z\",\"id\":\"new\",\"model\":\"fake\",\"input\":1,\"output\":1}\n",
            ProbeResult::Found,
        );
        check(
            &"{\"kind\":\"note\"}\n".repeat(MAX_RECORDS + 1),
            ProbeResult::Incomplete,
        );
    }

    #[test]
    fn negative_entries_are_bounded_and_invalidated_by_change_and_time() {
        let mut cache = UsageProbeCache::default();
        let now = Instant::now();
        let original = fixture_signature(0);
        cache.remember(original.clone(), now);
        assert!(cache.contains(&original, now));
        let mut changed = original.clone();
        changed.main.length += 1;
        assert!(!cache.contains(&changed, now));
        changed = original.clone();
        changed.main.identity = "new-file".into();
        assert!(!cache.contains(&changed, now));
        changed = original.clone();
        changed.main.modified += Duration::from_secs(1);
        assert!(!cache.contains(&changed, now));
        changed = original.clone();
        changed.wal = Some(changed.main.clone());
        assert!(!cache.contains(&changed, now));
        for id in 1..=CACHE_LIMIT {
            cache.remember(fixture_signature(id), now);
        }
        assert_eq!(cache.entries.len(), CACHE_LIMIT);
        assert!(!cache.contains(&original, now));
        assert!(cache.contains(&fixture_signature(CACHE_LIMIT), now));
        assert!(!cache.contains(&fixture_signature(CACHE_LIMIT), now + CACHE_TTL));
        assert!(cache.entries.is_empty());
    }
}
