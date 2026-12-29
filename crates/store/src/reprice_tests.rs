use std::{
    collections::{BTreeMap, BTreeSet},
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
    Currency, DuplicatePolicy::Ignore, FileState, Granularity, Money, Priced, Pricer,
    PricingStatus, ServiceTier, TokenCounts, UsageRecord, WriteRequest, dedup_key,
};
use rusqlite::Connection;
use serde_json::json;

use crate::{
    ChangeSignal, MIGRATIONS, PricingCombo, StoreError, UsageFile, open, open_read_only,
    query_pricing_combos, query_pricing_state, rebuild_rollup, reprice_with_state, spawn_writer,
    write_usage,
};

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
            "pikatok-reprice-{}-{time}-{}",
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
    for sql in MIGRATIONS {
        db.execute_batch(sql).unwrap();
    }
    db.pragma_update(None, "foreign_keys", true).unwrap();
    db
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

fn record(key: u64, provider: Option<&str>, model: &str, ts: &str, input: u64) -> UsageRecord {
    UsageRecord {
        plugin_id: "example".into(),
        stream_id: "example-stream".into(),
        dedup: dedup_key("example", &[Some(json!(key))]).unwrap(),
        dedup_parts: vec![json!(key)],
        ts: ts.parse().unwrap(),
        model: model.into(),
        provider: provider.map(str::to_owned),
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 10,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

fn priced(model: &str, tier: u8, nano: i64, currency: Currency) -> Priced {
    Priced {
        status: PricingStatus::Priced,
        price_model: Some(model.into()),
        price_from: Some(date(2025, 9, 29).try_into().unwrap()),
        tier: Some(tier),
        cost: Some(Money { nano, currency }),
    }
}

fn unpriced(status: PricingStatus, price_model: Option<&str>) -> Priced {
    Priced {
        status,
        price_model: price_model.map(str::to_owned),
        price_from: None,
        tier: None,
        cost: None,
    }
}

fn assert_rollup_matches_events(db: &Connection, tz: &TimeZone) {
    type Key = (String, String, String, i64, i64, i64, String);
    type Totals = [i64; 8];
    let mut expected = BTreeMap::<Key, Totals>::new();
    let mut stmt = db
        .prepare(
            "SELECT ts, plugin_id, model, coalesce(project_id, 0), status, coalesce(tier, -1),
                    coalesce(currency, ''), input, cache_read, cache_write_5m, cache_write_1h,
                    output, reasoning, coalesce(cost, 0)
             FROM usage_events",
        )
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let day = Timestamp::from_millisecond(row.get(0).unwrap())
            .unwrap()
            .to_zoned(tz.clone())
            .date()
            .to_string();
        let key = (
            day,
            row.get(1).unwrap(),
            row.get(2).unwrap(),
            row.get(3).unwrap(),
            row.get(4).unwrap(),
            row.get(5).unwrap(),
            row.get(6).unwrap(),
        );
        let totals = expected.entry(key).or_default();
        totals[0] += 1;
        for (slot, column) in totals[1..].iter_mut().zip(7..14) {
            *slot += row.get::<_, i64>(column).unwrap();
        }
    }
    let mut actual = BTreeMap::<Key, Totals>::new();
    let mut stmt = db
        .prepare(
            "SELECT day, plugin_id, model, project_id, status, tier, currency, requests,
                    input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost
             FROM daily_rollup",
        )
        .unwrap();
    let mut rows = stmt.query([]).unwrap();
    while let Some(row) = rows.next().unwrap() {
        let key = (
            row.get(0).unwrap(),
            row.get(1).unwrap(),
            row.get(2).unwrap(),
            row.get(3).unwrap(),
            row.get(4).unwrap(),
            row.get(5).unwrap(),
            row.get(6).unwrap(),
        );
        let totals = [
            row.get(7).unwrap(),
            row.get(8).unwrap(),
            row.get(9).unwrap(),
            row.get(10).unwrap(),
            row.get(11).unwrap(),
            row.get(12).unwrap(),
            row.get(13).unwrap(),
            row.get(14).unwrap(),
        ];
        assert!(actual.insert(key, totals).is_none());
    }
    assert_eq!(actual, expected);
}

#[test]
fn reprice_updates_costs_statuses_and_rebuilds_daily_rollup() {
    let mut db = memory_db();
    let initial: Pricer = Arc::new(|record| match record.model.as_str() {
        "model-a" => priced("price-a", 0, 1_000, Currency::Usd),
        "model-b" => unpriced(PricingStatus::UnpricedModel, None),
        _ => priced("price-other", 0, 500, Currency::Usd),
    });
    let records = vec![
        (
            record(1, None, "model-a", "2026-01-02T01:00:00Z", 100),
            Ignore,
        ),
        (
            record(2, None, "model-a", "2026-01-03T01:00:00Z", 300_000),
            Ignore,
        ),
        (
            record(3, Some("p1"), "model-b", "2026-01-02T02:00:00Z", 200),
            Ignore,
        ),
        (
            record(4, Some("p2"), "model-keep", "2026-01-02T03:00:00Z", 50),
            Ignore,
        ),
    ];
    write_usage(
        &mut db,
        &records,
        UsageFile::State(&file()),
        &initial,
        &TimeZone::UTC,
    )
    .unwrap();

    let updated: Pricer = Arc::new(|record| match record.model.as_str() {
        // 高档位无法匹配时保持未计价（cost 为 None），不退回低档或记 0。
        "model-a" if record.tokens.input > 200_000 => {
            unpriced(PricingStatus::TierUnmatched, Some("price-a"))
        }
        "model-a" => priced("price-a", 0, 2_500, Currency::Usd),
        // 原先未定价的模型新增价格后变为已计价。
        "model-b" => priced("price-b", 1, 8_000, Currency::Cny),
        _ => priced("price-other", 0, 999_999, Currency::Usd),
    });
    let digests = BTreeMap::from([
        ("price-a".into(), "digest-a-v2".into()),
        ("price-b".into(), "digest-b-v1".into()),
        ("price-other".into(), "digest-other-v1".into()),
    ]);
    let affected = reprice_with_state(
        &mut db,
        &[
            (None, "model-a".into()),
            (Some("p1".into()), "model-b".into()),
        ],
        Some(&digests),
        &updated,
        &TimeZone::UTC,
    )
    .unwrap();

    assert_eq!(
        affected,
        BTreeSet::from([date(2026, 1, 2), date(2026, 1, 3)])
    );
    assert_rollup_matches_events(&db, &TimeZone::UTC);

    // 未选中的组合保持原价。
    let kept_cost: i64 = db
        .query_row(
            "SELECT cost FROM usage_events WHERE model = 'model-keep'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept_cost, 500);

    // 无法定档的记录 status = TierUnmatched 且 cost IS NULL。
    let unmatched: (i64, Option<i64>, Option<String>) = db
        .query_row(
            "SELECT status, cost, price_model FROM usage_events WHERE input = 300000",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        unmatched,
        (
            i64::from(PricingStatus::TierUnmatched),
            None,
            Some("price-a".into())
        )
    );

    assert_eq!(query_pricing_state(&db).unwrap(), digests);
}

#[test]
fn writer_reprice_batches_only_persist_pricing_state_on_final_batch_and_rollback_on_failure() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    rebuild_rollup(&mut db, None, &TimeZone::UTC).unwrap();
    let initial: Pricer = Arc::new(|_| priced("price-v1", 0, 100, Currency::Usd));
    write_usage(
        &mut db,
        &[
            (
                record(1, None, "model-a", "2026-01-02T01:00:00Z", 10),
                Ignore,
            ),
            (
                record(2, Some("p1"), "model-b", "2026-01-02T02:00:00Z", 20),
                Ignore,
            ),
        ],
        UsageFile::State(&file()),
        &initial,
        &TimeZone::UTC,
    )
    .unwrap();

    let old_digests = BTreeMap::from([
        ("price-a".into(), "old-a".into()),
        ("removed-model".into(), "old-removed".into()),
    ]);
    reprice_with_state(&mut db, &[], Some(&old_digests), &initial, &TimeZone::UTC).unwrap();

    // 场景 1：第一批（digests: None）提交后不写 pricing_state；第二批失败时回滚，pricing_state 保持旧值。
    let fail_on_b: Pricer = Arc::new(|record| {
        if record.model == "model-b" {
            // status 为 Priced 但 cost 为 None，触发 InvalidPrice。
            Priced {
                status: PricingStatus::Priced,
                price_model: Some("price-b".into()),
                price_from: None,
                tier: Some(0),
                cost: None,
            }
        } else {
            priced("price-a", 0, 200, Currency::Usd)
        }
    });
    let new_digests = BTreeMap::from([
        ("price-a".into(), "new-a".into()),
        ("price-b".into(), "new-b".into()),
    ]);
    let writer = spawn_writer(db, initial.clone(), TimeZone::UTC).unwrap();
    writer
        .sender
        .send(WriteRequest::SetPricer(fail_on_b))
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::PricerApplied
    );
    writer
        .sender
        .send(WriteRequest::Reprice {
            groups: vec![(None, "model-a".into())],
            digests: None,
        })
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::Repriced
    );
    // 第一批完成但未写 pricing_state。
    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(query_pricing_state(&reader).unwrap(), old_digests);
    let cost_a: i64 = reader
        .query_row(
            "SELECT cost FROM usage_events WHERE model = 'model-a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cost_a, 200);

    // 第二批携带 digests 但在计价时失败：整批回滚，pricing_state 仍为旧值。
    writer
        .sender
        .send(WriteRequest::Reprice {
            groups: vec![(Some("p1".into()), "model-b".into())],
            digests: Some(new_digests.clone()),
        })
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT),
        Err(RecvTimeoutError::Disconnected)
    );
    assert!(matches!(writer.join(), Err(StoreError::InvalidPrice)));
    assert_eq!(query_pricing_state(&reader).unwrap(), old_digests);
    let cost_b: i64 = reader
        .query_row(
            "SELECT cost FROM usage_events WHERE model = 'model-b'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cost_b, 100);
    assert_rollup_matches_events(&reader, &TimeZone::UTC);
    drop(reader);

    // 场景 2：修复计价函数后重跑最后一批，成功更新 model-b 并全量替换 pricing_state（旧条目被清除）。
    let fixed: Pricer = Arc::new(|record| match record.model.as_str() {
        "model-b" => priced("price-b", 0, 300, Currency::Usd),
        _ => priced("price-a", 0, 200, Currency::Usd),
    });
    let writer = spawn_writer(open(dir.db()).unwrap(), fixed, TimeZone::UTC).unwrap();
    writer
        .sender
        .send(WriteRequest::Reprice {
            groups: vec![(Some("p1".into()), "model-b".into())],
            digests: Some(new_digests.clone()),
        })
        .unwrap();
    assert_eq!(
        writer.signals.recv_timeout(WAIT).unwrap(),
        ChangeSignal::Repriced
    );
    writer.join().unwrap();

    let reader = open_read_only(dir.db()).unwrap();
    assert_eq!(query_pricing_state(&reader).unwrap(), new_digests);
    let cost_b: i64 = reader
        .query_row(
            "SELECT cost FROM usage_events WHERE model = 'model-b'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cost_b, 300);
    assert_rollup_matches_events(&reader, &TimeZone::UTC);
}

#[test]
fn query_pricing_combos_and_state_support_skipping_unchanged_groups() {
    let mut db = memory_db();
    assert!(query_pricing_combos(&db).unwrap().is_empty());
    assert!(query_pricing_state(&db).unwrap().is_empty());

    let pricer: Pricer = Arc::new(|record| match record.model.as_str() {
        "model-a" => priced("price-a", 0, 100, Currency::Usd),
        _ => unpriced(PricingStatus::UnpricedModel, None),
    });
    write_usage(
        &mut db,
        &[
            (
                record(1, None, "model-a", "2026-01-02T01:00:00Z", 10),
                Ignore,
            ),
            (
                record(2, None, "model-a", "2026-01-02T02:00:00Z", 20),
                Ignore,
            ),
            (
                record(3, Some("p1"), "model-a", "2026-01-02T03:00:00Z", 30),
                Ignore,
            ),
            (
                record(4, Some("p1"), "model-b", "2026-01-02T04:00:00Z", 40),
                Ignore,
            ),
        ],
        UsageFile::State(&file()),
        &pricer,
        &TimeZone::UTC,
    )
    .unwrap();

    let sql = format!(
        "EXPLAIN QUERY PLAN {}",
        crate::pricing_state::PRICING_COMBOS_SQL
    );
    let plan = db
        .prepare(&sql)
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("; ");
    assert!(
        plan.contains("COVERING INDEX usage_events_provider_model_price"),
        "{plan}"
    );
    assert!(!plan.contains("TEMP B-TREE"), "{plan}");

    let combos = query_pricing_combos(&db).unwrap();
    assert_eq!(
        combos,
        vec![
            PricingCombo {
                provider: None,
                model: "model-a".into(),
                price_model: Some("price-a".into()),
                plugin_id: "example".into(),
                requests: 2,
            },
            PricingCombo {
                provider: Some("p1".into()),
                model: "model-a".into(),
                price_model: Some("price-a".into()),
                plugin_id: "example".into(),
                requests: 1,
            },
            PricingCombo {
                provider: Some("p1".into()),
                model: "model-b".into(),
                price_model: None,
                plugin_id: "example".into(),
                requests: 1,
            },
        ]
    );

    // 写入空 groups + Some(digests) 时仅更新 pricing_state。
    let digests = BTreeMap::from([("price-a".into(), "same-digest".into())]);
    let affected =
        reprice_with_state(&mut db, &[], Some(&digests), &pricer, &TimeZone::UTC).unwrap();
    assert!(affected.is_empty());
    let stored = query_pricing_state(&db).unwrap();
    assert_eq!(stored, digests);

    // 模拟 pricing 侧筛选：摘要不变且匹配模型不变的组合不被选中，仅未匹配组合被选中。
    let selected: Vec<_> = combos
        .iter()
        .filter(|combo| match combo.price_model.as_deref() {
            Some(id) => stored.get(id).map(String::as_str) != Some("same-digest"),
            None => true,
        })
        .map(|combo| (combo.provider.clone(), combo.model.clone()))
        .collect();
    assert_eq!(selected, vec![(Some("p1".into()), "model-b".into())]);
}

#[test]
fn scoped_reprice_does_not_touch_other_plugins_or_unchanged_history() {
    let mut db = memory_db();
    let initial: Pricer = Arc::new(|_| priced("model-price", 0, 1_000, Currency::Usd));
    for (plugin, day, key) in [
        ("scope-a", "2026-01-02T01:00:00Z", 41),
        ("scope-a", "2026-01-03T01:00:00Z", 42),
        ("scope-b", "2026-01-03T01:00:00Z", 43),
    ] {
        let mut file = file();
        file.plugin_id = plugin.into();
        let mut record = record(key, None, "same-model", day, 100);
        record.plugin_id = plugin.into();
        write_usage(
            &mut db,
            &[(record, Ignore)],
            UsageFile::State(&file),
            &initial,
            &TimeZone::UTC,
        )
        .unwrap();
    }
    db.execute_batch(
        "CREATE TEMP TABLE changed(plugin_id TEXT NOT NULL, cost INTEGER);
         CREATE TEMP TRIGGER watch_billing AFTER UPDATE OF cost ON usage_events BEGIN
          INSERT INTO changed VALUES(NEW.plugin_id, NEW.cost); END;",
    )
    .unwrap();
    let current: Pricer = Arc::new(|record| {
        let day = record.ts.to_zoned(TimeZone::UTC).date();
        let nano = if day >= date(2026, 1, 3) {
            2_500
        } else {
            1_000
        };
        priced("model-price", 0, nano, Currency::Usd)
    });
    let groups = [model::RepriceGroup {
        plugin_id: "scope-a".into(),
        provider: None,
        model: "same-model".into(),
    }];
    let digests = BTreeMap::from([("model-price".into(), "digest-latest".into())]);
    let affected = crate::write::reprice_scoped_with_state(
        &mut db,
        &groups,
        &[],
        crate::write::RepriceProgress::default(),
        Some(&digests),
        &current,
        &TimeZone::UTC,
    )
    .unwrap();
    assert_eq!(affected, BTreeSet::from([date(2026, 1, 3)]));
    assert_eq!(query_pricing_state(&db).unwrap(), digests);
    let changed = db
        .prepare("SELECT plugin_id, cost FROM changed")
        .unwrap()
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(changed, [("scope-a".into(), 2_500)]);
    assert_rollup_matches_events(&db, &TimeZone::UTC);
}

#[test]
fn legacy_status_reclassification_preserves_bills_and_rounds_fractional_cutoff_up() {
    let mut db = memory_db();
    let old: Pricer = Arc::new(|record| {
        if record.tokens.input == 2 {
            priced("model-price", 0, 987_654, Currency::Usd)
        } else {
            unpriced(PricingStatus::UnpricedVariant, Some("model-price"))
        }
    });
    let records = [
        (
            record(1, None, "same-model", "1969-12-31T23:59:59.997Z", 2),
            Ignore,
        ),
        (
            record(2, None, "same-model", "1969-12-31T23:59:59.998Z", 3),
            Ignore,
        ),
        (
            record(3, None, "same-model", "1969-12-31T23:59:59.999Z", 4),
            Ignore,
        ),
    ];
    write_usage(
        &mut db,
        &records,
        UsageFile::State(&file()),
        &old,
        &TimeZone::UTC,
    )
    .unwrap();
    let new: Pricer = Arc::new(|_| panic!("legacy status correction must not reprice any row"));
    let group = model::RepriceGroup {
        plugin_id: "example".into(),
        provider: None,
        model: "same-model".into(),
    };
    let boundaries = [(group, "1969-12-31T23:59:59.998500Z".parse().unwrap())];
    let marker = BTreeMap::from([("\0effective-dates-v1".into(), "1".into())]);
    let run = |conn: &mut Connection| {
        crate::write::reprice_scoped_with_state(
            conn,
            &[],
            &boundaries,
            crate::write::RepriceProgress::default(),
            Some(&marker),
            &new,
            &TimeZone::UTC,
        )
        .unwrap()
    };
    assert_eq!(run(&mut db), BTreeSet::from([date(1969, 12, 31)]));
    assert_eq!(query_pricing_state(&db).unwrap(), marker);
    assert!(run(&mut db).is_empty());

    let rows = db
        .prepare("SELECT status,cost,price_from FROM usage_events ORDER BY ts")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (
                i64::from(PricingStatus::Priced),
                Some(987_654),
                Some("2025-09-29".into())
            ),
            (i64::from(PricingStatus::NoEffectivePrice), None, None),
            (i64::from(PricingStatus::UnpricedVariant), None, None),
        ]
    );
    assert_rollup_matches_events(&db, &TimeZone::UTC);
}

