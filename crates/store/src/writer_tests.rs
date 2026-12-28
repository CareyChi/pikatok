use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::RecvTimeoutError;
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Account, Currency,
    DuplicatePolicy::{self, Ignore, Max, Replace},
    FileState, Granularity, Money, PluginPatch, Priced, Pricer, PricingStatus, ServiceTier,
    TokenCounts, UsageRecord, WriteRequest, dedup_key,
};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use serde_json::json;

use crate::{
    ChangeSignal, StoreError, UsageFile, WriterHandle, open, open_read_only, query_accounts,
    rebuild_rollup, spawn_writer, write_usage,
};

use super::{BulkPragmas, apply_request};

const WAIT: Duration = Duration::from_secs(5);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-writer-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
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
        let cleanup = fs::remove_dir_all(&self.0);
        // 断言失败时写线程可能尚未关闭数据库，保留原始断言错误。
        if !std::thread::panicking() {
            cleanup.unwrap();
        }
    }
}

fn file() -> FileState {
    FileState {
        plugin_id: "example".into(),
        stream_id: "example-stream".into(),
        path: if cfg!(windows) {
            PathBuf::from(r"C:\example\source.jsonl")
        } else {
            PathBuf::from("/example/source.jsonl")
        },
        file_key: "key".into(),
        size: 100,
        mtime: Timestamp::UNIX_EPOCH,
        offset: 10,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: Timestamp::UNIX_EPOCH,
    }
}

