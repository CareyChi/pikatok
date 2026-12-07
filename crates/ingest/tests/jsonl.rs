use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ingest::{FileStamp, IngestError, ReadResult, ReadStatus, read_jsonl};
use serde_json::Value;

struct TestFile {
    path: PathBuf,
}

impl TestFile {
    fn new(bytes: &[u8]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pikatok-jsonl-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("input");
        fs::write(&path, bytes).unwrap();
        Self { path }
    }

    fn append(&self, bytes: &[u8]) {
        OpenOptions::new()
            .append(true)
            .open(&self.path)
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn read(
        &self,
        compressed: bool,
        prev: Option<&FileStamp>,
        key: &str,
    ) -> (ReadResult, Vec<(Value, Vec<u8>, u64)>) {
        let mut rows = Vec::new();
        let result = read_jsonl(&self.path, compressed, prev, key, &|_| true, &mut |item| {
            assert!(item.cursor.is_none());
            rows.push((
                item.value.clone(),
                item.raw.unwrap().to_vec(),
                item.end_offset,
            ));
            Ok(())
        })
        .unwrap();
        assert!(matches!(result.status, ReadStatus::Done));
        assert!(result.cursor.is_none());
        (result, rows)
    }
}

impl Drop for TestFile {
    fn drop(&mut self) {
        fs::remove_dir_all(self.path.parent().unwrap()).unwrap();
    }
}

fn stamp(result: &ReadResult) -> FileStamp {
    FileStamp {
        file_key: "same".into(),
        size: result.size,
        mtime: result.mtime,
        offset: result.offset,
    }
}

#[test]
fn resumes_after_append() {
    let file = TestFile::new(b"1\n");
    let (first, rows) = file.read(false, None, "same");
    assert!(first.reset);
    assert_eq!(rows, [(Value::from(1), b"1".to_vec(), 2)]);
    file.append(b"2\n");
    let (next, rows) = file.read(false, Some(&stamp(&first)), "same");
    assert!(!next.reset);
    assert_eq!(next.offset, 4);
    assert_eq!(next.size, 4);
    assert_eq!(rows, [(Value::from(2), b"2".to_vec(), 4)]);
}

#[test]
fn leaves_unterminated_line_for_next_read() {
    let file = TestFile::new(b"1\n22");
    let (first, rows) = file.read(false, None, "same");
    assert_eq!(first.offset, 2);
    assert_eq!(first.size, 4);
    assert_eq!(first.bad_lines, 0);
    assert_eq!(rows.len(), 1);
    file.append(b"\n");
    let (next, rows) = file.read(false, Some(&stamp(&first)), "same");
    assert!(!next.reset);
    assert_eq!(next.offset, 5);
    assert_eq!(rows, [(Value::from(22), b"22".to_vec(), 5)]);
}

#[test]
fn resets_after_truncation_or_replacement() {
    let file = TestFile::new(b"1\n2\n");
    let (first, _) = file.read(false, None, "same");
    fs::write(&file.path, b"3\n").unwrap();
    let (next, rows) = file.read(false, Some(&stamp(&first)), "same");
    assert!(next.reset);
    assert_eq!(rows, [(Value::from(3), b"3".to_vec(), 2)]);
    fs::write(&file.path, b"4\n").unwrap();
    let (next, rows) = file.read(false, Some(&stamp(&next)), "replacement");
    assert!(next.reset);
    assert_eq!(rows, [(Value::from(4), b"4".to_vec(), 2)]);
}

fn frame(data: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 0).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn rereads_complete_zstd_frames_and_lines() {
    let file = TestFile::new(&frame(b"1\n"));
    let (first, rows) = file.read(true, None, "same");
    assert!(first.reset);
    assert_eq!(first.offset, 0);
    assert_eq!(rows, [(Value::from(1), b"1".to_vec(), 0)]);
    file.append(&frame(b"2\n3"));
    let last = frame(b"\n4\n");
    file.append(&last[..last.len() - 1]);
    let (next, rows) = file.read(true, Some(&stamp(&first)), "same");
    assert!(next.reset);
    assert_eq!(next.offset, 0);
    assert_eq!(next.bad_lines, 0);
    assert_eq!(
        rows,
        [
            (Value::from(1), b"1".to_vec(), 0),
            (Value::from(2), b"2".to_vec(), 0)
        ]
    );
    file.append(&last[last.len() - 1..]);
    let (_, rows) = file.read(true, Some(&stamp(&next)), "same");
    assert_eq!(
        rows.into_iter().map(|row| row.0).collect::<Vec<_>>(),
        [1, 2, 3, 4].map(Value::from)
    );
}

#[test]
fn skips_oversized_line_and_reads_the_next_one() {
    let file = TestFile::new(b"");
    let mut writer = File::create(&file.path).unwrap();
    let chunk = [b'x'; 64 * 1024];
    for _ in 0..256 {
        writer.write_all(&chunk).unwrap();
    }
    writer.write_all(b"x\n2\n").unwrap();
    drop(writer);
    let (result, rows) = file.read(false, None, "same");
    assert_eq!(result.bad_lines, 1);
    assert_eq!(
        result.last_error.as_deref(),
        Some("行超过 16 MiB（字节偏移 0）")
    );
    assert_eq!(result.offset, 16 * 1024 * 1024 + 4);
    assert_eq!(rows, [(Value::from(2), b"2".to_vec(), result.offset)]);
}

#[test]
fn filters_before_parsing_and_handles_crlf_and_empty_lines() {
    let file = TestFile::new(b"ignored invalid\n\r\n1\r\ninvalid\n2\n");
    let mut rows = Vec::new();
    let result = read_jsonl(
        &file.path,
        false,
        None,
        "same",
        &|raw| !raw.starts_with(b"ignored"),
        &mut |item| {
            rows.push((item.raw.unwrap().to_vec(), item.end_offset));
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(rows, [(b"1".to_vec(), 21), (b"2".to_vec(), 31)]);
    assert_eq!(result.bad_lines, 1);
    assert_eq!(
        result.last_error.as_deref(),
        Some("非法 JSON（字节偏移 21）")
    );
    assert_eq!(result.offset, 31);
}

#[test]
fn propagates_visit_error_without_visiting_later_rows() {
    let file = TestFile::new(b"1\n2\n3\n");
    let mut visited = Vec::new();
    let result = read_jsonl(&file.path, false, None, "same", &|_| true, &mut |item| {
        visited.push(item.value.clone());
        if item.value == &Value::from(2) {
            return Err(IngestError::Manifest("测试中止".into()));
        }
        Ok(())
    });
    assert!(matches!(result, Err(IngestError::Manifest(message)) if message == "测试中止"));
    assert_eq!(visited, [Value::from(1), Value::from(2)]);
}
