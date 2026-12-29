use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::{
    SignedDuration, Timestamp,
    civil::{Date, date},
    tz::TimeZone,
};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
    ServiceTier, TokenCounts, UsageRecord, dedup_key,
};
use rusqlite::Connection;
use serde_json::Value;

use crate::{
    CurrencyTotals, DateRange, LedgerFilter, LedgerStatusFilter, StoreError, UsageDimension,
    UsageFile, UsageGroup, UsageGroupKey, UsageRange, local_date_range_bounds, open,
    open_read_only, query_daily_series, query_first_usage_day, query_ledger_page, query_overview,
    query_overview_range_report, query_panel_summary, query_sessions_page, query_stream_stats,
    query_unpriced_models, query_unpriced_summary, query_usage_groups, query_usage_plugin_ids,
    query_usage_totals, rebuild_rollup, write_usage,
};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-query-{}-{time}-{}",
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
fn groups_and_unfiltered_overview_share_a_read_transaction() {
    let tz = TimeZone::UTC;
    let (_dir, db) = setup_populated_db(&tz);
    let range = DateRange {
        start: date(2026, 12, 1),
        end: date(2026, 12, 7),
    };
    let tx = db.unchecked_transaction().unwrap();
    let overview = query_overview(&tx, range, None).unwrap();
    let groups = query_usage_groups(
        &tx,
        UsageDimension::Model,
        range,
        &tz,
        None,
        LedgerStatusFilter::Unpriced,
    )
    .unwrap();
    assert!(overview.totals.requests > 0);
    assert_eq!(
        groups.iter().map(|g| g.totals.requests).sum::<u64>(),
        overview.unpriced_requests
    );
    tx.commit().unwrap();
}

#[test]
fn settings_usage_badges_deduplicate_daily_rollups() {
    let dir = TestDir::new();
    let db = open(dir.db()).unwrap();
    assert!(crate::query_rollup_plugin_ids(&db).unwrap().is_empty());
    let sql =
        "INSERT INTO daily_rollup(day,plugin_id,model,project_id,status,tier,currency,requests,
        input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,cost)
        VALUES (?1,?2,'m',0,0,-1,'USD',1,1,0,0,0,0,0,0)";
    for pair in [
        ["2026-12-20", "b"],
        ["2026-12-19", "b"],
        ["2026-12-20", "a"],
    ] {
        db.execute(sql, pair).unwrap();
    }
    assert_eq!(crate::query_rollup_plugin_ids(&db).unwrap(), ["a", "b"]);
}

fn tokens(input: u64, cache_read: u64, output: u64) -> TokenCounts {
    TokenCounts {
        input,
        cache_read,
        cache_write_5m: 10,
        cache_write_1h: 5,
        output,
        reasoning: 3,
    }
}

fn file_state(
    plugin_id: &str,
    stream_id: &str,
    name: &str,
    bad_records: u64,
    last_error: Option<&str>,
    inapplicable: bool,
    read_at: &str,
) -> FileState {
    let path = if cfg!(windows) {
        PathBuf::from(format!("C:\\logs\\{plugin_id}\\{stream_id}\\{name}"))
    } else {
        PathBuf::from(format!("/logs/{plugin_id}/{stream_id}/{name}"))
    };
    FileState {
        plugin_id: plugin_id.into(),
        stream_id: stream_id.into(),
        path,
        file_key: format!("key-{plugin_id}-{stream_id}-{name}"),
        size: 128,
        mtime: read_at.parse().unwrap(),
        offset: 128,
        cursor: None,
        context: serde_json::Map::new(),
        bad_records,
        last_error: last_error.map(str::to_owned),
        inapplicable,
        read_at: read_at.parse().unwrap(),
    }
}

#[allow(clippy::too_many_arguments)]
fn record(
    id: &str,
    plugin_id: &str,
    stream_id: &str,
    ts: &str,
    model: &str,
    session: Option<&str>,
    cwd: Option<&str>,
    input: u64,
) -> UsageRecord {
    UsageRecord {
        plugin_id: plugin_id.into(),
        stream_id: stream_id.into(),
        dedup: dedup_key(plugin_id, &[Some(Value::String(id.into()))]).unwrap(),
        dedup_parts: Vec::new(),
        ts: ts.parse().unwrap(),
        model: model.into(),
        provider: Some("example".into()),
        service_tier: ServiceTier::Standard,
        session: session.map(str::to_owned),
        session_title: None,
        effort: None,
        cwd: cwd.map(str::to_owned),
        subagent: false,
        granularity: Granularity::Request,
        tokens: tokens(input, 50, 20),
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

fn test_pricer() -> Pricer {
    Arc::new(|r: &UsageRecord| match r.model.as_str() {
        "model-usd-t0" => Priced {
            status: PricingStatus::Priced,
            price_model: Some("usd-v1".into()),
            price_from: Some(date(2026, 1, 1).try_into().unwrap()),
            tier: Some(0),
            cost: Some(Money {
                nano: 1_000_000,
                currency: Currency::Usd,
            }),
        },
        "model-usd-t1" => Priced {
            status: PricingStatus::Priced,
            price_model: Some("usd-v1".into()),
            price_from: Some(date(2026, 1, 1).try_into().unwrap()),
            tier: Some(1),
            cost: Some(Money {
                nano: 5_000_000,
                currency: Currency::Usd,
            }),
        },
        "model-cny-t2" => Priced {
            status: PricingStatus::Priced,
            price_model: Some("cny-v1".into()),
            price_from: Some(date(2026, 1, 1).try_into().unwrap()),
            tier: Some(2),
            cost: Some(Money {
                nano: 7_000_000,
                currency: Currency::Cny,
            }),
        },
        "model-unknown" => Priced {
            status: PricingStatus::UnpricedModel,
            price_model: None,
            price_from: None,
            tier: None,
            cost: None,
        },
        _ => Priced {
            status: PricingStatus::TierUnknown,
            price_model: Some("partial".into()),
            price_from: Some(date(2026, 1, 1).try_into().unwrap()),
            tier: None,
            cost: None,
        },
    })
}

fn setup_populated_db(tz: &TimeZone) -> (TestDir, Connection) {
    let dir = TestDir::new();
    let mut writer = open(dir.db()).unwrap();
    rebuild_rollup(&mut writer, None, tz).unwrap();
    let pricer = test_pricer();

    let f_alpha_main = file_state(
        "plugin-alpha",
        "main",
        "a.jsonl",
        2,
        Some("bad json"),
        false,
        "2026-12-07T04:00:00Z",
    );
    let f_alpha_extra = file_state(
        "plugin-alpha",
        "main",
        "b.jsonl",
        1,
        Some("truncated"),
        false,
        "2026-12-07T06:00:00Z",
    );
    let f_alpha_empty = file_state(
        "plugin-alpha",
        "aux",
        "empty.jsonl",
        0,
        None,
        true,
        "2026-12-07T05:00:00Z",
    );
    let f_beta = file_state(
        "plugin-beta",
        "chat",
        "c.jsonl",
        0,
        None,
        false,
        "2026-12-07T07:00:00Z",
    );

    let mut r_reported = record(
        "r1",
        "plugin-alpha",
        "main",
        "2026-12-07T01:15:00Z", // 09:15 in Asia/Shanghai
        "model-usd-t0",
        Some("sess-1"),
        Some("/work/proj-a"),
        100,
    );
    r_reported.reported_cost = Some(Money {
        nano: 1_200_000,
        currency: Currency::Usd,
    });

    let batch_a1 = vec![
        (r_reported, DuplicatePolicy::Ignore),
        (
            record(
                "r2",
                "plugin-alpha",
                "main",
                "2026-12-07T01:15:00Z", // same ts as r1 to test (ts, id) tie-breaking
                "model-usd-t1",
                Some("sess-1"),
                Some("/work/proj-a"),
                200,
            ),
            DuplicatePolicy::Ignore,
        ),
        (
            record(
                "r3",
                "plugin-alpha",
                "main",
                "2026-12-06T16:30:00Z", // 2026-12-07 00:30 in Asia/Shanghai!
                "model-cny-t2",
                Some("sess-2"),
                None,
                300,
            ),
            DuplicatePolicy::Ignore,
        ),
        (
            record(
                "r4",
                "plugin-alpha",
                "main",
                "2026-12-05T10:00:00Z", // 2026-12-05 18:00 in Asia/Shanghai
                "model-unknown",
                Some("sess-old"),
                Some("/work/proj-b"),
                400,
            ),
            DuplicatePolicy::Ignore,
        ),
    ];
    write_usage(
        &mut writer,
        &batch_a1,
        UsageFile::State(&f_alpha_main),
        &pricer,
        tz,
    )
    .unwrap();

    let batch_a2 = vec![(
        record(
            "r5",
            "plugin-alpha",
            "main",
            "2026-12-04T02:00:00Z", // 2026-12-04 10:00 in Asia/Shanghai (in prev 7d)
            "model-usd-t0",
            None, // no session
            Some("/work/proj-a"),
            500,
        ),
        DuplicatePolicy::Ignore,
    )];
    write_usage(
        &mut writer,
        &batch_a2,
        UsageFile::State(&f_alpha_extra),
        &pricer,
        tz,
    )
    .unwrap();

    // Empty file with 0 records
    write_usage(
        &mut writer,
        &[],
        UsageFile::State(&f_alpha_empty),
        &pricer,
        tz,
    )
    .unwrap();

    let batch_b = vec![
        (
            record(
                "r6",
                "plugin-beta",
                "chat",
                "2026-12-01T03:00:00Z", // 2026-12-01 11:00 in Asia/Shanghai (in prev 7d: Nov 30..Dec 6)
                "model-cny-t2",
                Some("sess-1"), // same session id as plugin-alpha, different plugin
                Some("/work/proj-b"),
                600,
            ),
            DuplicatePolicy::Ignore,
        ),
        (
            record(
                "r7",
                "plugin-beta",
                "chat",
                "2026-11-29T03:00:00Z", // 2026-11-29 (8 days before Dec 7, outside prev 7d)
                "model-usd-t1",
                Some("sess-ancient"),
                Some("/work/proj-b"),
                700,
            ),
            DuplicatePolicy::Ignore,
        ),
        (
            record(
                "r8",
                "plugin-beta",
                "chat",
                "2026-12-07T02:00:00Z", // 10:00 in Asia/Shanghai
                "model-tier-unknown",
                Some("sess-beta-today"),
                None,
                800,
            ),
            DuplicatePolicy::Ignore,
        ),
    ];
    write_usage(
        &mut writer,
        &batch_b,
        UsageFile::State(&f_beta),
        &pricer,
        tz,
    )
    .unwrap();

    drop(writer);
    let reader = open_read_only(dir.db()).unwrap();
    (dir, reader)
}

#[test]
fn model_efforts_follow_ledger_filters_and_order() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let tz = TimeZone::UTC;
    rebuild_rollup(&mut db, None, &tz).unwrap();
    let early = "2026-12-01T00:00:00Z";
    let late = "2026-12-02T00:00:00Z";
    for plugin in ["alpha", "beta"] {
        let file = file_state(plugin, "main", "a.jsonl", 0, None, false, late);
        let mut batch = Vec::new();
        for (id, ts, level, input) in [
            ("1", early, Some("z"), 1),
            ("2", early, Some("z"), 1),
            ("3", early, Some("a"), 10),
            ("4", late, Some("c"), 10),
            ("5", late, Some("b"), 10),
            ("6", late, None, 100),
            ("7", late, Some(""), 100),
            ("8", late, Some("priced"), 100),
        ] {
            let model = if id == "8" { "model-usd-t0" } else { "unknown" };
            let mut r = record(id, plugin, "main", ts, model, None, None, input);
            r.effort = level.map(String::from);
            batch.push((r, DuplicatePolicy::Ignore));
        }
        write_usage(
            &mut db,
            &batch,
            UsageFile::State(&file),
            &test_pricer(),
            &tz,
        )
        .unwrap();
    }
    let mut filter = LedgerFilter::default();
    let all = crate::query_model_efforts(&db, &filter).unwrap();
    let distinct: std::collections::BTreeSet<_> =
        all.iter().map(|e| (&e.identity.model, &e.effort)).collect();
    assert_eq!(distinct.len(), 5);
    assert_eq!(all.len(), 10);
    assert_eq!(all[0].identity.model, "model-usd-t0");
    assert_eq!(all[1].identity.plugin_id, "alpha");
    assert_eq!(all[1].tokens, 172);
    assert_eq!(
        all.iter()
            .filter(|e| e.effort == "z")
            .map(|e| e.tokens)
            .sum::<u64>(),
        344
    );
    filter.plugin_id = Some("alpha".into());
    filter.status = LedgerStatusFilter::Unpriced;
    let levels = crate::query_model_efforts(&db, &filter).unwrap();
    assert_eq!(
        levels
            .iter()
            .map(|l| (l.effort.as_str(), l.tokens))
            .collect::<Vec<_>>(),
        [("z", 172), ("b", 95), ("c", 95), ("a", 95)]
    );
    filter.end = Some(late.parse().unwrap());
    filter.start = Some(early.parse().unwrap());
    let levels = crate::query_model_efforts(&db, &filter).unwrap();
    assert_eq!(levels.len(), 2);
    assert_eq!(levels[0].last_ts, filter.start.unwrap());
    let page = query_ledger_page(&db, &filter, None, 1).unwrap();
    assert_eq!(page.rows[0].effort.as_deref(), Some("a"));
}

#[test]
fn empty_database_and_inverted_range_return_zeroed_results() {
    let dir = TestDir::new();
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let mut writer = open(dir.db()).unwrap();
    rebuild_rollup(&mut writer, None, &tz).unwrap();
    drop(writer);
    let conn = open_read_only(dir.db()).unwrap();

    let range = DateRange {
        start: date(2026, 12, 1),
        end: date(2026, 12, 7),
    };
    let inverted = DateRange {
        start: date(2026, 12, 7),
        end: date(2026, 12, 1),
    };

    assert!(query_daily_series(&conn, range, None).unwrap().is_empty());
    assert!(
        query_daily_series(&conn, inverted, None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(query_usage_totals(&conn, range, None).unwrap().requests, 0);
    assert_eq!(
        query_overview(&conn, range, None).unwrap().totals.requests,
        0
    );
    assert!(query_usage_plugin_ids(&conn).unwrap().is_empty());
    assert_eq!(
        query_ledger_page(&conn, &LedgerFilter::default(), None, 10)
            .unwrap()
            .rows
            .len(),
        0
    );
    assert_eq!(
        query_sessions_page(&conn, &LedgerFilter::default(), None, 10)
            .unwrap()
            .rows
            .len(),
        0
    );
    assert_eq!(query_unpriced_summary(&conn, None).unwrap().total, 0);
    assert_eq!(query_unpriced_summary(&conn, Some(range)).unwrap().total, 0);
    assert!(query_unpriced_models(&conn).unwrap().is_empty());
    let panel = query_panel_summary(&conn, date(2026, 12, 7), &tz).unwrap();
    assert_eq!(panel.today_requests, 0);
    assert_eq!(panel.prev_7d_active_days, 0);
    assert_eq!(panel.hourly_cost, [CurrencyTotals::default(); 24]);
    assert!(query_stream_stats(&conn, None).unwrap().is_empty());
}

#[test]
fn daily_series_and_overview_summary() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);

    let range = DateRange {
        start: date(2026, 12, 1),
        end: date(2026, 12, 7),
    };
    let series = query_daily_series(&conn, range, None).unwrap();
    assert_eq!(series.len(), 4);
    assert_eq!(series[0].day, date(2026, 12, 1));
    assert_eq!(series[0].totals.requests, 1);
    assert_eq!(series[0].totals.cost.cny_nano, 7_000_000);

    // Dec 7 has r1 (USD 1M, t0), r2 (USD 5M, t1), r3 (CNY 7M, t2), r8 (unpriced)
    let dec7 = series.last().unwrap();
    assert_eq!(dec7.day, date(2026, 12, 7));
    assert_eq!(dec7.totals.requests, 4);
    assert_eq!(dec7.totals.cost.usd_nano, 6_000_000);
    assert_eq!(dec7.totals.cost.cny_nano, 7_000_000);

    let totals = query_usage_totals(&conn, range, None).unwrap();
    assert_eq!(totals.requests, 7);
    assert_eq!(totals.cost.usd_nano, 7_000_000);
    assert_eq!(totals.cost.cny_nano, 14_000_000);

    let overview = query_overview(&conn, range, None).unwrap();
    assert_eq!(overview.totals, totals);
    assert_eq!(overview.unpriced_requests, 2); // r4 (Dec 5) + r8 (Dec 7)

    assert_eq!(overview.by_plugin.len(), 2);
    assert_eq!(overview.by_plugin[0].plugin_id, "plugin-alpha");
    assert_eq!(overview.by_plugin[0].totals.requests, 5);
    assert_eq!(overview.by_plugin[1].plugin_id, "plugin-beta");
    assert_eq!(overview.by_plugin[1].totals.requests, 2);
}

#[test]
fn plugin_filter_limits_every_aggregate_to_that_plugin() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);
    let range = DateRange {
        start: date(2026, 12, 5),
        end: date(2026, 12, 7),
    };
    let previous = DateRange {
        start: date(2026, 12, 2),
        end: date(2026, 12, 4),
    };
    let beta = Some("plugin-beta");

    let report = |previous: DateRange, plugin_id| {
        query_overview_range_report(&conn, range.into(), Some(previous.into()), plugin_id).unwrap()
    };

    let all = report(previous, None);
    assert_eq!(all.summary.totals.requests, 5);
    assert_eq!(all.unpriced.total, 2);
    assert_eq!(all.previous.requests, 1);

    // 范围内 plugin-beta 只有今天的一条未计价请求 r8。
    let only_beta = report(previous, beta);
    assert_eq!(only_beta.summary.totals.requests, 1);
    assert_eq!(only_beta.summary.unpriced_requests, 1);
    assert_eq!(only_beta.summary.by_plugin.len(), 1);
    assert_eq!(only_beta.unpriced.total, 1);
    assert_eq!(only_beta.unpriced.by_plugin["plugin-beta"], 1);
    assert_eq!(only_beta.previous.requests, 0);

    let groups = query_usage_groups(
        &conn,
        UsageDimension::Model,
        range,
        &tz,
        None,
        LedgerStatusFilter::All,
    )
    .unwrap();
    let (alpha, beta_tokens) = groups.iter().fold((0, 0), |(alpha, beta), group| {
        (
            alpha
                + group
                    .plugin_tokens
                    .get("plugin-alpha")
                    .copied()
                    .unwrap_or(0),
            beta + group.plugin_tokens.get("plugin-beta").copied().unwrap_or(0),
        )
    });
    assert!(alpha > 0 && beta_tokens > 800);
    assert!(
        query_usage_groups(
            &conn,
            UsageDimension::Model,
            range,
            &tz,
            beta,
            LedgerStatusFilter::All
        )
        .unwrap()
        .iter()
        .all(|group| group.plugin_tokens.is_empty())
    );

    // 上一范围内只有 plugin-alpha 的 r5。
    let only_alpha = report(previous, Some("plugin-alpha"));
    assert_eq!(only_alpha.summary.totals.requests, 4);
    assert_eq!(only_alpha.unpriced.total, 1);
    assert_eq!(only_alpha.previous.requests, 1);
    assert_eq!(only_alpha.previous.cost.usd_nano, 1_000_000);
    assert_eq!(only_alpha.previous_unpriced, 0);

    // 把比较范围换成含 r4 的单日，未计价数同样按插件过滤。
    let dec5 = DateRange {
        start: date(2026, 12, 5),
        end: date(2026, 12, 5),
    };
    assert_eq!(report(dec5, Some("plugin-alpha")).previous_unpriced, 1);
    assert_eq!(report(dec5, beta).previous_unpriced, 0);

    assert_eq!(
        query_usage_totals(&conn, range, beta).unwrap(),
        only_beta.summary.totals
    );
    assert_eq!(
        query_overview(&conn, range, Some("plugin-missing")).unwrap(),
        Default::default()
    );
}