#[test]
fn reprice_journal_migration_keeps_old_costs_and_rebuilds_exact_combo_index() {
    let mut db = Connection::open_in_memory().unwrap();
    for sql in &MIGRATIONS[..14] {
        db.execute_batch(sql).unwrap();
    }
    // 现行写入器用于构造样本，测试旧计价迁移前恢复旧的账本结构。
    db.execute_batch(MIGRATIONS[16]).unwrap();
    db.execute_batch("ALTER TABLE daily_rollup ADD COLUMN timed_first_token_ms INTEGER NOT NULL DEFAULT 0;
                      ALTER TABLE daily_rollup ADD COLUMN first_token_requests INTEGER NOT NULL DEFAULT 0;").unwrap();
    let pricer: Pricer = Arc::new(|_| priced("archived", 0, 12345, Currency::Usd));
    write_usage(
        &mut db,
        &[(
            record(42, None, "archived", "2026-01-02T01:00:00Z", 10),
            Ignore,
        )],
        UsageFile::State(&file()),
        &pricer,
        &TimeZone::UTC,
    )
    .unwrap();
    db.execute_batch("DROP TABLE request_timing_sources; ALTER TABLE usage_events DROP COLUMN timing_filled_mask;
                          ALTER TABLE daily_rollup DROP COLUMN first_token_requests;
                          ALTER TABLE daily_rollup DROP COLUMN timed_first_token_ms;").unwrap();
    let amount = |db: &Connection, table: &str| {
        db.query_row(&format!("SELECT sum(cost) FROM {table}"), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    for _ in 0..2 {
        db.execute_batch(MIGRATIONS[14]).unwrap();
        assert_eq!(amount(&db, "usage_events"), 12345);
        assert_eq!(amount(&db, "daily_rollup"), 12345);
        assert!(
            crate::query_reprice_journal(&db, "synthetic")
                .unwrap()
                .target
                .is_none()
        );
    }
    crate::drop_secondary_indexes(&mut db).unwrap();
    crate::ensure_indexes(&mut db).unwrap();
    let columns = db.prepare("SELECT name FROM pragma_index_info('usage_events_provider_model_price') ORDER BY seqno").unwrap()
        .query_map([], |r| r.get::<_,String>(0)).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(columns, ["provider", "model", "price_model", "plugin_id"]);
}

#[test]
fn failure_to_checkpoint_rolls_back_billing_and_rollup_for_the_batch() {
    let mut db = memory_db();
    let old: Pricer = Arc::new(|_| priced("m", 0, 101, Currency::Usd));
    let new: Pricer = Arc::new(|_| priced("m", 0, 222, Currency::Usd));
    write_usage(
        &mut db,
        &[(record(1, None, "m", "2026-01-02T01:00:00Z", 10), Ignore)],
        UsageFile::State(&file()),
        &old,
        &TimeZone::UTC,
    )
    .unwrap();
    let group = model::RepriceGroup {
        plugin_id: "example".into(),
        provider: None,
        model: "m".into(),
    };
    let groups = vec![group];
    let plan = model::RepricePlan {
        target: "synthetic".into(),
        pending: groups.clone(),
    };
    db.execute_batch(
        "CREATE TEMP TRIGGER deny_progress BEFORE UPDATE OF applied ON reprice_work
                      BEGIN SELECT RAISE(ABORT,'synthetic interrupt'); END;",
    )
    .unwrap();
    let error = crate::write::reprice_scoped_with_state(
        &mut db,
        &groups,
        &[],
        crate::write::RepriceProgress {
            plan: Some(&plan),
            transient_target: None,
        },
        None,
        &new,
        &TimeZone::UTC,
    )
    .unwrap_err();
    assert!(error.to_string().contains("synthetic interrupt"));
    for table in ["usage_events", "daily_rollup"] {
        assert_eq!(
            db.query_row(&format!("SELECT sum(cost) FROM {table}"), [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            101
        );
    }
    let journal = crate::query_reprice_journal(&db, "synthetic").unwrap();
    assert!(journal.target.is_none() && journal.applied.is_empty());
}

#[test]
fn transient_ingest_checkpoint_failure_leaves_cursor_ledger_and_rollup_unchanged() {
    let mut db = memory_db();
    let pricer: Pricer = Arc::new(|_| priced("m", 0, 123, Currency::Usd));
    db.execute_batch(
        "CREATE TEMP TRIGGER deny_ingest_progress BEFORE INSERT ON reprice_ingest
            BEGIN SELECT RAISE(ABORT,'synthetic ingest interrupt'); END;",
    )
    .unwrap();
    let recs = [(record(2, None, "m", "2026-01-02T01:00:00Z", 10), Ignore)];
    let f = file();
    let batch = crate::write::UsageBatchItem {
        records: &recs,
        infos: &[],
        file: UsageFile::State(&f),
        bulk: false,
        ranked: false,
    };
    let result = crate::write::write_usage_group_with_target(
        &mut db,
        &[batch],
        &pricer,
        &TimeZone::UTC,
        Some("example-target"),
    );
    assert!(
        matches!(result, Err(StoreError::Sqlite(error)) if error.to_string().contains("synthetic ingest interrupt"))
    );
    for table in ["files", "usage_events", "daily_rollup", "reprice_ingest"] {
        let count = db
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(count, 0, "{table}");
    }
}
