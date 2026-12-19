use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::{
    FileStamp, IngestError, Item, MAX_COMPRESSED_JSONL_BYTES, ReadResult, ReadStatus,
    read_decompressed_limited,
};

const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

pub(crate) enum JsonlEvent<'a> {
    Reset,
    Item(Item<'a>),
}

pub fn read_jsonl(
    path: &Path,
    compressed: bool,
    prev: Option<&FileStamp>,
    file_key: &str,
    accept: &dyn Fn(&[u8]) -> bool,
    visit: &mut dyn FnMut(Item<'_>) -> Result<(), IngestError>,
) -> Result<ReadResult, IngestError> {
    read_jsonl_inner(
        path,
        compressed,
        prev,
        file_key,
        None,
        None,
        accept,
        &mut |event| match event {
            JsonlEvent::Reset => Ok(()),
            JsonlEvent::Item(item) => visit(item),
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_jsonl_inner(
    path: &Path,
    compressed: bool,
    prev: Option<&FileStamp>,
    file_key: &str,
    cancel: Option<&AtomicBool>,
    snapshot: Option<(u64, jiff::Timestamp)>,
    accept: &dyn Fn(&[u8]) -> bool,
    visit: &mut dyn FnMut(JsonlEvent<'_>) -> Result<(), IngestError>,
) -> Result<ReadResult, IngestError> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let size = metadata.len();
    let mtime = jiff::Timestamp::try_from(metadata.modified()?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // 当活跃日志在本轮发现后继续追加，只读发现时的字节边界；后续通知以最新偏移续读。
    let (size, mtime) = snapshot
        .filter(|(n, _)| !compressed && *n < size)
        .unwrap_or((size, mtime));
    let resume =
        prev.filter(|prev| !compressed && prev.file_key == file_key && size >= prev.offset);
    let reset = resume.is_none();
    if reset {
        visit(JsonlEvent::Reset)?;
    }
    let mut result = ReadResult {
        status: ReadStatus::Done,
        reset,
        size,
        mtime,
        offset: resume.map_or(0, |prev| prev.offset),
        cursor: None,
        bad_lines: 0,
        last_error: None,
    };

    let decompressed;
    let mut buffered;
    let mut bytes;
    let reader: &mut dyn BufRead = if compressed {
        decompressed = read_decompressed_limited(path, true, MAX_COMPRESSED_JSONL_BYTES)?;
        bytes = decompressed.as_slice();
        &mut bytes
    } else {
        if let Some(prev) = resume {
            file.seek(SeekFrom::Start(prev.offset))?;
        }
        buffered = BufReader::with_capacity(64 * 1024, file.take(size - result.offset));
        &mut buffered
    };

    let mut line = Vec::new();
    let mut offset = result.offset;
    while let Some(line_bytes) = read_complete_line(reader, &mut line)? {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(IngestError::Cancelled);
        }
        let start = offset;
        offset += line_bytes + 1;
        if !compressed {
            result.offset = offset;
        }

        let raw = line.strip_suffix(b"\r").unwrap_or(&line);
        let error = if line_bytes > line.len() as u64 || raw.len() > MAX_LINE_BYTES {
            "行超过 16 MiB"
        } else if raw.is_empty() || !accept(raw) {
            continue;
        } else if let Ok(value) = serde_json::from_slice(raw) {
            visit(JsonlEvent::Item(Item {
                value: &value,
                raw: Some(raw),
                end_offset: result.offset,
                cursor: None,
            }))?;
            continue;
        } else {
            "非法 JSON"
        };
        result.bad_lines += 1;
        result.last_error = Some(format!("{error}（字节偏移 {start}）"));
    }
    Ok(result)
}

fn read_complete_line(reader: &mut dyn BufRead, line: &mut Vec<u8>) -> io::Result<Option<u64>> {
    line.clear();
    let mut length = 0;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            return Ok(None);
        }
        let newline = memchr::memchr(b'\n', chunk);
        let content_len = newline.unwrap_or(chunk.len());
        // 留一个字节给 CRLF 的 CR。超出后只移动读取位置。
        let keep = content_len.min(MAX_LINE_BYTES + 1 - line.len());
        line.extend_from_slice(&chunk[..keep]);
        length += content_len as u64;
        reader.consume(content_len + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(length));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discards_oversized_lines_without_growing_the_buffer() {
        let mut line = Vec::with_capacity(MAX_LINE_BYTES + 1);
        let capacity = line.capacity();
        let length = 3 * MAX_LINE_BYTES;
        let mut reader = BufReader::with_capacity(
            64 * 1024,
            io::Read::chain(
                io::Read::take(io::repeat(b'x'), length as u64),
                b"\n".as_slice(),
            ),
        );
        assert_eq!(
            read_complete_line(&mut reader, &mut line).unwrap(),
            Some(length as u64)
        );
        assert_eq!(line.len(), MAX_LINE_BYTES + 1);
        assert_eq!(line.capacity(), capacity);
    }
}
