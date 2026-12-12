use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::{StoreError, drop_secondary_indexes, ensure_indexes, migrate, open, open_read_only};

#[path = "multiplier_tests.rs"]
mod multiplier_tests;
#[path = "profile_tests.rs"]
mod profile_tests;
#[path = "write_tests.rs"]
mod write_tests;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-store-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn db(&self) -> PathBuf {
        self.0.join("pikatok.db")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn new_database_has_current_schema_and_connection_settings() {
    let dir = TestDir::new();
    let connection = open(dir.db()).unwrap();
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 6);
    let mut statement = connection
        .prepare(
            "SELECT type, name FROM sqlite_master WHERE name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap();
    let objects: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for table in [
        "plugins",
        "files",
        "projects",
        "usage_events",
        "daily_rollup",
        "app_state",
        "pricing_state",
        "quota_accounts",
        "quota_snapshots",
        "quota_state",
        "alerts_sent",
        "profiles",
        "switch_log",
    ] {
        assert!(objects.contains(&("table".into(), table.into())), "{table}");
    }
    assert_eq!(
        objects.iter().filter(|(kind, _)| kind == "table").count(),
        13
    );
    for index in [
        "usage_events_ts",
        "usage_events_plugin_ts",
        "usage_events_model_ts",
        "usage_events_project_ts",
        "usage_events_session_ts",
        "usage_events_file",
        "usage_events_provider_model_price",
        "usage_events_unpriced",
        "usage_events_high_tier",
        "quota_accounts_auto_plugin",
        "quota_snapshots_account_item_ts",
        "switch_log_target_ts",
    ] {
        assert!(objects.contains(&("index".into(), index.into())), "{index}");
    }
    let mode: String = connection
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    let synchronous: i64 = connection
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    let foreign_keys: i64 = connection
        .pragma_query_value(None, "foreign_keys", |row| row.get(0))
        .unwrap();
    let timeout: i64 = connection
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap();
    assert_eq!(
        (mode.as_str(), synchronous, foreign_keys, timeout),
        ("wal", 1, 1, 5000)
    );
    assert!(!dir.0.join("backups").exists());
}

#[test]
fn reopening_preserves_data_and_read_only_cannot_write() {
    let dir = TestDir::new();
    let connection = open(dir.db()).unwrap();
    connection
        .execute("INSERT INTO app_state VALUES ('example', 'value')", [])
        .unwrap();
    drop(connection);
    let writer = open(dir.db()).unwrap();
    let reader = open_read_only(dir.db()).unwrap();
    let value: String = reader
        .query_row(
            "SELECT value FROM app_state WHERE key = 'example'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "value");
    let timeout: i64 = reader
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .unwrap();
    assert_eq!(timeout, 5000);
    assert!(
        reader
            .execute("INSERT INTO app_state VALUES ('another', 'value')", [])
            .is_err()
    );
    assert!(!dir.0.join("backups").exists());
    drop(reader);
    drop(writer);
}

#[test]
fn newer_database_is_rejected_without_changing_file() {
    let dir = TestDir::new();
    let connection = Connection::open(dir.db()).unwrap();
    connection.execute_batch("CREATE TABLE example (value TEXT); INSERT INTO example VALUES ('kept'); PRAGMA user_version = 7;").unwrap();
    drop(connection);
    let before = fs::read(dir.db()).unwrap();
    assert!(matches!(
        open(dir.db()),
        Err(StoreError::NewerVersion {
            found: 7,
            supported: 6
        })
    ));
    assert!(matches!(
        open_read_only(dir.db()),
        Err(StoreError::NewerVersion {
            found: 7,
            supported: 6
        })
    ));
    assert_eq!(before, fs::read(dir.db()).unwrap());
}

#[test]
fn upgrades_from_v1_and_creates_pricing_state() {
    let dir = TestDir::new();
    let connection = Connection::open(dir.db()).unwrap();
    connection.execute_batch(crate::MIGRATIONS[0]).unwrap();
    connection
        .pragma_update(None, "user_version", 1_i64)
        .unwrap();
    drop(connection);

    let upgraded = open(dir.db()).unwrap();
    let version: i64 = upgraded
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 6);
    assert!(dir.0.join("backups/pikatok-v1.db").exists());
    let has_table: bool = upgraded
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'pricing_state')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(has_table);
}

#[test]
fn upgrades_back_up_existing_data_and_keep_three_versions() {
    let dir = TestDir::new();
    let mut connection = Connection::open(dir.db()).unwrap();
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .unwrap();
    connection
        .execute_batch("CREATE TABLE example (value TEXT); INSERT INTO example VALUES ('kept');")
        .unwrap();
    let migrations = [
        "CREATE TABLE one (id INTEGER);",
        "CREATE TABLE two (id INTEGER);",
        "CREATE TABLE three (id INTEGER);",
        "CREATE TABLE four (id INTEGER);",
    ];
    for count in 1..=4 {
        migrate(&mut connection, &dir.db(), &migrations[..count]).unwrap();
    }
    let backup_dir = dir.0.join("backups");
    assert!(!backup_dir.join("pikatok-v0.db").exists());
    for version in 1..=3 {
        let backup = Connection::open(backup_dir.join(format!("pikatok-v{version}.db"))).unwrap();
        let saved_version: i64 = backup
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        let value: String = backup
            .query_row("SELECT value FROM example", [], |row| row.get(0))
            .unwrap();
        assert_eq!(saved_version, version);
        assert_eq!(value, "kept");
    }
    assert_eq!(fs::read_dir(backup_dir).unwrap().count(), 3);
}

