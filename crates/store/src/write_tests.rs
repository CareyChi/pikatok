use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};

use jiff::{
    Timestamp,
    civil::{Date, date},
    tz::TimeZone,
};
use model::{
    Currency,
    DuplicatePolicy::{Ignore, Max, Replace},
    FileState, Granularity, Money, Priced, Pricer, PricingStatus, ServiceTier, TokenCounts,
    UsageRecord, dedup_key,
};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use serde_json::json;

use crate::{
    MIGRATIONS, StoreError, UsageFile, WriteStats, drop_secondary_indexes, ensure_indexes, open,
    rebuild_rollup, reprice, reset_file, write::write_usage_batch, write_usage,
};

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

fn file(name: &str) -> FileState {
    FileState {
        plugin_id: "example".into(),
        stream_id: "example-stream".into(),
        path: if cfg!(windows) {
            PathBuf::from(r"C:\example")
        } else {
            PathBuf::from("/example")
        }
        .join(name),
        file_key: "key".into(),
        size: 100,
        mtime: Timestamp::UNIX_EPOCH,
        offset: 10,
        cursor: Some(json!(42)),
        context: serde_json::from_value(json!({"example": true})).unwrap(),
        bad_records: 1,
        last_error: Some("example error".into()),
        inapplicable: false,
        read_at: Timestamp::UNIX_EPOCH,
    }
}

