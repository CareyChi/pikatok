use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
    ServiceTier, TokenCounts, UsageRecord, dedup_key,
};
use rusqlite::Connection;
use serde_json::Value;

use crate::{
    CurrencyTotals, DateRange, LedgerFilter, LedgerStatusFilter, StoreError, UsageFile,
    local_date_range_bounds, open, open_read_only, query_daily_series, query_high_tier_stats,
    query_ledger_page, query_overview, query_overview_report, query_panel_summary,
    query_sessions_page, query_stream_stats, query_unpriced_models, query_unpriced_summary,
    query_usage_plugin_ids, query_usage_totals, rebuild_rollup, write_usage,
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
        cwd: cwd.map(str::to_owned),
        subagent: false,
        granularity: Granularity::Request,
        tokens: tokens(input, 50, 20),
        reported_cost: None,
    }
}

fn test_pricer() -> Pricer {
    Arc::new(|r: &UsageRecord| match r.model.as_str() {
        "model-usd-t0" => Priced {
            status: PricingStatus::Priced,
            price_model: Some("usd-v1".into()),
            price_from: Some(date(2026, 1, 1)),
            tier: Some(0),
            cost: Some(Money {
                nano: 1_000_000,
                currency: Currency::Usd,
            }),
        },
        "model-usd-t1" => Priced {
            status: PricingStatus::Priced,
            price_model: Some("usd-v1".into()),
            price_from: Some(date(2026, 1, 1)),
            tier: Some(1),
            cost: Some(Money {
                nano: 5_000_000,
                currency: Currency::Usd,
            }),
        },
        "model-cny-t2" => Priced {
            status: PricingStatus::Priced,
            price_model: Some("cny-v1".into()),
            price_from: Some(date(2026, 1, 1)),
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
            price_from: Some(date(2026, 1, 1)),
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
    assert_eq!(
        query_high_tier_stats(&conn, range, None)
            .unwrap()
            .total
            .requests,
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
fn daily_series_overview_and_high_tier_stats() {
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
    // High tier in Dec 1..=Dec 7: r2 (t1, USD 5M), r3 (t2, CNY 7M), r6 (t2, CNY 7M)
    assert_eq!(overview.high_tier.requests, 3);
    assert_eq!(overview.high_tier.cost.usd_nano, 5_000_000);
    assert_eq!(overview.high_tier.cost.cny_nano, 14_000_000);

    assert_eq!(overview.by_plugin.len(), 2);
    assert_eq!(overview.by_plugin[0].plugin_id, "plugin-alpha");
    assert_eq!(overview.by_plugin[0].totals.requests, 5);
    assert_eq!(overview.by_plugin[1].plugin_id, "plugin-beta");
    assert_eq!(overview.by_plugin[1].totals.requests, 2);

    assert_eq!(overview.by_model.len(), 5);
    // Projects: proj-a (r1, r2, r5 = 3), proj-b (r4, r6 = 2), None (r3, r8 = 2)
    assert_eq!(overview.by_project.len(), 3);
    assert_eq!(overview.by_project[0].path.as_deref(), Some("/work/proj-a"));
    assert_eq!(overview.by_project[0].totals.requests, 3);
    assert!(
        overview
            .by_project
            .iter()
            .any(|p| p.project_id.is_none() && p.path.is_none() && p.totals.requests == 2)
    );

    let ht = query_high_tier_stats(&conn, range, None).unwrap();
    assert_eq!(ht.total, overview.totals);
    assert_eq!(ht.high_tier, overview.high_tier);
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

    let all = query_overview_report(&conn, range, previous, None).unwrap();
    assert_eq!(all.summary.totals.requests, 5);
    assert_eq!(all.unpriced.total, 2);
    assert_eq!(all.previous.requests, 1);

    // 范围内 plugin-beta 只有今天的一条未计价请求 r8。
    let only_beta = query_overview_report(&conn, range, previous, beta).unwrap();
    assert_eq!(only_beta.summary.totals.requests, 1);
    assert_eq!(only_beta.summary.unpriced_requests, 1);
    assert_eq!(only_beta.summary.by_plugin.len(), 1);
    assert_eq!(only_beta.summary.by_model[0].model, "model-tier-unknown");
    assert_eq!(only_beta.unpriced.total, 1);
    assert_eq!(only_beta.unpriced.by_plugin["plugin-beta"], 1);
    assert_eq!(only_beta.previous.requests, 0);

    // 上一范围内只有 plugin-alpha 的 r5。
    let only_alpha = query_overview_report(&conn, range, previous, Some("plugin-alpha")).unwrap();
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
    assert_eq!(
        query_overview_report(&conn, range, dec5, Some("plugin-alpha"))
            .unwrap()
            .previous_unpriced,
        1
    );
    assert_eq!(
        query_overview_report(&conn, range, dec5, beta)
            .unwrap()
            .previous_unpriced,
        0
    );

    assert_eq!(
        query_usage_totals(&conn, range, beta).unwrap(),
        only_beta.summary.totals
    );
    let tiers = query_high_tier_stats(&conn, range, Some("plugin-alpha")).unwrap();
    assert_eq!(tiers.total, only_alpha.summary.totals);
    assert_eq!(tiers.high_tier.requests, 2); // r2、r3
    assert_eq!(
        query_high_tier_stats(&conn, range, beta)
            .unwrap()
            .high_tier
            .requests,
        0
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

    // Filter by HighTier
    let ht_page = query_ledger_page(
        &conn,
        &LedgerFilter {
            status: LedgerStatusFilter::HighTier,
            ..Default::default()
        },
        None,
        20,
    )
    .unwrap();
    assert_eq!(ht_page.rows.len(), 4); // r2, r3, r6, r7
    assert!(ht_page.rows.iter().all(|r| r.priced.tier.unwrap() >= 1));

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
    combined.status = LedgerStatusFilter::HighTier;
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