fn record(key: u64, ts: &str) -> UsageRecord {
    UsageRecord {
        plugin_id: "example".into(),
        stream_id: "example-stream".into(),
        dedup: dedup_key("example", &[Some(json!(key))]).unwrap(),
        dedup_parts: vec![json!(key)],
        ts: ts.parse().unwrap(),
        model: "example-model".into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: key,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 1,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

fn fixed_price(nano: i64) -> Pricer {
    Arc::new(move |_| Priced {
        status: PricingStatus::Priced,
        price_model: Some("example-price".into()),
        price_from: Some(date(2025, 1, 1).try_into().unwrap()),
        tier: Some(0),
        cost: Some(Money {
            nano,
            currency: Currency::Usd,
        }),
    })
}

fn usage(key: u64, ts: &str, policy: DuplicatePolicy) -> WriteRequest {
    WriteRequest::Usage {
        records: vec![(record(key, ts), policy)],
        file: file(),
    }
}

fn usage_signal(days: impl IntoIterator<Item = i8>) -> ChangeSignal {
    ChangeSignal::Usage {
        plugin_id: "example".into(),
        days: days.into_iter().map(|day| date(2026, 1, day)).collect(),
    }
}

fn expect(writer: &WriterHandle, signal: &ChangeSignal) {
    assert_eq!(&writer.signals.recv_timeout(WAIT).unwrap(), signal);
}

fn index_count(connection: &Connection) -> (i64, i64) {
    connection
        .query_row(
            "SELECT count(*) FILTER (WHERE origin = 'c' AND name GLOB 'usage_events_*'),
                    count(*) FILTER (WHERE [unique] = 1)
             FROM pragma_index_list('usage_events')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

const MIB: u64 = 1024 * 1024;
const WAL_LIMIT: u64 = 16 * MIB;

fn wal_len(dir: &TestDir) -> u64 {
    fs::metadata(dir.db().with_extension("db-wal"))
        .unwrap()
        .len()
}

fn wait_for_file_size(what: &str, mut size: impl FnMut() -> u64, matches: impl Fn(u64) -> bool) {
    let start = std::time::Instant::now();
    loop {
        let bytes = size();
        if matches(bytes) {
            return;
        }
        assert!(start.elapsed() < WAIT, "{what}: still {bytes} bytes");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wal_fixture(dir: &TestDir) -> Connection {
    let db = open(dir.db()).unwrap();
    // 关闭提交时的自动检查点，单独观察写线程的空闲收缩。
    db.execute_batch(
        "PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE wal_sample (data BLOB NOT NULL);
         CREATE TRIGGER grow_wal AFTER INSERT ON usage_events WHEN NEW.input = 1
         BEGIN INSERT INTO wal_sample VALUES (zeroblob(17 * 1024 * 1024)); END;",
    )
    .unwrap();
    db
}

fn usage_count(db: &Connection) -> u64 {
    db.query_row("SELECT count(*) FROM usage_events", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn ordinary_write_shrinks_large_wal_when_idle() {
    let dir = TestDir::new();
    let writer = spawn_writer(wal_fixture(&dir), fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    writer
        .sender
        .send(usage(1, "2026-01-02T00:30:00Z", Ignore))
        .unwrap();
    expect(&writer, &usage_signal([2]));
    assert!(wal_len(&dir) > WAL_LIMIT);
    wait_for_file_size("idle WAL", || wal_len(&dir), |n| n <= WAL_LIMIT);
    assert_eq!(usage_count(&open_read_only(dir.db()).unwrap()), 1);
    writer.join().unwrap();
}

#[test]
fn busy_reader_allows_more_writes_then_idle_retries_without_new_requests() {
    let dir = TestDir::new();
    let db = wal_fixture(&dir);
    let main_len = || fs::metadata(dir.db()).unwrap().len();
    assert!(main_len() < 2 * MIB);
    db.execute(
        "INSERT INTO wal_sample VALUES (zeroblob(2 * 1024 * 1024))",
        [],
    )
    .unwrap();
    let mut first = open_read_only(dir.db()).unwrap();
    let first_snapshot = first.transaction().unwrap();
    assert_eq!(usage_count(&first_snapshot), 0); // 实际读取才会固定 WAL 快照。

    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    writer
        .sender
        .send(usage(1, "2026-01-02T00:30:00Z", Ignore))
        .unwrap();
    expect(&writer, &usage_signal([2]));
    assert!(wal_len(&dir) > WAL_LIMIT);
    // 第一份快照包含 2 MiB 样本；只有检查点会把样本写入主库。
    wait_for_file_size("first checkpoint", main_len, |n| n >= 2 * MIB);

    let mut second = open_read_only(dir.db()).unwrap();
    let second_snapshot = second.transaction().unwrap();
    assert_eq!(usage_count(&second_snapshot), 1);
    writer
        .sender
        .send(usage(2, "2026-01-03T00:30:00Z", Ignore))
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(Duration::from_secs(2)).unwrap(),
        usage_signal([3])
    );
    assert_eq!(usage_count(&first_snapshot), 0);
    first_snapshot.commit().unwrap();

    // 第二份快照允许 17 MiB 样本被写回，但仍阻止 TRUNCATE。
    // 写回发生后不再发请求，必须靠空闲重试完成收缩。
    wait_for_file_size("second checkpoint", main_len, |n| n >= 17 * MIB);
    assert!(wal_len(&dir) > WAL_LIMIT);
    second_snapshot.commit().unwrap();
    wait_for_file_size("released WAL", || wal_len(&dir), |n| n <= WAL_LIMIT);
    assert_eq!(usage_count(&second), 2);
    writer.join().unwrap();
}

#[test]
fn opening_oversized_leftover_wal_shrinks_it_without_losing_commits() {
    let dir = TestDir::new();
    {
        let db = wal_fixture(&dir);
        // 模拟上次退出后遗留的 WAL，不需强行结束进程。
        db.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        db.execute(
            "INSERT INTO wal_sample VALUES (zeroblob(17 * 1024 * 1024))",
            [],
        )
        .unwrap();
        db.close().unwrap();
    }
    assert!(wal_len(&dir) > WAL_LIMIT);
    // 保持空闲连接，使 open 内部只读预检的关闭不会触发最后连接的隐式检查点。
    let keeper = open_read_only(dir.db()).unwrap();
    assert_eq!(usage_count(&keeper), 0);
    assert!(wal_len(&dir) > WAL_LIMIT);
    let db = open(dir.db()).unwrap();
    assert!(wal_len(&dir) <= WAL_LIMIT);
    let bytes: u64 = db
        .query_row("SELECT length(data) FROM wal_sample", [], |row| row.get(0))
        .unwrap();
    assert_eq!(bytes, 17 * MIB);
    assert_eq!(
        db.pragma_query_value(None, "journal_size_limit", |row| row.get::<_, u64>(0))
            .unwrap(),
        WAL_LIMIT
    );
}

#[test]
fn index_requests_follow_usage_queue_order_and_are_idempotent() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
    let path = dir.db();
    let price = fixed_price(1);
    let observer: Pricer = Arc::new(move |record| {
        let reader = open_read_only(&path).unwrap();
        let expected = if record.tokens.input == 1 { 0 } else { 9 };
        assert_eq!(index_count(&reader), (expected, 1));
        price(record)
    });
    let writer = spawn_writer(db, observer, TimeZone::UTC).unwrap();
    let ts = "2026-01-02T00:30:00Z";
    for request in [
        WriteRequest::DropIndexes,
        WriteRequest::DropIndexes,
        usage(1, ts, Ignore),
        usage(1, ts, Ignore),
        WriteRequest::EnsureIndexes,
        WriteRequest::EnsureIndexes,
        usage(2, ts, Ignore),
    ] {
        writer.sender.send(request).unwrap();
    }
    for signal in [usage_signal([2]), usage_signal([2])] {
        expect(&writer, &signal);
    }
    let signals = writer.signals.clone();
    writer.join().unwrap();
    assert_eq!(
        signals.try_recv(),
        Err(crossbeam_channel::TryRecvError::Disconnected)
    );
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(index_count(&reader), (9, 1));
    let requests: i64 = reader
        .query_row("SELECT requests FROM daily_rollup", [], |row| row.get(0))
        .unwrap();
    assert_eq!(requests, 2);
}

#[test]
fn startup_restores_a_missing_index_before_processing_requests() {
    let dir = TestDir::new();
    let db = open(dir.db()).unwrap();
    db.execute_batch("DROP INDEX usage_events_model_ts;")
        .unwrap();
    assert_eq!(index_count(&db), (8, 1));
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(index_count(&reader), (9, 1));
    writer.join().unwrap();
}

#[test]
fn index_request_busy_error_stops_queue_and_can_be_retried() {
    let dir = TestDir::new();
    let mut other = open(dir.db()).unwrap();
    rebuild_rollup(&mut other, None, &TimeZone::UTC).unwrap();
    let db = open(dir.db()).unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
    let lock = other
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    writer.sender.send(WriteRequest::DropIndexes).unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        writer.join(),
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::DatabaseBusy
    ));
    assert_eq!(index_count(&lock), (9, 1));
    lock.commit().unwrap();
    let writer = spawn_writer(other, fixed_price(1), TimeZone::UTC).unwrap();
    writer.sender.send(WriteRequest::DropIndexes).unwrap();
    writer.join().unwrap();
    assert_eq!(index_count(&open_read_only(dir.db()).unwrap()), (0, 1));
}

#[test]
fn index_request_rejects_read_only_connection() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
    let writer = spawn_writer(
        open_read_only(dir.db()).unwrap(),
        fixed_price(1),
        TimeZone::UTC,
    )
    .unwrap();
    writer.sender.send(WriteRequest::DropIndexes).unwrap();
    assert!(matches!(
        writer.join(),
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::ReadOnly
    ));
    assert_eq!(index_count(&db), (9, 1));
}

#[test]
fn failed_index_rebuild_rolls_back_without_discarding_committed_usage() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    writer.sender.send(WriteRequest::DropIndexes).unwrap();
    writer
        .sender
        .send(usage(1, "2026-01-02T00:30:00Z", Ignore))
        .unwrap();
    expect(&writer, &usage_signal([2]));
    db.execute_batch("CREATE TABLE usage_events_model_ts (id INTEGER);")
        .unwrap();
    writer.sender.send(WriteRequest::EnsureIndexes).unwrap();
    assert!(matches!(writer.join(), Err(StoreError::Sqlite(_))));
    assert_eq!(index_count(&db), (0, 1));
    let requests: i64 = db
        .query_row("SELECT requests FROM daily_rollup", [], |row| row.get(0))
        .unwrap();
    assert_eq!(requests, 1);
    db.execute_batch("DROP TABLE usage_events_model_ts;")
        .unwrap();
    assert_eq!(index_count(&open(dir.db()).unwrap()), (9, 1));
}

#[test]
fn bulk_connection_settings_are_restored_after_repeated_requests() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let initial = BulkPragmas {
        cache_size: -4096,
        wal_autocheckpoint: 321,
    };
    initial.apply(&db).unwrap();
    let mut pricer = fixed_price(1);
    let mut original = None;
    for (request, expected) in [
        (WriteRequest::DropIndexes, &BulkPragmas::IMPORT),
        (WriteRequest::DropIndexes, &BulkPragmas::IMPORT),
        (WriteRequest::EnsureIndexes, &initial),
        (WriteRequest::EnsureIndexes, &initial),
    ] {
        assert_eq!(
            apply_request(
                &mut db,
                &mut pricer,
                &TimeZone::UTC,
                request,
                &mut original,
                &mut None
            )
            .unwrap(),
            None
        );
        let actual = BulkPragmas::read(&db).unwrap();
        assert_eq!(actual.cache_size, expected.cache_size);
        assert_eq!(actual.wal_autocheckpoint, expected.wal_autocheckpoint);
    }
}

#[test]
fn commits_in_queue_order_and_reports_old_and_new_days() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let tz = TimeZone::get("America/Los_Angeles").unwrap();
    rebuild_rollup(&mut db, None, &tz).unwrap();
    let writer = spawn_writer(db, fixed_price(1), tz).unwrap();
    let sender = writer.sender.clone();
    for (ts, policy) in [
        ("2026-01-02T00:30:00Z", Ignore),
        ("2026-01-03T00:30:00Z", Replace),
        ("2026-01-04T00:30:00Z", Max),
        ("2026-01-05T00:30:00Z", Ignore),
    ] {
        sender.send(usage(1, ts, policy)).unwrap();
    }
    drop(sender);
    let signals = writer.signals.clone();
    writer.join().unwrap();

    for expected in [
        usage_signal([1]),
        usage_signal([1, 2]),
        usage_signal([2, 3]),
    ] {
        assert_eq!(signals.recv_timeout(WAIT).unwrap(), expected);
    }
    assert_eq!(
        signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    let reader = open_read_only(dir.db()).unwrap();
    let (day, requests, cost): (String, i64, i64) = reader
        .query_row("SELECT day, requests, cost FROM daily_rollup", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!((day.as_str(), requests, cost), ("2026-01-03", 1, 1));
    let count: i64 = reader
        .query_row("SELECT count(*) FROM daily_rollup", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 1);
}

/// 数据库类来源每次增量扫描都重发游标边界行，库内记录与文件状态都未变时不发用量变更信号；
/// 文件状态变化（新文件、坏记录数、最近错误、不适用）时即使没有记录也发空日期信号。
#[test]
fn resent_boundary_rows_do_not_signal_usage() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    let ts = "2026-01-02T00:30:00Z";
    for policy in [Ignore, Ignore, Replace, Max] {
        writer.sender.send(usage(1, ts, policy)).unwrap();
    }
    // 空批次只推进读取位置与时间，文件状态不变。
    let mut advanced = file();
    advanced.offset = 20;
    advanced.read_at = Timestamp::from_second(60).unwrap();
    writer
        .sender
        .send(WriteRequest::Usage {
            records: Vec::new(),
            file: advanced,
        })
        .unwrap();
    // 内容变化的重发照常发信号。
    let mut grown = record(1, ts);
    grown.tokens.output = 2;
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(grown.clone(), Max)],
            file: file(),
        })
        .unwrap();
    // 记录相同但计价结果不同也是更新。
    writer
        .sender
        .send(WriteRequest::SetPricer(fixed_price(2)))
        .unwrap();
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(grown, Replace)],
            file: file(),
        })
        .unwrap();
    // 没有记录但出现坏记录与最近错误：文件状态变化照常发信号，重复提交同一状态不再发。
    let mut failing = file();
    failing.bad_records = 1;
    failing.last_error = Some("example error".into());
    for _ in 0..2 {
        writer
            .sender
            .send(WriteRequest::Usage {
                records: Vec::new(),
                file: failing.clone(),
            })
            .unwrap();
    }
    // 新文件即使没有记录也发信号。
    let mut fresh = file();
    fresh.path = fresh.path.with_file_name("fresh.jsonl");
    writer
        .sender
        .send(WriteRequest::Usage {
            records: Vec::new(),
            file: fresh,
        })
        .unwrap();
    let signals = writer.signals.clone();
    writer.join().unwrap();

    assert_eq!(
        signals.iter().collect::<Vec<_>>(),
        [
            usage_signal([2]),
            usage_signal([2]),
            ChangeSignal::PricerApplied,
            usage_signal([2]),
            usage_signal([]),
            usage_signal([]),
        ]
    );
    let (requests, output, cost): (i64, i64, i64) = open_read_only(dir.db())
        .unwrap()
        .query_row(
            "SELECT requests, output, cost FROM daily_rollup",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((requests, output, cost), (1, 2, 2));
}

