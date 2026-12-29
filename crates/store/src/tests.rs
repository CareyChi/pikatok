use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;

use crate::{StoreError, drop_secondary_indexes, ensure_indexes, migrate, open, open_read_only};

#[path = "model_hours_tests.rs"]
mod model_hours_tests;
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
    assert_eq!(version, crate::MIGRATIONS.len() as i64);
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
    let expected_tables = [
        "plugins",
        "files",
        "projects",
        "usage_events",
        "request_timing_sources",
        "daily_rollup",
        "session_hours",
        "model_hours",
        "session_info",
        "session_info_sources",
        "prompt_backfill_v12",
        "app_state",
        "pricing_state",
        "reprice_run",
        "reprice_work",
        "reprice_ingest",
        "quota_accounts",
        "quota_group_visibility",
        "quota_snapshots",
        "quota_state",
        "alerts_sent",
        "profiles",
        "switch_log",
    ];
    assert_eq!(
        objects.iter().filter(|(kind, _)| kind == "table").count(),
        expected_tables.len()
    );
    for table in expected_tables {
        assert!(objects.contains(&("table".into(), table.into())), "{table}");
    }
    for index in [
        "usage_events_ts",
        "usage_session_model_time",
        "usage_session_known_title",
        "usage_plugin_session_title",
        "session_info_sources_key",
        "request_timing_sources_key",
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
    let supported = crate::MIGRATIONS.len() as i64;
    connection
        .execute_batch("CREATE TABLE example (value TEXT); INSERT INTO example VALUES ('kept');")
        .unwrap();
    connection
        .pragma_update(None, "user_version", supported + 1)
        .unwrap();
    drop(connection);
    let before = fs::read(dir.db()).unwrap();
    for result in [open(dir.db()), open_read_only(dir.db())] {
        assert!(
            matches!(result, Err(StoreError::NewerVersion{found,supported:limit}) if found==supported+1 && limit==supported)
        );
    }
    assert_eq!(before, fs::read(dir.db()).unwrap());
}

#[test]
fn quota_v13_migration_preserves_existing_window_and_account() {
    let dir = TestDir::new();
    let mut db = Connection::open(dir.db()).unwrap();
    migrate(&mut db, &dir.db(), &crate::MIGRATIONS[..12]).unwrap();
    db.execute_batch(
        "INSERT INTO quota_accounts(id,plugin_id,auto,label,inputs,secret_refs,enabled,sort)
        VALUES(1,'example',1,'demo','{}','{}',1,0);
        INSERT INTO quota_snapshots(id,account_id,item,ts,label,used_ppm,unit,window_minutes)
        VALUES(42,1,'window-a',100,'5h',120000,'percent',300);",
    )
    .unwrap();
    drop(db);
    let upgraded = open(dir.db()).unwrap();
    let rows = crate::query_quota_snapshots(&upgraded, 1).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].item.as_str(),
            rows[0].label.as_deref(),
            rows[0].used_ppm,
            rows[0].group.as_deref()
        ),
        ("window-a", Some("5h"), Some(120000), None)
    );
}