fn record(key: u64, input: u64, cache_read: u64) -> UsageRecord {
    let dedup = dedup_key("example", &[Some(json!(key))]).unwrap();
    UsageRecord {
        plugin_id: "example".into(),
        stream_id: "example-stream".into(),
        dedup,
        dedup_parts: vec![json!(key)],
        ts: "2026-01-02T00:30:00Z".parse().unwrap(),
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
            input,
            cache_read,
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

fn priced(model: &str, tier: u8, cost: i64) -> Priced {
    Priced {
        status: PricingStatus::Priced,
        price_model: Some(model.into()),
        price_from: Some(date(2025, 1, 1).try_into().unwrap()),
        tier: Some(tier),
        cost: Some(Money {
            nano: cost,
            currency: Currency::Usd,
        }),
    }
}

fn fixed_price(cost: i64) -> Pricer {
    Arc::new(move |_| priced("example-price", 0, cost))
}

type Key = (String, String, String, i64, i64, i64, String);
type Totals = [i64; 12];

fn compare_with_events(db: &Connection, tz: &TimeZone) {
    let mut expected = std::collections::BTreeMap::<Key, Totals>::new();
    let mut query = db
        .prepare(
            "SELECT ts, plugin_id, model, coalesce(project_id, 0), status, coalesce(tier, -1),
                coalesce(currency, ''), input, cache_read, cache_write_5m, cache_write_1h,
                output, reasoning, coalesce(cost, 0),
                CASE WHEN duration_ms > 0 THEN output ELSE 0 END,
                CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END,
                ifnull(first_token_ms,0), first_token_ms IS NOT NULL
             FROM usage_events",
        )
        .unwrap();
    let mut rows = query.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let day = Timestamp::from_millisecond(row.get(0).unwrap())
            .unwrap()
            .to_zoned(tz.clone())
            .date();
        let key = (
            day.to_string(),
            row.get(1).unwrap(),
            row.get(2).unwrap(),
            row.get(3).unwrap(),
            row.get(4).unwrap(),
            row.get(5).unwrap(),
            row.get(6).unwrap(),
        );
        let totals = expected.entry(key).or_default();
        totals[0] += 1;
        for (index, total) in totals.iter_mut().enumerate().skip(1) {
            *total += row.get::<_, i64>(index + 6).unwrap();
        }
    }
    let mut query = db
        .prepare(
            "SELECT day, plugin_id, model, project_id, status, tier, currency, requests,
                input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost,
                timed_output, timed_duration_ms,timed_first_token_ms,first_token_requests
         FROM daily_rollup ORDER BY day, plugin_id, model, project_id, status, tier, currency",
        )
        .unwrap();
    let actual = query
        .query_map([], |row| {
            let key = (
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            );
            let mut totals = [0; 12];
            for (index, total) in totals.iter_mut().enumerate() {
                *total = row.get(index + 7)?;
            }
            Ok((key, totals))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual, expected.into_iter().collect::<Vec<_>>());
}

fn count(db: &Connection, table: &str) -> i64 {
    db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn bulk_and_normal_duplicate_policies_produce_identical_rows() {
    let mut normal = memory_db();
    let mut bulk = memory_db();
    drop_secondary_indexes(&mut bulk).unwrap();
    let state = file("source.jsonl");
    let records = [
        (record(1, 10, 3), Ignore),
        (record(1, 90, 9), Ignore),
        (record(2, 20, 4), Ignore),
        (record(1, 30, 2), Replace),
        (record(2, 15, 8), Max),
        (record(3, 50, 0), Ignore),
    ];
    for (db, bulk) in [(&mut normal, false), (&mut bulk, true)] {
        write_usage_batch(
            db,
            &records,
            UsageFile::State(&state),
            &fixed_price(7),
            &TimeZone::UTC,
            bulk,
        )
        .unwrap();
        compare_with_events(db, &TimeZone::UTC);
        reprice(
            db,
            &[(None, "example-model".into())],
            &fixed_price(11),
            &TimeZone::UTC,
        )
        .unwrap();
        compare_with_events(db, &TimeZone::UTC);
    }
    ensure_indexes(&mut bulk).unwrap();
    for table in ["usage_events", "daily_rollup", "files"] {
        let sql = format!("SELECT * FROM {table} ORDER BY 1");
        let rows = |db: &Connection| {
            let mut statement = db.prepare(&sql).unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|index| row.get::<_, rusqlite::types::Value>(index))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        assert_eq!(rows(&normal), rows(&bulk), "{table}");
    }
}

#[test]
fn coalesced_rollup_overflow_has_the_same_error_and_rolls_back_the_batch() {
    let mut db = memory_db();
    let state = file("source.jsonl");
    let records = [
        (record(1, i64::MAX as u64, 0), Ignore),
        (record(2, 1, 0), Ignore),
        (record(1, 0, 0), Replace),
    ];
    let error = |db: &mut Connection, records, bulk| {
        write_usage_batch(
            db,
            records,
            UsageFile::State(&state),
            &fixed_price(7),
            &TimeZone::UTC,
            bulk,
        )
        .unwrap_err()
    };
    for bulk in [false, true] {
        assert!(matches!(
            error(&mut db, &records, bulk),
            StoreError::Sqlite(rusqlite::Error::InvalidColumnType(
                1, column, rusqlite::types::Type::Real,
            )) if column == "input"
        ));
        for table in ["usage_events", "daily_rollup", "projects", "files"] {
            assert_eq!(count(&db, table), 0);
        }
    }
    write_usage_batch(
        &mut db,
        &records[..1],
        UsageFile::State(&state),
        &fixed_price(7),
        &TimeZone::UTC,
        true,
    )
    .unwrap();
    compare_with_events(&db, &TimeZone::UTC);
}

#[test]
fn ignore_replay_updates_checkpoint_without_repricing_or_counting_twice() {
    let mut db = memory_db();
    let mut state = file("source.jsonl");
    let record = record(1, 30, 3);
    let batch = [(record, Ignore)];
    assert_eq!(
        write_usage(
            &mut db,
            &batch,
            UsageFile::State(&state),
            &fixed_price(7),
            &TimeZone::UTC
        )
        .unwrap(),
        WriteStats {
            inserted: 1,
            affected_days: BTreeSet::from([date(2026, 1, 2)]),
            ..WriteStats::default()
        },
    );
    state.offset = 80;
    let fail_if_called: Pricer = Arc::new(|_| panic!("重复记录不应计价"));
    assert_eq!(
        write_usage(
            &mut db,
            &batch,
            UsageFile::State(&state),
            &fail_if_called,
            &TimeZone::UTC
        )
        .unwrap(),
        WriteStats {
            ignored: 1,
            ..WriteStats::default()
        },
    );
    assert_eq!(count(&db, "usage_events"), 1);
    let checkpoint: (i64, String, String, i64, String) = db
        .query_row(
            "SELECT offset, cursor, context, bad_records, last_error FROM files",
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
        checkpoint,
        (
            80,
            "42".into(),
            r#"{"example":true}"#.into(),
            1,
            "example error".into()
        )
    );
    compare_with_events(&db, &TimeZone::UTC);
}

#[test]
fn replace_and_max_move_rollup_dimensions_and_price_the_final_record() {
    let mut db = memory_db();
    let first_file = file("first.jsonl");
    let second_file = file("second.jsonl");
    write_usage(
        &mut db,
        &[(record(1, 50, 0), Ignore)],
        UsageFile::State(&first_file),
        &fixed_price(5),
        &TimeZone::UTC,
    )
    .unwrap();
    let mut replacement = record(1, 150_000, 10_000);
    replacement.ts = "2026-01-03T00:30:00Z".parse().unwrap();
    replacement.cwd = Some("example/project".into());
    let tiered: Pricer = Arc::new(|record| {
        let prompt = record.tier_basis("prompt_total").unwrap();
        if prompt > 200_000 {
            assert_eq!(prompt, 238_412);
            priced("high", 1, i64::try_from(prompt).unwrap() * 3)
        } else {
            priced("low", 0, i64::try_from(prompt).unwrap())
        }
    });
    let stats = write_usage(
        &mut db,
        &[(replacement, Replace)],
        UsageFile::State(&second_file),
        &tiered,
        &TimeZone::UTC,
    )
    .unwrap();
    assert_eq!(stats.replaced, 1);
    assert_eq!(
        stats.affected_days,
        BTreeSet::from([date(2026, 1, 2), date(2026, 1, 3)])
    );
    let cost: i64 = db
        .query_row("SELECT cost FROM usage_events", [], |row| row.get(0))
        .unwrap();
    assert_eq!(cost, 160_000);
    compare_with_events(&db, &TimeZone::UTC);

    let mut new = record(1, 70_000, 88_412);
    new.subagent = true;
    let stats = write_usage(
        &mut db,
        &[(new, Max)],
        UsageFile::State(&first_file),
        &tiered,
        &TimeZone::UTC,
    )
    .unwrap();
    assert_eq!(stats.merged, 1);
    assert_eq!(
        stats.affected_days,
        BTreeSet::from([date(2026, 1, 2), date(2026, 1, 3)])
    );
    let saved: (i64, i64, String, i64, i64, bool, Option<i64>) = db.query_row(
        "SELECT input, cache_read, price_model, tier, cost, subagent, project_id FROM usage_events", [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
    ).unwrap();
    assert_eq!(
        saved,
        (150_000, 88_412, "high".into(), 1, 715_236, true, None)
    );
    let rollup_cost: i64 = db
        .query_row("SELECT cost FROM daily_rollup", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rollup_cost, 715_236);
    assert_eq!(count(&db, "daily_rollup"), 1);
    compare_with_events(&db, &TimeZone::UTC);
}

#[test]
fn reset_is_scoped_to_file_and_repeatable() {
    let mut db = memory_db();
    let first = file("first.jsonl");
    let mut second = first.clone();
    second.stream_id = "other-stream".into();
    let mut other = record(2, 20, 0);
    other.stream_id = second.stream_id.clone();
    write_usage(
        &mut db,
        &[(record(1, 10, 0), Ignore)],
        UsageFile::State(&first),
        &fixed_price(1),
        &TimeZone::UTC,
    )
    .unwrap();
    write_usage(
        &mut db,
        &[(other, Ignore)],
        UsageFile::State(&second),
        &fixed_price(2),
        &TimeZone::UTC,
    )
    .unwrap();
    assert_eq!(
        reset_file(
            &mut db,
            &first.plugin_id,
            &first.stream_id,
            &first.path,
            &TimeZone::UTC
        )
        .unwrap(),
        BTreeSet::from([date(2026, 1, 2)]),
    );
    let stream: String = db
        .query_row("SELECT stream_id FROM files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stream, second.stream_id);
    assert_eq!(count(&db, "usage_events"), 1);
    assert!(
        reset_file(
            &mut db,
            &first.plugin_id,
            &first.stream_id,
            &first.path,
            &TimeZone::UTC
        )
        .unwrap()
        .is_empty()
    );
    compare_with_events(&db, &TimeZone::UTC);
}

fn rollup_days(db: &Connection) -> Vec<(Date, i64, i64)> {
    db.prepare("SELECT day, requests, cost FROM daily_rollup ORDER BY day")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?.parse().unwrap(),
                row.get(1)?,
                row.get(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn full_rebuild_changes_time_zone_partial_rebuild_repairs_only_selected_dates() {
    let mut db = memory_db();
    let mut noon = record(2, 2, 0);
    noon.ts = "2026-01-02T12:00:00Z".parse().unwrap();
    write_usage(
        &mut db,
        &[(record(1, 1, 0), Ignore), (noon, Ignore)],
        UsageFile::State(&file("source.jsonl")),
        &fixed_price(9),
        &TimeZone::UTC,
    )
    .unwrap();
    rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
    assert_eq!(rollup_days(&db), [(date(2026, 1, 2), 2, 18)]);
    let pacific = TimeZone::get("America/Los_Angeles").unwrap();
    let selected = BTreeSet::from([date(2026, 1, 1)]);
    assert!(matches!(
        rebuild_rollup(&mut db, Some(&selected), &pacific),
        Err(StoreError::RollupTimeZoneChanged { .. })
    ));
    assert_eq!(rollup_days(&db), [(date(2026, 1, 2), 2, 18)]);
    rebuild_rollup(&mut db, None, &pacific).unwrap();
    let expected = [(date(2026, 1, 1), 1, 9), (date(2026, 1, 2), 1, 9)];
    assert_eq!(rollup_days(&db), expected);
    let name: String = db
        .query_row(
            "SELECT value FROM app_state WHERE key = 'rollup_tz'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(name, "America/Los_Angeles");
    db.execute("DELETE FROM daily_rollup WHERE day = '2026-01-01'", [])
        .unwrap();
    rebuild_rollup(&mut db, Some(&selected), &pacific).unwrap();
    assert_eq!(rollup_days(&db), expected);
    compare_with_events(&db, &pacific);
}

#[test]
fn reprice_crosses_page_boundary_without_skipping_or_changing_other_groups() {
    let mut db = memory_db();
    let state = file("source.jsonl");
    let first_page: Vec<_> = (0..1000).map(|key| (record(key, key, 0), Ignore)).collect();
    write_usage(
        &mut db,
        &first_page,
        UsageFile::State(&state),
        &fixed_price(1),
        &TimeZone::UTC,
    )
    .unwrap();
    let mut other = record(1001, 0, 0);
    other.provider = Some("other".into());
    let mut final_record = record(1000, 1000, 0);
    final_record.granularity = Granularity::Aggregate;
    final_record.cwd = Some("example/project".into());
    final_record.service_tier = ServiceTier::Priority;
    final_record.reported_cost = Some(Money {
        nano: 25,
        currency: Currency::Cny,
    });
    write_usage(
        &mut db,
        &[(final_record, Ignore), (other, Ignore)],
        UsageFile::State(&state),
        &fixed_price(1),
        &TimeZone::UTC,
    )
    .unwrap();
    let groups = [(None, "example-model".to_owned())];
    db.execute_batch(
        "CREATE TEMP TABLE reprice_observed(provider TEXT);
         CREATE TEMP TRIGGER watch_reprice_page AFTER UPDATE OF cost ON usage_events BEGIN
          INSERT INTO reprice_observed VALUES (NEW.provider); END;",
    )
    .unwrap();
    let observed_updates = |db: &Connection| {
        db.query_row(
            "SELECT COUNT(*), COUNT(provider) FROM reprice_observed",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .unwrap()
    };
    let fail_last: Pricer = Arc::new(|record| {
        let mut result = priced("new", 1, 5);
        if record.tokens.input == 1000 {
            result.cost = None;
        }
        result
    });
    assert!(matches!(
        reprice(&mut db, &groups, &fail_last, &TimeZone::UTC),
        Err(StoreError::InvalidPrice)
    ));
    let changed: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM usage_events WHERE price_model = 'new'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(changed, 0);
    assert_eq!(observed_updates(&db), (0, 0));
    compare_with_events(&db, &TimeZone::UTC);
    let new: Pricer = Arc::new(|record| {
        if record.tokens.input == 1000 {
            assert_eq!(record.granularity, Granularity::Aggregate);
            assert_eq!(record.cwd.as_deref(), Some("example/project"));
            assert_eq!(record.service_tier, ServiceTier::Priority);
            assert_eq!(
                record.reported_cost,
                Some(Money {
                    nano: 25,
                    currency: Currency::Cny
                })
            );
        }
        priced("new", 1, 5)
    });
    for (expected_days, expected_updates) in [
        (BTreeSet::from([date(2026, 1, 2)]), 1001),
        (BTreeSet::new(), 0),
    ] {
        assert_eq!(
            reprice(&mut db, &groups, &new, &TimeZone::UTC).unwrap(),
            expected_days
        );
        assert_eq!(observed_updates(&db), (expected_updates, 0));
        db.execute("DELETE FROM reprice_observed", []).unwrap();
        let priced: i64 = db.query_row("SELECT COUNT(*) FROM usage_events WHERE cost = 5 AND price_model = 'new' AND tier = 1 AND price_from = '2025-01-01'", [], |row| row.get(0)).unwrap();
        assert_eq!(priced, 1001);
        let other: i64 = db
            .query_row(
                "SELECT cost FROM usage_events WHERE provider = 'other'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(other, 1);
        compare_with_events(&db, &TimeZone::UTC);
    }
}

#[test]
fn integer_overflow_rolls_back_checkpoint_records_projects_and_rollup() {
    let mut db = memory_db();
    let mut state = file("source.jsonl");
    let mut first = record(1, i64::MAX as u64, 0);
    first.cwd = Some("example/project".into());
    let mut second = record(2, 1, 0);
    second.cwd = first.cwd.clone();
    let batch = [(first, Ignore), (second, Ignore)];
    assert!(matches!(
        write_usage(
            &mut db,
            &batch,
            UsageFile::State(&state),
            &fixed_price(1),
            &TimeZone::UTC
        ),
        Err(StoreError::Sqlite(rusqlite::Error::InvalidColumnType(..))),
    ));
    for table in ["usage_events", "daily_rollup", "files", "projects"] {
        assert_eq!(count(&db, table), 0, "{table}");
    }
    state.offset = 50;
    write_usage(
        &mut db,
        &batch[..1],
        UsageFile::State(&state),
        &fixed_price(1),
        &TimeZone::UTC,
    )
    .unwrap();
    state.offset = 99;
    assert!(
        write_usage(
            &mut db,
            &batch,
            UsageFile::State(&state),
            &fixed_price(1),
            &TimeZone::UTC
        )
        .is_err()
    );
    let offset: i64 = db
        .query_row("SELECT offset FROM files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(offset, 50);

    let mut retry = batch;
    retry[1].0.tokens.input = 0;
    let stats = write_usage(
        &mut db,
        &retry,
        UsageFile::State(&state),
        &fixed_price(1),
        &TimeZone::UTC,
    )
    .unwrap();
    assert_eq!((stats.inserted, stats.ignored), (1, 1));
    assert_eq!(count(&db, "projects"), 1);
    let offset: i64 = db
        .query_row("SELECT offset FROM files", [], |row| row.get(0))
        .unwrap();
    assert_eq!(offset, 99);
    compare_with_events(&db, &TimeZone::UTC);
}

#[test]
fn existing_file_cannot_receive_another_plugin_or_streams_records() {
    let mut db = memory_db();
    write_usage(
        &mut db,
        &[],
        UsageFile::State(&file("source.jsonl")),
        &fixed_price(1),
        &TimeZone::UTC,
    )
    .unwrap();
    let id = db
        .query_row("SELECT id FROM files", [], |row| row.get(0))
        .unwrap();
    for field in ["plugin", "stream"] {
        let mut foreign = record(2, 2, 0);
        if field == "plugin" {
            foreign.plugin_id = "other-plugin".into();
        } else {
            foreign.stream_id = "other-stream".into();
        }
        assert!(matches!(
            write_usage(
                &mut db,
                &[(record(1, 1, 0), Ignore), (foreign, Ignore)],
                UsageFile::Existing(id),
                &fixed_price(1),
                &TimeZone::UTC
            ),
            Err(StoreError::FileScopeMismatch),
        ));
        assert_eq!(count(&db, "usage_events"), 0);
        compare_with_events(&db, &TimeZone::UTC);
    }
}

#[test]
fn project_resolution_and_unpriced_counts_are_preserved() {
    let mut db = memory_db();
    let mut first = record(1, 1, 0);
    first.cwd = Some("example/project".into());
    let mut second = first.clone();
    second.dedup = record(2, 1, 0).dedup;
    let unpriced: Pricer = Arc::new(|_| Priced {
        status: PricingStatus::UnpricedModel,
        price_model: None,
        price_from: None,
        tier: None,
        cost: None,
    });
    write_usage(
        &mut db,
        &[(first, Ignore), (second, Ignore), (record(3, 1, 0), Ignore)],
        UsageFile::State(&file("source.jsonl")),
        &unpriced,
        &TimeZone::UTC,
    )
    .unwrap();
    assert_eq!(count(&db, "projects"), 1);
    let project_usage: i64 = db.query_row(
        "SELECT count(*) FROM usage_events JOIN projects ON projects.id = usage_events.project_id
         WHERE path = 'example/project'", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(project_usage, 2);
    let nulls: (i64, i64) = db
        .query_row(
            "SELECT count(*) - count(project_id), count(*) - count(cost) FROM usage_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(nulls, (1, 3));
    let totals: (i64, i64) = db
        .query_row(
            "SELECT sum(requests), sum(cost) FROM daily_rollup WHERE status <> 0",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(totals, (3, 0));
    compare_with_events(&db, &TimeZone::UTC);
}

#[test]
fn busy_writer_leaves_no_changes_and_can_be_retried_after_commit() {
    let dir = super::TestDir::new();
    let state = file("source.jsonl");
    let mut first = open(dir.db()).unwrap();
    let mut second = open(dir.db()).unwrap();
    second.busy_timeout(Duration::ZERO).unwrap();
    let lock = first
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let batch = [(record(1, 1, 0), Ignore)];
    let result = write_usage(
        &mut second,
        &batch,
        UsageFile::State(&state),
        &fixed_price(1),
        &TimeZone::UTC,
    );
    assert!(matches!(
        result, Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::DatabaseBusy,
    ));
    assert_eq!(count(&second, "files"), 0);
    assert_eq!(count(&second, "usage_events"), 0);
    lock.commit().unwrap();
    assert_eq!(
        write_usage(
            &mut first,
            &batch,
            UsageFile::State(&state),
            &fixed_price(1),
            &TimeZone::UTC
        )
        .unwrap()
        .inserted,
        1
    );
    assert_eq!(
        write_usage(
            &mut second,
            &batch,
            UsageFile::State(&state),
            &fixed_price(2),
            &TimeZone::UTC
        )
        .unwrap()
        .ignored,
        1
    );
    compare_with_events(&second, &TimeZone::UTC);
}

#[test]
fn partial_rebuild_requires_a_recorded_matching_zone() {
    let mut db = memory_db();
    let mut later = record(2, 2, 0);
    later.ts = "2026-01-05T00:30:00Z".parse().unwrap();
    write_usage(
        &mut db,
        &[(record(1, 1, 0), Ignore), (later, Ignore)],
        UsageFile::State(&file("source.jsonl")),
        &fixed_price(9),
        &TimeZone::UTC,
    )
    .unwrap();
    let pacific = TimeZone::get("America/Los_Angeles").unwrap();
    let selected = BTreeSet::from([date(2026, 1, 1)]);
    let original = [(date(2026, 1, 2), 1, 9), (date(2026, 1, 5), 1, 9)];
    assert!(matches!(
        rebuild_rollup(&mut db, Some(&selected), &pacific),
        Err(StoreError::RollupTimeZoneUnset)
    ));
    assert_eq!(rollup_days(&db), original);
    assert_eq!(count(&db, "app_state"), 0);

    rebuild_rollup(&mut db, None, &pacific).unwrap();
    let expected = [(date(2026, 1, 1), 1, 9), (date(2026, 1, 4), 1, 9)];
    rebuild_rollup(&mut db, Some(&selected), &pacific).unwrap();
    assert!(matches!(
        rebuild_rollup(&mut db, Some(&selected), &TimeZone::UTC),
        Err(StoreError::RollupTimeZoneChanged { stored, requested })
            if stored == "America/Los_Angeles" && requested == "UTC"
    ));
    assert_eq!(rollup_days(&db), expected);
}

#[test]
fn partial_rebuild_rechecks_the_zone_after_a_busy_writer() {
    let dir = super::TestDir::new();
    let mut first = open(dir.db()).unwrap();
    let mut second = open(dir.db()).unwrap();
    second.busy_timeout(Duration::ZERO).unwrap();
    rebuild_rollup(&mut first, None, &TimeZone::UTC).unwrap();
    let lock = first
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    let selected = BTreeSet::from([date(2026, 1, 2)]);
    let result = rebuild_rollup(&mut second, Some(&selected), &TimeZone::UTC);
    assert!(matches!(
        result, Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(error, _)))
            if error.code == ErrorCode::DatabaseBusy,
    ));
    lock.commit().unwrap();

    let pacific = TimeZone::get("America/Los_Angeles").unwrap();
    rebuild_rollup(&mut first, None, &pacific).unwrap();
    assert!(matches!(
        rebuild_rollup(&mut second, Some(&selected), &TimeZone::UTC),
        Err(StoreError::RollupTimeZoneChanged { stored, requested })
            if stored == "America/Los_Angeles" && requested == "UTC"
    ));
    rebuild_rollup(&mut second, Some(&selected), &pacific).unwrap();
}

#[test]
fn partial_rebuild_respects_extreme_offsets_and_dst_day_boundaries() {
    let cases = [
        (
            "Pacific/Kiritimati",
            date(2026, 1, 2),
            "2026-01-01T10:00:00Z",
            "2026-01-02T10:00:00Z",
        ),
        (
            "Etc/GMT+12",
            date(2026, 1, 2),
            "2026-01-02T12:00:00Z",
            "2026-01-03T12:00:00Z",
        ),
        (
            "America/Los_Angeles",
            date(2026, 3, 8),
            "2026-03-08T08:00:00Z",
            "2026-03-09T07:00:00Z",
        ),
        (
            "America/Los_Angeles",
            date(2026, 11, 1),
            "2026-11-01T07:00:00Z",
            "2026-11-02T08:00:00Z",
        ),
    ];
    for (name, day, start, end) in cases {
        let mut db = memory_db();
        let tz = TimeZone::get(name).unwrap();
        let start = start.parse::<Timestamp>().unwrap().as_millisecond();
        let end = end.parse::<Timestamp>().unwrap().as_millisecond();
        let batch = [start - 1, start, end - 1, end].map(|millis| {
            let mut item = record(millis as u64, 1, 0);
            item.ts = Timestamp::from_millisecond(millis).unwrap();
            (item, Ignore)
        });
        rebuild_rollup(&mut db, None, &tz).unwrap();
        write_usage(
            &mut db,
            &batch,
            UsageFile::State(&file("source.jsonl")),
            &fixed_price(3),
            &tz,
        )
        .unwrap();
        db.execute("DELETE FROM daily_rollup WHERE day = ?1", [day.to_string()])
            .unwrap();
        rebuild_rollup(&mut db, Some(&BTreeSet::from([day])), &tz).unwrap();
        assert_eq!(
            rollup_days(&db),
            [
                (day.yesterday().unwrap(), 1, 3),
                (day, 2, 6),
                (day.tomorrow().unwrap(), 1, 3)
            ],
            "{name}"
        );
        compare_with_events(&db, &tz);
    }
}

#[test]
fn duplicates_within_a_batch_obey_each_policy_and_preserve_rollup_totals() {
    let mut first = record(1, 6, 1);
    first.tokens.cache_write_5m = 7;
    first.tokens.cache_write_1h = 2;
    first.tokens.output = 8;
    first.tokens.reasoning = 3;
    first.session = Some("old-session".into());
    first.provider = Some("old-provider".into());
    first.reported_cost = Some(Money {
        nano: 4,
        currency: Currency::Usd,
    });

    let mut second = record(1, 1, 6);
    second.tokens.cache_write_5m = 2;
    second.tokens.cache_write_1h = 7;
    second.tokens.output = 3;
    second.tokens.reasoning = 8;
    second.session = Some("new-session".into());
    second.provider = Some("new-provider".into());
    second.service_tier = ServiceTier::Priority;
    second.granularity = Granularity::Aggregate;
    second.reported_cost = Some(Money {
        nano: 11,
        currency: Currency::Cny,
    });

    for (policy, expected, ignored, replaced, merged) in [
        (Ignore, [6, 1, 7, 2, 8, 3], 1, 0, 0),
        (Replace, [1, 6, 2, 7, 3, 8], 0, 1, 0),
        (Max, [6, 6, 7, 7, 8, 8], 0, 0, 1),
    ] {
        let mut db = memory_db();
        let stats = write_usage(
            &mut db,
            &[(first.clone(), Ignore), (second.clone(), policy)],
            UsageFile::State(&file("source.jsonl")),
            &fixed_price(5),
            &TimeZone::UTC,
        )
        .unwrap();
        assert_eq!(
            stats,
            WriteStats {
                inserted: 1,
                replaced,
                merged,
                ignored,
                purged: 0,
                affected_days: BTreeSet::from([date(2026, 1, 2)]),
            }
        );
        let (requests, tokens) = db
            .query_row(
                "SELECT requests, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning
                 FROM daily_rollup",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        [row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?],
                    ))
                },
            )
            .unwrap();
        assert_eq!((requests, tokens), (1, expected));
        if policy == Replace {
            let matching: i64 = db
                .query_row(
                    "SELECT count(*) FROM usage_events
                     WHERE session = 'new-session' AND provider = 'new-provider'
                       AND service_tier = 'priority' AND granularity = 1
                       AND reported_cost = 11 AND reported_currency = 'CNY'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(matching, 1);
        }
        compare_with_events(&db, &TimeZone::UTC);
    }
}

#[test]
fn replace_max_and_reprice_move_requests_between_status_and_currency_dimensions() {
    let mut db = memory_db();
    let state = file("source.jsonl");
    let mut item = record(1, 4, 0);
    item.provider = Some("example-provider".into());
    let unpriced: Pricer = Arc::new(|_| Priced {
        status: PricingStatus::UnpricedModel,
        price_model: None,
        price_from: None,
        tier: None,
        cost: None,
    });
    let usd = fixed_price(5);
    let cny: Pricer = Arc::new(|_| {
        let mut result = priced("example-price", 0, 8);
        result.cost = Some(Money {
            nano: 8,
            currency: Currency::Cny,
        });
        result
    });
    let groups = [(item.provider.clone(), item.model.clone())];
    let assert_dimension = |db: &Connection, status, currency, cost| {
        let actual = db
            .query_row(
                "SELECT status, currency, requests, cost FROM daily_rollup",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get::<_, String>(1)?,
                        row.get(2)?,
                        row.get(3)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            actual,
            (i64::from(status), String::from(currency), 1_i64, cost)
        );
        compare_with_events(db, &TimeZone::UTC);
    };
    let priced = PricingStatus::Priced;
    let missing = PricingStatus::UnpricedModel;
    for (policy, price, status, currency, cost) in [
        (Ignore, &unpriced, missing, "", 0),
        (Replace, &usd, priced, "USD", 5),
        (Replace, &unpriced, missing, "", 0),
        (Max, &cny, priced, "CNY", 8),
        (Max, &unpriced, missing, "", 0),
    ] {
        write_usage(
            &mut db,
            &[(item.clone(), policy)],
            UsageFile::State(&state),
            price,
            &TimeZone::UTC,
        )
        .unwrap();
        assert_dimension(&db, status, currency, cost);
    }
    for (price, currency, cost) in [(&usd, "USD", 5), (&cny, "CNY", 8)] {
        assert_eq!(
            reprice(&mut db, &groups, price, &TimeZone::UTC).unwrap(),
            BTreeSet::from([date(2026, 1, 2)])
        );
        assert_dimension(&db, priced, currency, cost);
    }
    // 无模型价格时保留最后的历史金额，汇总也无需重建。
    assert!(
        reprice(&mut db, &groups, &unpriced, &TimeZone::UTC)
            .unwrap()
            .is_empty()
    );
    assert_dimension(&db, priced, "CNY", 8);

    // 有模型但没有适用档位仍然必须转为未计价：旧金额不能变成兜底价。
    let unmatched: Pricer = Arc::new(|_| Priced {
        status: PricingStatus::TierUnmatched,
        price_model: Some("example-price".into()),
        price_from: Some(date(2026, 1, 1).try_into().unwrap()),
        tier: None,
        cost: None,
    });
    assert_eq!(
        reprice(&mut db, &groups, &unmatched, &TimeZone::UTC).unwrap(),
        BTreeSet::from([date(2026, 1, 2)])
    );
    assert_dimension(&db, PricingStatus::TierUnmatched, "", 0);
}

#[test]
fn reprice_chunk_failure_rolls_back_and_retry_only_updates_the_selected_provider() {
    let mut db = memory_db();
    let last = crate::write::REPRICE_CHUNK_SIZE as u64;
    let mut batch = vec![(record(0, 0, 0), Ignore)];
    batch.extend((0..=last).map(|key| {
        let mut item = record(key + 1, key, 0);
        item.provider = Some("example-provider".into());
        (item, Ignore)
    }));
    write_usage(
        &mut db,
        &batch,
        UsageFile::State(&file("source.jsonl")),
        &fixed_price(1),
        &TimeZone::UTC,
    )
    .unwrap();
    let groups = [(Some("example-provider".into()), "example-model".into())];
    let fail_last: Pricer = Arc::new(move |item| {
        let amount = if item.tokens.input == last { -1 } else { 5 };
        priced("new", 0, amount)
    });
    assert!(matches!(
        reprice(&mut db, &groups, &fail_last, &TimeZone::UTC),
        Err(StoreError::NegativePrice)
    ));
    let requests = i64::try_from(batch.len()).unwrap();
    assert_eq!(rollup_days(&db), [(date(2026, 1, 2), requests, requests)]);
    compare_with_events(&db, &TimeZone::UTC);
    reprice(&mut db, &groups, &fixed_price(5), &TimeZone::UTC).unwrap();
    assert_eq!(
        rollup_days(&db),
        [(date(2026, 1, 2), requests, (requests - 1) * 5 + 1)]
    );
    let other: i64 = db
        .query_row(
            "SELECT cost FROM usage_events WHERE provider IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(other, 1);
    compare_with_events(&db, &TimeZone::UTC);
}

#[test]
fn invalid_batch_path_and_time_zone_leave_the_database_empty() {
    let mut db = memory_db();
    let mut state = file("source.jsonl");
    let oversized = vec![(record(1, 1, 0), Ignore); 1001];
    let price = fixed_price(1);
    assert!(matches!(
        write_usage(
            &mut db,
            &oversized,
            UsageFile::State(&state),
            &price,
            &TimeZone::UTC
        ),
        Err(StoreError::BatchTooLarge(1001))
    ));
    state.path = PathBuf::from("relative.jsonl");
    assert!(matches!(
        write_usage(
            &mut db,
            &oversized[..1],
            UsageFile::State(&state),
            &price,
            &TimeZone::UTC
        ),
        Err(StoreError::InvalidFilePath)
    ));
    let fixed = TimeZone::fixed(jiff::tz::offset(1));
    assert!(matches!(
        rebuild_rollup(&mut db, None, &fixed),
        Err(StoreError::UnnamedTimeZone)
    ));
    assert!(matches!(
        write_usage(
            &mut db,
            &oversized[..1],
            UsageFile::State(&file("source.jsonl")),
            &price,
            &fixed
        ),
        Err(StoreError::UnnamedTimeZone)
    ));
    for table in ["files", "usage_events", "daily_rollup", "app_state"] {
        assert_eq!(count(&db, table), 0);
    }
}

#[test]
fn negative_rollup_cost_rejects_adjustment_and_rolls_back() {
    let mut db = memory_db();
    let mut state = file("source.jsonl");
    write_usage(
        &mut db,
        &[(record(1, 1, 0), Ignore), (record(2, 1, 0), Ignore)],
        UsageFile::State(&state),
        &fixed_price(5),
        &TimeZone::UTC,
    )
    .unwrap();
    db.execute("UPDATE daily_rollup SET cost = 4", []).unwrap();
    state.offset = 99;
    assert!(matches!(
        write_usage(
            &mut db,
            &[(record(1, 2, 0), Replace)],
            UsageFile::State(&state),
            &fixed_price(5),
            &TimeZone::UTC,
        ),
        Err(StoreError::InconsistentRollup)
    ));
    assert_eq!(rollup_days(&db), [(date(2026, 1, 2), 2, 4)]);
    let (offset, input): (i64, i64) = db
        .query_row(
            "SELECT offset, (SELECT sum(input) FROM usage_events) FROM files",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((offset, input), (10, 2));
}

fn with_cwd(mut record: UsageRecord, cwd: Option<&str>) -> UsageRecord {
    record.cwd = cwd.map(Into::into);
    record
}

fn table_rows(db: &Connection, table: &str, order: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let mut statement = db
        .prepare(&format!("SELECT * FROM {table} ORDER BY {order}"))
        .unwrap();
    let columns = statement.column_count();
    statement
        .query_map([], |row| {
            (0..columns)
                .map(|index| row.get::<_, rusqlite::types::Value>(index))
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

fn event_projects(db: &Connection) -> Vec<(String, Option<String>)> {
    db.prepare(
        "SELECT dedup, projects.path FROM usage_events
         LEFT JOIN projects ON projects.id = project_id ORDER BY usage_events.id",
    )
    .unwrap()
    .query_map([], |row| {
        let dedup: Vec<u8> = row.get(0)?;
        Ok((format!("{dedup:02x?}"), row.get(1)?))
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

#[test]
fn interleaved_dimensions_and_duplicates_match_between_normal_and_bulk() {
    let pricer: Pricer = Arc::new(|record| {
        priced(
            "example-price",
            u8::from(record.tokens.input > 10),
            record.tokens.input as i64 * 3,
        )
    });
    let cwds = [Some("example/a"), Some("example/b"), None];
    let models = ["example-model", "other-model"];
    let times = [
        "2026-01-02T00:30:00Z",
        "2026-01-02T23:30:00Z",
        "2026-01-03T12:00:00Z",
    ];
    let mut first = Vec::new();
    for key in 0..36_u64 {
        let mut item = with_cwd(record(key, key % 13 + 1, key % 5), cwds[(key % 3) as usize]);
        item.model = models[(key % 2) as usize].into();
        item.ts = times[((key / 2) % 3) as usize].parse().unwrap();
        first.push((item, Ignore));
    }
    // 回减旧行之前必须先落库所有待合并的增量，再继续累加到相同的键。
    let mut moved = with_cwd(record(4, 30, 0), Some("example/b"));
    moved.model = "other-model".into();
    moved.ts = times[2].parse().unwrap();
    first.push((moved, Replace));
    first.push((record(7, 40, 0), Max));
    first.push((with_cwd(record(100, 2, 0), Some("example/a")), Ignore));
    first.push((record(5, 99, 0), Ignore));
    first.push((with_cwd(record(101, 3, 0), Some("example/a")), Ignore));
    let second = [
        (with_cwd(record(1, 12, 0), Some("example/c")), Replace),
        (with_cwd(record(200, 1, 1), Some("example/c")), Ignore),
    ];

    let mut normal = memory_db();
    let mut bulk = memory_db();
    drop_secondary_indexes(&mut bulk).unwrap();
    let mut stats = Vec::new();
    for (db, bulk) in [(&mut normal, false), (&mut bulk, true)] {
        let mut result = Vec::new();
        for (state, records) in [
            (file("a.jsonl"), &first[..]),
            (file("a.jsonl"), &second[..]),
        ] {
            result.push(
                write_usage_batch(
                    db,
                    records,
                    UsageFile::State(&state),
                    &pricer,
                    &TimeZone::UTC,
                    bulk,
                )
                .unwrap(),
            );
        }
        compare_with_events(db, &TimeZone::UTC);
        stats.push(result);
    }
    assert_eq!(stats[0], stats[1]);
    assert_eq!(
        (
            stats[0][0].replaced,
            stats[0][0].merged,
            stats[0][0].ignored
        ),
        (1, 1, 1)
    );
    ensure_indexes(&mut bulk).unwrap();
    for (table, order) in [
        ("usage_events", "id"),
        ("projects", "id"),
        (
            "daily_rollup",
            "day, plugin_id, model, project_id, status, tier, currency",
        ),
    ] {
        assert_eq!(
            table_rows(&normal, table, order),
            table_rows(&bulk, table, order),
            "{table}"
        );
    }
}

#[test]
fn each_cwd_in_a_batch_resolves_to_one_project_in_both_modes() {
    let records = [
        (with_cwd(record(1, 1, 0), Some("example/a")), Ignore),
        (with_cwd(record(2, 1, 0), Some("example/b")), Ignore),
        (with_cwd(record(3, 1, 0), Some("example/a")), Ignore),
        (record(4, 1, 0), Ignore),
        (with_cwd(record(5, 1, 0), Some("example/b")), Ignore),
        (with_cwd(record(6, 1, 0), Some("example/a")), Ignore),
    ];
    for bulk in [false, true] {
        let mut db = memory_db();
        write_usage_batch(
            &mut db,
            &records,
            UsageFile::State(&file("source.jsonl")),
            &fixed_price(1),
            &TimeZone::UTC,
            bulk,
        )
        .unwrap();
        let projects: Vec<(i64, String)> = db
            .prepare("SELECT id, path FROM projects ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            projects,
            [(1, "example/a".to_owned()), (2, "example/b".to_owned())]
        );
        let paths: Vec<Option<String>> = event_projects(&db)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        let expected = [
            "example/a",
            "example/b",
            "example/a",
            "",
            "example/b",
            "example/a",
        ];
        assert_eq!(
            paths,
            expected
                .iter()
                .map(|path| (!path.is_empty()).then(|| (*path).to_owned()))
                .collect::<Vec<_>>()
        );
        compare_with_events(&db, &TimeZone::UTC);
    }
}

#[test]
fn rolled_back_batch_leaves_no_project_for_the_next_batch_to_reuse() {
    let failing = [
        (
            with_cwd(record(1, i64::MAX as u64, 0), Some("example/lost")),
            Ignore,
        ),
        (with_cwd(record(2, 1, 0), Some("example/lost")), Ignore),
    ];
    let retry = [
        (with_cwd(record(3, 1, 0), Some("example/kept")), Ignore),
        (with_cwd(record(4, 1, 0), Some("example/lost")), Ignore),
        (with_cwd(record(5, 1, 0), Some("example/kept")), Ignore),
    ];
    for bulk in [false, true] {
        let mut db = memory_db();
        let state = file("source.jsonl");
        let write = |db: &mut Connection, records: &[(UsageRecord, _)]| {
            write_usage_batch(
                db,
                records,
                UsageFile::State(&state),
                &fixed_price(1),
                &TimeZone::UTC,
                bulk,
            )
        };
        assert!(write(&mut db, &failing).is_err());
        assert_eq!(count(&db, "projects"), 0);
        write(&mut db, &retry).unwrap();
        let ids: Vec<(i64, String)> = db
            .prepare("SELECT id, path FROM projects ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            ids,
            [
                (1, "example/kept".to_owned()),
                (2, "example/lost".to_owned())
            ]
        );
        let paths: Vec<Option<String>> = event_projects(&db)
            .into_iter()
            .map(|(_, path)| path)
            .collect();
        assert_eq!(
            paths,
            ["example/kept", "example/lost", "example/kept"].map(|path| Some(path.to_owned()))
        );
        compare_with_events(&db, &TimeZone::UTC);
    }
}

#[test]
fn session_title_obeys_duplicate_policy_and_survives_reprice() {
    for (policy, expected) in [(Ignore, "first"), (Replace, "second"), (Max, "second")] {
        let mut db = memory_db();
        let mut first = record(1, 10, 0);
        first.session_title = Some("first".into());
        let mut second = first.clone();
        second.session_title = Some("second".into());
        write_usage(
            &mut db,
            &[(first, Ignore), (second, policy)],
            UsageFile::State(&file("source.jsonl")),
            &fixed_price(5),
            &TimeZone::UTC,
        )
        .unwrap();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let captured = Arc::clone(&seen);
        let pricer: Pricer = Arc::new(move |record| {
            *captured.lock().unwrap() = record.session_title.clone();
            priced("example-price", 0, 5)
        });
        reprice(
            &mut db,
            &[(None, "example-model".into())],
            &pricer,
            &TimeZone::UTC,
        )
        .unwrap();
        assert_eq!(seen.lock().unwrap().as_deref(), Some(expected));
    }
}

#[test]
fn ranked_reverse_file_arrival_matches_serial_ignore_replace_and_max() {
    let price: Pricer = Arc::new(|r| {
        priced(
            &r.model,
            0,
            (r.tokens.input + r.tokens.output + r.tokens.cache_read) as i64,
        )
    });
    for policy in [Ignore, Replace, Max] {
        let mut serial = memory_db();
        let mut parallel = memory_db();
        let a = file("a.jsonl");
        let b = file("b.jsonl");
        let mut first = record(1, 500, 0);
        first.model = "fictional-first".into();
        first.session = Some("one".into());
        first.effort = Some("low".into());
        first.cwd = Some("/project-one".into());
        first.duration_ms = Some(1200);
        first.first_token_ms = Some(150);
        let mut second = record(1, 99, 250);
        second.model = "fictional-last".into();
        second.session = Some("two".into());
        second.effort = Some("high".into());
        second.cwd = Some("/project-two".into());
        second.duration_ms = Some(2400);
        second.first_token_ms = Some(300);
        second.ts = second.ts.checked_add(jiff::Span::new().hours(3)).unwrap();
        for (db, reverse) in [(&mut serial, false), (&mut parallel, true)] {
            let mut pair = [(&a, &first), (&b, &second)];
            if reverse {
                pair.reverse();
            }
            for (file, r) in pair {
                if reverse {
                    crate::write::write_ranked(
                        db,
                        &[(r.clone(), policy)],
                        file,
                        &price,
                        &TimeZone::UTC,
                    )
                    .unwrap();
                } else {
                    write_usage(
                        db,
                        &[(r.clone(), policy)],
                        UsageFile::State(file),
                        &price,
                        &TimeZone::UTC,
                    )
                    .unwrap();
                }
            }
        }
        let row = |db: &Connection| {
            db.query_row("SELECT f.path,u.model,u.effort,u.session,p.path,u.ts,u.input,u.cache_read,u.cost,u.duration_ms,u.first_token_ms FROM usage_events u JOIN files f ON f.id=u.file_id JOIN projects p ON p.id=u.project_id",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,i64>(5)?,r.get::<_,i64>(6)?,r.get::<_,i64>(7)?,r.get::<_,i64>(8)?,r.get::<_,Option<i64>>(9)?,r.get::<_,Option<i64>>(10)?))).unwrap()
        };
        assert_eq!(row(&serial), row(&parallel), "{policy:?}");
        let groups = |db: &Connection| {
            crate::query_usage_groups(
                db,
                crate::UsageDimension::Session,
                crate::DateRange {
                    start: date(2026, 1, 2),
                    end: date(2026, 1, 2),
                },
                &TimeZone::UTC,
                None,
                crate::LedgerStatusFilter::All,
            )
            .unwrap()
        };
        assert_eq!(groups(&serial), groups(&parallel));
        let winner = if policy == Ignore { &a } else { &b };
        reset_file(
            &mut parallel,
            "example",
            "example-stream",
            &winner.path,
            &TimeZone::UTC,
        )
        .unwrap();
        assert!(groups(&parallel).is_empty());
    }
}

fn compare_model_hours_with_events(db: &Connection) {
    let diff: i64 = db
        .query_row(
            "WITH expected AS (
           SELECT (ts - ((ts % 3600000 + 3600000) % 3600000)),plugin_id,provider IS NOT NULL,
                  coalesce(provider,''),model,coalesce(effort,''),status<>0,coalesce(currency,''),
                  count(*),sum(input),sum(cache_read),sum(cache_write_5m),sum(cache_write_1h),
                  sum(output),sum(reasoning),sum(coalesce(cost,0)),max(ts),
                  sum(CASE WHEN duration_ms>0 THEN output ELSE 0 END),
                  sum(CASE WHEN duration_ms>0 THEN duration_ms ELSE 0 END),
                  sum(ifnull(first_token_ms,0)),count(first_token_ms)
           FROM usage_events GROUP BY 1,2,3,4,5,6,7,8
         ), lost AS (SELECT * FROM expected EXCEPT SELECT * FROM model_hours),
            extra AS (SELECT * FROM model_hours EXCEPT SELECT * FROM expected)
         SELECT (SELECT count(*) FROM lost) + (SELECT count(*) FROM extra)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(diff, 0);
}

fn compare_session_hours_with_events(db: &Connection) {
    let expected: Vec<_> = db
        .prepare(
            "SELECT (ts - ((ts % 3600000 + 3600000) % 3600000)) AS bucket,
                    plugin_id, session IS NOT NULL, ifnull(session, ''), model,
                    status <> 0, ifnull(currency, ''),
                    COUNT(*), SUM(output),
                    SUM(CASE WHEN duration_ms > 0 THEN output ELSE 0 END),
                    SUM(CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END),SUM(ifnull(first_token_ms,0)),COUNT(first_token_ms)
             FROM usage_events
             GROUP BY 1, 2, 3, 4, 5, 6, 7
             ORDER BY 1, 2, 3, 4, 5, 6, 7",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                (r.get::<_, i64>(10)?,r.get::<_, i64>(11)?,r.get::<_, i64>(12)?),
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let actual: Vec<_> = db
        .prepare(
            "SELECT bucket, plugin_id, known, session, model, unpriced, currency,
                    requests, output, timed_output, timed_duration_ms,timed_first_token_ms,first_token_requests
             FROM session_hours
             ORDER BY 1, 2, 3, 4, 5, 6, 7",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                (r.get::<_, i64>(10)?,r.get::<_, i64>(11)?,r.get::<_, i64>(12)?),
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn timing_fields_round_trip_obey_duplicate_policies_and_keep_rollups_consistent() {
    let mut db = memory_db();
    let tz = TimeZone::UTC;
    rebuild_rollup(&mut db, None, &tz).unwrap();

    let state_a = file("a.jsonl");
    let mut state_b = file("b.jsonl");
    state_b.plugin_id = "other-plugin".into();

    let mut r1 = record(1, 10, 0);
    r1.session = Some("s1".into());
    r1.cwd = Some("/proj-a".into());
    r1.tokens.output = 40;
    r1.duration_ms = Some(2000);
    r1.first_token_ms = Some(120);

    let mut r2 = record(2, 20, 0);
    r2.session = Some("s1".into());
    r2.cwd = Some("/proj-a".into());
    r2.tokens.output = 60;
    r2.duration_ms = None;
    r2.first_token_ms = None;

    let mut r3 = record(3, 30, 0);
    r3.plugin_id = "other-plugin".into();
    r3.dedup = dedup_key("other-plugin", &[Some(json!(3))]).unwrap();
    r3.session = Some("s2".into());
    r3.tokens.output = 80;
    r3.duration_ms = Some(4000);
    r3.first_token_ms = Some(500);

    // 1. 写入并读回
    write_usage(
        &mut db,
        &[(r1.clone(), Ignore), (r2.clone(), Ignore)],
        UsageFile::State(&state_a),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    write_usage(
        &mut db,
        &[(r3.clone(), Ignore)],
        UsageFile::State(&state_b),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    let page = crate::query_ledger_page(&db, &crate::LedgerFilter::default(), None, 10).unwrap();
    assert_eq!(page.rows.len(), 3);
    let timings: Vec<_> = page
        .rows
        .iter()
        .map(|row| (row.tokens.output, row.duration_ms, row.first_token_ms))
        .collect();
    assert!(timings.contains(&(40, Some(2000), Some(120))));
    assert!(timings.contains(&(60, None, None)));
    assert!(timings.contains(&(80, Some(4000), Some(500))));

    // 2. 同键更新：Ignore 保持旧值；Replace 改日期、改会话、改耗时有->无；Max 合并 token 且元数据按新记录（耗时无->有）
    let mut r1_ignored = r1.clone();
    r1_ignored.duration_ms = Some(9999);
    r1_ignored.first_token_ms = Some(999);
    write_usage(
        &mut db,
        &[(r1_ignored, Ignore)],
        UsageFile::State(&state_a),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    let mut r1_replaced = r1.clone();
    r1_replaced.ts = "2026-01-03T05:00:00Z".parse().unwrap();
    r1_replaced.session = Some("s1-moved".into());
    r1_replaced.duration_ms = None;
    r1_replaced.first_token_ms = None;
    let mut r2_merged = r2.clone();
    r2_merged.tokens.output = 30; // 小于旧值 60，Max 后应为 60
    r2_merged.effort = Some("high".into());
    r2_merged.duration_ms = Some(1500);
    r2_merged.first_token_ms = Some(200);
    write_usage(
        &mut db,
        &[(r1_replaced, Replace), (r2_merged, Max)],
        UsageFile::State(&state_a),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    let merged_row: (Option<String>, i64, Option<i64>, Option<i64>) = db
        .query_row(
            "SELECT effort, output, duration_ms, first_token_ms FROM usage_events WHERE dedup = ?1",
            [r2.dedup],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(merged_row, (Some("high".into()), 60, Some(1500), Some(200)));

    // 3. 重新计价后保持一致
    reprice(
        &mut db,
        &[(None, "example-model".into())],
        &fixed_price(25),
        &tz,
    )
    .unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    // 4. 清除一个插件（reset_file）后保持一致
    reset_file(
        &mut db,
        &state_b.plugin_id,
        &state_b.stream_id,
        &state_b.path,
        &tz,
    )
    .unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    // 5. purge 删除早于 2026-01-03 的记录后保持一致
    crate::write::purge(&mut db, date(2026, 1, 3), &tz).unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    // 6. 重建后保持一致
    let mut r4 = record(4, 15, 0);
    r4.ts = "2026-01-03T06:00:00Z".parse().unwrap();
    r4.session = Some("s1-moved".into());
    r4.tokens.output = 50;
    r4.duration_ms = Some(1000);
    write_usage(
        &mut db,
        &[(r4, Ignore)],
        UsageFile::State(&state_a),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    rebuild_rollup(&mut db, None, &tz).unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);
}

fn timing_sample(
    record: &UsageRecord,
    duration_ms: u64,
    first_token_ms: Option<u64>,
) -> model::RequestTiming {
    model::RequestTiming {
        plugin_id: record.plugin_id.clone(),
        dedup: record.dedup,
        duration_ms,
        first_token_ms,
    }
}

fn stored_timing(db: &Connection, record: &UsageRecord) -> (Option<u64>, Option<u64>, i64) {
    db.query_row(
        "SELECT duration_ms, first_token_ms, timing_filled_mask FROM usage_events
         WHERE plugin_id=?1 AND dedup=?2",
        rusqlite::params![record.plugin_id, record.dedup],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn timing_file(name: &str) -> FileState {
    let mut state = file(name);
    state.stream_id = "timing-source".into();
    state
}

#[test]
fn request_timing_snapshot_matches_both_orders_and_preserves_usage_price() {
    use crate::request_timing::write_snapshot;

    let mut db = memory_db();
    let tz = TimeZone::UTC;
    rebuild_rollup(&mut db, None, &tz).unwrap();
    let usage = file("usage.jsonl");
    let source = timing_file("timing.sqlite");

    let mut first = record(1, 10, 3);
    first.tokens.output = 40;
    first.session = Some("session".into());
    // 原生首字缺总耗时时，保留原生首字，不用新来源的首字替换。
    first.first_token_ms = Some(250);
    let mut later = record(2, 20, 4);
    later.tokens.output = 60;
    later.session = first.session.clone();
    write_usage(
        &mut db,
        &[(first.clone(), Ignore)],
        UsageFile::State(&usage),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    let snapshot = [
        timing_sample(&first, 2000, Some(300)),
        timing_sample(&later, 3000, Some(400)),
    ];
    let (days, _) = write_snapshot(&mut db, &snapshot, &source, &tz).unwrap();
    assert_eq!(days, BTreeSet::from([date(2026, 1, 2)]));
    assert_eq!(stored_timing(&db, &first), (Some(2000), Some(250), 1));
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM usage_events", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    write_usage(
        &mut db,
        &[(later.clone(), Ignore)],
        UsageFile::State(&usage),
        &fixed_price(20),
        &tz,
    )
    .unwrap();
    assert_eq!(stored_timing(&db, &later), (Some(3000), Some(400), 3));
    assert_eq!(
        db.query_row(
            "SELECT SUM(cost), SUM(input), SUM(cache_read), SUM(output), COUNT(*),
                    COUNT(*) FILTER (WHERE price_model='example-price' AND price_from='2025-01-01' AND tier=0 AND status=0 AND currency='USD')
             FROM usage_events",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?,
                      row.get::<_, i64>(3)?, row.get::<_, i64>(4)?, row.get::<_, i64>(5)?)),
        )
        .unwrap(),
        (30, 30, 7, 100, 2, 2)
    );
    assert_eq!(
        db.query_row(
            "SELECT SUM(timed_output),SUM(timed_duration_ms) FROM daily_rollup",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        )
        .unwrap(),
        (100, 5000)
    );
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    // 同一完整快照重读不会重复计数，也不产生刷新。
    let repeated = write_snapshot(&mut db, &snapshot, &source, &tz).unwrap();
    assert_eq!(repeated, (BTreeSet::new(), false));

    // 晚到新耗时替换补录字段，但不会覆盖原生首字。
    let updated = [
        timing_sample(&first, 1000, Some(100)),
        timing_sample(&later, 1500, Some(200)),
    ];
    write_snapshot(&mut db, &updated, &source, &tz).unwrap();
    assert_eq!(stored_timing(&db, &first), (Some(1000), Some(250), 1));
    assert_eq!(stored_timing(&db, &later), (Some(1500), Some(200), 3));
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);

    // 已存在的原生耗时后续由真实用量更新时优先。
    later.duration_ms = Some(700);
    later.first_token_ms = Some(100);
    write_usage(
        &mut db,
        &[(later.clone(), Replace)],
        UsageFile::State(&usage),
        &fixed_price(20),
        &tz,
    )
    .unwrap();
    assert_eq!(stored_timing(&db, &later), (Some(700), Some(100), 0));

    // 明确删除计时来源仅撤补录字段；自然消失不会触发 reset_file。
    let affected = reset_file(
        &mut db,
        &source.plugin_id,
        &source.stream_id,
        &source.path,
        &tz,
    )
    .unwrap();
    assert_eq!(affected, BTreeSet::from([date(2026, 1, 2)]));
    assert_eq!(stored_timing(&db, &first), (None, Some(250), 0));
    assert_eq!(stored_timing(&db, &later), (Some(700), Some(100), 0));
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);
}

#[test]
fn request_timing_conflict_invalid_scope_and_purge_never_fabricate_usage() {
    use crate::request_timing::write_snapshot;

    let mut db = memory_db();
    let tz = TimeZone::UTC;
    rebuild_rollup(&mut db, None, &tz).unwrap();
    let state = file("usage.jsonl");
    let a = timing_file("a.sqlite");
    let b = timing_file("b.sqlite");
    let mut other = record(2, 20, 0);
    let first = record(1, 10, 0);
    other.plugin_id = "other".into();
    other.dedup = first.dedup;
    let mut other_state = file("other.jsonl");
    other_state.plugin_id = other.plugin_id.clone();
    write_usage(
        &mut db,
        &[(first.clone(), Ignore)],
        UsageFile::State(&state),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    write_usage(
        &mut db,
        &[(other.clone(), Ignore)],
        UsageFile::State(&other_state),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    let sample = timing_sample(&first, 1000, Some(50));
    let conflict = timing_sample(&first, 2000, Some(50));
    write_snapshot(&mut db, std::slice::from_ref(&sample), &a, &tz).unwrap();
    assert_eq!(stored_timing(&db, &first), (Some(1000), Some(50), 3));
    assert_eq!(stored_timing(&db, &other), (None, None, 0));
    write_snapshot(&mut db, std::slice::from_ref(&conflict), &b, &tz).unwrap();
    assert_eq!(stored_timing(&db, &first), (None, None, 0));
    write_snapshot(&mut db, std::slice::from_ref(&sample), &b, &tz).unwrap();
    assert_eq!(stored_timing(&db, &first), (Some(1000), Some(50), 3));
    // 同源重复但不同值也不可借另一来源掩盖。
    write_snapshot(&mut db, &[sample.clone(), conflict], &b, &tz).unwrap();
    assert_eq!(stored_timing(&db, &first), (None, None, 0));
    write_snapshot(&mut db, &[], &b, &tz).unwrap();
    assert_eq!(stored_timing(&db, &first), (Some(1000), Some(50), 3));
    assert!(matches!(
        write_snapshot(&mut db, &[timing_sample(&other, 1000, None)], &a, &tz),
        Err(StoreError::FileScopeMismatch)
    ));
    assert_eq!(stored_timing(&db, &first), (Some(1000), Some(50), 3));
    write_snapshot(
        &mut db,
        &[
            timing_sample(&first, 0, None),
            timing_sample(&first, 1000, Some(1001)),
            timing_sample(&first, u64::MAX, None),
        ],
        &a,
        &tz,
    )
    .unwrap();
    assert_eq!(stored_timing(&db, &first), (None, None, 0));

    write_snapshot(&mut db, std::slice::from_ref(&sample), &a, &tz).unwrap();
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);
    crate::write::purge(&mut db, date(2026, 1, 3), &tz).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM request_timing_sources", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    write_snapshot(&mut db, &[sample], &a, &tz).unwrap();
    let stats = write_usage(
        &mut db,
        &[(first, Ignore)],
        UsageFile::State(&state),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    assert_eq!(stats.purged, 1);
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM usage_events", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);
}

/// V16 既有时长和首字作为原生字段保留；不会被独立来源覆盖。
#[test]
fn request_timing_v17_migration_preserves_native_and_aggregate_semantics() {
    use crate::request_timing::write_snapshot;
    let mut db = Connection::open_in_memory().unwrap();
    for migration in &MIGRATIONS[..16] {
        db.execute_batch(migration).unwrap();
    }
    let tz = TimeZone::UTC;
    let first = record(1, 10, 0);
    let mut aggregate = record(2, 20, 0);
    aggregate.granularity = Granularity::Aggregate;
    db.execute_batch(
        "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
         VALUES(1,'example','example-stream','fixture','key',0,0,0,0,0,0)",
    ).unwrap();
    db.execute(
        "INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,subagent,granularity,input,
          cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost,duration_ms,first_token_ms)
         VALUES('example',1,?1,?2,'native-model',0,0,10,0,0,0,1,0,0,'USD',123,900,100)",
        rusqlite::params![first.dedup, first.ts.as_millisecond()],
    ).unwrap();
    db.execute_batch(MIGRATIONS[16]).unwrap();
    db.execute_batch(MIGRATIONS[17]).unwrap();
    rebuild_rollup(&mut db, None, &tz).unwrap();
    assert_eq!(stored_timing(&db, &first), (Some(900), Some(100), 0));
    let mut partial = record(3, 30, 0);
    partial.first_token_ms = Some(700);
    let state = file("usage.jsonl");
    write_usage(
        &mut db,
        &[(aggregate.clone(), Ignore), (partial.clone(), Ignore)],
        UsageFile::State(&state),
        &fixed_price(10),
        &tz,
    )
    .unwrap();
    write_snapshot(
        &mut db,
        &[
            timing_sample(&first, 800, Some(30)),
            timing_sample(&aggregate, 800, Some(30)),
            timing_sample(&partial, 600, Some(30)),
        ],
        &timing_file("source.sqlite"),
        &tz,
    )
    .unwrap();
    assert_eq!(stored_timing(&db, &first), (Some(900), Some(100), 0));
    assert_eq!(stored_timing(&db, &aggregate), (None, None, 0));
    assert_eq!(stored_timing(&db, &partial), (None, Some(700), 0));
    compare_with_events(&db, &tz);
    compare_session_hours_with_events(&db);
    compare_model_hours_with_events(&db);
}

#[test]
fn request_timing_fills_only_missing_first_token_for_equal_native_duration() {
    use crate::request_timing::write_snapshot;
    let tz = TimeZone::UTC;
    for timing_first in [false, true] {
        let mut db = memory_db();
        rebuild_rollup(&mut db, None, &tz).unwrap();
        let usage = file("usage.jsonl");
        let source = timing_file("timing.sqlite");
        let mut request = record(1, 50, 0);
        request.duration_ms = Some(1000);
        let timing = timing_sample(&request, 1000, Some(0));
        if timing_first {
            write_snapshot(&mut db, std::slice::from_ref(&timing), &source, &tz).unwrap();
        }
        write_usage(
            &mut db,
            &[(request.clone(), Ignore)],
            UsageFile::State(&usage),
            &fixed_price(123),
            &tz,
        )
        .unwrap();
        if !timing_first {
            assert_eq!(stored_timing(&db, &request), (Some(1000), None, 0));
            write_snapshot(&mut db, std::slice::from_ref(&timing), &source, &tz).unwrap();
        }
        assert_eq!(stored_timing(&db, &request), (Some(1000), Some(0), 2));

        // 原生总耗时和来源总耗时不相同，不能仅借用首字。
        write_snapshot(
            &mut db,
            &[timing_sample(&request, 1001, Some(100))],
            &source,
            &tz,
        )
        .unwrap();
        assert_eq!(stored_timing(&db, &request), (Some(1000), None, 0));

        write_snapshot(
            &mut db,
            &[timing_sample(&request, 1000, Some(100))],
            &source,
            &tz,
        )
        .unwrap();
        assert_eq!(stored_timing(&db, &request), (Some(1000), Some(100), 2));
        // 清除独立计时来源只撤独立首字，原生时长与速率统计仍保留。
        reset_file(
            &mut db,
            &source.plugin_id,
            &source.stream_id,
            &source.path,
            &tz,
        )
        .unwrap();
        assert_eq!(stored_timing(&db, &request), (Some(1000), None, 0));
        assert_eq!(
            db.query_row(
                "SELECT SUM(cost),SUM(timed_output),SUM(timed_duration_ms) FROM daily_rollup",
                [],
                |row| Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?
                ))
            )
            .unwrap(),
            (123, 1, 1000)
        );
        compare_with_events(&db, &tz);
        compare_session_hours_with_events(&db);
        compare_model_hours_with_events(&db);
    }
}