#[test]
fn daily_series_carries_metric_inputs_and_marks_unpriced_days() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);
    let range = DateRange {
        start: date(2026, 12, 1),
        end: date(2026, 12, 7),
    };

    let all = query_daily_series(&conn, range, None).unwrap();
    // 没有记录的日期不出现。
    assert_eq!(
        all.iter().map(|point| point.day).collect::<Vec<_>>(),
        [1, 4, 5, 7].map(|day| date(2026, 12, day))
    );
    // 12-05 只有未计价请求：金额为 0 但全部未计价。
    assert_eq!(all[2].totals.requests, 1);
    assert_eq!(all[2].unpriced_requests, 1);
    assert_eq!(all[2].totals.cost, CurrencyTotals::default());
    // 12-07 部分未计价。
    assert_eq!(all[3].totals.requests, 4);
    assert_eq!(all[3].unpriced_requests, 1);
    assert_eq!(all[0].unpriced_requests, 0);
    // 命中率与输出占比的原料：r1、r2、r3、r8 的输入之和与每条固定的缓存、输出量。
    assert_eq!(
        all[3].totals.tokens,
        TokenCounts {
            input: 1400,
            cache_read: 200,
            cache_write_5m: 40,
            cache_write_1h: 20,
            output: 80,
            reasoning: 12,
        }
    );

    let beta = query_daily_series(&conn, range, Some("plugin-beta")).unwrap();
    assert_eq!(beta.len(), 2);
    assert_eq!(beta[0].day, date(2026, 12, 1));
    assert_eq!(beta[0].totals.cost.cny_nano, 7_000_000);
    assert_eq!(beta[0].unpriced_requests, 0);
    assert_eq!(beta[1].totals.requests, 1);
    assert_eq!(beta[1].unpriced_requests, 1);
    assert_eq!(beta[1].totals.tokens.input, 800);
}

/// 分组的可比较摘要：键名、请求数、输入、USD、CNY、未计价数、最近请求时间。
type GroupSummary = (String, u64, u64, i64, i64, u64, String);

fn summarize(groups: &[UsageGroup]) -> Vec<GroupSummary> {
    let mut summaries: Vec<_> = groups
        .iter()
        .map(|group| {
            let name = match &group.key {
                UsageGroupKey::Model(model) => model.model.clone(),
                UsageGroupKey::Plugin(id) => id.clone(),
                UsageGroupKey::Project { path, .. } => path.clone().unwrap_or_default(),
                UsageGroupKey::Session(session) => session.clone().unwrap_or_default(),
            };
            (
                name,
                group.totals.requests,
                group.totals.tokens.input,
                group.totals.cost.usd_nano,
                group.totals.cost.cny_nano,
                group.unpriced_requests,
                group.last_ts.to_string(),
            )
        })
        .collect();
    summaries.sort();
    summaries
}

fn group(
    name: &str,
    requests: u64,
    input: u64,
    usd: i64,
    cny: i64,
    unpriced: u64,
    last: &str,
) -> GroupSummary {
    (
        name.into(),
        requests,
        input,
        usd,
        cny,
        unpriced,
        last.into(),
    )
}