#[test]
fn upgrade_from_v2_clears_only_usage_digests_once() {
    type Row = (String, bool, Option<String>, String, Option<String>, String);
    fn plugin_rows(db: &Connection) -> Vec<Row> {
        db.prepare(
            "SELECT id, enabled, approved_digest, extra_roots, usage_digest, dedup_digest
             FROM plugins ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }

    let dir = TestDir::new();
    let mut connection = Connection::open(dir.db()).unwrap();
    migrate(&mut connection, &dir.db(), &crate::MIGRATIONS[..2]).unwrap();
    connection
        .execute_batch(
            "INSERT INTO plugins VALUES
               ('another-example', 0, 'approved', '[\"example\"]', 'other-usage', 'other-dedup'),
               ('example', 1, NULL, '[]', 'usage', 'dedup');",
        )
        .unwrap();
    let before = plugin_rows(&connection);
    drop(connection);

    let upgraded = open(dir.db()).unwrap();
    let cleared: Vec<Row> = before
        .iter()
        .cloned()
        .map(|(id, enabled, approved, roots, _, dedup)| (id, enabled, approved, roots, None, dedup))
        .collect();
    assert_eq!(plugin_rows(&upgraded), cleared);
    let backup = open_read_only(dir.0.join("backups").join("pikatok-v2.db")).unwrap();
    assert_eq!(plugin_rows(&backup), before);

    // 重读完成后写入的摘要在再次打开时保留。
    upgraded
        .execute("UPDATE plugins SET usage_digest = 'reread'", [])
        .unwrap();
    drop(upgraded);
    let reopened = open(dir.db()).unwrap();
    assert!(
        plugin_rows(&reopened)
            .iter()
            .all(|row| row.4.as_deref() == Some("reread"))
    );
}

#[test]
fn upgrade_from_v3_keeps_approval_and_adds_empty_approved_access() {
    let dir = TestDir::new();
    let mut connection = Connection::open(dir.db()).unwrap();
    migrate(&mut connection, &dir.db(), &crate::MIGRATIONS[..3]).unwrap();
    connection
        .execute(
            "INSERT INTO plugins VALUES ('example', 1, 'approved', '[]', 'usage', 'dedup')",
            [],
        )
        .unwrap();
    drop(connection);

    let upgraded = open(dir.db()).unwrap();
    let row: (String, Option<String>, String) = upgraded
        .query_row(
            "SELECT approved_digest, approved_access, usage_digest FROM plugins",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(row, ("approved".into(), None, "usage".into()));
    assert!(dir.0.join("backups/pikatok-v3.db").exists());
}

#[test]
fn upgrade_from_v4_adds_profile_tables_and_keeps_data() {
    let dir = TestDir::new();
    let mut connection = Connection::open(dir.db()).unwrap();
    migrate(&mut connection, &dir.db(), &crate::MIGRATIONS[..4]).unwrap();
    connection
        .execute(
            "INSERT INTO plugins VALUES ('example', 1, 'approved', '[]', 'usage', 'dedup', NULL)",
            [],
        )
        .unwrap();
    drop(connection);

    let upgraded = open(dir.db()).unwrap();
    let version: i64 = upgraded
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 6);
    assert!(dir.0.join("backups/pikatok-v4.db").exists());
    let usage: String = upgraded
        .query_row("SELECT usage_digest FROM plugins", [], |row| row.get(0))
        .unwrap();
    assert_eq!(usage, "usage");
    assert!(crate::query_profiles(&upgraded).unwrap().is_empty());
    assert!(
        crate::query_latest_switch(&upgraded, "example-target")
            .unwrap()
            .is_none()
    );
}

#[test]
fn failed_migration_rolls_back_and_keeps_backup() {
    let dir = TestDir::new();
    let mut connection = Connection::open(dir.db()).unwrap();
    connection
        .execute_batch("CREATE TABLE example (value TEXT); PRAGMA user_version = 1;")
        .unwrap();
    let migrations = ["", "CREATE TABLE transient (id INTEGER); INVALID SQL;"];
    assert!(migrate(&mut connection, &dir.db(), &migrations).is_err());
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'transient')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!exists);
    assert!(dir.0.join("backups/pikatok-v1.db").exists());
}