#[test]
fn pricer_applied_follows_prior_commit_and_only_changes_later_writes() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(3), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    writer
        .sender
        .send(usage(1, "2026-01-02T00:30:00Z", Ignore))
        .unwrap();
    writer
        .sender
        .send(WriteRequest::SetPricer(fixed_price(7)))
        .unwrap();
    writer
        .sender
        .send(usage(2, "2026-01-03T00:30:00Z", Ignore))
        .unwrap();
    expect(&writer, &usage_signal([2]));
    expect(&writer, &ChangeSignal::PricerApplied);
    let reader = open_read_only(dir.db()).unwrap();
    let prior: i64 = reader
        .query_row("SELECT cost FROM usage_events WHERE input = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(prior, 3);
    expect(&writer, &usage_signal([3]));
    let later: i64 = reader
        .query_row("SELECT cost FROM usage_events WHERE input = 2", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(later, 7);
    writer.join().unwrap();
}

#[test]
fn missing_or_different_zone_rebuilds_before_queued_usage() {
    for stored in [false, true] {
        let dir = TestDir::new();
        let mut db = open(dir.db()).unwrap();
        if stored {
            rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
        }
        write_usage(
            &mut db,
            &[(record(1, "2026-01-02T00:30:00Z"), Ignore)],
            UsageFile::State(&file()),
            &fixed_price(1),
            &TimeZone::UTC,
        )
        .unwrap();
        let tz = TimeZone::get("America/Los_Angeles").unwrap();
        let writer = spawn_writer(db, fixed_price(1), tz).unwrap();
        writer
            .sender
            .send(usage(2, "2026-01-03T00:30:00Z", Ignore))
            .unwrap();
        expect(&writer, &ChangeSignal::RollupRebuilt);
        expect(&writer, &usage_signal([2]));
        writer.join().unwrap();
        let reader = open_read_only(dir.db()).unwrap();
        let name: String = reader
            .query_row(
                "SELECT value FROM app_state WHERE key = 'rollup_tz'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(name, "America/Los_Angeles");
        let mut stmt = reader.prepare("SELECT day FROM daily_rollup").unwrap();
        let days = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<BTreeSet<_>, _>>()
            .unwrap();
        assert_eq!(
            days,
            BTreeSet::from(["2026-01-01".into(), "2026-01-02".into()])
        );
    }
}

#[test]
fn unnamed_zone_fails_at_spawn() {
    let db = Connection::open_in_memory().unwrap();
    let tz = TimeZone::fixed(jiff::tz::offset(1));
    assert!(matches!(
        spawn_writer(db, fixed_price(1), tz),
        Err(StoreError::UnnamedTimeZone)
    ));
}

#[test]
fn failed_request_stops_writer_without_a_success_signal() {
    let dir = TestDir::new();
    let db = open(dir.db()).unwrap();
    db.execute_batch("DROP TABLE profiles;").unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    writer
        .sender
        .send(WriteRequest::ProfileDelete { id: 1 })
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    // 已删去配置表，删除配置请求必定触发 SQLite 错误。
    assert!(matches!(writer.join(), Err(StoreError::Sqlite(_))));
}

fn account() -> Account {
    Account {
        id: 0,
        plugin_id: "example".into(),
        auto: false,
        label: "示例".into(),
        inputs: [("endpoint".into(), "https://example.com".into())].into(),
        secret_refs: [("key".into(), "pikatok-example-entry".into())].into(),
        refresh_secs: None,
        enabled: true,
        sort: 0,
    }
}

fn save_and_wait(writer: &WriterHandle, account: Account) -> i64 {
    writer
        .sender
        .send(WriteRequest::AccountSave(account))
        .unwrap();
    let ChangeSignal::AccountChanged { id } = writer.signals.recv_timeout(WAIT).unwrap() else {
        panic!("预期收到账户变更信号");
    };
    id
}

#[test]
fn account_read_write_and_repeated_requests() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    let reader = open_read_only(dir.db()).unwrap();
    let mut current = account();
    current.id = save_and_wait(&writer, current.clone());
    assert!(current.id > 0);
    assert_eq!(query_accounts(&reader).unwrap(), [current.clone()]);

    let second = Account {
        sort: -1,
        ..account()
    };
    let second = Account {
        id: save_and_wait(&writer, second.clone()),
        ..second
    };
    current.enabled = false;
    current.refresh_secs = Some(0);
    for _ in 0..2 {
        assert_eq!(save_and_wait(&writer, current.clone()), current.id);
    }
    assert_eq!(
        query_accounts(&reader).unwrap(),
        [second.clone(), current.clone()]
    );

    for _ in 0..2 {
        writer
            .sender
            .send(WriteRequest::AccountDelete { id: current.id })
            .unwrap();
        expect(&writer, &ChangeSignal::AccountChanged { id: current.id });
    }
    assert_eq!(query_accounts(&reader).unwrap(), [second]);
    writer.join().unwrap();
}

#[test]
fn deleted_max_account_id_is_not_reused() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);

    let deleted_id = save_and_wait(&writer, account());
    writer
        .sender
        .send(WriteRequest::AccountDelete { id: deleted_id })
        .unwrap();
    expect(&writer, &ChangeSignal::AccountChanged { id: deleted_id });

    let new_id = save_and_wait(&writer, account());
    assert_ne!(new_id, deleted_id);
    writer.join().unwrap();
}

#[test]
fn duplicate_auto_account_rejects_only_the_conflicting_write() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    let auto = Account {
        auto: true,
        ..account()
    };
    let id = save_and_wait(&writer, auto.clone());
    writer
        .sender
        .send(WriteRequest::AccountSave(Account {
            label: "重复创建".into(),
            ..auto.clone()
        }))
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        writer.join(),
        Err(StoreError::Sqlite(error)) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
    ));
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(query_accounts(&reader).unwrap(), [Account { id, ..auto }]);
}