#[test]
fn usage_groups_by_dimension_and_status() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, db) = setup_populated_db(&tz);
    let range = DateRange {
        start: date(2026, 11, 29),
        end: date(2026, 12, 7),
    };
    let groups = |dimension, plugin_id, status| {
        summarize(&query_usage_groups(&db, dimension, range, &tz, plugin_id, status).unwrap())
    };
    const M: i64 = 1_000_000;

    assert_eq!(
        groups(UsageDimension::Model, None, LedgerStatusFilter::All),
        [
            group("model-cny-t2", 1, 300, 0, 7 * M, 0, "2026-12-06T16:30:00Z"),
            group("model-cny-t2", 1, 600, 0, 7 * M, 0, "2026-12-01T03:00:00Z"),
            group(
                "model-tier-unknown",
                1,
                800,
                0,
                0,
                1,
                "2026-12-07T02:00:00Z"
            ),
            group("model-unknown", 1, 400, 0, 0, 1, "2026-12-05T10:00:00Z"),
            group("model-usd-t0", 2, 600, 2 * M, 0, 0, "2026-12-07T01:15:00Z"),
            group("model-usd-t1", 1, 200, 5 * M, 0, 0, "2026-12-07T01:15:00Z"),
            group("model-usd-t1", 1, 700, 5 * M, 0, 0, "2026-11-29T03:00:00Z"),
        ]
    );
    let model_rows = groups(UsageDimension::Model, None, LedgerStatusFilter::All);
    for expected in [
        group("model-cny-t2", 2, 900, 0, 14 * M, 0, "2026-12-06T16:30:00Z"),
        group("model-usd-t1", 2, 900, 10 * M, 0, 0, "2026-12-07T01:15:00Z"),
    ] {
        let mut merged = group(&expected.0, 0, 0, 0, 0, 0, "");
        for row in model_rows.iter().filter(|r| r.0 == expected.0) {
            merged.1 += row.1;
            merged.2 += row.2;
            merged.3 += row.3;
            merged.4 += row.4;
            merged.5 += row.5;
            merged.6 = merged.6.max(row.6.clone());
        }
        assert_eq!(merged, expected);
    }
    assert_eq!(
        groups(UsageDimension::Plugin, None, LedgerStatusFilter::All),
        [
            group(
                "plugin-alpha",
                5,
                1500,
                7 * M,
                7 * M,
                1,
                "2026-12-07T01:15:00Z"
            ),
            group(
                "plugin-beta",
                3,
                2100,
                5 * M,
                7 * M,
                1,
                "2026-12-07T02:00:00Z"
            ),
        ]
    );
    assert_eq!(
        groups(UsageDimension::Project, None, LedgerStatusFilter::All),
        [
            group("", 2, 1100, 0, 7 * M, 1, "2026-12-07T02:00:00Z"),
            group("/work/proj-a", 3, 800, 7 * M, 0, 0, "2026-12-07T01:15:00Z"),
            group(
                "/work/proj-b",
                3,
                1700,
                5 * M,
                7 * M,
                1,
                "2026-12-05T10:00:00Z"
            ),
        ]
    );
    assert_eq!(
        groups(UsageDimension::Session, None, LedgerStatusFilter::All),
        [
            group("", 1, 500, M, 0, 0, "2026-12-04T02:00:00Z"),
            group("sess-1", 1, 600, 0, 7 * M, 0, "2026-12-01T03:00:00Z"),
            group("sess-1", 2, 300, 6 * M, 0, 0, "2026-12-07T01:15:00Z"),
            group("sess-2", 1, 300, 0, 7 * M, 0, "2026-12-06T16:30:00Z"),
            group("sess-ancient", 1, 700, 5 * M, 0, 0, "2026-11-29T03:00:00Z"),
            group("sess-beta-today", 1, 800, 0, 0, 1, "2026-12-07T02:00:00Z"),
            group("sess-old", 1, 400, 0, 0, 1, "2026-12-05T10:00:00Z"),
        ]
    );
    // 最近请求时间只取符合状态与插件条件的请求。
    assert_eq!(
        groups(UsageDimension::Model, None, LedgerStatusFilter::Unpriced),
        [
            group(
                "model-tier-unknown",
                1,
                800,
                0,
                0,
                1,
                "2026-12-07T02:00:00Z"
            ),
            group("model-unknown", 1, 400, 0, 0, 1, "2026-12-05T10:00:00Z"),
        ]
    );
    assert_eq!(
        groups(
            UsageDimension::Model,
            Some("plugin-beta"),
            LedgerStatusFilter::All
        ),
        [
            group("model-cny-t2", 1, 600, 0, 7 * M, 0, "2026-12-01T03:00:00Z"),
            group(
                "model-tier-unknown",
                1,
                800,
                0,
                0,
                1,
                "2026-12-07T02:00:00Z"
            ),
            group("model-usd-t1", 1, 700, 5 * M, 0, 0, "2026-11-29T03:00:00Z"),
        ]
    );
    let inverted = DateRange {
        start: range.end,
        end: range.start,
    };
    assert!(
        query_usage_groups(
            &db,
            UsageDimension::Model,
            inverted,
            &tz,
            None,
            LedgerStatusFilter::All
        )
        .unwrap()
        .is_empty()
    );
    assert!(
        query_usage_groups(
            &db,
            UsageDimension::Session,
            inverted,
            &tz,
            None,
            LedgerStatusFilter::All
        )
        .unwrap()
        .is_empty()
    );
}

#[test]
fn every_usage_group_has_matching_ledger_rows() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, db) = setup_populated_db(&tz);
    // 范围起点排除 11 月 29 日的请求。
    let range = DateRange {
        start: date(2026, 12, 1),
        end: date(2026, 12, 7),
    };
    let (start, end) = local_date_range_bounds(range, &tz).unwrap();
    let mut unknown_project_seen = false;
    let mut unknown_session_seen = false;
    for dimension in [
        UsageDimension::Model,
        UsageDimension::Plugin,
        UsageDimension::Project,
        UsageDimension::Session,
    ] {
        for plugin_id in [None, Some("plugin-alpha")] {
            for status in [LedgerStatusFilter::All, LedgerStatusFilter::Unpriced] {
                let groups =
                    query_usage_groups(&db, dimension, range, &tz, plugin_id, status).unwrap();
                assert!(!groups.is_empty());
                for group in groups {
                    let mut filter = LedgerFilter {
                        start: Some(start),
                        end: Some(end),
                        plugin_id: plugin_id.map(str::to_owned),
                        status,
                        ..LedgerFilter::default()
                    };
                    match &group.key {
                        UsageGroupKey::Model(model) => {
                            filter.model_identities = Some(vec![model.clone()]);
                        }
                        UsageGroupKey::Plugin(id) => filter.plugin_id = Some(id.clone()),
                        UsageGroupKey::Project { id, path } => {
                            assert_eq!(id.is_none(), path.is_none());
                            unknown_project_seen |= id.is_none();
                            filter.project_id = Some(*id);
                        }
                        UsageGroupKey::Session(session) => {
                            unknown_session_seen |= session.is_none();
                            if group.session_plugin.is_some() {
                                filter.plugin_id = group.session_plugin.clone();
                            }
                            filter.session_value = Some(session.clone());
                        }
                    }
                    let rows = query_ledger_page(&db, &filter, None, 100).unwrap().rows;
                    assert_eq!(rows.len() as u64, group.totals.requests, "{filter:?}");
                    assert_eq!(rows[0].ts, group.last_ts, "{filter:?}");
                    assert_eq!(
                        rows.iter().filter(|row| row.priced.cost.is_none()).count() as u64,
                        group.unpriced_requests
                    );
                }
            }
        }
    }
    assert!(unknown_project_seen);
    assert!(unknown_session_seen);
}

#[test]
fn usage_plugin_ids_cover_all_time() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);
    assert_eq!(
        query_usage_plugin_ids(&conn).unwrap(),
        ["plugin-alpha", "plugin-beta"]
    );
}

#[test]
fn ledger_keyset_pagination_and_filters() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);

    // Paginate all 8 rows with page size 2, verifying strict (ts DESC, id DESC) order
    let mut all_ids = Vec::new();
    let mut all_ts_id = Vec::new();
    let mut cursor = None;
    loop {
        let page = query_ledger_page(&conn, &LedgerFilter::default(), cursor, 2).unwrap();
        for row in &page.rows {
            all_ids.push(row.id);
            all_ts_id.push((row.ts, row.id));
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(all_ids.len(), 8);
    // Ensure strictly descending by (ts, id) even across duplicate timestamps (r1 & r2)
    for pair in all_ts_id.windows(2) {
        assert!(pair[0] > pair[1], "order violated: {pair:?}");
    }

    // Filter by Unpriced
    let unpriced_page = query_ledger_page(
        &conn,
        &LedgerFilter {
            status: LedgerStatusFilter::Unpriced,
            ..Default::default()
        },
        None,
        20,
    )
    .unwrap();
    assert_eq!(unpriced_page.rows.len(), 2); // r4, r8
    assert!(
        unpriced_page
            .rows
            .iter()
            .all(|r| r.priced.status != PricingStatus::Priced)
    );

    // Filter by project_id = None (no project)
    let no_proj = query_ledger_page(
        &conn,
        &LedgerFilter {
            project_id: Some(None),
            ..Default::default()
        },
        None,
        20,
    )
    .unwrap();
    assert_eq!(no_proj.rows.len(), 2); // r3, r8

    let one_session = query_ledger_page(
        &conn,
        &LedgerFilter {
            session_value: Some(Some("sess-1".into())),
            ..Default::default()
        },
        None,
        20,
    )
    .unwrap();
    assert_eq!(one_session.rows.len(), 3); // r1, r2, r6
    assert!(
        one_session
            .rows
            .iter()
            .all(|row| row.session.as_deref() == Some("sess-1"))
    );

    let no_session = query_ledger_page(
        &conn,
        &LedgerFilter {
            session_value: Some(None),
            ..Default::default()
        },
        None,
        20,
    )
    .unwrap();
    assert_eq!(no_session.rows.len(), 1); // r5
    assert!(no_session.rows[0].session.is_none());

    // Filter by session + plugin_id and verify detail fields (reported_cost, stream_id, project_path)
    let sess_page = query_ledger_page(
        &conn,
        &LedgerFilter {
            plugin_id: Some("plugin-alpha".into()),
            session: Some("sess-1".into()),
            ..Default::default()
        },
        None,
        20,
    )
    .unwrap();
    assert_eq!(sess_page.rows.len(), 2);
    assert!(sess_page.rows.iter().all(|r| r.stream_id == "main"));
    assert!(
        sess_page
            .rows
            .iter()
            .all(|r| r.project_path.as_deref() == Some("/work/proj-a"))
    );
    assert!(sess_page.rows.iter().any(|r| {
        r.reported_cost
            == Some(Money {
                nano: 1_200_000,
                currency: Currency::Usd,
            })
    }));

    // Filter by local date range bounds (Dec 7 in Asia/Shanghai)
    let (start, end) = local_date_range_bounds(
        DateRange {
            start: date(2026, 12, 7),
            end: date(2026, 12, 7),
        },
        &tz,
    )
    .unwrap();
    let dec7_page = query_ledger_page(
        &conn,
        &LedgerFilter {
            start: Some(start),
            end: Some(end),
            ..Default::default()
        },
        None,
        20,
    )
    .unwrap();
    assert_eq!(dec7_page.rows.len(), 4); // r1, r2, r3, r8

    // Limit 0
    assert!(
        query_ledger_page(&conn, &LedgerFilter::default(), None, 0)
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn ledger_exact_model_aliases_use_bounded_index_branches_and_keep_global_cursor() {
    let db = open(":memory:").unwrap();
    db.execute_batch(
        "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at) VALUES
           (1,'fixture-a','usage','a','a',0,0,0,0,0,0),(2,'fixture-b','usage','b','b',0,0,0,0,0,0);
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<2048)
         INSERT INTO usage_events(id,plugin_id,file_id,dedup,ts,model,provider,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status)
         SELECT i,'fixture-a',1,CAST(i AS BLOB),i+500,'noise','vendor',0,0,1,0,0,0,0,0,1 FROM seq;
         INSERT INTO usage_events(id,plugin_id,file_id,dedup,ts,model,provider,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost) VALUES
           (2101,'fixture-a',1,X'0001',600,'alias-a',NULL,0,0,1,0,0,0,0,0,1,NULL,NULL),
           (2102,'fixture-a',1,X'0002',600,'alias-b','vendor',0,0,1,0,0,0,0,0,1,NULL,NULL),
           (2103,'fixture-a',1,X'0003',600,'alias-a','',0,0,1,0,0,0,0,0,1,NULL,NULL),
           (2104,'fixture-b',2,X'0001',601,'alias-a',NULL,0,0,1,0,0,0,0,0,1,NULL,NULL),
           (2105,'fixture-a',1,X'0005',601,'alias-a','vendor',0,0,1,0,0,0,0,0,1,NULL,NULL),
           (2106,'fixture-a',1,X'0006',601,'alias-b','vendor',0,0,1,0,0,0,0,0,0,'USD',1),
           (2107,'fixture-a',1,X'0007',599,'alias-b','vendor',0,0,1,0,0,0,0,0,1,NULL,NULL),
           (2108,'fixture-a',1,X'0008',602,'alias-b','vendor',0,0,1,0,0,0,0,0,1,NULL,NULL);",
    ).unwrap();
    let identity = |model: &str, provider: Option<&str>| crate::ModelIdentity {
        plugin_id: "fixture-a".into(),
        provider: provider.map(str::to_owned),
        model: model.into(),
    };
    let mut ids = vec![
        identity("alias-a", None),
        identity("alias-a", Some("")),
        identity("alias-b", Some("vendor")),
        identity("alias-b", Some("vendor")),
    ];
    let mut filter = LedgerFilter {
        start: Some(Timestamp::from_millisecond(600).unwrap()),
        end: Some(Timestamp::from_millisecond(602).unwrap()),
        status: LedgerStatusFilter::Unpriced,
        plugin_id: Some("fixture-a".into()),
        model_identities: Some(ids.clone()),
        ..Default::default()
    };
    let (sql, params) = super::ledger_page_query(&filter, None, 3);
    let plan: Vec<String> = db
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(rusqlite::params_from_iter(params), |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        plan.iter()
            .filter(|line| line.contains("SEARCH u USING INDEX usage_events_model_ts"))
            .count(),
        3,
        "{plan:?}"
    );

    let read_ids = |filter: &LedgerFilter| {
        let first = query_ledger_page(&db, filter, None, 2).unwrap();
        let cursor = first.next_cursor.unwrap();
        assert_eq!(cursor.id, 2102);
        let second = query_ledger_page(&db, filter, Some(cursor), 2).unwrap();
        assert_eq!(second.next_cursor, None);
        first
            .rows
            .into_iter()
            .chain(second.rows)
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(read_ids(&filter), [2103, 2102, 2101]);

    for i in 0..super::EXACT_MODEL_PAGE_BRANCH_CAP {
        ids.push(identity(&format!("alias-missing-{i}"), None));
    }
    filter.model_identities = Some(ids);
    assert_eq!(read_ids(&filter), [2103, 2102, 2101]);
    filter.plugin_id = Some("fixture-b".into());
    assert!(
        query_ledger_page(&db, &filter, None, 2)
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn ledger_and_sessions_filter_by_several_models() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);
    let all = query_ledger_page(&conn, &LedgerFilter::default(), None, 20)
        .unwrap()
        .rows;
    let names = ["model-usd-t0", "model-cny-t2"];
    let filtered = |models: &[&str]| LedgerFilter {
        models: Some(models.iter().map(|&name| name.to_owned()).collect()),
        ..Default::default()
    };
    let expected: Vec<_> = all
        .iter()
        .filter(|row| names.contains(&row.model.as_str()))
        .map(|row| row.id)
        .collect();
    assert!(
        names
            .iter()
            .all(|name| all.iter().any(|r| r.model == *name))
    );

    // 逐页续读得到两个原名的全部请求，顺序仍为 (ts DESC, id DESC)。
    for limit in [1, 2, 20] {
        let mut ids = Vec::new();
        let mut cursor = None;
        loop {
            let page = query_ledger_page(&conn, &filtered(&names), cursor, limit).unwrap();
            ids.extend(page.rows.iter().map(|row| row.id));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(ids, expected, "limit {limit}");
    }

    // 与其他条件同时生效。
    let mut combined = filtered(&names);
    combined.plugin_id = Some("plugin-beta".into());
    let rows = query_ledger_page(&conn, &combined, None, 20).unwrap().rows;
    assert!(!rows.is_empty());
    assert!(rows.iter().all(|row| row.model == "model-cny-t2"));

    let one = query_ledger_page(&conn, &filtered(&names[..1]), None, 20).unwrap();
    assert!(one.rows.iter().all(|row| row.model == "model-usd-t0"));
    let none = query_ledger_page(&conn, &filtered(&[]), None, 20).unwrap();
    assert!(none.rows.is_empty());

    let sessions = query_sessions_page(&conn, &filtered(&names), None, 20).unwrap();
    let in_sessions = all
        .iter()
        .filter(|row| names.contains(&row.model.as_str()) && row.session.is_some())
        .count();
    assert!(in_sessions > 0);
    assert_eq!(
        sessions
            .rows
            .iter()
            .map(|row| row.totals.requests)
            .sum::<u64>(),
        in_sessions as u64
    );
}

#[test]
fn sessions_grouping_and_keyset_pagination() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);

    // Total 6 distinct (plugin_id, session) pairs; r5 has session = None and must be excluded.
    let mut sessions = Vec::new();
    let mut cursor = None;
    loop {
        let page =
            query_sessions_page(&conn, &LedgerFilter::default(), cursor.as_ref(), 2).unwrap();
        sessions.extend(page.rows);
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(sessions.len(), 6);
    // Most recent session is sess-beta-today (2026-12-07T02:00:00Z)
    assert_eq!(sessions[0].plugin_id, "plugin-beta");
    assert_eq!(sessions[0].session, "sess-beta-today");
    assert_eq!(sessions[0].unpriced_requests, 1);

    // Next is plugin-alpha / sess-1 (r1 + r2 at 2026-12-07T01:15:00Z)
    assert_eq!(sessions[1].plugin_id, "plugin-alpha");
    assert_eq!(sessions[1].session, "sess-1");
    assert_eq!(sessions[1].totals.requests, 2);
    assert_eq!(sessions[1].totals.cost.usd_nano, 6_000_000);
    assert_eq!(sessions[1].high_tier_requests, 1);
    assert_eq!(sessions[1].project_path.as_deref(), Some("/work/proj-a"));

    // Verify plugin-beta / sess-1 is kept separate from plugin-alpha / sess-1
    assert!(
        sessions
            .iter()
            .any(|s| s.plugin_id == "plugin-beta" && s.session == "sess-1")
    );
}

#[test]
fn before_effective_price_counts_as_unpriced_not_missing_model() {
    let tz = TimeZone::UTC;
    let (dir, _reader) = setup_populated_db(&tz);
    let conn = open(dir.db()).unwrap();
    conn.execute("UPDATE usage_events SET status = 6 WHERE status = 5", [])
        .unwrap();
    let summary = query_unpriced_summary(&conn, None).unwrap();
    assert_eq!(summary.total, 2);
    assert!(
        summary
            .by_status
            .contains(&(PricingStatus::NoEffectivePrice, 1))
    );
    let rows = query_ledger_page(
        &conn,
        &LedgerFilter {
            status: LedgerStatusFilter::Unpriced,
            ..Default::default()
        },
        None,
        10,
    )
    .unwrap()
    .rows;
    assert!(
        rows.iter()
            .any(|r| r.priced.status == PricingStatus::NoEffectivePrice && r.priced.cost.is_none())
    );
    assert_eq!(query_unpriced_models(&conn).unwrap().len(), 1);
    assert!(crate::legacy_variant_minima(&conn).unwrap().is_empty());
    conn.execute("UPDATE usage_events SET status = 2 WHERE status = 6", [])
        .unwrap();
    assert_eq!(crate::legacy_variant_minima(&conn).unwrap().len(), 1);
}

#[test]
fn unpriced_counts_and_models() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);

    let global = query_unpriced_summary(&conn, None).unwrap();
    assert_eq!(global.total, 2);
    assert_eq!(
        global.by_status,
        vec![
            (PricingStatus::UnpricedModel, 1),
            (PricingStatus::TierUnknown, 1),
        ]
    );

    let dec7_only = query_unpriced_summary(
        &conn,
        Some(DateRange {
            start: date(2026, 12, 7),
            end: date(2026, 12, 7),
        }),
    )
    .unwrap();
    assert_eq!(dec7_only.total, 1);
    assert_eq!(dec7_only.by_status, vec![(PricingStatus::TierUnknown, 1)]);

    let models = query_unpriced_models(&conn).unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].model, "model-unknown");
    assert_eq!(models[0].requests, 1);
}