#[test]
fn failed_migration_can_reopen_and_succeed_after_fix() {
    let dir = TestDir::new();
    let mut connection = Connection::open(dir.db()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE example (value TEXT);
             INSERT INTO example VALUES ('before-first');
             PRAGMA user_version = 1;",
        )
        .unwrap();
    let broken = ["", "CREATE TABLE transient (id INTEGER); INVALID SQL;"];
    assert!(migrate(&mut connection, &dir.db(), &broken).is_err());
    assert!(dir.0.join("backups/pikatok-v1.db").exists());

    // 模拟上次迁移前数据更新以及遗留的临时备份文件。
    connection
        .execute("UPDATE example SET value = 'before-retry'", [])
        .unwrap();
    let temp_backup = dir.0.join("backups/pikatok-v1.db.tmp");
    fs::write(&temp_backup, b"stale temp backup").unwrap();

    let fixed = ["", "CREATE TABLE upgraded (id INTEGER);"];
    migrate(&mut connection, &dir.db(), &fixed).unwrap();
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let has_upgraded: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'upgraded')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(has_upgraded);
    assert!(!temp_backup.exists());

    let backup = Connection::open(dir.0.join("backups/pikatok-v1.db")).unwrap();
    let backup_version: i64 = backup
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    let backup_value: String = backup
        .query_row("SELECT value FROM example", [], |row| row.get(0))
        .unwrap();
    assert_eq!(backup_version, 1);
    assert_eq!(backup_value, "before-retry");
    assert_eq!(fs::read_dir(dir.0.join("backups")).unwrap().count(), 1);
}

#[test]
fn indexes_are_restored_on_reopen_and_ensure_is_idempotent() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    drop_secondary_indexes(&mut db).unwrap();
    drop_secondary_indexes(&mut db).unwrap();
    let indexes: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(indexes, 0);
    let unique: i64 = db
        .query_row(
            "SELECT count(*) FROM pragma_index_list('usage_events') WHERE [unique] = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unique, 1);
    drop(db);
    let mut db = open(dir.db()).unwrap();
    ensure_indexes(&mut db).unwrap();
    ensure_indexes(&mut db).unwrap();
    let indexes: i64 = db.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(indexes, 9);
    for (query, index) in [
        (
            "EXPLAIN QUERY PLAN SELECT * FROM usage_events WHERE model = 'x' AND ts > 1",
            "usage_events_model_ts",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT * FROM usage_events WHERE file_id = 1",
            "usage_events_file",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT * FROM usage_events WHERE status <> 0",
            "usage_events_unpriced",
        ),
        (
            "EXPLAIN QUERY PLAN SELECT id FROM usage_events WHERE provider IS NULL AND model = 'x' ORDER BY id",
            "usage_events_provider_model_price",
        ),
    ] {
        let plan: String = db.query_row(query, [], |row| row.get(3)).unwrap();
        assert!(plan.contains(index), "{plan}");
    }
    let mut reader = open_read_only(dir.db()).unwrap();
    assert!(drop_secondary_indexes(&mut reader).is_err());
    assert_eq!(db.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL", [], |row| row.get::<_, i64>(0)).unwrap(), 9);
}

#[test]
fn failed_index_rebuild_rolls_back_and_can_be_retried() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    drop_secondary_indexes(&mut db).unwrap();
    db.execute_batch("CREATE TABLE usage_events_model_ts (id INTEGER);")
        .unwrap();
    assert!(ensure_indexes(&mut db).is_err());
    let indexes: i64 = db.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL", [], |row| row.get(0)).unwrap();
    assert_eq!(indexes, 0);
    db.execute_batch("DROP TABLE usage_events_model_ts;")
        .unwrap();
    ensure_indexes(&mut db).unwrap();
}

#[test]
fn competing_write_lock_returns_error_without_partial_drop() {
    let dir = TestDir::new();
    let mut first = open(dir.db()).unwrap();
    let mut second = open(dir.db()).unwrap();
    second.busy_timeout(std::time::Duration::ZERO).unwrap();
    let lock = first
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert!(drop_secondary_indexes(&mut second).is_err());
    let indexes: i64 = second.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL", [], |row| row.get(0)).unwrap();
    assert_eq!(indexes, 9);
    lock.commit().unwrap();
    drop_secondary_indexes(&mut second).unwrap();
    ensure_indexes(&mut second).unwrap();
}

#[test]
fn upgrade_from_v5_adds_nullable_session_title() {
    let dir = TestDir::new();
    let mut connection = Connection::open(dir.db()).unwrap();
    migrate(&mut connection, &dir.db(), &crate::MIGRATIONS[..5]).unwrap();
    connection.execute_batch(
        "INSERT INTO files (id, plugin_id, stream_id, path, file_key, size, mtime, offset, bad_records, inapplicable, read_at)
         VALUES (1, 'example', 'stream', '/example', 'key', 0, 0, 0, 0, 0, 0);
         INSERT INTO usage_events (plugin_id, file_id, dedup, ts, model, subagent, granularity, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, status)
         VALUES ('example', 1, X'01', 0, 'model', 0, 0, 0, 0, 0, 0, 0, 0, 0);",
    ).unwrap();
    drop(connection);

    let upgraded = open(dir.db()).unwrap();
    let title: Option<String> = upgraded
        .query_row("SELECT session_title FROM usage_events", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(title, None);
    assert!(dir.0.join("backups/pikatok-v5.db").exists());
}