#[test]
fn account_update_cannot_take_over_another_plugins_account() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    let original = account();
    let id = save_and_wait(&writer, original.clone());
    writer
        .sender
        .send(WriteRequest::AccountSave(Account {
            id,
            plugin_id: "another-example".into(),
            ..original.clone()
        }))
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        writer.join(),
        Err(StoreError::Sqlite(rusqlite::Error::QueryReturnedNoRows))
    ));
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(
        query_accounts(&reader).unwrap(),
        [Account { id, ..original }]
    );
}

#[test]
fn failed_account_delete_restores_snapshots_and_account() {
    let dir = TestDir::new();
    let db = open(dir.db()).unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    let original = account();
    let id = save_and_wait(&writer, original.clone());
    writer.join().unwrap();

    let db = open(dir.db()).unwrap();
    db.execute(
        "INSERT INTO quota_snapshots (account_id, item, ts, unit)
         VALUES (?1, 'example-window', 1000, 'percent')",
        [id],
    )
    .unwrap();
    db.execute(
        "INSERT INTO quota_state (account_id, fetched_at) VALUES (?1, 1000)",
        [id],
    )
    .unwrap();
    db.execute(
        "INSERT INTO alerts_sent (account_id, item, threshold, period)
         VALUES (?1, 'example-window', '80', 2000)",
        [id],
    )
    .unwrap();
    db.execute(
        "INSERT INTO app_state(key,value) VALUES (?1, '{}')",
        [crate::quota::observation_key(id)],
    )
    .unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_account_delete AFTER DELETE ON quota_accounts
         BEGIN SELECT RAISE(ABORT, 'example delete failed'); END;",
    )
    .unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    writer
        .sender
        .send(WriteRequest::AccountDelete { id })
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        writer.join(),
        Err(StoreError::Sqlite(error)) if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation)
    ));
    let db = open(dir.db()).unwrap();
    assert_eq!(query_accounts(&db).unwrap(), [Account { id, ..original }]);
    let dependent_counts = |db: &Connection| -> (i64, i64, i64) {
        db.query_row(
            "SELECT (SELECT COUNT(*) FROM quota_snapshots WHERE account_id = ?1),
                    (SELECT COUNT(*) FROM quota_state WHERE account_id = ?1),
                    (SELECT COUNT(*) FROM alerts_sent WHERE account_id = ?1)",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
    };
    assert_eq!(dependent_counts(&db), (1, 1, 1));
    let observation_exists = |db: &Connection| -> bool {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM app_state WHERE key=?1)",
            [crate::quota::observation_key(id)],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert!(observation_exists(&db));
    db.execute_batch("DROP TRIGGER reject_account_delete;")
        .unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    writer
        .sender
        .send(WriteRequest::AccountDelete { id })
        .unwrap();
    expect(&writer, &ChangeSignal::AccountChanged { id });
    writer.join().unwrap();
    let reader = open_read_only(dir.db()).unwrap();
    assert!(query_accounts(&reader).unwrap().is_empty());
    assert_eq!(dependent_counts(&reader), (0, 0, 0));
    assert!(!observation_exists(&reader));
}

#[test]
fn account_write_lock_conflict_rolls_back_and_can_be_retried() {
    let dir = TestDir::new();
    let mut locker = open(dir.db()).unwrap();
    rebuild_rollup(&mut locker, None, &TimeZone::UTC).unwrap();
    let db = open(dir.db()).unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    let lock = locker
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    writer
        .sender
        .send(WriteRequest::AccountSave(account()))
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        writer.join(),
        Err(StoreError::Sqlite(error)) if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
    ));
    let reader = open_read_only(dir.db()).unwrap();
    assert!(query_accounts(&reader).unwrap().is_empty());
    lock.commit().unwrap();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    let id = save_and_wait(&writer, account());
    assert_eq!(
        query_accounts(&reader).unwrap(),
        [Account { id, ..account() }]
    );
    writer.join().unwrap();
}

#[test]
fn passive_quota_reread_patch_clears_only_the_targeted_usage_digest() {
    let dir = TestDir::new();
    let db = open(dir.db()).unwrap();
    db.execute_batch(
        "INSERT INTO plugins (id, enabled, approved_digest, extra_roots, usage_digest, dedup_digest)
         VALUES
           ('example', 1, 'approved', '[]', 'usage', 'dedup'),
           ('another-example', 1, NULL, '[]', 'other-usage', 'other-dedup');",
    )
    .unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    for _ in 0..2 {
        writer
            .sender
            .send(WriteRequest::PluginState {
                id: "example".into(),
                patch: PluginPatch {
                    enabled: None,
                    approved_digest: None,
                    approved_access: None,
                    extra_roots: None,
                    usage_digest: Some(None),
                    dedup_digest: None,
                },
            })
            .unwrap();
        expect(
            &writer,
            &ChangeSignal::PluginChanged {
                id: "example".into(),
            },
        );
    }
    writer.join().unwrap();
    let reader = open_read_only(dir.db()).unwrap();
    let state: (bool, String, String, Option<String>, String) = reader
        .query_row(
            "SELECT enabled, approved_digest, extra_roots, usage_digest, dedup_digest
         FROM plugins WHERE id = 'example'",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        state,
        (true, "approved".into(), "[]".into(), None, "dedup".into())
    );
    let other: String = reader
        .query_row(
            "SELECT usage_digest FROM plugins WHERE id = 'another-example'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(other, "other-usage");
}

#[test]
fn cross_plugin_batch_rolls_back_without_a_success_signal() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    writer
        .sender
        .send(usage(1, "2026-01-02T00:30:00Z", Ignore))
        .unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    expect(&writer, &usage_signal([2]));
    let mut state = file();
    state.offset = 99;
    let ts = "2026-01-03T00:30:00Z";
    let mut foreign = record(3, ts);
    foreign.plugin_id = "other-plugin".into();
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(record(2, ts), Ignore), (foreign, Ignore)],
            file: state,
        })
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(writer.join(), Err(StoreError::FileScopeMismatch)));
    let reader = open_read_only(dir.db()).unwrap();
    let actual: (i64, i64, i64) = reader.query_row(
        "SELECT offset, (SELECT count(*) FROM usage_events), (SELECT sum(requests) FROM daily_rollup) FROM files",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).unwrap();
    assert_eq!(actual, (10, 1, 1));
}

#[test]
fn concurrent_write_conflict_is_returned_without_retry_or_signal() {
    let dir = TestDir::new();
    let mut other = open(dir.db()).unwrap();
    rebuild_rollup(&mut other, None, &TimeZone::UTC).unwrap();
    let db = open(dir.db()).unwrap();
    db.busy_timeout(Duration::ZERO).unwrap();
    let lock = other
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    writer
        .sender
        .send(usage(1, "2026-01-02T00:30:00Z", Ignore))
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(
        writer.join(),
        Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::DatabaseBusy
    ));
    lock.commit().unwrap();
    let count: i64 = other
        .query_row("SELECT count(*) FROM files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 0);
}

fn quota_window(used_ppm: u32) -> model::QuotaWindow {
    model::QuotaWindow {
        id: "weekly".into(),
        label: None,
        group: None,
        used_ppm,
        used: None,
        limit: None,
        unit: model::Unit::Percent,
        window_minutes: Some(10_080),
        resets_at: None,
    }
}