#[test]
fn panel_summary_hourly_and_prev_7d_comparison() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);

    let panel = query_panel_summary(&conn, date(2026, 12, 7), &tz).unwrap();
    assert_eq!(panel.today, date(2026, 12, 7));
    assert_eq!(panel.today_requests, 4);
    assert_eq!(panel.today_cost.usd_nano, 6_000_000);
    assert_eq!(panel.today_cost.cny_nano, 7_000_000);

    // Hour 0 (00:30 local): r3 (CNY 7M)
    assert_eq!(panel.hourly_cost[0].cny_nano, 7_000_000);
    assert_eq!(panel.hourly_cost[0].usd_nano, 0);
    // Hour 9 (09:15 local): r1 (USD 1M) + r2 (USD 5M)
    assert_eq!(panel.hourly_cost[9].usd_nano, 6_000_000);
    // Hour 10 (10:00 local): r8 is unpriced -> 0 cost
    assert_eq!(panel.hourly_cost[10], CurrencyTotals::default());

    // Prev 7 full days: Nov 30 ..= Dec 6
    // Dec 1: r6 (CNY 7M), Dec 4: r5 (USD 1M), Dec 5: r4 (unpriced, 1 req).
    // Nov 29 (r7) MUST NOT be included!
    assert_eq!(panel.prev_7d_active_days, 3);
    assert_eq!(panel.prev_7d_total_cost.usd_nano, 1_000_000);
    assert_eq!(panel.prev_7d_total_cost.cny_nano, 7_000_000);
    // 1_000_000 / 7 = 142_857.14 -> 142_857; 7_000_000 / 7 = 1_000_000
    assert_eq!(panel.prev_7d_daily_avg_cost.usd_nano, 142_857);
    assert_eq!(panel.prev_7d_daily_avg_cost.cny_nano, 1_000_000);
}

#[test]
fn panel_summary_handles_dst_transition_day() {
    let dir = TestDir::new();
    let tz = TimeZone::get("America/New_York").unwrap();
    let mut writer = open(dir.db()).unwrap();
    rebuild_rollup(&mut writer, None, &tz).unwrap();
    let pricer = test_pricer();
    let file = file_state(
        "plugin-dst",
        "main",
        "dst.jsonl",
        0,
        None,
        false,
        "2026-11-01T12:00:00Z",
    );
    // 2026-11-01 is fall-back day in America/New_York (01:00 occurs twice: 05:30Z and 06:30Z)
    let batch = vec![
        (
            record(
                "dst1",
                "plugin-dst",
                "main",
                "2026-11-01T05:30:00Z",
                "model-usd-t0",
                None,
                None,
                10,
            ),
            DuplicatePolicy::Ignore,
        ),
        (
            record(
                "dst2",
                "plugin-dst",
                "main",
                "2026-11-01T06:30:00Z",
                "model-usd-t0",
                None,
                None,
                10,
            ),
            DuplicatePolicy::Ignore,
        ),
    ];
    write_usage(&mut writer, &batch, UsageFile::State(&file), &pricer, &tz).unwrap();
    drop(writer);
    let conn = open_read_only(dir.db()).unwrap();

    let panel = query_panel_summary(&conn, date(2026, 11, 1), &tz).unwrap();
    assert_eq!(panel.today_requests, 2);
    assert_eq!(panel.hourly_cost[1].usd_nano, 2_000_000);
}

#[test]
fn stream_stats_per_plugin_and_all() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);

    let all = query_stream_stats(&conn, None).unwrap();
    assert_eq!(all.len(), 3);

    // plugin-alpha / aux: 1 empty file, inapplicable = true
    assert_eq!(all[0].plugin_id, "plugin-alpha");
    assert_eq!(all[0].stream_id, "aux");
    assert_eq!(all[0].file_count, 1);
    assert_eq!(all[0].request_count, 0);
    assert!(all[0].inapplicable);

    // plugin-alpha / main: 2 files (4 + 1 = 5 requests), bad_records = 2 + 1 = 3, latest error = "truncated"
    assert_eq!(all[1].plugin_id, "plugin-alpha");
    assert_eq!(all[1].stream_id, "main");
    assert_eq!(all[1].file_count, 2);
    assert_eq!(all[1].request_count, 5);
    assert_eq!(all[1].bad_records, 3);
    assert_eq!(all[1].last_error.as_deref(), Some("truncated"));
    assert_eq!(
        all[1].last_read_at,
        Some("2026-12-07T06:00:00Z".parse::<Timestamp>().unwrap())
    );

    // Scoped to plugin-beta
    let beta = query_stream_stats(&conn, Some("plugin-beta")).unwrap();
    assert_eq!(beta.len(), 1);
    assert_eq!(beta[0].stream_id, "chat");
    assert_eq!(beta[0].file_count, 1);
    assert_eq!(beta[0].request_count, 3);
}

#[test]
fn invalid_stored_values_return_error() {
    let dir = TestDir::new();
    let tz = TimeZone::get("UTC").unwrap();
    let mut conn = open(dir.db()).unwrap();
    rebuild_rollup(&mut conn, None, &tz).unwrap();

    conn.execute(
        "INSERT INTO daily_rollup
         (day, plugin_id, model, project_id, status, tier, currency, requests,
          input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, cost)
         VALUES ('2026-12-07', 'p', 'm', 0, 0, 0, 'EUR', 1, 1, 0, 0, 0, 0, 0, 100)",
        [],
    )
    .unwrap();

    let range = DateRange {
        start: date(2026, 12, 7),
        end: date(2026, 12, 7),
    };
    assert!(matches!(
        query_daily_series(&conn, range, None),
        Err(StoreError::InvalidStoredValue("currency"))
    ));
    assert!(matches!(
        query_overview(&conn, range, None),
        Err(StoreError::InvalidStoredValue("currency"))
    ));
    assert!(matches!(
        query_panel_summary(&conn, date(2026, 12, 7), &tz),
        Err(StoreError::InvalidStoredValue("currency"))
    ));
}

/// 按给定时间写入请求，输入 token 依次为 1、2、4……，合计值即可指认计入了哪几条。
fn db_with_requests(tz: &TimeZone, stamps: &[&str]) -> (TestDir, Connection) {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    rebuild_rollup(&mut db, None, tz).unwrap();
    let records: Vec<_> = stamps
        .iter()
        .enumerate()
        .map(|(index, ts)| {
            let record = record(
                &format!("b{index}"),
                "plugin-alpha",
                "main",
                ts,
                "model-usd-t0",
                None,
                None,
                1 << index,
            );
            (record, DuplicatePolicy::Ignore)
        })
        .collect();
    let file = file_state(
        "plugin-alpha",
        "main",
        "range.jsonl",
        0,
        None,
        false,
        "2026-12-07T00:00:00Z",
    );
    write_usage(
        &mut db,
        &records,
        UsageFile::State(&file),
        &test_pricer(),
        tz,
    )
    .unwrap();
    (dir, db)
}

