use std::{
    collections::BTreeSet,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crossbeam_channel::RecvTimeoutError;
use jiff::{
    Timestamp,
    civil::{Date, date},
    tz::TimeZone,
};
use model::{
    Currency,
    DuplicatePolicy::{Ignore, Replace},
    FileState, Granularity, Money, Priced, Pricer, PricingStatus, ServiceTier, TokenCounts,
    UsageRecord, WriteRequest, dedup_key,
};
use rusqlite::{Connection, OptionalExtension, types::Value};
use serde_json::json;

use crate::{
    ChangeSignal, MIGRATIONS, UsageFile, WriteStats, open, open_read_only, rebuild_rollup,
    reset_file, spawn_writer,
    write::{purge, write_usage_batch},
    write_usage,
};

const WAIT: Duration = Duration::from_secs(5);
const ROLLUP: &str = "SELECT * FROM daily_rollup
     ORDER BY day, plugin_id, model, project_id, status, tier, currency";
const EVENTS: &str = "SELECT dedup, ts, input, cost, status FROM usage_events ORDER BY dedup";

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-purge-{}-{time}-{}",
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
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn memory_db() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(MIGRATIONS[0]).unwrap();
    db.execute_batch(MIGRATIONS[5]).unwrap();
    db.execute_batch(MIGRATIONS[7]).unwrap();
    db.execute_batch(MIGRATIONS[8]).unwrap();
    db.execute_batch(MIGRATIONS[9]).unwrap();
    db.execute_batch(MIGRATIONS[10]).unwrap();
    db.execute_batch(MIGRATIONS[15]).unwrap();
    db.execute_batch(MIGRATIONS[16]).unwrap();
    db.execute_batch(MIGRATIONS[17]).unwrap();
    db.pragma_update(None, "foreign_keys", true).unwrap();
    db
}

