use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ingest::{IngestError, ReadResult, ReadStatus, read_sqlite};
use rusqlite::{Connection, Error};
use serde_json::{Value, json};

const QUERY: &str = "SELECT * FROM events WHERE id >= :cursor ORDER BY id";

struct TestDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TestDb {
    fn new() -> Self {
        Self::with_location(None, "events.db")
    }

    fn with_location(subdir: Option<&str>, file: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pikatok-sqlite-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).unwrap();
        let db_dir = match subdir {
            Some(name) => {
                let sub = dir.join(name);
                fs::create_dir(&sub).unwrap();
                sub
            }
            None => dir.clone(),
        };
        let path = db_dir.join(file);
        Self { dir, path }
    }

    fn open(&self, sql: &str) -> Connection {
        let conn = Connection::open(&self.path).unwrap();
        conn.execute_batch(sql).unwrap();
        conn
    }

    fn read(&self, prev: Option<&Value>) -> (ReadResult, Vec<Value>) {
        let mut cursors = Vec::new();
        let result = read_sqlite(&self.path, QUERY, "id", &[], prev, &mut |item| {
            assert!(item.raw.is_none());
            assert_eq!(item.end_offset, 0);
            assert_eq!(item.cursor, item.value.get("id"));
            cursors.push(item.cursor.unwrap().clone());
            Ok(())
        })
        .unwrap();
        (result, cursors)
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.dir).unwrap();
    }
}

#[test]
fn advances_cursor_and_includes_equal_rows() {
    let db = TestDb::new();
    let conn = db.open("CREATE TABLE events(id); INSERT INTO events VALUES (-1), (1), (2)");
    let (first, rows) = db.read(None);
    assert!(matches!(first.status, ReadStatus::Done));
    assert_eq!(rows, [json!(1), json!(2)]);
    assert_eq!(first.cursor, Some(json!(2)));
    let metadata = fs::metadata(&db.path).unwrap();
    assert_eq!(first.size, metadata.len());
    assert_eq!(
        first.mtime,
        jiff::Timestamp::try_from(metadata.modified().unwrap()).unwrap()
    );
    assert!(!first.reset);
    assert_eq!(first.offset, 0);
    conn.execute_batch("INSERT INTO events VALUES (2), (3)")
        .unwrap();
    let (second, rows) = db.read(first.cursor.as_ref());
    assert!(matches!(second.status, ReadStatus::Done));
    assert_eq!(rows, [json!(2), json!(2), json!(3)]);
    assert_eq!(second.cursor, Some(json!(3)));
    let (empty, rows) = db.read(Some(&json!(4)));
    assert!(rows.is_empty());
    assert_eq!(empty.cursor, Some(json!(4)));
}

#[test]
fn converts_columns_and_counts_bad_json_rows() {
    let db = TestDb::new();
    let _conn = db.open(
        "CREATE TABLE events(id, payload, extra, binary, absent, infinite);
         INSERT INTO events VALUES
         (1.5, '{\"key\":true}', '42', X'00FF', NULL, 1e999),
         (2.5, 'private-invalid', 'also-invalid', NULL, NULL, NULL)",
    );
    let mut values = Vec::new();
    let result = read_sqlite(
        &db.path,
        QUERY,
        "id",
        &["payload".into(), "extra".into()],
        Some(&json!(1.5)),
        &mut |item| {
            values.push(item.value.clone());
            Ok(())
        },
    )
    .unwrap();
    assert!(matches!(result.status, ReadStatus::Done));
    assert_eq!(values.len(), 2);
    assert_eq!(
        values[0],
        json!({"id": 1.5, "payload": {"key": true}, "extra": 42,
               "binary": null, "absent": null, "infinite": null})
    );
    assert_eq!(values[1]["payload"], Value::Null);
    assert_eq!(values[1]["extra"], Value::Null);
    assert_eq!(result.bad_lines, 1);
    assert_eq!(result.last_error.as_deref(), Some("非法 JSON 列"));
}

#[test]
fn reads_committed_wal_with_active_writer() {
    let db = TestDb::new();
    let conn = db.open(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE events(id);
         INSERT INTO events VALUES ('a'), ('b');
         BEGIN IMMEDIATE;
         INSERT INTO events VALUES ('c')",
    );
    let (result, rows) = db.read(Some(&json!("b")));
    assert!(matches!(result.status, ReadStatus::Done));
    assert_eq!(rows, [json!("b")]);
    assert_eq!(result.cursor, Some(json!("b")));
    conn.execute_batch("COMMIT").unwrap();
    assert_eq!(db.read(result.cursor.as_ref()).1, [json!("b"), json!("c")]);
}