#[test]
fn hourly_trailing_minute_and_half_open_boundaries() {
    let stamps = [
        "2026-12-06T10:24:59.999Z",
        "2026-12-06T10:25:00Z",
        "2026-12-06T11:24:59.999Z",
        "2026-12-06T11:25:00Z",
        "2026-12-07T09:25:00Z",
        "2026-12-07T10:25:00Z",
        "2026-12-07T10:25:59.999Z",
        "2026-12-07T10:26:00Z",
    ];
    let tz = TimeZone::get("Asia/Kolkata").unwrap();
    let (_dir, db) = db_with_requests(&tz, &stamps);
    let (start, end) = (stamps[1].parse().unwrap(), stamps[7].parse().unwrap());
    let points = super::query_hourly_series(&db, start, end, 24, None).unwrap();
    assert_eq!(
        points
            .iter()
            .map(|p| (p.bucket, p.totals.tokens.input))
            .collect::<Vec<_>>(),
        [(0, 2 + 4), (1, 8), (23, 16 + 32 + 64)]
    );
}

#[test]
fn hourly_local_day_uses_elapsed_hours_across_clock_changes_and_half_hour_offsets() {
    fn check(zone: &str, day: Date, count: usize, stamps: &[&str], expected: &[(usize, u64)]) {
        let tz = TimeZone::get(zone).unwrap();
        let (_dir, db) = db_with_requests(&tz, stamps);
        let dates = DateRange {
            start: day,
            end: day,
        };
        let (start, end) = local_date_range_bounds(dates, &tz).unwrap();
        assert_eq!(
            (end.duration_since(start).as_secs() as u64).div_ceil(3600) as usize,
            count
        );
        let points = super::query_hourly_series(&db, start, end, count, None).unwrap();
        let observed: Vec<_> = points
            .iter()
            .map(|p| (p.bucket, p.totals.tokens.input))
            .collect();
        assert_eq!(observed, expected, "{day} {zone}");
        let summary = query_overview(&db, dates, None).unwrap();
        assert_eq!(
            points.iter().map(|p| p.totals.requests).sum::<u64>(),
            summary.totals.requests
        );
        assert_eq!(
            points.iter().map(|p| p.totals.tokens.input).sum::<u64>(),
            summary.totals.tokens.input
        );
        assert_eq!(
            points.iter().map(|p| p.totals.cost.usd_nano).sum::<i64>(),
            summary.totals.cost.usd_nano
        );
    }
    // 纽约的两个 01:30 必须占不同桶；春季 01:59 后直接是 03:00，桶仍相邻。
    check(
        "America/New_York",
        date(2026, 11, 1),
        25,
        &[
            "2026-11-01T03:59:59.999Z",
            "2026-11-01T04:00:00Z",
            "2026-11-01T05:30:00Z",
            "2026-11-01T06:30:00Z",
            "2026-11-02T04:59:59.999Z",
            "2026-11-02T05:00:00Z",
        ],
        &[(0, 2), (1, 4), (2, 8), (24, 16)],
    );
    check(
        "America/New_York",
        date(2026, 3, 8),
        23,
        &[
            "2026-03-08T04:59:59.999Z",
            "2026-03-08T05:00:00Z",
            "2026-03-08T06:59:59.999Z",
            "2026-03-08T07:00:00Z",
            "2026-03-09T03:59:59.999Z",
            "2026-03-09T04:00:00Z",
        ],
        &[(0, 2), (1, 4), (2, 8), (22, 16)],
    );
    // 印度本地小时边界在 UTC xx:30；豪勋爵岛回拨半小时后末桶只有 30 分钟。
    check(
        "Asia/Kolkata",
        date(2026, 12, 7),
        24,
        &[
            "2026-12-06T18:29:59.999Z",
            "2026-12-06T18:30:00Z",
            "2026-12-06T19:29:59.999Z",
            "2026-12-06T19:30:00Z",
            "2026-12-07T18:29:59.999Z",
            "2026-12-07T18:30:00Z",
        ],
        &[(0, 6), (1, 8), (23, 16)],
    );
    check(
        "Australia/Lord_Howe",
        date(2026, 4, 5),
        25,
        &[
            "2026-04-04T12:59:59.999Z",
            "2026-04-04T13:00:00Z",
            "2026-04-04T14:45:00Z",
            "2026-04-04T15:15:00Z",
            "2026-04-05T13:29:59.999Z",
            "2026-04-05T13:30:00Z",
        ],
        &[(0, 2), (1, 4), (2, 8), (24, 16)],
    );
}

#[test]
fn hourly_sums_agree_with_readings_for_all_plugins_and_each_filter() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, db) = setup_populated_db(&tz);
    let start = "2026-12-06T02:00:00Z".parse().unwrap();
    let end = "2026-12-07T02:01:00Z".parse().unwrap();
    let range = UsageRange::between(start, end, &tz).unwrap();
    for plugin in [
        None,
        Some("plugin-beta"),
        Some("plugin-alpha"),
        Some("absent"),
    ] {
        let points = super::query_hourly_series(&db, start, end, 24, plugin).unwrap();
        let mut actual = super::UsageTotals::default();
        let mut unpriced = 0;
        for point in points {
            actual.requests += point.totals.requests;
            super::add_tokens(&mut actual.tokens, &point.totals.tokens).unwrap();
            actual.cost.add_assign(point.totals.cost).unwrap();
            unpriced += point.unpriced_requests;
        }
        let summary = query_overview(&db, range, plugin).unwrap();
        assert_eq!(actual, summary.totals);
        assert_eq!(unpriced, summary.unpriced_requests);
    }
}

/// 合成一百万条每秒一条的计费明细；计时只包含与 UI 相同的查询和 Rust 结果合并。
#[test]
#[ignore = "百万明细基准独立运行，避免与常规测试争用资源"]
fn million_event_hourly_window_query() {
    let db = Connection::open_in_memory().unwrap();
    for migration in crate::MIGRATIONS {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch(
        "INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
         VALUES(1,'one','demo','/demo/one','a',0,0,0,0,0,0),(2,'two','demo','/demo/two','b',0,0,0,0,0,0);
         WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<999999)
         INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,subagent,granularity,input,cache_read,
             cache_write_5m,cache_write_1h,output,reasoning,status,currency,cost)
         SELECT CASE i%2 WHEN 0 THEN 'one' ELSE 'two' END,1+i%2,CAST(i AS BLOB),i*1000,'demo',
             0,0,9,4,2,1,7,2,0,'USD',9 FROM n;",
    ).unwrap();
    let start = Timestamp::from_second(900_000).unwrap();
    let end = Timestamp::from_second(986_460).unwrap();
    for plugin in [None, Some("one")] {
        let now = std::time::Instant::now();
        let points = super::query_hourly_series(&db, start, end, 24, plugin).unwrap();
        let elapsed = now.elapsed();
        assert_eq!(points.len(), 24);
        assert_eq!(
            points.iter().map(|p| p.totals.requests).sum::<u64>(),
            if plugin.is_none() { 86_460 } else { 43_230 }
        );
        let explain = format!("EXPLAIN QUERY PLAN {}", super::HOURLY_SERIES_SQL);
        let plan = db
            .prepare(&explain)
            .unwrap()
            .query_map(
                rusqlite::params![start.as_millisecond(), end.as_millisecond(), 23, plugin],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|line| line.contains("SEARCH usage_events USING INDEX usage_events_ts"))
        );
        eprintln!("hourly/1M {plugin:?}: {elapsed:?}, {plan:?}");
    }
}

/// 范围内各查询入口读到的输入 token 合计须一致，返回该值与按日序列。
fn range_inputs(db: &Connection, range: UsageRange, tz: &TimeZone) -> (u64, Vec<(Date, u64)>) {
    let totals = query_usage_totals(db, range, None).unwrap();
    let input = totals.tokens.input;
    assert_eq!(query_overview(db, range, None).unwrap().totals, totals);
    let report = query_overview_range_report(db, range, None, None).unwrap();
    assert_eq!(report.summary.totals, totals);
    assert_eq!(report.previous.requests, 0);
    let (start, end) = range.bounds(tz).unwrap();
    let filter = LedgerFilter {
        start: Some(start),
        end: Some(end),
        ..LedgerFilter::default()
    };
    let rows = query_ledger_page(db, &filter, None, 100).unwrap().rows;
    assert_eq!(rows.iter().map(|row| row.tokens.input).sum::<u64>(), input);
    let groups = query_usage_groups(
        db,
        UsageDimension::Model,
        range,
        tz,
        None,
        LedgerStatusFilter::All,
    )
    .unwrap();
    assert_eq!(
        groups
            .iter()
            .map(|group| group.totals.tokens.input)
            .sum::<u64>(),
        input
    );
    assert_eq!(
        groups.first().map(|group| group.last_ts),
        rows.first().map(|row| row.ts)
    );
    let series = query_daily_series(db, range, None)
        .unwrap()
        .iter()
        .map(|point| (point.day, point.totals.tokens.input))
        .collect();
    (input, series)
}

fn between(start: &str, end: &str, tz: &TimeZone) -> UsageRange {
    UsageRange::between(start.parse().unwrap(), end.parse().unwrap(), tz).unwrap()
}

#[test]
fn partial_range_counts_requests_by_minute_boundaries() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    // 本地 12-07 10:29:59.999、10:30、10:59:59.999、11:00。
    let (_dir, db) = db_with_requests(
        &tz,
        &[
            "2026-12-07T02:29:59.999Z",
            "2026-12-07T02:30:00Z",
            "2026-12-07T02:59:59.999Z",
            "2026-12-07T03:00:00Z",
        ],
    );
    let range = between("2026-12-07T02:30:00Z", "2026-12-07T03:00:00Z", &tz);
    assert_eq!(
        range_inputs(&db, range, &tz),
        (2 + 4, vec![(date(2026, 12, 7), 2 + 4)])
    );
    let empty = between("2026-12-07T02:30:00Z", "2026-12-07T02:30:00Z", &tz);
    assert_eq!(range_inputs(&db, empty, &tz), (0, Vec::new()));
}

#[test]
fn partial_head_and_tail_days_combine_with_whole_days() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    // 本地：12-01 17:59、18:00，12-02 00:00，12-03 23:59，12-04 00:00、08:59、09:00。
    let (_dir, db) = db_with_requests(
        &tz,
        &[
            "2026-12-01T09:59:00Z",
            "2026-12-01T10:00:00Z",
            "2026-12-01T16:00:00Z",
            "2026-12-03T15:59:00Z",
            "2026-12-03T16:00:00Z",
            "2026-12-04T00:59:00Z",
            "2026-12-04T01:00:00Z",
        ],
    );
    let range = between("2026-12-01T10:00:00Z", "2026-12-04T01:00:00Z", &tz);
    assert_eq!(
        range_inputs(&db, range, &tz),
        (
            2 + 4 + 8 + 16 + 32,
            vec![
                (date(2026, 12, 1), 2),
                (date(2026, 12, 2), 4),
                (date(2026, 12, 3), 8),
                (date(2026, 12, 4), 16 + 32),
            ]
        )
    );
    // 起点恰为零点时首日整日计入。
    let from_midnight = between("2026-12-01T16:00:00Z", "2026-12-04T01:00:00Z", &tz);
    assert_eq!(range_inputs(&db, from_midnight, &tz).0, 4 + 8 + 16 + 32);

    // 首尾部分时段同样按插件筛选，未计价与项目为空的明细行与汇总口径一致。
    assert_eq!(
        query_usage_totals(&db, range, Some("plugin-beta"))
            .unwrap()
            .requests,
        0
    );
    let report =
        query_overview_range_report(&db, range, Some(from_midnight), Some("plugin-alpha")).unwrap();
    assert_eq!(report.summary.totals.requests, 5);
    assert_eq!(report.summary.totals.cost.usd_nano, 5_000_000);
    assert_eq!(report.previous.requests, 4);
}

#[test]
fn partial_ranges_read_unpriced_and_projects_like_the_rollup() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, db) = setup_populated_db(&tz);
    let whole = DateRange {
        start: date(2026, 11, 29),
        end: date(2026, 12, 7),
    };
    let (start, end) = local_date_range_bounds(whole, &tz).unwrap();
    // 首尾各缩进一分钟：没有请求落在缩掉的时段，但首尾两天改从明细读取。
    let partial = UsageRange::between(
        start.checked_add(SignedDuration::from_mins(1)).unwrap(),
        end.checked_sub(SignedDuration::from_mins(1)).unwrap(),
        &tz,
    )
    .unwrap();
    for plugin_id in [None, Some("plugin-beta")] {
        let expected =
            query_overview_range_report(&db, whole.into(), Some(whole.into()), plugin_id).unwrap();
        assert_eq!(
            query_overview_range_report(&db, partial, Some(partial), plugin_id).unwrap(),
            expected
        );
        assert_eq!(
            query_daily_series(&db, partial, plugin_id).unwrap(),
            query_daily_series(&db, whole, plugin_id).unwrap()
        );
    }
}