fn file() -> FileState {
    FileState {
        plugin_id: "example".into(),
        stream_id: "example-stream".into(),
        path: if cfg!(windows) {
            PathBuf::from(r"C:\example\source.json")
        } else {
            PathBuf::from("/example/source.json")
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

fn priced() -> Priced {
    Priced {
        status: PricingStatus::Priced,
        price_model: Some("example-price".into()),
        price_from: Some(date(2025, 1, 1).try_into().unwrap()),
        tier: Some(0),
        cost: Some(Money {
            nano: 10,
            currency: Currency::Usd,
        }),
    }
}

fn fixed_price() -> Pricer {
    Arc::new(|_| priced())
}

fn counting_price(calls: Arc<AtomicUsize>) -> Pricer {
    Arc::new(move |_| {
        calls.fetch_add(1, Ordering::Relaxed);
        priced()
    })
}

fn usage(record: UsageRecord) -> WriteRequest {
    WriteRequest::Usage {
        records: vec![(record, Ignore)],
        file: file(),
    }
}

fn usage_signal(days: &[Date]) -> ChangeSignal {
    ChangeSignal::Usage {
        plugin_id: "example".into(),
        days: days.iter().copied().collect(),
    }
}

fn write_records(db: &mut Connection, records: &[UsageRecord], tz: &TimeZone) -> WriteStats {
    let batch: Vec<_> = records
        .iter()
        .map(|record| (record.clone(), Ignore))
        .collect();
    write_usage(db, &batch, UsageFile::State(&file()), &fixed_price(), tz).unwrap()
}

fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

fn stored_cutoff(db: &Connection) -> Option<String> {
    db.query_row(
        "SELECT value FROM app_state WHERE key = 'purge_before'",
        [],
        |row| row.get(0),
    )
    .optional()
    .unwrap()
}

fn daily(db: &Connection) -> Vec<(String, i64, i64)> {
    db.prepare("SELECT day, sum(requests), sum(cost) FROM daily_rollup GROUP BY day ORDER BY day")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn rows(db: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut query = db.prepare(sql).unwrap();
    let width = query.column_count();
    let mut rows = query.query([]).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        out.push(
            (0..width)
                .map(|index| row.get::<_, Value>(index).unwrap())
                .collect(),
        );
    }
    out
}

/// 以整库重建作为独立依据，核对增量维护的汇总与请求一致。
fn assert_rollup_matches_requests(db: &mut Connection, tz: &TimeZone) {
    let maintained = rows(db, ROLLUP);
    rebuild_rollup(db, None, tz).unwrap();
    assert_eq!(rows(db, ROLLUP), maintained);
}

#[test]
fn purge_removes_requests_before_local_date_and_rebuilds_their_days() {
    let mut db = memory_db();
    let tz = TimeZone::get("America/Los_Angeles").unwrap();
    // 洛杉矶本地日期依次为 01-01、01-02、01-02（UTC 已是 01-03）、01-03、01-04。
    write_records(
        &mut db,
        &[
            record(1, "2026-01-01T12:00:00Z"),
            record(2, "2026-01-02T12:00:00Z"),
            record(3, "2026-01-03T04:00:00Z"),
            record(4, "2026-01-03T12:00:00Z"),
            record(5, "2026-01-04T12:00:00Z"),
        ],
        &tz,
    );
    assert_eq!(daily(&db).len(), 4);

    let affected = purge(&mut db, date(2026, 1, 3), &tz).unwrap();
    assert_eq!(
        affected,
        BTreeSet::from([date(2026, 1, 1), date(2026, 1, 2)])
    );
    assert_eq!(count(&db, "usage_events"), 2);
    assert_eq!(
        daily(&db),
        vec![
            ("2026-01-03".to_string(), 1, 10),
            ("2026-01-04".to_string(), 1, 10),
        ]
    );
    assert_rollup_matches_requests(&mut db, &tz);
}

#[test]
fn purge_before_is_recorded_monotonically_and_never_moves_back() {
    let mut db = memory_db();
    let tz = TimeZone::UTC;
    assert!(purge(&mut db, date(2026, 1, 5), &tz).unwrap().is_empty());
    assert_eq!(stored_cutoff(&db).as_deref(), Some("2026-01-05"));

    assert!(purge(&mut db, date(2026, 1, 3), &tz).unwrap().is_empty());
    assert_eq!(stored_cutoff(&db).as_deref(), Some("2026-01-05"));
    // 较早的清理不会重新打开 01-03 至 01-04 的入库窗口。
    let stats = write_records(&mut db, &[record(1, "2026-01-04T00:30:00Z")], &tz);
    assert_eq!((stats.purged, stats.inserted), (1, 0));
    assert_eq!(count(&db, "usage_events"), 0);

    purge(&mut db, date(2026, 1, 7), &tz).unwrap();
    assert_eq!(stored_cutoff(&db).as_deref(), Some("2026-01-07"));
}

#[test]
fn requests_before_cutoff_are_dropped_before_pricing_and_counted() {
    let mut db = memory_db();
    let tz = TimeZone::get("America/Los_Angeles").unwrap();
    purge(&mut db, date(2026, 1, 3), &tz).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut state = file();
    state.offset = 77;
    let batch = [
        record(1, "2026-01-01T12:00:00Z"),
        record(2, "2026-01-02T12:00:00Z"),
        // UTC 日期已是 01-03，本地日期仍为 01-02。
        record(3, "2026-01-03T04:00:00Z"),
        record(4, "2026-01-03T12:00:00Z"),
        record(4, "2026-01-03T12:00:00Z"),
        record(5, "2026-01-04T12:00:00Z"),
    ]
    .map(|record| (record, Ignore));
    let stats = write_usage(
        &mut db,
        &batch,
        UsageFile::State(&state),
        &counting_price(calls.clone()),
        &tz,
    )
    .unwrap();
    assert_eq!(
        stats,
        WriteStats {
            inserted: 2,
            ignored: 1,
            purged: 3,
            affected_days: BTreeSet::from([date(2026, 1, 3), date(2026, 1, 4)]),
            ..WriteStats::default()
        }
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    let offset: i64 = db
        .query_row("SELECT offset FROM files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(offset, 77);
    assert_eq!(count(&db, "usage_events"), 2);
    assert_eq!(
        daily(&db),
        vec![
            ("2026-01-03".to_string(), 1, 10),
            ("2026-01-04".to_string(), 1, 10),
        ]
    );
    assert_rollup_matches_requests(&mut db, &tz);
}

#[test]
fn whole_file_reread_does_not_restore_purged_requests() {
    let mut db = memory_db();
    let tz = TimeZone::UTC;
    let source = [
        record(1, "2026-01-02T12:00:00Z"),
        record(2, "2026-01-04T12:00:00Z"),
    ];
    write_records(&mut db, &source, &tz);
    purge(&mut db, date(2026, 1, 3), &tz).unwrap();
    assert_eq!(count(&db, "usage_events"), 1);

    // 整体重读：先按 ResetFile 清空该文件的请求与读取状态，再写入同样的记录。
    let state = file();
    reset_file(
        &mut db,
        &state.plugin_id,
        &state.stream_id,
        &state.path,
        &tz,
    )
    .unwrap();
    let stats = write_records(&mut db, &source, &tz);
    assert_eq!((stats.purged, stats.inserted), (1, 1));
    assert_eq!(count(&db, "usage_events"), 1);

    // 不经 ResetFile 的重复写入同样不恢复已清理的请求。
    let stats = write_records(&mut db, &source, &tz);
    assert_eq!((stats.purged, stats.ignored), (1, 1));
    assert_eq!(daily(&db), vec![("2026-01-04".to_string(), 1, 10)]);
    assert_rollup_matches_requests(&mut db, &tz);
}

#[test]
fn bulk_import_drops_and_counts_requests_before_cutoff_like_normal_mode() {
    let batch = [
        (record(1, "2026-01-02T12:00:00Z"), Ignore),
        (record(2, "2026-01-03T12:00:00Z"), Replace),
        (record(3, "2026-01-03T13:00:00Z"), Ignore),
        (record(2, "2026-01-03T12:00:00Z"), Replace),
        (record(4, "2026-01-04T12:00:00Z"), Ignore),
        (record(3, "2026-01-02T02:00:00Z"), Ignore),
    ];
    let tz = TimeZone::get("America/Los_Angeles").unwrap();
    let mut outcomes = Vec::new();
    for bulk in [false, true] {
        let mut db = memory_db();
        purge(&mut db, date(2026, 1, 3), &tz).unwrap();
        let stats = write_usage_batch(
            &mut db,
            &batch,
            UsageFile::State(&file()),
            &fixed_price(),
            &tz,
            bulk,
        )
        .unwrap();
        outcomes.push((stats, rows(&db, EVENTS), rows(&db, ROLLUP)));
    }
    assert_eq!(outcomes[0], outcomes[1]);
    assert_eq!(
        outcomes[0].0,
        WriteStats {
            inserted: 3,
            replaced: 1,
            purged: 2,
            affected_days: BTreeSet::from([date(2026, 1, 3), date(2026, 1, 4)]),
            ..WriteStats::default()
        }
    );
}

#[test]
fn purge_request_is_committed_in_queue_order_and_signals_removed_days() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
    let writer = spawn_writer(db, fixed_price(), TimeZone::UTC).unwrap();
    for request in [
        usage(record(1, "2026-01-01T12:00:00Z")),
        usage(record(2, "2026-01-02T12:00:00Z")),
        WriteRequest::Purge {
            before: date(2026, 1, 2),
        },
        usage(record(3, "2026-01-01T12:00:00Z")),
        usage(record(4, "2026-01-03T12:00:00Z")),
    ] {
        writer.sender.send(request).unwrap();
    }
    let signals = writer.signals.clone();
    writer.join().unwrap();
    for expected in [
        usage_signal(&[date(2026, 1, 1)]),
        usage_signal(&[date(2026, 1, 2)]),
        ChangeSignal::Purged {
            days: BTreeSet::from([date(2026, 1, 1)]),
        },
        usage_signal(&[date(2026, 1, 3)]),
    ] {
        assert_eq!(signals.recv_timeout(WAIT).unwrap(), expected);
    }
    assert_eq!(
        signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(count(&reader, "usage_events"), 2);
    assert_eq!(stored_cutoff(&reader).as_deref(), Some("2026-01-02"));
    assert_eq!(
        daily(&reader),
        vec![
            ("2026-01-02".to_string(), 1, 10),
            ("2026-01-03".to_string(), 1, 10),
        ]
    );
}
