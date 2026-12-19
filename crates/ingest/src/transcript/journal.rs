//! 可声明的消息修订日志。索引只保留标识和字节偏移；一次只在内存中合并一条消息。
use super::reader::{MAX_LINE, Visitor};
use super::{Error, Origin, Pointer, Position, Source, check};
use plugin::Journal;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom},
    sync::{Arc, atomic::AtomicBool},
};
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    base: u64,
    slot: Option<usize>,
    patches: Vec<(u64, Option<usize>)>,
}
impl Entry {
    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.patches.capacity() * std::mem::size_of::<(u64, Option<usize>)>()
    }
}
fn record(r: &mut BufReader<File>, at: u64) -> Result<Value, Error> {
    r.seek(SeekFrom::Start(at))?;
    let mut bytes = Vec::new();
    let count = r
        .by_ref()
        .take(MAX_LINE + 2)
        .read_until(b'\n', &mut bytes)?;
    if count as u64 > MAX_LINE + 1 {
        return Err(Error::TooLarge);
    }
    Ok(serde_json::from_slice(&bytes)?)
}
fn overlay(target: &mut Value, patch: &Value, fields: &[String]) {
    let Some(to) = target.as_object_mut() else {
        return;
    };
    for field in fields {
        if let Some(value) = patch.get(field) {
            to.insert(field.clone(), value.clone());
        }
    }
}
fn merge(
    r: &mut BufReader<File>,
    j: &Journal,
    entry: &Entry,
    c: &AtomicBool,
    snapshot_cache: &mut Option<(u64, Value)>,
) -> Result<Value, Error> {
    let mut row = if let Some(slot) = entry.slot {
        if snapshot_cache
            .as_ref()
            .is_none_or(|(at, _)| *at != entry.base)
        {
            *snapshot_cache = Some((entry.base, record(r, entry.base)?));
        }
        let raw = &snapshot_cache.as_ref().ok_or(Error::Stale)?.1;
        let group = j
            .snapshot
            .as_deref()
            .and_then(|key| raw.get(key))
            .unwrap_or(raw);
        group
            .get(j.records.as_deref().ok_or(Error::Stale)?)
            .and_then(|v| v.get(slot))
            .ok_or(Error::Stale)?
            .clone()
    } else {
        record(r, entry.base)?
    };
    for (at, index) in &entry.patches {
        check(c)?;
        let line = record(r, *at)?;
        let Some(group) = line.get(&j.patch) else {
            return Err(Error::Stale);
        };
        let p = if let Some(i) = index {
            group
                .get(&j.updates)
                .and_then(|a| a.get(*i))
                .ok_or(Error::Stale)?
        } else {
            group
        };
        if p.get(&j.key) != row.get(&j.key) {
            return Err(Error::Stale);
        }
        overlay(&mut row, p, &j.fields);
        for list in &j.lists {
            if let Some(changes) = p.get(&list.field).and_then(Value::as_array)
                && let Some(items) = row.get_mut(&list.field).and_then(Value::as_array_mut)
            {
                for change in changes {
                    if let Some(key) = change.get(&list.key)
                        && let Some(item) = items.iter_mut().find(|v| v.get(&list.key) == Some(key))
                    {
                        overlay(item, change, &list.fields);
                    }
                }
            }
        }
    }
    Ok(row)
}
type EntryList = Vec<Option<(Option<String>, Entry)>>;