#[test]
fn day_boundaries_follow_daylight_saving_changes() {
    let tz = TimeZone::get("America/Los_Angeles").unwrap();
    // 2026-03-08 只有 23 小时：本地 03-07 23:59，03-08 00:00、23:59，03-09 00:00。
    let (_dir, db) = db_with_requests(
        &tz,
        &[
            "2026-03-08T07:59:00Z",
            "2026-03-08T08:00:00Z",
            "2026-03-09T06:59:00Z",
            "2026-03-09T07:00:00Z",
        ],
    );
    let whole_day = between("2026-03-08T08:00:00Z", "2026-03-09T07:00:00Z", &tz);
    assert_eq!(
        whole_day,
        UsageRange::from(DateRange {
            start: date(2026, 3, 8),
            end: date(2026, 3, 8),
        })
    );
    assert_eq!(
        range_inputs(&db, whole_day, &tz),
        (2 + 4, vec![(date(2026, 3, 8), 2 + 4)])
    );

    // 2026-11-01 有 25 小时，本地 01:30 出现两次。
    let (_dir, db) = db_with_requests(
        &tz,
        &[
            "2026-11-01T08:30:00Z",
            "2026-11-01T09:30:00Z",
            "2026-11-02T07:59:00Z",
            "2026-11-02T08:00:00Z",
        ],
    );
    let from_second_pass = between("2026-11-01T09:00:00Z", "2026-11-02T08:00:00Z", &tz);
    assert_eq!(
        range_inputs(&db, from_second_pass, &tz),
        (2 + 4, vec![(date(2026, 11, 1), 2 + 4)])
    );
}

#[test]
fn first_usage_day_is_the_earliest_local_day() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, db) = db_with_requests(&tz, &[]);
    assert_eq!(query_first_usage_day(&db).unwrap(), None);
    let (_dir, db) = db_with_requests(&tz, &["2026-12-07T00:00:00Z", "2025-12-31T16:00:00Z"]);
    assert_eq!(query_first_usage_day(&db).unwrap(), Some(date(2026, 1, 1)));
}

#[test]
fn query_plans_use_indexes_without_scanning_usage_events() {
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    let (_dir, conn) = setup_populated_db(&tz);

    let explain = |sql: &str| -> Vec<String> {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };

    let queries = [
        // Range ruler daily series
        "SELECT day, currency, SUM(requests) FROM daily_rollup WHERE day >= '2026-12-01' AND day <= '2026-12-07' GROUP BY day, currency",
        // Unpriced global count (covering partial index)
        "SELECT status, COUNT(*) FROM usage_events WHERE status <> 0 GROUP BY status",
        // Ledger by time range + keyset
        "SELECT u.id FROM usage_events u WHERE u.ts >= 1000 AND u.ts < 2000 AND (u.ts, u.id) < (1500, 10) ORDER BY u.ts DESC, u.id DESC LIMIT 50",
        // Ledger by plugin + time
        "SELECT u.id FROM usage_events u WHERE u.plugin_id = 'plugin-alpha' AND u.ts >= 1000 ORDER BY u.ts DESC, u.id DESC LIMIT 50",
        // Ledger by model + time
        "SELECT u.id FROM usage_events u WHERE u.model = 'model-usd-t0' AND u.ts >= 1000 ORDER BY u.ts DESC, u.id DESC LIMIT 50",
        // Ledger by several models: one indexed page per model, merged by id
        "SELECT u.id FROM usage_events u WHERE u.id IN (SELECT id FROM (SELECT u.id FROM usage_events u WHERE u.model = 'model-usd-t0' ORDER BY u.ts DESC, u.id DESC LIMIT 50) UNION ALL SELECT id FROM (SELECT u.id FROM usage_events u WHERE u.model = 'model-cny-t2' ORDER BY u.ts DESC, u.id DESC LIMIT 50)) ORDER BY +u.ts DESC, u.id DESC LIMIT 50",
        // Ledger by project + time
        "SELECT u.id FROM usage_events u WHERE u.project_id = 1 AND u.ts >= 1000 ORDER BY u.ts DESC, u.id DESC LIMIT 50",
        // Ledger by session + time
        "SELECT u.id FROM usage_events u WHERE u.session = 'sess-1' AND u.ts >= 1000 ORDER BY u.ts DESC, u.id DESC LIMIT 50",
        // Ledger high tier + time (partial index)
        "SELECT u.id FROM usage_events u WHERE u.tier >= 1 AND u.ts >= 1000 ORDER BY u.ts DESC, u.id DESC LIMIT 50",
        // Panel today hourly
        "SELECT ts, currency, cost FROM usage_events WHERE ts >= 1000 AND ts < 2000 AND cost IS NOT NULL",
        // Stream stats per file (covering index)
        "SELECT COUNT(*) FROM usage_events u WHERE u.file_id = 1",
    ];

    // 按插件筛选仍按 `day` 主键范围读取汇总表。
    let filtered = explain(
        "SELECT currency, SUM(requests) FROM daily_rollup WHERE day >= '2026-12-01' AND day <= '2026-12-07' AND ('plugin-alpha' IS NULL OR plugin_id = 'plugin-alpha') GROUP BY currency",
    );
    assert!(
        filtered
            .iter()
            .any(|line| line.starts_with("SEARCH daily_rollup") && line.contains("day>")),
        "{filtered:?}"
    );

    // 非整日首尾与整日部分拼接时，两部分各走自己的索引范围。
    let partial = explain(
        "WITH usage_rows(day, requests) AS (SELECT day, requests FROM daily_rollup WHERE day >= '2026-12-02' AND day <= '2026-12-06' AND (NULL IS NULL OR plugin_id = NULL) UNION ALL SELECT '2026-12-07', 1 FROM usage_events WHERE ts >= 1000 AND ts < 2000 AND ('plugin-alpha' IS NULL OR plugin_id = 'plugin-alpha')) SELECT day, SUM(requests) FROM usage_rows GROUP BY day",
    );
    assert!(
        partial
            .iter()
            .any(|line| line.starts_with("SEARCH daily_rollup") && line.contains("day>"))
            && partial
                .iter()
                .any(|line| line.contains("usage_events_ts") && line.contains("ts>")),
        "{partial:?}"
    );

    // 插件列表逐个跳读索引，不扫描用量表。
    let plugin_ids = explain(
        "WITH RECURSIVE ids(plugin_id) AS (SELECT MIN(plugin_id) FROM usage_events UNION ALL SELECT (SELECT MIN(plugin_id) FROM usage_events WHERE plugin_id > ids.plugin_id) FROM ids WHERE ids.plugin_id IS NOT NULL) SELECT plugin_id FROM ids WHERE plugin_id IS NOT NULL ORDER BY plugin_id",
    );
    assert!(
        plugin_ids
            .iter()
            .any(|line| line.starts_with("SEARCH usage_events") && line.contains("plugin_id>"))
            && !plugin_ids
                .iter()
                .any(|line| line.starts_with("SCAN usage_events")),
        "{plugin_ids:?}"
    );

    let merged = explain(queries[5]);
    assert_eq!(
        merged
            .iter()
            .filter(|line| line.contains("usage_events_model_ts"))
            .count(),
        2,
        "{merged:?}"
    );
    assert!(
        merged
            .iter()
            .any(|line| line.contains("INTEGER PRIMARY KEY")),
        "{merged:?}"
    );

    // 单个原名的 `IN` 与等号一样按 (model, ts) 索引顺序读取，不另排序。
    let single = explain(
        "SELECT u.id FROM usage_events u WHERE u.model IN ('model-usd-t0') AND u.ts >= 1000 ORDER BY u.ts DESC, u.id DESC LIMIT 50",
    );
    assert!(
        single
            .iter()
            .any(|line| line.contains("usage_events_model_ts"))
            && !single.iter().any(|line| line.contains("TEMP B-TREE")),
        "{single:?}"
    );

    for sql in queries {
        let plan = explain(sql);
        for line in &plan {
            if line.contains("SCAN usage_events") || line.contains("SCAN u") {
                assert!(
                    line.contains("USING COVERING INDEX") || line.contains("USING INDEX"),
                    "full table scan on usage_events for `{sql}`: {plan:?}"
                );
            }
        }
    }
}

#[test]
fn session_groups_show_latest_non_null_title() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let state = file_state(
        "example",
        "main",
        "source.jsonl",
        0,
        None,
        false,
        "2026-01-01T00:00:00Z",
    );
    let mut records = Vec::new();
    for (id, session, title, ts) in [
        ("1", Some("one"), None, "2026-01-01T01:00:00Z"),
        ("2", Some("one"), Some("A"), "2026-01-01T02:00:00Z"),
        ("3", Some("one"), Some("B"), "2026-01-01T03:00:00Z"),
        ("4", Some("one"), None, "2026-01-01T04:00:00Z"),
        ("5", Some("empty"), None, "2026-01-01T05:00:00Z"),
        ("6", None, Some("unknown"), "2026-01-01T06:00:00Z"),
    ] {
        let mut item = record(id, "example", "main", ts, "model-usd-t0", session, None, 10);
        item.session_title = title.map(str::to_owned);
        records.push((item, DuplicatePolicy::Ignore));
    }
    write_usage(
        &mut db,
        &records,
        UsageFile::State(&state),
        &test_pricer(),
        &TimeZone::UTC,
    )
    .unwrap();
    let groups = query_usage_groups(
        &db,
        UsageDimension::Session,
        DateRange {
            start: date(2026, 1, 1),
            end: date(2026, 1, 1),
        },
        &TimeZone::UTC,
        None,
        LedgerStatusFilter::All,
    )
    .unwrap();
    let titles: Vec<_> = groups
        .into_iter()
        .map(|group| (group.key, group.session_title))
        .collect();
    assert_eq!(
        titles,
        vec![
            (UsageGroupKey::Session(None), None),
            (UsageGroupKey::Session(Some("empty".into())), None),
            (UsageGroupKey::Session(Some("one".into())), Some("B".into())),
        ]
    );
}

