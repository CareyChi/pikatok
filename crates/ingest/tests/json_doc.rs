use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ingest::{IngestError, load_json_document, select_records};
use serde_json::{Value, json};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-json-doc-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn load(&self, bytes: &[u8], compressed: bool) -> Result<Value, IngestError> {
        let path = self.0.join("input.json");
        fs::write(&path, bytes).unwrap();
        load_json_document(&path, compressed)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn loads_document_and_selects_top_level_array() {
    let doc = TestDir::new()
        .load(br#"{"messages":[{"id":1},{"id":2}]}"#, false)
        .unwrap();
    assert_eq!(
        select_records(&doc, "/messages").unwrap(),
        vec![&json!({"id": 1}), &json!({"id": 2})]
    );
}

#[test]
fn empty_pointer_selects_whole_document_as_one_record() {
    let doc = json!([1, 2]);
    assert_eq!(select_records(&doc, "").unwrap(), vec![&doc]);
}

#[test]
fn selects_array_through_nested_pointer() {
    let doc = json!({"groups": [{"records": [3]}]});
    assert_eq!(
        select_records(&doc, "/groups/0/records").unwrap(),
        vec![&json!(3)]
    );
}

#[test]
fn missing_pointer_returns_error() {
    let doc = json!({"messages": []});
    assert!(matches!(
        select_records(&doc, "/missing"),
        Err(IngestError::RecordPointer { .. })
    ));
    assert!(select_records(&doc, "/messages").unwrap().is_empty());
}

#[test]
fn non_array_target_returns_error() {
    let doc = json!({"messages": {"id": 1}});
    assert!(matches!(
        select_records(&doc, "/messages"),
        Err(IngestError::RecordPointer { .. })
    ));
}

#[test]
fn invalid_json_returns_json_error() {
    let dir = TestDir::new();
    for bytes in [b"{".as_slice(), b"{} []"] {
        assert!(matches!(dir.load(bytes, false), Err(IngestError::Json(_))));
    }
}

#[test]
fn missing_file_returns_io_error() {
    let dir = TestDir::new();
    assert!(matches!(
        load_json_document(&dir.0.join("missing.json"), false),
        Err(IngestError::Io(error)) if error.kind() == io::ErrorKind::NotFound
    ));
}

#[test]
fn loads_zstd_document() {
    let bytes = zstd::stream::encode_all(br#"{"messages":[1]}"#.as_slice(), 0).unwrap();
    let doc = TestDir::new().load(&bytes, true).unwrap();
    assert_eq!(doc, json!({"messages": [1]}));
}

#[test]
fn resolves_escaped_pointer_tokens() {
    let doc = json!({"a~b": {"c/d": [4]}, "~1": [5]});
    assert_eq!(select_records(&doc, "/a~0b/c~1d").unwrap(), vec![&json!(4)]);
    assert_eq!(select_records(&doc, "/~01").unwrap(), vec![&json!(5)]);
}

#[test]
fn invalid_escape_returns_error_even_if_literal_key_exists() {
    let doc = json!({"a~2": [], "b~": []});
    for pointer in ["/a~2", "/b~"] {
        assert!(matches!(
            select_records(&doc, pointer),
            Err(IngestError::RecordPointer { .. })
        ));
    }
}

#[test]
fn rejects_compressed_json_document_over_64_mib() {
    use std::io::Write as _;

    let dir = TestDir::new();
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 1).unwrap();
    encoder.write_all(b"{\"pad\":\"").unwrap();
    let chunk = vec![b'a'; 1024 * 1024];
    for _ in 0..64 {
        encoder.write_all(&chunk).unwrap();
    }
    encoder.write_all(b"\"}").unwrap();
    let compressed = encoder.finish().unwrap();

    assert!(matches!(
        dir.load(&compressed, true),
        Err(IngestError::TooLarge { limit }) if limit == ingest::MAX_JSON_DOC_BYTES as u64
    ));
}
