use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use app::pricing_sync::{
    overrides_path, sync_pricing_with_builtin, sync_pricing_with_builtin_and_progress,
};
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, PricingStatus, ServiceTier,
    TokenCounts, UsageRecord, WriteRequest, dedup_key,
};
use pricing::{make_pricer, parse_price_table, table_digests};
use serde_json::json;
use store::{
    ChangeSignal, DateRange, LedgerFilter, open, open_read_only, query_ledger_page,
    query_pricing_state, query_usage_totals, spawn_writer,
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
            "pikatok-pricing-sync-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn db_path(&self) -> PathBuf {
        self.0.join("pikatok.db")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn synthetic_file() -> FileState {
    FileState {
        plugin_id: "example-plugin".into(),
        stream_id: "example-stream".into(),
        path: if cfg!(windows) {
            PathBuf::from(r"C:\example\usage.jsonl")
        } else {
            PathBuf::from("/example/usage.jsonl")
        },
        file_key: "synthetic-key".into(),
        size: 128,
        mtime: Timestamp::UNIX_EPOCH,
        offset: 128,
        cursor: None,
        context: Default::default(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: Timestamp::UNIX_EPOCH,
    }
}

fn synthetic_record(
    key: u64,
    provider: Option<&str>,
    model: &str,
    input: u64,
    output: u64,
) -> UsageRecord {
    UsageRecord {
        plugin_id: "example-plugin".into(),
        stream_id: "example-stream".into(),
        dedup: dedup_key("example-plugin", &[Some(json!(key))]).unwrap(),
        dedup_parts: vec![json!(key)],
        ts: "2026-06-15T12:00:00Z".parse().unwrap(),
        model: model.into(),
        provider: provider.map(str::to_owned),
        service_tier: ServiceTier::Standard,
        session: None,
        session_title: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output,
            reasoning: 0,
        },
        reported_cost: None,
    }
}

const BUILTIN_V1: &str = r#"
{"models": [
  {
   "id": "example-alpha",
   "name": "Example Alpha",
   "provider": "example-cloud",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["example-alpha"],
   "source_url": "https://example.com/pricing",
   "checked": "2026-06-01",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "input": "2.00", "output": "10.00"}
   ]
  }
]}
"#;

const BUILTIN_V2: &str = r#"
{"models": [
  {
   "id": "example-alpha",
   "name": "Example Alpha",
   "provider": "example-cloud",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["example-alpha"],
   "source_url": "https://example.com/pricing",
   "checked": "2026-06-15",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "input": "4.00", "output": "20.00"}
   ]
  }
]}
"#;

const OVERRIDE_ADD_MODELS: &str = r#"
{"models": [
  {
   "id": "example-beta",
   "name": "Example Beta",
   "provider": "example-cloud",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["example-beta"],
   "source_url": "https://example.com/override",
   "checked": "2026-06-15",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "prompt_max": 100000, "input": "3.00", "output": "15.00"},
    {"from": "2026-01-01", "service_tier": "standard", "input": "6.00", "output": "30.00"}
   ]
  },
  {
   "id": "example-gamma",
   "name": "Example Gamma",
   "provider": "example-cloud",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["example-gamma"],
   "source_url": "https://example.com/override",
   "checked": "2026-06-15",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "prompt_max": 100000, "input": "1.00", "output": "5.00"}
   ]
  }
]}
"#;