#[test]
fn quota_observation_preserves_v17_and_removes_only_withdrawn_active_items() {
    let dir = TestDir::new();
    let mut db = Connection::open(dir.db()).unwrap();
    migrate(&mut db, &dir.db(), &crate::MIGRATIONS[..17]).unwrap();
    db.execute_batch(
        "INSERT INTO quota_accounts(id,plugin_id,auto,label,inputs,secret_refs,enabled,sort)
         VALUES(1,'sample',1,'legacy','{}','{}',1,0);
         INSERT INTO quota_snapshots(account_id,item,ts,used_ppm,unit)
         VALUES(1,'prior-window',100,1000,'percent');
         INSERT INTO quota_snapshots(account_id,item,ts,amount,unit)
         VALUES(1,'balance:legacy',100,'22','credits');
         INSERT INTO quota_state(account_id, plan, fetched_at) VALUES(1, 'Sample', 100);",
    )
    .unwrap();
    drop(db);
    let mut db = open(dir.db()).unwrap();
    assert_eq!(
        db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        crate::MIGRATIONS.len() as i64
    );
    let items = |db: &Connection| {
        crate::query_quota_snapshots(db, 1)
            .unwrap()
            .into_iter()
            .map(|s| s.item)
            .collect::<Vec<_>>()
    };
    assert_eq!(items(&db), ["balance:legacy", "prior-window"]);
    assert_eq!(
        crate::query_quota_state(&db, 1)
            .unwrap()
            .unwrap()
            .plan
            .as_deref(),
        Some("Sample")
    );
    crate::quota::quota_result(
        &mut db,
        1,
        Ok(model::QuotaReport {
            fetched_at: jiff::Timestamp::from_millisecond(200).unwrap(),
            plan: None,
            windows: vec![],
            balances: vec![],
        }),
    )
    .unwrap();
    assert_eq!(items(&db), ["prior-window"]);
    drop(db);
    let db = open(dir.db()).unwrap();
    assert_eq!(items(&db), ["prior-window"]);
    let json: String = db
        .query_row(
            "SELECT value FROM app_state WHERE key = 'quota_observation:1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(state["active_items"], serde_json::json!([]));
    assert_eq!(state["passive_items"], serde_json::json!(["prior-window"]));
    assert_eq!(state["observed_at"]["prior-window"], 100);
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
    assert_eq!(version, crate::MIGRATIONS.len() as i64);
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
fn upgrades_back_up_existing_data_and_keep_one_version() {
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
    for count in 1..=3 {
        migrate(&mut connection, &dir.db(), &migrations[..count]).unwrap();
    }
    let backup_dir = dir.0.join("backups");
    fs::write(backup_dir.join("pikatok-v0.db"), b"old").unwrap();
    fs::write(backup_dir.join("pikatok-v1.db"), b"old").unwrap();
    fs::write(backup_dir.join("pikatok-v99.db"), b"old newer version").unwrap();
    fs::write(backup_dir.join("other.db"), b"unrelated").unwrap();
    migrate(&mut connection, &dir.db(), &migrations[..4]).unwrap();
    for version in 0..=2 {
        assert!(!backup_dir.join(format!("pikatok-v{version}.db")).exists());
    }
    assert!(!backup_dir.join("pikatok-v99.db").exists());
    assert_eq!(fs::read(backup_dir.join("other.db")).unwrap(), b"unrelated");
    for version in 3..=3 {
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
    assert_eq!(fs::read_dir(backup_dir).unwrap().count(), 2);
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
    assert_eq!(version, crate::MIGRATIONS.len() as i64);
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
fn v8_session_rollup_backfills_exactly_and_tracks_last_row_removal() {
    let dir = TestDir::new();
    let mut db = Connection::open(dir.db()).unwrap();
    migrate(&mut db, &dir.db(), &crate::MIGRATIONS[..8]).unwrap();
    db.execute_batch("INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
        VALUES(1,'fictional','s','sample','k',0,0,0,0,0,0);
        INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,session,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost)
        VALUES ('fictional',1,x'01',-1,'m',NULL,0,0,2,0,0,0,1,0,0,'USD',11),
               ('fictional',1,x'02',0,'m','',0,0,4,0,0,0,2,0,0,'USD',13),
               ('fictional',1,x'03',5,'m','',0,0,8,0,0,0,3,0,0,'USD',17),
               ('fictional',1,x'04',3600000,'m','',0,0,16,0,0,0,4,0,0,'USD',19);").unwrap();
    drop(db);
    let db = open(dir.db()).unwrap();
    let groups = || {
        db.prepare("SELECT bucket,known,requests,input,cost,last_ts FROM session_hours ORDER BY bucket,known").unwrap()
            .query_map([],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,bool>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?,r.get::<_,i64>(4)?,r.get::<_,i64>(5)?))).unwrap().collect::<Result<Vec<_>,_>>().unwrap()
    };
    assert_eq!(
        groups(),
        [
            (-3600000, false, 1, 2, 11, -1),
            (0, true, 2, 12, 30, 5),
            (3600000, true, 1, 16, 19, 3600000)
        ]
    );
    db.execute("DELETE FROM usage_events WHERE dedup=x'03'", [])
        .unwrap();
    db.execute(
        "UPDATE usage_events SET ts=9,session=NULL,cost=7 WHERE dedup=x'04'",
        [],
    )
    .unwrap();
    assert_eq!(
        groups(),
        [
            (-3600000, false, 1, 2, 11, -1),
            (0, false, 1, 16, 7, 9),
            (0, true, 1, 4, 13, 0)
        ]
    );
}

#[test]
fn effort_upgrade_keeps_costs_dedup_and_approval_and_starts_null() {
    let dir = TestDir::new();
    let mut old = Connection::open(dir.db()).unwrap();
    migrate(&mut old, &dir.db(), &crate::MIGRATIONS[..7]).unwrap();
    old.execute_batch(
        "INSERT INTO plugins(id,enabled,approved_digest,usage_digest,dedup_digest,extra_roots)
         VALUES ('fictional',1,'approved','old-usage','old-dedup','[]');
         INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
         VALUES (1,'fictional','s','fictional.jsonl','key',0,0,0,0,0,0);
         INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,subagent,granularity,input,cache_read,
         cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost) VALUES
         ('fictional',1,x'0102',0,'k',0,0,7,5,0,0,2,1,0,'USD',1234);"
    ).unwrap();
    drop(old);
    let db = open(dir.db()).unwrap();
    let kept: (String, Option<String>, i64, i64, String, i64) = db
        .query_row(
            "SELECT hex(dedup),effort,input,output,currency,cost FROM usage_events",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(kept, ("0102".into(), None, 7, 2, "USD".into(), 1234));
    let state: String = db
        .query_row(
            "SELECT approved_digest || '/' || usage_digest || '/' || dedup_digest FROM plugins",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "approved/old-usage/old-dedup");
    assert!(dir.0.join("backups/pikatok-v7.db").is_file());
}

#[test]
fn detection_migration_and_every_preference_transition() {
    let dir = TestDir::new();
    let mut old = Connection::open(dir.db()).unwrap();
    migrate(&mut old, &dir.db(), &crate::MIGRATIONS[..6]).unwrap();
    old.execute_batch(
        "INSERT INTO plugins (id, enabled, extra_roots) VALUES ('off',0,'[]'),('on',1,'[]')",
    )
    .unwrap();
    drop(old);
    let db = open(dir.db()).unwrap();
    let state = |id: &str| {
        db.query_row(
            "SELECT enabled,enabled_origin,last_detected FROM plugins WHERE id=?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, bool>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<bool>>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert_eq!(state("off"), (false, "user".into(), None));
    assert_eq!(state("on"), (true, "auto".into(), None));
    for origin in ["user", "auto"] {
        for enabled in [false, true] {
            for last in [None, Some(false), Some(true)] {
                for found in [false, true] {
                    db.execute("INSERT OR REPLACE INTO plugins(id,enabled,extra_roots,enabled_origin,last_detected) VALUES ('p',?1,'[]',?2,?3)",
            rusqlite::params![enabled,origin,last]).unwrap();
                    crate::register_plugin(&db, "p", Some(found)).unwrap();
                    let expected = if last == Some(false) && found {
                        true
                    } else if origin == "auto" && last != Some(found) {
                        found
                    } else {
                        enabled
                    };
                    assert_eq!(state("p"), (expected, origin.into(), Some(found)));
                }
            }
        }
    }
    for (id, found) in [
        ("new", Some(false)),
        ("present", Some(true)),
        ("service", None),
    ] {
        crate::register_plugin(&db, id, found).unwrap();
        assert_eq!(state(id), (found.unwrap_or(true), "auto".into(), found));
    }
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
        "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL AND name GLOB 'usage_events_*'",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(indexes, 0);
    let permanent: Vec<String> = db.prepare("SELECT name FROM pragma_index_list('usage_events') WHERE name GLOB 'usage_session_*' ORDER BY name").unwrap().query_map([],|r|r.get(0)).unwrap().collect::<Result<_,_>>().unwrap();
    assert_eq!(
        permanent,
        ["usage_session_known_title", "usage_session_model_time"]
    );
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
        "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL AND name GLOB 'usage_events_*'",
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
    assert_eq!(db.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL AND name GLOB 'usage_events_*'", [], |row| row.get::<_, i64>(0)).unwrap(), 9);
}

#[test]
fn failed_index_rebuild_rolls_back_and_can_be_retried() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    drop_secondary_indexes(&mut db).unwrap();
    db.execute_batch("CREATE TABLE usage_events_model_ts (id INTEGER);")
        .unwrap();
    assert!(ensure_indexes(&mut db).is_err());
    let indexes: i64 = db.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL AND name GLOB 'usage_events_*'", [], |row| row.get(0)).unwrap();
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
    let indexes: i64 = second.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name = 'usage_events' AND sql IS NOT NULL AND name GLOB 'usage_events_*'", [], |row| row.get(0)).unwrap();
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

#[test]
fn upgrade_from_v9_adds_timing_columns_and_preserves_existing_rows() {
    let dir = TestDir::new();
    let mut old = Connection::open(dir.db()).unwrap();
    migrate(&mut old, &dir.db(), &crate::MIGRATIONS[..9]).unwrap();
    old.execute_batch(
        "INSERT INTO plugins(id,enabled,approved_digest,usage_digest,dedup_digest,extra_roots)
         VALUES ('fictional',1,'approved','keep-usage','keep-dedup','[]');
         INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
         VALUES (1,'fictional','s','/example/a.jsonl','key',0,0,0,0,0,0);
         INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,session,subagent,granularity,
             input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost)
         VALUES ('fictional',1,x'0102',3600000,'m','s1',0,0,10,0,0,0,25,5,0,'USD',1234);
         INSERT INTO daily_rollup(day,plugin_id,model,project_id,status,tier,currency,
             requests,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,cost)
         VALUES ('1970-01-01','fictional','m',0,0,-1,'USD',1,10,0,0,0,25,5,1234);",
    )
    .unwrap();
    drop(old);

    let upgraded = open(dir.db()).unwrap();
    let version: i64 = upgraded
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, crate::MIGRATIONS.len() as i64);
    assert!(dir.0.join("backups/pikatok-v9.db").is_file());

    let event: (String, i64, Option<i64>, Option<i64>) = upgraded
        .query_row(
            "SELECT hex(dedup), output, duration_ms, first_token_ms FROM usage_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(event, ("0102".into(), 25, None, None));

    let rollup: (i64, i64, i64) = upgraded
        .query_row(
            "SELECT output, timed_output, timed_duration_ms FROM daily_rollup",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(rollup, (25, 0, 0));

    let session_hour: (i64, i64, i64) = upgraded
        .query_row(
            "SELECT output, timed_output, timed_duration_ms FROM session_hours",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(session_hour, (25, 0, 0));

    // 不重置插件用量摘要。
    let usage_digest: Option<String> = upgraded
        .query_row(
            "SELECT usage_digest FROM plugins WHERE id = 'fictional'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(usage_digest.as_deref(), Some("keep-usage"));
}

#[test]
fn v18_backfills_only_first_token_samples_in_stored_local_days() {
    let dir = TestDir::new();
    let mut db = Connection::open(dir.db()).unwrap();
    migrate(&mut db, &dir.db(), &crate::MIGRATIONS[..17]).unwrap();
    db.execute_batch(
        "INSERT INTO app_state(key,value) VALUES('rollup_tz','America/Los_Angeles');
         INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
           VALUES(1,'alpha','s','a','k',0,0,0,0,0,0);
         INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,session,effort,subagent,granularity,
          input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,cost,currency,first_token_ms)
           VALUES('alpha',1,x'01',-1,'m','s','low',0,0,1,0,0,0,1,0,0,12,'USD',0),
                 ('alpha',1,x'02',0,'m','s','low',0,0,1,0,0,0,1,0,0,12,'USD',120),
                 ('alpha',1,x'03',7,'m','s','high',0,0,1,0,0,0,1,0,0,12,'USD',NULL);
         INSERT INTO daily_rollup(day,plugin_id,model,project_id,status,tier,currency,requests,
             input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,cost)
           VALUES('1969-12-31','alpha','m',0,0,-1,'USD',3,3,0,0,0,3,0,36);",
    ).unwrap();
    migrate(&mut db, &dir.db(), crate::MIGRATIONS).unwrap();
    let totals = |table: &str, db: &Connection| {
        db.query_row(
            &format!("SELECT SUM(timed_first_token_ms),SUM(first_token_requests),SUM(requests),SUM(cost) FROM {table}"),
            [], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,i64>(3)?))
        ).unwrap()
    };
    for table in ["daily_rollup", "model_hours", "session_hours"] {
        assert_eq!(totals(table, &db), (120, 2, 3, 36));
    }
    let tz = jiff::tz::TimeZone::get("America/Los_Angeles").unwrap();
    crate::rebuild_rollup(&mut db, None, &tz).unwrap();
    assert_eq!(totals("daily_rollup", &db), (120, 2, 3, 36));
    let day: String = db
        .query_row("SELECT day FROM daily_rollup", [], |r| r.get(0))
        .unwrap();
    assert_eq!(day, "1969-12-31");
}