#[test]
fn timed_totals_match_direct_events_across_dimensions_partial_ranges_and_missing_durations() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let tz = TimeZone::UTC;
    rebuild_rollup(&mut db, None, &tz).unwrap();
    let pricer = test_pricer();

    let state = file_state(
        "plugin-alpha",
        "main",
        "timed.jsonl",
        0,
        None,
        false,
        "2026-12-07T12:00:00Z",
    );
    let make = |id: &str,
                ts: &str,
                model: &str,
                session: Option<&str>,
                cwd: Option<&str>,
                output: u64,
                duration_ms: Option<u64>,
                first_token_ms: Option<u64>| {
        let mut r = record(id, "plugin-alpha", "main", ts, model, session, cwd, 100);
        r.tokens.output = output;
        r.duration_ms = duration_ms;
        r.first_token_ms = first_token_ms;
        (r, DuplicatePolicy::Ignore)
    };
    let batch = vec![
        // 混有缺失耗时与 0 耗时的分组：只统计 duration_ms > 0 的请求
        make(
            "t1",
            "2026-12-07T00:30:00Z",
            "model-usd-t0",
            Some("s1"),
            Some("/proj/a"),
            100,
            Some(2000),
            Some(100),
        ),
        make(
            "t2",
            "2026-12-07T01:30:00Z",
            "model-usd-t0",
            Some("s1"),
            Some("/proj/a"),
            200,
            None,
            None,
        ),
        make(
            "t3",
            "2026-12-07T02:30:00Z",
            "model-usd-t0",
            Some("s1"),
            Some("/proj/a"),
            50,
            Some(0),
            Some(0),
        ),
        make(
            "t4",
            "2026-12-07T03:30:00Z",
            "model-usd-t0",
            Some("s1"),
            Some("/proj/a"),
            300,
            Some(3000),
            Some(250),
        ),
        // 全缺失耗时的分组：两项合计均为 0
        make(
            "t5",
            "2026-12-07T02:00:00Z",
            "model-usd-t1",
            Some("s2"),
            Some("/proj/b"),
            500,
            None,
            None,
        ),
    ];
    write_usage(&mut db, &batch, UsageFile::State(&state), &pricer, &tz).unwrap();

    let full_day = UsageRange::from(DateRange {
        start: date(2026, 12, 7),
        end: date(2026, 12, 7),
    });
    // 非整日、非整小时范围：覆盖 t1 (00:30), t2 (01:30), t3 (02:30), t5 (02:00)，不含 t4 (03:30)
    let partial = UsageRange::between(
        "2026-12-07T00:15:00Z".parse().unwrap(),
        "2026-12-07T03:00:00Z".parse().unwrap(),
        &tz,
    )
    .unwrap();

    for (range, expected_s1) in [(full_day, (400_u64, 5000_u64)), (partial, (100, 2000))] {
        for dim in [
            UsageDimension::Model,
            UsageDimension::Plugin,
            UsageDimension::Project,
            UsageDimension::Session,
        ] {
            let groups =
                query_usage_groups(&db, dim, range, &tz, None, LedgerStatusFilter::All).unwrap();
            let sum_timed: (u64, u64) = groups.iter().fold((0, 0), |(o, d), g| {
                (o + g.timed_output, d + g.timed_duration_ms)
            });
            assert_eq!(sum_timed, expected_s1, "{dim:?}");
            let expected_first = if range == full_day {
                (350, 3)
            } else {
                (100, 2)
            };
            let summed = groups.iter().fold((0, 0), |(ms, n), g| {
                (
                    ms + g.first_token.timed_first_token_ms,
                    n + g.first_token.first_token_requests,
                )
            });
            assert_eq!(summed, expected_first, "{dim:?}");
            for g in &groups {
                assert_eq!(
                    g.first_token.plugin_ids.contains("plugin-alpha"),
                    g.first_token.first_token_requests > 0
                );
            }
            for g in &groups {
                match &g.key {
                    UsageGroupKey::Model(m) if m.model == "model-usd-t1" => {
                        assert_eq!((g.timed_output, g.timed_duration_ms), (0, 0));
                    }
                    UsageGroupKey::Session(Some(s)) if s == "s2" => {
                        assert_eq!((g.timed_output, g.timed_duration_ms), (0, 0));
                    }
                    UsageGroupKey::Session(Some(s)) if s == "s1" => {
                        assert_eq!((g.timed_output, g.timed_duration_ms), expected_s1);
                    }
                    _ => {}
                }
            }
        }
    }

    // query_sessions_page 与明细一致
    let sessions = query_sessions_page(&db, &LedgerFilter::default(), None, 10).unwrap();
    let by_session: std::collections::BTreeMap<_, _> = sessions
        .rows
        .into_iter()
        .map(|s| (s.session, (s.timed_output, s.timed_duration_ms)))
        .collect();
    assert_eq!(by_session.get("s1"), Some(&(400, 5000)));
    assert_eq!(by_session.get("s2"), Some(&(0, 0)));
}

#[test]
fn first_token_sources_exclude_unsampled_plugins_and_preserve_zero_and_effort() {
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let tz = TimeZone::UTC;
    let ts = "2026-12-07T01:15:00Z";
    for (plugin, samples) in [
        ("exact", [Some(20), None]),
        ("estimated", [Some(0), Some(60)]),
        ("unsampled", [None, None]),
    ] {
        let file = file_state(plugin, "main", "log", 0, None, false, ts);
        let rows: Vec<_> = samples
            .iter()
            .enumerate()
            .map(|(i, sample)| {
                let mut request = record(
                    &i.to_string(),
                    plugin,
                    "main",
                    ts,
                    "model-usd-t0",
                    None,
                    Some("/example/shared"),
                    1,
                );
                request.effort = Some(if i == 0 { "low" } else { "high" }.into());
                request.first_token_ms = *sample;
                (request, DuplicatePolicy::Ignore)
            })
            .collect();
        write_usage(&mut db, &rows, UsageFile::State(&file), &test_pricer(), &tz).unwrap();
    }
    let range = DateRange {
        start: date(2026, 12, 7),
        end: date(2026, 12, 7),
    };
    for dim in [UsageDimension::Project, UsageDimension::Session] {
        let groups =
            query_usage_groups(&db, dim, range, &tz, None, LedgerStatusFilter::All).unwrap();
        assert_eq!(groups.len(), 1);
        let f = &groups[0].first_token;
        assert_eq!((f.timed_first_token_ms, f.first_token_requests), (80, 3));
        assert_eq!(
            f.plugin_ids.iter().map(String::as_str).collect::<Vec<_>>(),
            ["estimated", "exact"]
        );
    }
    let verify = |filter: &LedgerFilter| {
        let rows = crate::query_model_efforts(&db, filter).unwrap();
        assert_eq!(rows.len(), 6);
        for row in rows {
            let (ms, count) = match (row.identity.plugin_id.as_str(), row.effort.as_str()) {
                ("estimated", "high") => (60, 1),
                ("estimated", "low") => (0, 1),
                ("exact", "low") => (20, 1),
                _ => (0, 0),
            };
            assert_eq!(
                (
                    row.first_token.timed_first_token_ms,
                    row.first_token.first_token_requests
                ),
                (ms, count)
            );
            assert_eq!(
                row.first_token.plugin_ids.contains(&row.identity.plugin_id),
                count > 0
            );
        }
    };
    verify(&LedgerFilter::default());
    verify(&LedgerFilter {
        model: Some("model-usd-t0".into()),
        ..Default::default()
    });
}