#[test]
fn passive_quota_batch_applies_every_report_in_read_order() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::RollupRebuilt
    );
    let account_id = save_and_wait(
        &writer,
        Account {
            auto: true,
            ..account()
        },
    );
    let report = |ms, ppm| {
        (
            vec![quota_window(ppm)],
            Timestamp::from_millisecond(ms).unwrap(),
        )
    };
    let send = |reports| {
        writer
            .sender
            .send(WriteRequest::PassiveQuota {
                plugin_id: account().plugin_id,
                reports,
            })
            .unwrap();
    };
    send(vec![
        report(100, 12),
        report(200, 12), // 与已存最新一条相同
        report(50, 13),  // 早于已存最新一条
        report(300, 14),
        report(300, 15), // 同一时间、不同值
        report(300, 15),
        report(400, 12),
        report(250, 16), // 末项被跳过，整批仍发信号
    ]);
    // 全部被跳过的批不发信号。
    send(vec![report(350, 17), report(500, 12)]);
    let signals = writer.signals.clone();
    writer.join().unwrap();
    assert_eq!(
        signals.try_recv(),
        Ok(ChangeSignal::QuotaChanged { account_id })
    );
    assert_eq!(
        signals.try_recv(),
        Err(crossbeam_channel::TryRecvError::Disconnected)
    );

    let reader = open_read_only(dir.db()).unwrap();
    let mut statement = reader
        .prepare("SELECT ts, used_ppm FROM quota_snapshots WHERE account_id = ?1 ORDER BY id")
        .unwrap();
    let rows: Vec<(i64, u32)> = statement
        .query_map([account_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows, [(100, 12), (300, 14), (300, 15), (400, 12)]);
}