fn file_names(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn create_checkpointed_wal_db(db: &TestDb) {
    drop(db.open(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE events(id);
         INSERT INTO events VALUES (1), (2), (3)",
    ));
    // 关闭最后一个连接时 SQLite 通常已清理；仍存在的空文件由这里删除，保证只剩主库。
    for suffix in ["-wal", "-shm"] {
        let mut name = db.path.clone().into_os_string();
        name.push(suffix);
        let _ = fs::remove_file(name);
    }
}

#[test]
fn reads_wal_database_without_sidecar_files_and_creates_nothing() {
    let db = TestDb::new();
    create_checkpointed_wal_db(&db);
    assert_eq!(file_names(&db.dir), ["events.db"]);
    let (result, rows) = db.read(None);
    assert!(matches!(result.status, ReadStatus::Done));
    assert_eq!(rows, [json!(1), json!(2), json!(3)]);
    assert_eq!(result.cursor, Some(json!(3)));
    assert_eq!(file_names(&db.dir), ["events.db"]);
}

#[test]
fn reads_uncheckpointed_wal_with_open_writer() {
    let db = TestDb::new();
    let conn = db.open(
        "PRAGMA journal_mode = WAL;
         PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE events(id);
         INSERT INTO events VALUES (1), (2)",
    );
    conn.execute_batch("INSERT INTO events VALUES (3)").unwrap();
    assert!(fs::metadata(db.dir.join("events.db-wal")).unwrap().len() > 0);
    let (result, rows) = db.read(None);
    assert!(matches!(result.status, ReadStatus::Done));
    assert_eq!(rows, [json!(1), json!(2), json!(3)]);
}

#[test]
fn immutable_open_handles_spaces_and_non_ascii_paths() {
    let db = TestDb::with_location(Some("目录 with space #1"), "库 é%20.db");
    create_checkpointed_wal_db(&db);
    let (result, rows) = db.read(None);
    assert!(matches!(result.status, ReadStatus::Done));
    assert_eq!(rows, [json!(1), json!(2), json!(3)]);
    assert_eq!(file_names(db.path.parent().unwrap()), ["库 é%20.db"]);
}

#[test]
fn rollback_journal_exclusive_lock_preserves_cursor() {
    let db = TestDb::new();
    let _conn = db.open("PRAGMA journal_mode = DELETE; CREATE TABLE events(id); BEGIN EXCLUSIVE");
    let (result, rows) = db.read(Some(&json!(2)));
    assert!(matches!(result.status, ReadStatus::Locked));
    assert!(rows.is_empty());
    assert_eq!(result.cursor, Some(json!(2)));
}

#[test]
fn missing_table_and_syntax_errors_are_inapplicable() {
    let db = TestDb::new();
    let _conn = db.open("CREATE TABLE other(id)");
    for (query, reason) in [
        (QUERY, "no such table: events"),
        ("SELECT FROM events WHERE id >= :cursor", "syntax error"),
    ] {
        let result = read_sqlite(&db.path, query, "id", &[], None, &mut |_| {
            panic!("失败的查询不能交付记录")
        })
        .unwrap();
        assert!(matches!(result.status, ReadStatus::Inapplicable(text) if text.contains(reason)));
    }
}

#[test]
fn rejects_write_and_multiple_statements() {
    let db = TestDb::new();
    let _conn = db.open("CREATE TABLE events(id); INSERT INTO events VALUES (1)");
    for query in [
        "DELETE FROM events WHERE id >= :cursor RETURNING id",
        "SELECT id FROM events WHERE id >= :cursor; SELECT 2",
    ] {
        let error = read_sqlite(&db.path, query, "id", &[], None, &mut |_| {
            panic!("拒绝的语句不能交付记录")
        })
        .unwrap_err();
        assert!(matches!(error, IngestError::Sqlite(Error::InvalidQuery)));
    }
    assert_eq!(db.read(None).1, [json!(1)]);
}

#[test]
fn returns_visitor_error_without_visiting_more_rows() {
    let db = TestDb::new();
    let _conn = db.open("CREATE TABLE events(id); INSERT INTO events VALUES (1), (2)");
    let mut seen = Vec::new();
    let error = read_sqlite(&db.path, QUERY, "id", &[], None, &mut |item| {
        seen.push(item.cursor.unwrap().clone());
        Err(IngestError::Sqlite(Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("访问失败".into()),
        )))
    })
    .unwrap_err();
    assert_eq!(seen, [json!(1)]);
    assert!(matches!(
        error,
        IngestError::Sqlite(Error::SqliteFailure(_, Some(text))) if text == "访问失败"
    ));
}

#[test]
fn missing_file_is_inapplicable_and_not_created() {
    let db = TestDb::new();
    let (result, rows) = db.read(None);
    assert!(matches!(result.status, ReadStatus::Inapplicable(_)));
    assert!(rows.is_empty());
    assert_eq!(result.size, 0);
    assert!(fs::read_dir(&db.dir).unwrap().next().is_none());
}
