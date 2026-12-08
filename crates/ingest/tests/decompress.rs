use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ingest::{IngestError, read_decompressed, read_decompressed_limited};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-ingest-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn read(&self, bytes: &[u8], compressed: bool) -> Result<Vec<u8>, IngestError> {
        let path = self.0.join("input");
        fs::write(&path, bytes).unwrap();
        read_decompressed(&path, compressed)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn frame(data: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 0).unwrap();
    encoder.include_checksum(true).unwrap();
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn reads_uncompressed_bytes() {
    let bytes = b"plain\x00\xff";
    assert_eq!(TestDir::new().read(bytes, false).unwrap(), bytes);
}

#[test]
fn decompresses_a_single_frame() {
    let bytes = vec![b'a'; 256 * 1024];
    assert_eq!(TestDir::new().read(&frame(&bytes), true).unwrap(), bytes);
}

#[test]
fn concatenates_complete_frames() {
    let bytes = [frame(b"first"), frame(b"second")].concat();
    assert_eq!(TestDir::new().read(&bytes, true).unwrap(), b"firstsecond");
}

#[test]
fn discards_a_truncated_final_frame() {
    let last = frame(&vec![b'b'; 256 * 1024]);
    let dir = TestDir::new();
    for prefix_len in 1..last.len() {
        let bytes = [frame(b"complete").as_slice(), &last[..prefix_len]].concat();
        assert_eq!(dir.read(&bytes, true).unwrap(), b"complete");
    }
}

#[test]
fn reads_empty_compressed_input() {
    assert!(TestDir::new().read(b"", true).unwrap().is_empty());
}

#[test]
fn rejects_non_zstd_data() {
    let dir = TestDir::new();
    for bytes in [b"not a zstd frame".as_slice(), b"no"] {
        assert!(matches!(dir.read(bytes, true), Err(IngestError::Zstd(_))));
    }
}

#[test]
fn rejects_a_corrupt_middle_frame() {
    let mut corrupt = frame(b"middle");
    *corrupt.last_mut().unwrap() ^= 1;
    let bytes = [frame(b"first"), corrupt, frame(b"last")].concat();
    assert!(matches!(
        TestDir::new().read(&bytes, true),
        Err(IngestError::Zstd(_))
    ));
}

#[test]
fn rejects_uncompressed_and_compressed_inputs_exceeding_limit() {
    let dir = TestDir::new();
    let limit = 1024;
    let exact = vec![b'x'; limit];
    let over = vec![b'x'; limit + 1];

    let plain_ok = dir.0.join("plain_ok");
    fs::write(&plain_ok, &exact).unwrap();
    assert_eq!(
        read_decompressed_limited(&plain_ok, false, limit).unwrap(),
        exact
    );

    let plain_over = dir.0.join("plain_over");
    fs::write(&plain_over, &over).unwrap();
    assert!(matches!(
        read_decompressed_limited(&plain_over, false, limit),
        Err(IngestError::TooLarge { limit: 1024 })
    ));

    let zst_ok = dir.0.join("zst_ok.zst");
    fs::write(&zst_ok, frame(&exact)).unwrap();
    assert_eq!(
        read_decompressed_limited(&zst_ok, true, limit).unwrap(),
        exact
    );

    let zst_over = dir.0.join("zst_over.zst");
    fs::write(&zst_over, frame(&over)).unwrap();
    assert!(matches!(
        read_decompressed_limited(&zst_over, true, limit),
        Err(IngestError::TooLarge { limit: 1024 })
    ));
}