#[test]
fn quota_snapshots_merge_and_prune_after_commit() {
    use crate::{query_quota_snapshots, query_quota_state};

    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::RollupRebuilt
    );
    let account_id = save_and_wait(
        &writer,
        Account {
            auto: true,
            ..account()
        },
    );
    let reader = open_read_only(dir.db()).unwrap();
    let at = |ms| Timestamp::from_millisecond(ms).unwrap();
    let passive = |ms, ppm| WriteRequest::PassiveQuota {
        plugin_id: account().plugin_id,
        reports: vec![(vec![quota_window(ppm)], at(ms))],
    };
    let send = |request| writer.sender.send(request).unwrap();
    send(passive(100, 12));
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::QuotaChanged { account_id }
    );
    assert_eq!(
        query_quota_snapshots(&reader, account_id).unwrap()[0].used_ppm,
        Some(12)
    );
    send(passive(200, 12));
    send(passive(50, 13));
    send(WriteRequest::QuotaResult {
        account_id,
        result: Ok(model::QuotaReport {
            plan: Some("example-plan".into()),
            windows: vec![model::QuotaWindow {
                group: Some("示例窗口组".into()),
                ..quota_window(20)
            }],
            balances: vec![model::Balance {
                id: "wallet".into(),
                label: None,
                amount: "1.25".parse().unwrap(),
                total: None,
                unit: model::Unit::Money(Currency::Usd),
            }],
            fetched_at: at(300),
        }),
    });
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::QuotaChanged { account_id }
    );
    let snapshots = query_quota_snapshots(&reader, account_id).unwrap();
    assert_eq!(snapshots.len(), 2);
    assert_eq!(snapshots[1].item, "balance:wallet");
    assert_eq!(snapshots[1].amount, Some("1.25".parse().unwrap()));
    assert_eq!(snapshots[1].unit, model::Unit::Money(Currency::Usd));
    assert_eq!(snapshots[0].used_ppm, Some(20));
    assert_eq!(snapshots[1].group, None);
    assert_eq!(snapshots[0].group.as_deref(), Some("示例窗口组"));

    send(WriteRequest::QuotaResult {
        account_id,
        result: Err((model::QuotaErrorKind::Network, "example failure".into())),
    });
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::QuotaChanged { account_id }
    );
    let failed = query_quota_state(&reader, account_id).unwrap().unwrap();
    assert_eq!(failed.fetched_at, Some(at(300)));
    assert_eq!(failed.plan.as_deref(), Some("example-plan"));
    assert_eq!(failed.error_kind, Some(model::QuotaErrorKind::Network));
    assert_eq!(failed.error_message.as_deref(), Some("example failure"));
    assert!(failed.error_at.is_some());

    let error_kinds = [
        (
            model::QuotaErrorKind::CredentialMissing,
            "credential_missing",
        ),
        (
            model::QuotaErrorKind::CredentialExpired,
            "credential_expired",
        ),
        (
            model::QuotaErrorKind::CredentialRejected,
            "credential_rejected",
        ),
        (model::QuotaErrorKind::RateLimited, "rate_limited"),
        (model::QuotaErrorKind::HostNotAllowed, "host_not_allowed"),
        (model::QuotaErrorKind::Network, "network"),
        (model::QuotaErrorKind::HttpStatus, "http_status"),
        (model::QuotaErrorKind::Rejected, "rejected"),
        (model::QuotaErrorKind::BadInput, "bad_input"),
        (model::QuotaErrorKind::BadResponse, "bad_response"),
        (model::QuotaErrorKind::ProgramMissing, "program_missing"),
        (model::QuotaErrorKind::ProgramFailed, "program_failed"),
    ];
    for (kind, identifier) in error_kinds {
        send(WriteRequest::QuotaResult {
            account_id,
            result: Err((kind, "example failure".into())),
        });
        assert_eq!(
            writer.signals.recv_timeout(WAIT).unwrap(),
            ChangeSignal::QuotaChanged { account_id }
        );
        let state = query_quota_state(&reader, account_id).unwrap().unwrap();
        assert_eq!(state.error_kind, Some(kind));
        let stored: String = reader
            .query_row(
                "SELECT error_kind FROM quota_state WHERE account_id = ?1",
                [account_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(stored, identifier);
    }

    assert_eq!(
        query_quota_snapshots(&reader, account_id).unwrap(),
        snapshots
    );

    let count = || {
        reader
            .query_row("SELECT count(*) FROM quota_snapshots", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(count(), 3);
    send(WriteRequest::PruneSnapshots { before: at(300) });
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::SnapshotsPruned
    );
    assert_eq!(count(), 2);
    assert_eq!(
        query_quota_snapshots(&reader, account_id).unwrap(),
        snapshots
    );
    writer.join().unwrap();
}

#[test]
fn current_quota_items_keep_report_order_without_erasing_passive_windows_or_history() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    db.execute_batch(
        "INSERT INTO quota_accounts(id,plugin_id,auto,label,inputs,secret_refs,enabled,sort)
        VALUES (1,'sample',1,'sample','{}','{}',1,0)",
    )
    .unwrap();
    let window = |id: &str| model::QuotaWindow {
        id: id.into(),
        ..quota_window(10)
    };
    let report = |ids: &[&str], balance: bool, ms| model::QuotaReport {
        windows: ids.iter().map(|id| window(id)).collect(),
        balances: if balance {
            vec![model::Balance {
                id: "credits".into(),
                label: None,
                amount: "12".parse().unwrap(),
                total: None,
                unit: model::Unit::Credits,
            }]
        } else {
            vec![]
        },
        plan: None,
        fetched_at: Timestamp::from_millisecond(ms).unwrap(),
    };
    let items = |db: &Connection| {
        crate::query_quota_snapshots(db, 1)
            .unwrap()
            .into_iter()
            .map(|s| s.item)
            .collect::<Vec<_>>()
    };
    crate::quota::passive_quota(
        &mut db,
        "sample",
        vec![(vec![window("z"), window("a")], Timestamp::UNIX_EPOCH)],
    )
    .unwrap();
    assert!(crate::query_quota_state(&db, 1).unwrap().is_none());
    assert_eq!(items(&db), ["z", "a"]);
    crate::quota::quota_result(&mut db, 1, Ok(report(&["y", "b", "z"], true, 10))).unwrap();
    assert_eq!(items(&db), ["y", "b", "z", "balance:credits", "a"]);
    crate::quota::quota_result(&mut db, 1, Ok(report(&["b", "y"], false, 20))).unwrap();
    assert_eq!(items(&db), ["b", "y", "z", "a"]);
    crate::quota::quota_result(
        &mut db,
        1,
        Err((model::QuotaErrorKind::Network, "test".into())),
    )
    .unwrap();
    assert_eq!(items(&db), ["b", "y", "z", "a"]);
    crate::quota::quota_result(&mut db, 1, Ok(report(&["y"], true, 5))).unwrap();
    assert_eq!(items(&db), ["b", "y", "z", "a"]);
    crate::quota::quota_result(&mut db, 1, Ok(report(&[], false, 30))).unwrap();
    assert_eq!(items(&db), ["z", "a"]);
    let history: i64 = db
        .query_row(
            "SELECT count(*) FROM quota_snapshots WHERE account_id = 1 AND item='balance:credits'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(history, 1);
}

#[test]
fn quota_observation_rejects_late_updates_and_preserves_order_in_both_directions() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    db.execute_batch(
        "INSERT INTO quota_accounts(id,plugin_id,auto,label,inputs,secret_refs,enabled,sort)
         VALUES (1,'sample',1,'sample','{}','{}',1,0)",
    )
    .unwrap();
    let at = |ms| Timestamp::from_millisecond(ms).unwrap();
    let window = |id: &str, used_ppm| model::QuotaWindow {
        id: id.into(),
        ..quota_window(used_ppm)
    };
    let passive = |db: &mut Connection, ms, ids: &[&str], used_ppm| {
        crate::quota::passive_quota(
            db,
            "sample",
            vec![(ids.iter().map(|id| window(id, used_ppm)).collect(), at(ms))],
        )
        .unwrap()
    };
    let active = |db: &mut Connection, ms, ids: &[&str], used_ppm| {
        crate::quota::apply_quota_result(
            db,
            1,
            Ok(model::QuotaReport {
                plan: None,
                windows: ids.iter().map(|id| window(id, used_ppm)).collect(),
                balances: Vec::new(),
                fetched_at: at(ms),
            }),
        )
        .unwrap()
    };
    let current = |db: &Connection| {
        crate::query_quota_snapshots(db, 1)
            .unwrap()
            .into_iter()
            .map(|s| (s.item, s.used_ppm.unwrap()))
            .collect::<Vec<_>>()
    };
    let expected = |ids: &[&str], used| {
        ids.iter()
            .map(|id| ((*id).to_owned(), used))
            .collect::<Vec<_>>()
    };
    assert_eq!(passive(&mut db, 100, &["a", "b", "c"], 200_000), Some(1));
    assert_eq!(passive(&mut db, 300, &["a", "b", "c"], 200_000), None);
    assert_eq!(passive(&mut db, 200, &["a", "c"], 800_000), None);
    assert_eq!(current(&db), expected(&["a", "b", "c"], 200_000));
    // 被动的同值新观测拒绝旧主动值，提醒也不能使用这条旧记录。
    let (_, report) = active(&mut db, 250, &["a"], 800_000);
    assert!(report.unwrap().windows.is_empty());
    assert_eq!(current(&db), expected(&["a", "b", "c"], 200_000));
    // 新主动同值更新同一水位，拒绝随后到达的旧被动值。
    let (_, report) = active(&mut db, 500, &["a"], 200_000);
    assert_eq!(report.unwrap().windows[0].used_ppm, 200_000);
    assert_eq!(passive(&mut db, 400, &["a"], 800_000), None);
    assert_eq!(current(&db), expected(&["a", "b", "c"], 200_000));
    assert_eq!(active(&mut db, 499, &[], 0), (false, None));
    let count: i64 = db
        .query_row("SELECT count(*) FROM quota_snapshots", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 3);
    drop(db);
    let mut db = open(dir.db()).unwrap();
    assert_eq!(passive(&mut db, 499, &["a"], 800_000), None);
    // 新报告可只重排，不需要历史值变化。
    assert_eq!(passive(&mut db, 600, &["c", "b"], 200_000), Some(1));
    assert_eq!(current(&db), expected(&["a", "c", "b"], 200_000));
}

#[test]
fn first_unchanged_passive_observation_initializes_v17_state() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    db.execute_batch(
        "INSERT INTO quota_accounts(id,plugin_id,auto,label,inputs,secret_refs,enabled,sort)
         VALUES (1,'sample',1,'sample','{}','{}',1,0)",
    )
    .unwrap();
    let window = quota_window(20);
    // 先通过无状态的旧历史模拟同一份已读报告。
    crate::quota::passive_quota(
        &mut db,
        "sample",
        vec![(vec![window.clone()], Timestamp::UNIX_EPOCH)],
    )
    .unwrap();
    db.execute("DELETE FROM app_state WHERE key='quota_observation:1'", [])
        .unwrap();
    assert_eq!(
        crate::quota::passive_quota(
            &mut db,
            "sample",
            vec![(vec![window], Timestamp::from_millisecond(300).unwrap())]
        )
        .unwrap(),
        None
    );
    let json: String = db
        .query_row(
            "SELECT value FROM app_state WHERE key='quota_observation:1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let state: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(state["active_items"], serde_json::Value::Null);
    assert_eq!(
        state["observed_at"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap(),
        300
    );
    assert_eq!(crate::query_quota_snapshots(&db, 1).unwrap().len(), 1);
}

#[test]
fn older_passive_report_cannot_reorder_disjoint_known_items() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    db.execute_batch(
        "INSERT INTO quota_accounts(id,plugin_id,auto,label,inputs,secret_refs,enabled,sort)
         VALUES (1,'sample',1,'sample','{}','{}',1,0)",
    )
    .unwrap();
    let write = |db: &mut Connection, ms, ids: &[&str], used_ppm| {
        crate::quota::passive_quota(
            db,
            "sample",
            vec![(
                ids.iter()
                    .map(|id| model::QuotaWindow {
                        id: (*id).to_owned(),
                        ..quota_window(used_ppm)
                    })
                    .collect(),
                Timestamp::from_millisecond(ms).unwrap(),
            )],
        )
        .unwrap()
    };
    let current = |db: &Connection| {
        crate::query_quota_snapshots(db, 1)
            .unwrap()
            .into_iter()
            .map(|s| (s.item, s.used_ppm.unwrap()))
            .collect::<Vec<_>>()
    };
    let expected = |values: &[(&str, u32)]| {
        values
            .iter()
            .map(|(id, used)| ((*id).to_owned(), *used))
            .collect::<Vec<_>>()
    };
    assert_eq!(write(&mut db, 100, &["a", "b", "c"], 10), Some(1));
    assert_eq!(write(&mut db, 300, &["b", "d"], 20), Some(1));
    // 模拟旧版观测键没有报告级时间，读取兼容并恢复可推导的水位。
    db.execute(
        "UPDATE app_state SET value=json_remove(value, '$.passive_order_at') WHERE key='quota_observation:1'",
        [],
    ).unwrap();
    drop(db);
    let mut db = open(dir.db()).unwrap();
    assert_eq!(write(&mut db, 200, &["c", "a"], 30), Some(1));
    assert_eq!(
        current(&db),
        expected(&[("a", 30), ("b", 20), ("d", 20), ("c", 30)])
    );
    // 旧报告中新项目只追加；同毫秒的有效报告依提交顺序允许重排。
    assert_eq!(write(&mut db, 250, &["c", "e", "a"], 40), Some(1));
    assert_eq!(
        current(&db),
        expected(&[("a", 40), ("b", 20), ("d", 20), ("c", 40), ("e", 40)])
    );
    assert_eq!(write(&mut db, 300, &["c", "a"], 40), Some(1));
    assert_eq!(
        current(&db),
        expected(&[("c", 40), ("a", 40), ("b", 20), ("d", 20), ("e", 40)])
    );
}

#[test]
fn quota_observation_rejects_a_report_older_than_snapshots_written_after_downgrade() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    db.execute_batch(
        "INSERT INTO quota_accounts(id,plugin_id,auto,label,inputs,secret_refs,enabled,sort)
         VALUES (1,'sample',1,'sample','{}','{}',1,0)",
    )
    .unwrap();
    let at = |ms| Timestamp::from_millisecond(ms).unwrap();
    let window = quota_window(100_000);
    crate::quota::passive_quota(&mut db, "sample", vec![(vec![window.clone()], at(100))]).unwrap();
    // 模拟旧版本写入变化后的值，不知道 app_state 中的观测键。
    db.execute(
        "INSERT INTO quota_snapshots(account_id,item,ts,used_ppm,unit)
         VALUES (1,?1,300,200000,'percent')",
        [&window.id],
    )
    .unwrap();
    drop(db);
    let mut db = open(dir.db()).unwrap();
    let report = |ms, used_ppm| model::QuotaReport {
        plan: None,
        windows: vec![model::QuotaWindow {
            used_ppm,
            ..window.clone()
        }],
        balances: vec![],
        fetched_at: at(ms),
    };
    let (_, alert) =
        crate::quota::apply_quota_result(&mut db, 1, Ok(report(200, 900_000))).unwrap();
    assert!(alert.unwrap().windows.is_empty());
    assert_eq!(
        crate::query_quota_snapshots(&db, 1).unwrap()[0].used_ppm,
        Some(200_000)
    );
    // 新版再收到正常观测后恢复维护水位，旧被动报告不能覆盖它。
    let (_, alert) =
        crate::quota::apply_quota_result(&mut db, 1, Ok(report(500, 300_000))).unwrap();
    assert_eq!(alert.unwrap().windows[0].used_ppm, 300_000);
    assert_eq!(
        crate::quota::passive_quota(
            &mut db,
            "sample",
            vec![(report(400, 900_000).windows, at(400))]
        )
        .unwrap(),
        None
    );
    assert_eq!(
        crate::query_quota_snapshots(&db, 1).unwrap()[0].used_ppm,
        Some(300_000)
    );
}

