use super::*;
use crate::sqlite_reader::{
    column_value, is_checkpointed_wal, open_immutable, open_readonly, prepare_query,
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};

pub(super) type Visitor<'a> = dyn FnMut(&Value, &Arc<Origin>, Position) -> Result<(), Error> + 'a;
pub(super) const MAX_LINE: u64 = 16 * 1024 * 1024;

pub(super) fn value_digest(value: &Value) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hash_value(&mut hasher, value);
    hasher.finalize().into()
}

fn hash_value(h: &mut Sha256, v: &Value) {
    match v {
        Value::Null => h.update([0]),
        Value::Bool(b) => h.update([1, u8::from(*b)]),
        Value::Number(n) => {
            h.update([2]);
            let s = n.to_string();
            h.update((s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        Value::String(s) => {
            h.update([3]);
            h.update((s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        Value::Array(arr) => {
            h.update([4]);
            h.update((arr.len() as u64).to_le_bytes());
            for item in arr {
                hash_value(h, item);
            }
        }
        Value::Object(map) => {
            h.update([5]);
            h.update((map.len() as u64).to_le_bytes());
            for (k, val) in map {
                h.update((k.len() as u64).to_le_bytes());
                h.update(k.as_bytes());
                hash_value(h, val);
            }
        }
    }
}

pub(super) fn sibling_paths(source: &Source) -> Result<Vec<PathBuf>, Error> {
    let pattern = source.siblings().ok_or(Error::Scope)?;
    let (dir, pat) = pattern.split_once('/').ok_or(Error::Scope)?;
    if dir.is_empty()
        || dir == "."
        || dir == ".."
        || dir.contains(['/', '\\', ':', '*', '?', '['])
        || pat.is_empty()
        || pat.contains(['/', '\\', ':'])
    {
        return Err(Error::Scope);
    }
    let parent = source.path.parent().ok_or(Error::Scope)?;
    let dir = plugin::safe_join(parent, Path::new(dir)).map_err(|e| match e {
        plugin::RootError::Io { source, .. } => Error::from(source),
        _ => Error::Scope,
    })?;
    if !dir.starts_with(&source.root) {
        return Err(Error::Scope);
    }
    let matcher = glob(pat)?;
    let mut paths = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && matcher.is_match(entry.file_name()) {
            let p = entry.path();
            source.check(&p)?;
            paths.push(p);
        }
    }
    paths.sort();
    Ok(paths)
}

fn doc(path: &Path, compressed: bool) -> Result<Value, Error> {
    let bytes = crate::read_decompressed_limited(path, compressed, crate::MAX_JSON_DOC_BYTES)
        .map_err(|_| Error::Invalid)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub(super) fn visit(
    source: &Source,
    cancel: &AtomicBool,
    start: u64,
    only: Option<&Pointer>,
    visitor: &mut Visitor<'_>,
) -> Result<u64, Error> {
    let origin = source.origin(&source.path)?;
    if let Some(j) = source.journal() {
        return super::journal::visit(source, j, &origin, cancel, only, visitor);
    }
    if source.siblings().is_some() {
        let mut queue = Vec::new();
        for path in sibling_paths(source)? {
            check(cancel)?;
            if only.is_some_and(|p| p.origin.path != path) {
                continue;
            }
            // 索引中的消息分文件保存；只在最近一次打开时读取，按记录时间排序，不依赖 UUID 文件名。
            let o = source.origin(&path)?;
            let v = doc(&path, false)?;
            let time = source
                .rules()
                .find_map(|(_, r)| r.time.as_ref())
                .and_then(|expr| {
                    let scope = plugin::Scope {
                        record: &v,
                        ..Default::default()
                    };
                    mapping::value(expr, &scope)
                })
                .unwrap_or_default();
            queue.push((time, o));
        }
        queue.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
        for (_, o) in queue {
            check(cancel)?;
            visitor(&doc(&o.path, false)?, &o, Position::Sibling)?;
        }
        return Ok(0);
    }
    let stream = source.stream();
    match stream.format {
        StreamFormat::Jsonl => {
            let file = File::open(&source.path)?;
            let compressed = source.compressed();
            let target = match only.map(|p| &p.position) {
                Some(Position::Line(offset, _)) => *offset,
                None => start,
                _ => return Err(Error::Stale),
            };
            let mut reader: Box<dyn BufRead> = if compressed {
                let mut r = zstd::stream::read::Decoder::new(file)?;
                let mut skip = target;
                let mut scratch = [0; 64 * 1024];
                while skip > 0 {
                    check(cancel)?;
                    let n = skip.min(scratch.len() as u64) as usize;
                    r.read_exact(&mut scratch[..n])?;
                    skip -= n as u64;
                }
                Box::new(BufReader::with_capacity(64 * 1024, r))
            } else {
                let mut file = file;
                file.seek(SeekFrom::Start(target))?;
                Box::new(BufReader::with_capacity(64 * 1024, file))
            };
            let mut offset = target;
            let mut line = Vec::new();
            loop {
                check(cancel)?;
                line.clear();
                let bytes = reader
                    .by_ref()
                    .take(MAX_LINE + 2)
                    .read_until(b'\n', &mut line)?;
                if bytes == 0 {
                    break;
                }
                if bytes as u64 > MAX_LINE + 1 {
                    return Err(Error::TooLarge);
                }
                if compressed && offset + bytes as u64 > crate::MAX_COMPRESSED_JSONL_BYTES as u64 {
                    return Err(Error::TooLarge);
                }
                if line.last() != Some(&b'\n') {
                    // 正在附加的一行不可作为永久无效内容跳过。
                    break;
                }
                if line.iter().any(|b| !b.is_ascii_whitespace()) {
                    let v: Value = serde_json::from_slice(&line)?;
                    visitor(
                        &v,
                        &origin,
                        Position::Line(offset, Sha256::digest(&line).into()),
                    )?;
                }
                offset += bytes as u64;
                if only.is_some() {
                    break;
                }
            }
            Ok(offset)
        }
        StreamFormat::Json => {
            let document = doc(&source.path, source.compressed())?;
            let records = crate::select_records(&document, stream.records.as_deref().unwrap_or(""))
                .map_err(|_| Error::Invalid)?;
            let target = match only.map(|p| &p.position) {
                Some(Position::Document(n)) => Some(*n),
                None => None,
                _ => return Err(Error::Stale),
            };
            for (n, v) in records.into_iter().enumerate() {
                check(cancel)?;
                if target.is_none_or(|i| i == n) {
                    visitor(v, &origin, Position::Document(n))?;
                }
                if target == Some(n) {
                    break;
                }
            }
            Ok(0)
        }
        StreamFormat::Sqlite => {
            let rule = source
                .rules()
                .find_map(|(_, r)| r.query.as_ref().map(|q| (r, q)))
                .ok_or(Error::Invalid)?;
            let conn = if is_checkpointed_wal(&source.path)? {
                open_immutable(&source.path)?
            } else {
                open_readonly(&source.path)?
            };
            conn.pragma_update(None, "query_only", true)?;
            conn.pragma_update(None, "trusted_schema", false)?;
            conn.pragma_update(None, "temp_store", "MEMORY")?;
            let target = match only.map(|p| &p.position) {
                Some(Position::Row(n, _)) => Some(*n),
                None => None,
                _ => return Err(Error::Stale),
            };
            let mut stmt = prepare_query(&conn, rule.1)?;
            if stmt.parameter_count() != 1 || stmt.parameter_name(1) != Some(":session") {
                return Err(Error::Scope);
            }
            let names: Vec<_> = stmt
                .column_names()
                .into_iter()
                .map(|n| {
                    (
                        n.to_owned(),
                        rule.0.json_columns.iter().flatten().any(|c| c == n),
                    )
                })
                .collect();
            let mut rows = stmt.query(&[(":session", &source.session)])?;
            let mut ordinal = 0;
            while let Some(row) = rows.next()? {
                check(cancel)?;
                if target.is_none_or(|i| i == ordinal) {
                    let mut obj = serde_json::Map::new();
                    for (i, (name, parse)) in names.iter().enumerate() {
                        let col = row.get_ref(i)?;
                        let val = if let rusqlite::types::ValueRef::Text(bytes) = col
                            && *parse
                        {
                            serde_json::from_slice(bytes)?
                        } else {
                            column_value(col)?
                        };
                        obj.insert(name.clone(), val);
                    }
                    let value = Value::Object(obj);
                    let digest = value_digest(&value);
                    visitor(&value, &origin, Position::Row(ordinal, digest))?;
                }
                if target == Some(ordinal) {
                    break;
                }
                ordinal += 1;
            }
            Ok(0)
        }
    }
}