fn index_entries(
    file: &mut BufReader<File>,
    j: &Journal,
    cancel: &AtomicBool,
) -> Result<(EntryList, u64), Error> {
    let mut ids = HashMap::<String, usize>::new();
    let mut entries: EntryList = Vec::new();
    let mut line = Vec::new();
    let mut offset = 0u64;
    loop {
        check(cancel)?;
        line.clear();
        let n = file
            .by_ref()
            .take(MAX_LINE + 2)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            break;
        }
        if n as u64 > MAX_LINE + 1 {
            return Err(Error::TooLarge);
        }
        if line.last() != Some(&b'\n') {
            break;
        }
        let at = offset;
        offset += n as u64;
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let v: Value = serde_json::from_slice(&line)?;
        if let Some(key) = v.get(&j.rewind).and_then(Value::as_str) {
            let start = ids.get(key).copied().unwrap_or(0);
            for (id, _) in entries.drain(start..).flatten() {
                if let Some(id) = id {
                    ids.remove(&id);
                }
            }
        } else if let Some(p) = v.get(&j.patch) {
            let mut attach = |p: &Value, index: Option<usize>| {
                if let Some(i) = p
                    .get(&j.key)
                    .and_then(Value::as_str)
                    .and_then(|id| ids.get(id))
                    && let Some(Some((_, entry))) = entries.get_mut(*i)
                {
                    entry.patches.push((at, index));
                }
            };
            attach(p, None);
            if let Some(updates) = p.get(&j.updates).and_then(Value::as_array) {
                for (i, u) in updates.iter().enumerate() {
                    attach(u, Some(i));
                }
            }
            if let Some(remove) = p.get(&j.remove).and_then(Value::as_array) {
                for id in remove.iter().filter_map(Value::as_str) {
                    if let Some(i) = ids.remove(id) {
                        entries[i] = None;
                    }
                }
            }
            if let Some(order) = j
                .order
                .as_deref()
                .and_then(|k| p.get(k))
                .and_then(Value::as_array)
            {
                // 未列出的较早记录维持相对次序；被点名的记录按新顺序放在其后。
                let suffix: Vec<_> = order
                    .iter()
                    .filter_map(Value::as_str)
                    .filter_map(|id| ids.get(id))
                    .filter_map(|&i| entries[i].take())
                    .collect();
                entries.retain(Option::is_some);
                entries.extend(suffix.into_iter().map(Some));
                ids.clear();
                for (i, e) in entries.iter().enumerate() {
                    if let Some((Some(id), _)) = e {
                        ids.insert(id.clone(), i);
                    }
                }
            }
        } else {
            let snapshot = j.snapshot.as_deref().and_then(|k| v.get(k));
            let group = j
                .records
                .as_deref()
                .and_then(|k| snapshot.unwrap_or(&v).get(k))
                .and_then(Value::as_array);
            if snapshot.is_some() && group.is_some() {
                entries.clear();
                ids.clear();
            }
            let mut insert = |value: &Value, slot: Option<usize>| {
                let id = value.get(&j.key).and_then(Value::as_str).map(str::to_owned);
                let e = Entry {
                    base: at,
                    slot,
                    patches: Vec::new(),
                };
                if let Some(&i) = id.as_ref().and_then(|id| ids.get(id)) {
                    entries[i] = Some((id, e));
                } else {
                    if let Some(id) = &id {
                        ids.insert(id.clone(), entries.len());
                    }
                    entries.push(Some((id, e)));
                }
            };
            if let Some(group) = group {
                for (i, m) in group.iter().enumerate() {
                    if m.get(&j.key).and_then(Value::as_str).is_some() {
                        insert(m, Some(i));
                    }
                }
            } else if snapshot.is_none() {
                insert(&v, None);
            }
        }
    }
    Ok((entries, offset))
}

pub(super) fn visit(
    source: &Source,
    j: &Journal,
    origin: &Arc<Origin>,
    cancel: &AtomicBool,
    only: Option<&Pointer>,
    visitor: &mut Visitor<'_>,
) -> Result<u64, Error> {
    if source.compressed() {
        return Err(Error::Invalid);
    }
    let mut file = BufReader::with_capacity(64 * 1024, File::open(&source.path)?);
    let mut snapshot_cache = None;
    if let Some(ptr) = only {
        let Position::Journal(saved_entry, _) = &ptr.position else {
            return Err(Error::Stale);
        };
        let entry = if origin.stamp == ptr.origin.stamp {
            saved_entry.clone()
        } else {
            let (entries, _) = index_entries(&mut file, j, cancel)?;
            let Some((_, live)) = entries
                .into_iter()
                .flatten()
                .find(|(_, e)| e == saved_entry.as_ref())
            else {
                return Err(Error::Stale);
            };
            Arc::new(live)
        };
        let value = merge(&mut file, j, &entry, cancel, &mut snapshot_cache)?;
        let digest = super::reader::value_digest(&value);
        visitor(&value, origin, Position::Journal(entry, digest))?;
        return Ok(0);
    }
    let (entries, offset) = index_entries(&mut file, j, cancel)?;
    for (_, entry) in entries.into_iter().flatten() {
        check(cancel)?;
        let value = merge(&mut file, j, &entry, cancel, &mut snapshot_cache)?;
        let digest = super::reader::value_digest(&value);
        visitor(&value, origin, Position::Journal(Arc::new(entry), digest))?;
    }
    Ok(offset)
}