#[test]
fn quota_alert_receipt_is_committed_and_excludes_late_active_values() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let account_id = crate::accounts::save_account(
        &mut db,
        &Account {
            auto: true,
            ..account()
        },
    )
    .unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    writer
        .sender
        .send(WriteRequest::PassiveQuota {
            plugin_id: account().plugin_id,
            reports: vec![(
                vec![quota_window(100_000)],
                Timestamp::from_millisecond(300).unwrap(),
            )],
        })
        .unwrap();
    expect(&writer, &ChangeSignal::QuotaChanged { account_id });
    let (committed, receipt) = std::sync::mpsc::channel();
    writer
        .sender
        .send(WriteRequest::QuotaResultForAlert {
            account_id,
            report: model::QuotaReport {
                windows: vec![quota_window(900_000)],
                balances: vec![],
                plan: None,
                fetched_at: Timestamp::from_millisecond(200).unwrap(),
            },
            committed,
        })
        .unwrap();
    let report = receipt.recv_timeout(WAIT).unwrap().unwrap();
    assert!(report.windows.is_empty());
    let db = open_read_only(dir.db()).unwrap();
    assert_eq!(
        crate::query_quota_snapshots(&db, account_id).unwrap()[0].used_ppm,
        Some(100_000)
    );
    assert_eq!(
        crate::query_quota_state(&db, account_id)
            .unwrap()
            .unwrap()
            .fetched_at,
        Some(Timestamp::from_millisecond(200).unwrap())
    );
    expect(&writer, &ChangeSignal::QuotaChanged { account_id });
    writer.join().unwrap();
}

#[test]
fn unknown_quota_error_kind_is_invalid_stored_value() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let account_id = crate::accounts::save_account(&mut db, &account()).unwrap();
    db.execute(
        "INSERT INTO quota_state (account_id, error_kind) VALUES (?1, 'future_kind')",
        [account_id],
    )
    .unwrap();

    assert!(matches!(
        crate::query_quota_state(&db, account_id),
        Err(StoreError::InvalidStoredValue("error_kind"))
    ));
}

#[test]
fn alerts_deduplicate_and_clear_by_full_primary_key() {
    use std::collections::HashSet;

    use crate::query_alert_sent;

    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::RollupRebuilt
    );
    let account_id = save_and_wait(&writer, account());
    let reader = open_read_only(dir.db()).unwrap();
    let send = |request| writer.sender.send(request).unwrap();
    let set = |period| WriteRequest::AlertSet {
        account_id,
        item: "weekly".into(),
        threshold: "80".into(),
        period,
    };
    let clear = |period| WriteRequest::AlertClear {
        account_id,
        item: "weekly".into(),
        threshold: "80".into(),
        period,
    };
    send(set(100));
    send(set(100));
    send(set(200));
    send(set(0));
    send(clear(0));
    send(clear(100));
    send(clear(999));
    for _ in 0..5 {
        assert_eq!(
            writer.signals.recv_timeout(WAIT).unwrap(),
            ChangeSignal::AlertsChanged { account_id }
        );
    }
    assert_eq!(
        query_alert_sent(&reader, account_id).unwrap(),
        HashSet::from([("weekly".into(), "80".into(), 200)])
    );
    send(set(0));
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::AlertsChanged { account_id }
    );
    assert_eq!(
        query_alert_sent(&reader, account_id).unwrap(),
        HashSet::from([
            ("weekly".into(), "80".into(), 0),
            ("weekly".into(), "80".into(), 200),
        ])
    );
    assert!(writer.signals.try_recv().is_err());
    writer.join().unwrap();
}