#[test]
fn v12_only_backfills_prompt_preserving_ledger_pending_cursors_and_winners() {
    use crate::session_names::{backfill_prompts, pending_prompt_files};
    use crate::write::{UsageBatchItem, write_usage_group};
    use std::collections::HashMap;
    fn rows(db: &Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let mut s = db.prepare(sql).unwrap();
        let n = s.column_count();
        s.query_map([], |r| (0..n).map(|i| r.get(i)).collect())
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }
    let snapshot = |db: &Connection| {
        [
        "SELECT * FROM usage_events ORDER BY id","SELECT * FROM daily_rollup ORDER BY 1,2,3",
        "SELECT * FROM files ORDER BY id","SELECT * FROM plugins ORDER BY id",
        "SELECT seq,file_id,plugin_id,session,title,title_ts,title_seq,parent,parent_seq,prompt_seq FROM session_info_sources ORDER BY seq",
    ].map(|q| rows(db,q))
    };
    let range = DateRange {
        start: date(2026, 12, 7),
        end: date(2026, 12, 7),
    };
    for (policy, marker, winning_tokens) in [
        (DuplicatePolicy::Ignore, "ordered", 10),
        (DuplicatePolicy::Replace, "ranked", 20),
    ] {
        let dir = TestDir::new();
        let mut db = Connection::open(dir.db()).unwrap();
        crate::migrate(&mut db, &dir.db(), &crate::MIGRATIONS[..11]).unwrap();
        // 现行写入器要求计时来源表；仅构造样本时临时补入，迁移前恢复旧结构。
        db.execute_batch(crate::MIGRATIONS[16]).unwrap();
        db.execute_batch("ALTER TABLE daily_rollup ADD COLUMN timed_first_token_ms INTEGER NOT NULL DEFAULT 0;
                      ALTER TABLE daily_rollup ADD COLUMN first_token_requests INTEGER NOT NULL DEFAULT 0;").unwrap();
        let tz = TimeZone::UTC;
        rebuild_rollup(&mut db, None, &tz).unwrap();
        let when = "2026-12-07T01:00:00Z";
        // pending 插件在迁移前已读完 z、a，普通导入将续读而非重置游标。
        db.execute("INSERT INTO plugins(id,enabled,extra_roots,usage_digest,dedup_digest) VALUES ('fixture',1,'[]',NULL,?1),('healthy',1,'[]','original','untouched')",
            [format!("pending:{marker}:usage:dedup")]).unwrap();
        for (path, session, dedup, input, title, prompt) in [
            (
                "z",
                "shared",
                "duplicate",
                10,
                Some("Native title"),
                "first prompt…",
            ),
            ("a", "shared", "duplicate", 20, None, "early\0record…"),
            ("gone", "gone", "different", 5, None, "missing name…"),
            ("short", "short", "short", 2, None, "short"),
            ("z", "changed", "other", 11, None, "different ab…"),
            ("z", "absent", "other2", 13, None, "nothing here…"),
            ("z", "equal", "other3", 17, None, "same length!…"),
        ] {
            let file = file_state("fixture", "s", path, 0, None, false, when);
            let usage = record(
                dedup,
                "fixture",
                "s",
                when,
                "model-usd-t0",
                Some(session),
                None,
                input,
            );
            let info = model::SessionInfo {
                plugin_id: "fixture".into(),
                session: session.into(),
                title: title.map(str::to_owned),
                prompt: Some(prompt.into()),
                parent: Some("parent".into()),
                time: Some(when.parse().unwrap()),
            };
            write_usage_group(
                &mut db,
                &[UsageBatchItem {
                    records: &[(usage, policy)],
                    infos: &[info],
                    file: UsageFile::State(&file),
                    bulk: false,
                    ranked: false,
                }],
                &test_pricer(),
                &tz,
            )
            .unwrap();
        }
        let old = snapshot(&db);
        let before = query_usage_totals(&db, range, Some("fixture")).unwrap();
        assert_eq!(
            (before.requests, before.tokens.input),
            (6, winning_tokens + 48)
        );
        db.execute_batch("DROP TABLE request_timing_sources; ALTER TABLE usage_events DROP COLUMN timing_filled_mask;
                          ALTER TABLE daily_rollup DROP COLUMN first_token_requests;
                          ALTER TABLE daily_rollup DROP COLUMN timed_first_token_ms;").unwrap();
        drop(db);
        let mut db = open(dir.db()).unwrap();
        assert_eq!(old, snapshot(&db));
        let mut targets = pending_prompt_files(&db).unwrap();
        assert_eq!(targets.len(), 3);
        targets.sort_by(|a, b| a.path.cmp(&b.path));
        let a = &targets[0];
        let z = &targets[2];
        assert!(a.path.ends_with("a") && z.path.ends_with("z"));
        let preview = |s: &str| HashMap::from([("shared".to_owned(), s.to_owned())]);
        let read = |db: &Connection, s: &str| {
            db.query_row(
                "SELECT prompt FROM session_info WHERE plugin_id='fixture' AND session=?1",
                [s],
                |r| r.get::<_, String>(0),
            )
            .unwrap()
        };
        assert!(
            !backfill_prompts(
                &mut db,
                z.id,
                "fixture",
                "replaced-file",
                &preview("first prompt is longer")
            )
            .unwrap()
        );
        assert_eq!(pending_prompt_files(&db).unwrap().len(), 3);
        let reads = std::cell::Cell::new(0);
        let attempt = |db: &Connection, key: &str, size: u64, mtime: &str| {
            let files = pending_prompt_files(db).unwrap();
            let target = files.iter().find(|f| f.id == z.id).unwrap();
            if target.needs_attempt(key, size, mtime) {
                reads.set(reads.get() + 1);
                let writer =
                    crate::spawn_writer(open(dir.db()).unwrap(), test_pricer(), tz.clone())
                        .unwrap();
                writer
                    .sender
                    .send(model::WriteRequest::BackfillPromptFailed {
                        file_id: target.id,
                        file_key: key.into(),
                        plugin_id: target.plugin_id.clone(),
                        size,
                        mtime: mtime.into(),
                    })
                    .unwrap();
                writer.join().unwrap();
            }
        };
        attempt(&db, &z.file_key, 128, "2026-12-07T01:00:00.00001Z");
        assert_eq!(reads.get(), 1);
        drop(db);
        let mut db = open(dir.db()).unwrap();
        attempt(&db, &z.file_key, 128, "2026-12-07T01:00:00.00001Z");
        // 消失不会清除上次尝试，变为其他身份也不会读错源。
        attempt(&db, "replaced-file", 128, "2026-12-07T01:00:00.00001Z");
        assert_eq!(reads.get(), 1);
        attempt(&db, &z.file_key, 128, "2026-12-07T01:00:00.00002Z");
        assert_eq!(reads.get(), 2);
        attempt(&db, &z.file_key, 128, "2026-12-07T01:00:00.00002Z");
        assert_eq!(reads.get(), 2);
        attempt(&db, &z.file_key, 129, "2026-12-07T01:00:00.00002Z");
        assert_eq!(reads.get(), 3);
        // a 先回填，但不替换 z 既有的首条名称来源或账本赢家。
        assert!(
            !backfill_prompts(
                &mut db,
                a.id,
                "fixture",
                &a.file_key,
                &preview("early\0record is longer")
            )
            .unwrap()
        );
        assert_eq!(read(&db, "shared"), "first prompt…");
        drop(db);
        let mut db = open(dir.db()).unwrap();
        assert_eq!(pending_prompt_files(&db).unwrap().len(), 2);
        assert!(
            backfill_prompts(
                &mut db,
                z.id,
                "fixture",
                &z.file_key,
                &HashMap::from([
                    ("shared".into(), "first prompt is longer 🍊".into()),
                    ("changed".into(), "wrong prefix that is longer".into()),
                    ("equal".into(), "same length!x".into()),
                ])
            )
            .unwrap()
        );
        assert!(
            !backfill_prompts(
                &mut db,
                z.id,
                "fixture",
                &z.file_key,
                &preview("first prompt cannot overwrite it")
            )
            .unwrap()
        );
        assert_eq!(read(&db, "shared"), "first prompt is longer 🍊");
        assert_eq!(read(&db, "gone"), "missing name…");
        assert_eq!(read(&db, "changed"), "different ab…");
        assert_eq!(read(&db, "absent"), "nothing here…");
        assert_eq!(read(&db, "equal"), "same length!…");
        assert_eq!(
            db.query_row(
                "SELECT title FROM session_info WHERE session='shared'",
                [],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "Native title"
        );
        assert_eq!(
            before,
            query_usage_totals(&db, range, Some("fixture")).unwrap()
        );
        assert_eq!(old, snapshot(&db));
        drop(db);
        assert_eq!(
            pending_prompt_files(&open(dir.db()).unwrap())
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn session_metadata_is_independent_of_usage_order_plugin_and_source() {
    use crate::write::{UsageBatchItem, write_usage_group};
    let dir = TestDir::new();
    let mut db = open(dir.db()).unwrap();
    let tz = TimeZone::UTC;
    rebuild_rollup(&mut db, None, &tz).unwrap();
    let pricer = test_pricer();
    let ts = "2026-12-07T01:00:00Z";
    let source = |plugin, name| file_state(plugin, "main", name, 0, None, false, ts);
    let a = source("plugin-a", "usage.jsonl");
    let b = source("plugin-b", "usage.jsonl");
    let ma = source("plugin-a", "info.jsonl");
    let ma2 = source("plugin-a", "more.json");
    let mb = source("plugin-b", "info.jsonl");
    let meta = |p: &str,
                id: &str,
                t: Option<&str>,
                text: Option<&str>,
                parent: Option<&str>,
                time: Option<&str>| model::SessionInfo {
        plugin_id: p.into(),
        session: id.into(),
        title: t.map(str::to_owned),
        prompt: text.map(str::to_owned),
        parent: parent.map(str::to_owned),
        time: time.map(|v| v.parse().unwrap()),
    };
    let send = |db: &mut Connection, file: &FileState, infos: &[model::SessionInfo]| {
        write_usage_group(
            db,
            &[UsageBatchItem {
                records: &[],
                infos,
                file: UsageFile::State(file),
                bulk: false,
                ranked: false,
            }],
            &pricer,
            &tz,
        )
        .unwrap();
    };
    let make = |p: &str, id: &str, t: Option<&str>| {
        let mut r = record(id, p, "main", ts, "model-usd-t0", Some(id), None, 40);
        r.session_title = t.map(str::to_owned);
        (r, DuplicatePolicy::Ignore)
    };
    let resolve = |db: &Connection| {
        let groups = query_usage_groups(
            db,
            UsageDimension::Session,
            DateRange {
                start: date(2026, 12, 7),
                end: date(2026, 12, 7),
            },
            &tz,
            None,
            LedgerStatusFilter::All,
        )
        .unwrap();
        let rows = query_ledger_page(db, &LedgerFilter::default(), None, 20)
            .unwrap()
            .rows;
        assert_eq!(rows.len(), groups.len());
        for r in rows {
            let g = groups
                .iter()
                .find(|g| {
                    g.session_plugin.as_deref() == Some(&r.plugin_id)
                        && g.key == UsageGroupKey::Session(r.session.clone())
                })
                .unwrap();
            assert_eq!(
                (&g.session_title, g.session_is_child),
                (&r.session_title, r.session_is_child)
            );
            assert_eq!(g.totals.requests, 1);
        }
        groups
            .into_iter()
            .map(|g| {
                let UsageGroupKey::Session(Some(s)) = g.key else {
                    panic!()
                };
                (
                    (g.session_plugin.unwrap(), s),
                    (g.session_title, g.session_is_child),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    // A 的元信息先到，B 的用量先到；父与祖先只有元信息，没有计费行。
    send(
        &mut db,
        &ma,
        &[
            meta(
                "plugin-a",
                "leaf",
                None,
                Some("unused"),
                Some("middle"),
                None,
            ),
            meta("plugin-a", "middle", None, None, Some("root"), None),
            meta(
                "plugin-a",
                "root",
                None,
                Some("  fictional   root\ntext forever "),
                None,
                None,
            ),
            meta("plugin-a", "root", None, Some("later"), None, None),
            meta(
                "plugin-a",
                "cycle",
                None,
                Some("cycle name"),
                Some("other"),
                None,
            ),
            meta("plugin-a", "other", None, None, Some("cycle"), None),
            meta("plugin-a", "orphan", None, None, Some("absent"), None),
            meta(
                "plugin-a",
                "dated",
                Some("old"),
                None,
                None,
                Some("2026-12-01T00:00:00Z"),
            ),
        ],
    );
    write_usage(
        &mut db,
        &[
            make("plugin-a", "leaf", None),
            make("plugin-a", "cycle", None),
            make("plugin-a", "orphan", None),
            make("plugin-a", "dated", Some("usage title")),
        ],
        UsageFile::State(&a),
        &pricer,
        &tz,
    )
    .unwrap();
    write_usage(
        &mut db,
        &[make("plugin-b", "leaf", None)],
        UsageFile::State(&b),
        &pricer,
        &tz,
    )
    .unwrap();
    send(
        &mut db,
        &mb,
        &[
            meta("plugin-b", "leaf", Some("first"), None, None, None),
            meta("plugin-b", "leaf", Some("last"), None, None, None),
        ],
    );
    let g = resolve(&db);
    let key = |p: &str, s: &str| (p.to_owned(), s.to_owned());
    assert_eq!(
        g[&key("plugin-a", "leaf")],
        (Some("fictional root text forever".into()), true)
    );
    assert_eq!(
        g[&key("plugin-a", "cycle")],
        (Some("cycle name".into()), false)
    );
    assert_eq!(g[&key("plugin-a", "orphan")], (Some("absent".into()), true));
    assert_eq!(g[&key("plugin-b", "leaf")], (Some("last".into()), false));
    assert_eq!(
        g[&key("plugin-a", "dated")],
        (Some("usage title".into()), false)
    );
    send(
        &mut db,
        &ma2,
        &[
            meta(
                "plugin-a",
                "dated",
                Some("newest"),
                None,
                None,
                Some("2026-12-08T01:00:00Z"),
            ),
            meta("plugin-a", "dated", Some("stale"), None, None, Some(ts)),
        ],
    );
    assert_eq!(
        resolve(&db)[&key("plugin-a", "dated")],
        (Some("newest".into()), false)
    );
    crate::reset_file(&mut db, &ma2.plugin_id, &ma2.stream_id, &ma2.path, &tz).unwrap();
    assert_eq!(
        resolve(&db)[&key("plugin-a", "dated")],
        (Some("usage title".into()), false)
    );
    crate::reset_file(&mut db, &ma.plugin_id, &ma.stream_id, &ma.path, &tz).unwrap();
    assert_eq!(resolve(&db)[&key("plugin-a", "leaf")], (None, false));
    assert_eq!(
        resolve(&db)[&key("plugin-b", "leaf")],
        (Some("last".into()), false)
    );
}

#[test]
fn v10_migration_preserves_existing_usage_title_and_backfills_separate_metadata() {
    use crate::write::{UsageBatchItem, write_usage_group};
    let dir = TestDir::new();
    let mut db = Connection::open(dir.db()).unwrap();
    crate::migrate(&mut db, &dir.db(), &crate::MIGRATIONS[..10]).unwrap();
    // 构造历史账目仍使用现行写入器；迁移前恢复实际旧结构。
    db.execute_batch(crate::MIGRATIONS[16]).unwrap();
    db.execute_batch("ALTER TABLE daily_rollup ADD COLUMN timed_first_token_ms INTEGER NOT NULL DEFAULT 0;
                      ALTER TABLE daily_rollup ADD COLUMN first_token_requests INTEGER NOT NULL DEFAULT 0;").unwrap();
    let tz = TimeZone::UTC;
    rebuild_rollup(&mut db, None, &tz).unwrap();
    let ts = "2026-12-07T06:00:00Z";
    let file = file_state("plugin-a", "main", "usage.json", 0, None, false, ts);
    let mut event = record(
        "unit",
        "plugin-a",
        "main",
        ts,
        "model-usd-t0",
        Some("unit"),
        None,
        83,
    );
    event.session_title = Some("old label".into());
    write_usage(
        &mut db,
        &[(event, DuplicatePolicy::Ignore)],
        UsageFile::State(&file),
        &test_pricer(),
        &tz,
    )
    .unwrap();
    db.execute_batch("DROP TABLE request_timing_sources; ALTER TABLE usage_events DROP COLUMN timing_filled_mask;
                          ALTER TABLE daily_rollup DROP COLUMN first_token_requests;
                          ALTER TABLE daily_rollup DROP COLUMN timed_first_token_ms;").unwrap();
    drop(db);
    let mut db = open(dir.db()).unwrap();
    let read = |db: &Connection| {
        let rows = query_ledger_page(db, &LedgerFilter::default(), None, 5)
            .unwrap()
            .rows;
        assert_eq!(rows.len(), 1);
        (rows[0].tokens.input, rows[0].session_title.clone())
    };
    assert_eq!(read(&db), (83, Some("old label".into())));
    let info = model::SessionInfo {
        plugin_id: "plugin-a".into(),
        session: "unit".into(),
        title: Some("new label".into()),
        time: Some("2026-12-08T00:00:00Z".parse().unwrap()),
        parent: None,
        prompt: None,
    };
    let metadata = file_state("plugin-a", "index", "titles.json", 0, None, false, ts);
    let batch = UsageBatchItem {
        records: &[],
        infos: std::slice::from_ref(&info),
        file: UsageFile::State(&metadata),
        bulk: false,
        ranked: false,
    };
    for expected in [true, false] {
        let outcomes =
            write_usage_group(&mut db, std::slice::from_ref(&batch), &test_pricer(), &tz).unwrap();
        assert_eq!(outcomes[0].names_changed, expected);
        assert!(outcomes[0].stats.affected_days.is_empty());
    }
    assert_eq!(read(&db), (83, Some("new label".into())));
}

/// 合成 100 万计费明细，2000 会话横跨两个插件，2000 个名称中混用标题、子代理与旧用量标题。
/// 独立运行，防止大量样本与常规测试争用资源。仅计完整会话查询，不含建库与界面绘制。
#[test]
#[ignore = "独立百万明细性能基准，避免与普通测试并行干扰"]
fn million_event_session_names_first_query() {
    let db = Connection::open_in_memory().unwrap();
    for migration in &crate::MIGRATIONS[..8] {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch("INSERT INTO files(id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at) VALUES
       (1,'one','demo','/demo/a','a',0,0,0,0,0,0),(2,'two','demo','/demo/b','b',0,0,0,0,0,0);
       WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<999999)
       INSERT INTO usage_events(id,plugin_id,file_id,dedup,ts,model,session,session_title,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status)
       SELECT i+1,CASE i/500000 WHEN 0 THEN 'one' ELSE 'two' END,1+i/500000,CAST(i AS BLOB),i*600,'m','s'||((i/500)%1000),
              CASE WHEN i%1500=0 THEN 'old' END,0,0,9,0,0,0,1,0,1 FROM n;").unwrap();
    for migration in &crate::MIGRATIONS[8..] {
        db.execute_batch(migration).unwrap();
    }
    db.execute_batch(
        "INSERT INTO session_info(plugin_id,session,title,title_ts,parent)
       SELECT plugin_id,session,CASE WHEN id%3=1 THEN 'title' END,ts,CASE WHEN id%3=2 THEN 's0' END
       FROM usage_events WHERE (id-1)%500=0;",
    )
    .unwrap();
    let t = std::time::Instant::now();
    let groups = query_usage_groups(
        &db,
        UsageDimension::Session,
        DateRange {
            start: date(1970, 1, 1),
            end: date(1970, 1, 7),
        },
        &TimeZone::UTC,
        None,
        LedgerStatusFilter::All,
    )
    .unwrap();
    let elapsed = t.elapsed();
    assert_eq!(groups.len(), 2000);
    assert_eq!(
        groups.iter().map(|g| g.totals.requests).sum::<u64>(),
        1_000_000
    );
    eprintln!("million-event, 2000 sessions: {elapsed:?} (query + resolve, without UI)");
    assert!(
        elapsed < std::time::Duration::from_millis(100),
        "{elapsed:?}"
    );
}