#[test]
fn override_prices_unpriced_model_and_skips_unchanged_combos() {
    let dir = TestDir::new();
    let db_path = dir.db_path();
    let builtin = parse_price_table(BUILTIN_V1).unwrap();
    let writer = spawn_writer(
        open(&db_path).unwrap(),
        make_pricer(Arc::new(builtin.clone())),
        TimeZone::UTC,
    )
    .unwrap();

    // 写入三条请求：alpha 已定价，beta 与 gamma 均未定价（其中 gamma 输入超出后续覆盖档位上限）。
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![
                (
                    synthetic_record(
                        1,
                        Some("example-cloud"),
                        "example-alpha",
                        1_000_000,
                        100_000,
                    ),
                    DuplicatePolicy::Ignore,
                ),
                (
                    synthetic_record(2, Some("example-cloud"), "example-beta", 200_000, 50_000),
                    DuplicatePolicy::Ignore,
                ),
                (
                    synthetic_record(3, Some("example-cloud"), "example-gamma", 150_000, 10_000),
                    DuplicatePolicy::Ignore,
                ),
            ],
            file: synthetic_file(),
        })
        .unwrap();

    // 首次同步（模拟启动比对）：建立 pricing_state，且确认等待期间保留先前排队的信号。
    let initial = sync_pricing_with_builtin(
        &dir.0,
        &db_path,
        &builtin,
        &writer.sender,
        &writer.signals,
        1,
    )
    .unwrap();
    assert!(initial.override_error.is_none());
    assert!(
        initial
            .other_signals
            .iter()
            .any(|signal| matches!(signal, ChangeSignal::Usage { .. }))
    );

    let reader = open_read_only(&db_path).unwrap();
    assert_eq!(
        query_pricing_state(&reader).unwrap(),
        table_digests(&builtin)
    );
    drop(reader);

    // 写入覆盖文件：为未定价的 beta 与 gamma 添加价格，不改动 alpha。
    fs::write(overrides_path(&dir.0), OVERRIDE_ADD_MODELS).unwrap();

    let mut progress = Vec::new();
    let updated = sync_pricing_with_builtin_and_progress(
        &dir.0,
        &db_path,
        &builtin,
        &writer.sender,
        &writer.signals,
        1,
        |done, total| progress.push((done, total)),
    )
    .unwrap();
    assert!(updated.override_error.is_none());
    // 摘要不变的 example-alpha 不在重算列表中；2 个新增组合按 batch_size = 1 分两批重算。
    assert_eq!(
        updated.repriced_groups,
        vec![
            (Some("example-cloud".into()), "example-beta".into()),
            (Some("example-cloud".into()), "example-gamma".into()),
        ]
    );
    assert_eq!(updated.batches, 2);
    assert_eq!(progress, [(0, 2), (1, 2), (2, 2)]);

    // 再次调用（无任何变化）：不触发重算，也不发 Reprice 请求。
    let mut progress = Vec::new();
    let noop = sync_pricing_with_builtin_and_progress(
        &dir.0,
        &db_path,
        &builtin,
        &writer.sender,
        &writer.signals,
        1,
        |done, total| progress.push((done, total)),
    )
    .unwrap();
    assert!(noop.override_error.is_none());
    assert!(noop.repriced_groups.is_empty());
    assert_eq!(noop.batches, 0);
    assert_eq!(progress, [(0, 0)]);

    writer.join().unwrap();

    // 核对账本与日汇总：
    // - alpha 保持原价：1M * $2 + 0.1M * $10 = $3.00 = 3_000_000_000 纳元；
    // - beta 落第二档（200_000 > 100_000）：0.2M * $6 + 0.05M * $30 = $2.70 = 2_700_000_000 纳元；
    // - gamma 无法定档（150_000 > 100_000 且无无上限档）：TierUnmatched，cost 为 None。
    let reader = open_read_only(&db_path).unwrap();
    let page = query_ledger_page(&reader, &LedgerFilter::default(), None, 10).unwrap();
    let by_model: BTreeMap<_, _> = page
        .rows
        .into_iter()
        .map(|row| (row.model.clone(), row.priced))
        .collect();

    assert_eq!(by_model["example-alpha"].status, PricingStatus::Priced);
    assert_eq!(
        by_model["example-alpha"].cost,
        Some(Money {
            nano: 3_000_000_000,
            currency: Currency::Usd,
        })
    );
    assert_eq!(by_model["example-beta"].status, PricingStatus::Priced);
    assert_eq!(by_model["example-beta"].tier, Some(1));
    assert_eq!(
        by_model["example-beta"].cost,
        Some(Money {
            nano: 2_700_000_000,
            currency: Currency::Usd,
        })
    );
    assert_eq!(
        by_model["example-gamma"].status,
        PricingStatus::TierUnmatched
    );
    assert_eq!(by_model["example-gamma"].cost, None);

    let totals = query_usage_totals(
        &reader,
        DateRange {
            start: date(2026, 6, 15),
            end: date(2026, 6, 15),
        },
        None,
    )
    .unwrap();
    assert_eq!(totals.requests, 3);
    assert_eq!(totals.cost.usd_nano, 5_700_000_000);
    assert_eq!(
        query_pricing_state(&reader).unwrap(),
        table_digests(&updated.table)
    );
}

#[test]
fn invalid_override_falls_back_to_builtin_and_builtin_upgrade_reprices() {
    let dir = TestDir::new();
    let db_path = dir.db_path();
    let builtin_v1 = parse_price_table(BUILTIN_V1).unwrap();
    let writer = spawn_writer(
        open(&db_path).unwrap(),
        make_pricer(Arc::new(builtin_v1.clone())),
        TimeZone::UTC,
    )
    .unwrap();

    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(
                synthetic_record(
                    1,
                    Some("example-cloud"),
                    "example-alpha",
                    1_000_000,
                    100_000,
                ),
                DuplicatePolicy::Ignore,
            )],
            file: synthetic_file(),
        })
        .unwrap();

    // 写入损坏的覆盖文件：按 pricing.md §8.3 整体不生效并回退到内置表，同时返回错误。
    fs::write(overrides_path(&dir.0), "[[model]\nid = broken").unwrap();
    let fallback = sync_pricing_with_builtin(
        &dir.0,
        &db_path,
        &builtin_v1,
        &writer.sender,
        &writer.signals,
        32,
    )
    .unwrap();
    assert!(fallback.override_error.is_some());
    assert_eq!(fallback.table.as_ref(), &builtin_v1);

    // 移除坏覆盖文件并模拟程序升级后的内置表变化（单价翻倍），走同一同步函数。
    fs::remove_file(overrides_path(&dir.0)).unwrap();
    let builtin_v2 = parse_price_table(BUILTIN_V2).unwrap();
    let upgraded = sync_pricing_with_builtin(
        &dir.0,
        &db_path,
        &builtin_v2,
        &writer.sender,
        &writer.signals,
        32,
    )
    .unwrap();
    assert!(upgraded.override_error.is_none());
    assert_eq!(
        upgraded.repriced_groups,
        vec![(Some("example-cloud".into()), "example-alpha".into())]
    );
    assert_eq!(upgraded.batches, 1);

    writer.join().unwrap();

    let reader = open_read_only(&db_path).unwrap();
    let page = query_ledger_page(&reader, &LedgerFilter::default(), None, 10).unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(
        page.rows[0].priced.cost,
        Some(Money {
            nano: 6_000_000_000,
            currency: Currency::Usd,
        })
    );
    assert_eq!(
        query_pricing_state(&reader).unwrap(),
        table_digests(&builtin_v2)
    );
}