#[test]
fn quota_result_rolls_back_snapshots_when_state_write_fails() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let account_id = crate::accounts::save_account(&mut db, &account()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_quota_state BEFORE INSERT ON quota_state
         BEGIN SELECT RAISE(ABORT, 'example failure'); END;",
    )
    .unwrap();
    let writer = spawn_writer(db, fixed_price(1), TimeZone::UTC).unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::RollupRebuilt
    );
    let signals = writer.signals.clone();
    let (committed, receipt) = std::sync::mpsc::channel();
    writer
        .sender
        .send(WriteRequest::QuotaResultForAlert {
            account_id,
            report: model::QuotaReport {
                plan: None,
                windows: vec![model::QuotaWindow {
                    group: Some("示例窗口组".into()),
                    ..quota_window(20)
                }],
                balances: Vec::new(),
                fetched_at: Timestamp::UNIX_EPOCH,
            },
            committed,
        })
        .unwrap();
    assert_eq!(
        receipt.recv_timeout(WAIT),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(matches!(writer.join(), Err(StoreError::Sqlite(_))));
    assert_eq!(
        signals.try_recv(),
        Err(crossbeam_channel::TryRecvError::Disconnected)
    );
    let reader = open_read_only(dir.db()).unwrap();
    let state_exists: bool = reader
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM app_state WHERE key = ?1)",
            [crate::quota::observation_key(account_id)],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!state_exists);
    assert!(
        crate::query_quota_snapshots(&reader, account_id)
            .unwrap()
            .is_empty()
    );
    assert!(
        crate::query_quota_state(&reader, account_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn writes_for_a_deleted_account_are_discarded() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    // 先建保留的账户，避免它复用被删账户的 id。
    let kept = save_and_wait(&writer, account());
    let auto = Account {
        auto: true,
        plugin_id: "removed-example".into(),
        ..account()
    };
    let deleted = save_and_wait(&writer, auto.clone());
    let send = |request| writer.sender.send(request).unwrap();
    send(WriteRequest::AccountDelete { id: deleted });
    expect(&writer, &ChangeSignal::AccountChanged { id: deleted });

    send(WriteRequest::QuotaResult {
        account_id: deleted,
        result: Ok(model::QuotaReport {
            plan: None,
            windows: vec![model::QuotaWindow {
                group: Some("示例窗口组".into()),
                ..quota_window(20)
            }],
            balances: Vec::new(),
            fetched_at: Timestamp::UNIX_EPOCH,
        }),
    });
    send(WriteRequest::QuotaResult {
        account_id: deleted,
        result: Err((model::QuotaErrorKind::Network, "example failure".into())),
    });
    send(WriteRequest::PassiveQuota {
        plugin_id: auto.plugin_id,
        reports: vec![(vec![quota_window(30)], Timestamp::UNIX_EPOCH)],
    });
    let set = |account_id| WriteRequest::AlertSet {
        account_id,
        item: "weekly".into(),
        threshold: "80".into(),
        period: 0,
    };
    send(set(deleted));
    send(WriteRequest::AlertClear {
        account_id: deleted,
        item: "weekly".into(),
        threshold: "80".into(),
        period: 0,
    });
    send(set(kept));
    expect(&writer, &ChangeSignal::AlertsChanged { account_id: kept });
    let signals = writer.signals.clone();
    writer.join().unwrap();
    assert_eq!(
        signals.try_recv(),
        Err(crossbeam_channel::TryRecvError::Disconnected)
    );

    let reader = open_read_only(dir.db()).unwrap();
    let counts: (i64, i64, i64) = reader
        .query_row(
            "SELECT (SELECT COUNT(*) FROM quota_snapshots),
                    (SELECT COUNT(*) FROM quota_state),
                    (SELECT COUNT(*) FROM alerts_sent)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(counts, (0, 0, 1));
}

#[test]
fn coalesced_usage_batches_commit_records_rollup_and_files_atomically() {
    let dir = TestDir::new();
    let db = open(dir.db()).unwrap();
    let writer = spawn_writer(db, fixed_price(10), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);

    let mut f1 = file();
    f1.path = dir.0.join("batch-1.jsonl");
    let mut f2 = file();
    f2.path = dir.0.join("batch-2.jsonl");

    // 同一批次内包含 Ignore / Replace / Max 重复，再紧跟另一文件批次，写线程可合并进同一事务。
    let mut r_max_1 = record(1, "2026-01-02T01:00:00Z");
    r_max_1.tokens.input = 10;
    r_max_1.tokens.output = 5;
    let mut r_max_2 = record(1, "2026-01-02T01:00:00Z");
    r_max_2.tokens.input = 3;
    r_max_2.tokens.output = 20;

    let mut r_rep_1 = record(2, "2026-01-02T02:00:00Z");
    r_rep_1.tokens.input = 50;
    let mut r_rep_2 = record(2, "2026-01-02T02:00:00Z");
    r_rep_2.tokens.input = 7;

    let mut r_ign_1 = record(3, "2026-01-03T02:00:00Z");
    r_ign_1.tokens.input = 11;
    let mut r_ign_2 = record(3, "2026-01-03T02:00:00Z");
    r_ign_2.tokens.input = 99;

    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![
                (r_max_1, DuplicatePolicy::Max),
                (r_max_2, DuplicatePolicy::Max),
                (r_rep_1, DuplicatePolicy::Replace),
                (r_rep_2, DuplicatePolicy::Replace),
                (r_ign_1, DuplicatePolicy::Ignore),
                (r_ign_2, DuplicatePolicy::Ignore),
            ],
            file: f1,
        })
        .unwrap();
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(record(4, "2026-01-03T03:00:00Z"), DuplicatePolicy::Ignore)],
            file: f2,
        })
        .unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    writer.sender.send(WriteRequest::ImportFence(tx)).unwrap();
    rx.recv_timeout(WAIT).unwrap();
    writer.join().unwrap();

    let reader = open_read_only(dir.db()).unwrap();
    let totals: (i64, i64, i64) = reader
        .query_row(
            "SELECT COUNT(*), SUM(input), SUM(output) FROM usage_events",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    // input: 10 (max) + 7 (replace) + 11 (ignore) + 4 (f2) = 32
    // output: 20 (max) + 1 + 1 + 1 = 23
    assert_eq!(totals, (4, 32, 23));

    let rollup: (i64, i64, i64, i64) = reader
        .query_row(
            "SELECT SUM(requests), SUM(input), SUM(output), SUM(cost) FROM daily_rollup",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(rollup, (4, 32, 23, 40));

    let files_count: i64 = reader
        .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
        .unwrap();
    assert_eq!(files_count, 2);
}

#[test]
fn update_notice_survives_restart_until_removed() {
    let dir = TestDir::new();
    let read = || crate::query_update_notice(&open_read_only(dir.db()).unwrap()).unwrap();
    let start = || spawn_writer(open(dir.db()).unwrap(), fixed_price(1), TimeZone::UTC).unwrap();
    let writer = start();
    assert_eq!(read(), None);
    writer.update_notice.send(Some("1.0".into())).unwrap();
    writer.join().unwrap();
    assert_eq!(read().as_deref(), Some("1.0"));
    let writer = start();
    writer.update_notice.send(Some("1.1".into())).unwrap();
    writer.join().unwrap();
    assert_eq!(read().as_deref(), Some("1.1"));
    let writer = start();
    writer.update_notice.send(None).unwrap();
    writer.join().unwrap();
    assert_eq!(read(), None);
}

#[test]
fn request_timing_writer_signals_real_changes_without_repricing() {
    let dir = TestDir::new();
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed_price(3), TimeZone::UTC).unwrap();
    expect(&writer, &ChangeSignal::RollupRebuilt);
    writer
        .sender
        .send(usage(1, "2026-01-02T00:30:00Z", Ignore))
        .unwrap();
    expect(&writer, &usage_signal([2]));
    writer
        .sender
        .send(WriteRequest::SetPricer(fixed_price(99)))
        .unwrap();
    expect(&writer, &ChangeSignal::PricerApplied);
    let mut source = file();
    source.stream_id = "independent-timing".into();
    source.path.set_file_name("timing.sqlite");
    let sample = model::RequestTiming {
        plugin_id: "example".into(),
        dedup: record(1, "2026-01-02T00:30:00Z").dedup,
        duration_ms: 1000,
        first_token_ms: Some(100),
    };
    for _ in 0..2 {
        writer
            .sender
            .send(WriteRequest::RequestTiming {
                timings: vec![sample.clone()],
                file: source.clone(),
            })
            .unwrap();
    }
    expect(&writer, &usage_signal([2]));
    let (done, finished) = std::sync::mpsc::channel();
    writer.sender.send(WriteRequest::ImportFence(done)).unwrap();
    finished.recv_timeout(WAIT).unwrap();
    assert!(writer.signals.try_recv().is_err());
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(
        reader
            .query_row(
                "SELECT cost,duration_ms,first_token_ms FROM usage_events",
                [],
                |row| Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?
                ))
            )
            .unwrap(),
        (3, 1000, 100)
    );
    writer.join().unwrap();
}
