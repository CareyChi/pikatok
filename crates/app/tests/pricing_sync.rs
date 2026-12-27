use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use app::pricing_sync::{
    overrides_path, sync_pricing_with_builtin, sync_pricing_with_builtin_and_progress,
};
use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, PricingStatus, RepriceGroup,
    ServiceTier, TokenCounts, UsageRecord, WriteRequest, dedup_key,
};
use pricing::{billing_table_digests, make_pricer, parse_price_table};
use serde_json::json;
use store::{
    ChangeSignal, DateRange, LedgerFilter, open, open_read_only, query_ledger_page,
    query_pricing_state, query_usage_totals, spawn_writer,
};

// 全部模型摘要之外，大版本状态迁移还会在末批记下已核对旧的 status=2 行。
fn expected_state(table: &pricing::PriceTable) -> BTreeMap<String, String> {
    let mut state = billing_table_digests(table);
    state.insert("\0effective-dates-v1".into(), "1".into());
    state
}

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

fn wait_signals(
    signals: &crossbeam_channel::Receiver<ChangeSignal>,
    expected: usize,
    matches_signal: impl Fn(&ChangeSignal) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    while seen < expected {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("等待写线程信号超时");
        let signal = signals.recv_timeout(remaining).expect("等待写线程信号超时");
        if matches_signal(&signal) {
            seen += 1;
        }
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
        effort: None,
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
        duration_ms: None,
        first_token_ms: None,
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
        expected_state(&builtin)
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
            RepriceGroup {
                plugin_id: "example-plugin".into(),
                provider: Some("example-cloud".into()),
                model: "example-beta".into()
            },
            RepriceGroup {
                plugin_id: "example-plugin".into(),
                provider: Some("example-cloud".into()),
                model: "example-gamma".into()
            },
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
        expected_state(&updated.table)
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
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });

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
        vec![RepriceGroup {
            plugin_id: "example-plugin".into(),
            provider: Some("example-cloud".into()),
            model: "example-alpha".into()
        }]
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
        expected_state(&builtin_v2)
    );
}

#[test]
fn bundled_plugin_aliases_reprice_previously_unknown_history() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    app::resources::init(
        &root.join("plugins"),
        &root.join("crates/pricing/data/prices.json"),
    )
    .unwrap();
    let dir = TestDir::new();
    let db = dir.db_path();
    let empty = parse_price_table(r#"{"models":[]}"#).unwrap();
    let writer = spawn_writer(
        open(&db).unwrap(),
        make_pricer(Arc::new(empty)),
        TimeZone::UTC,
    )
    .unwrap();
    assert!(matches!(
        writer
            .signals
            .recv_timeout(std::time::Duration::from_secs(4)),
        Ok(ChangeSignal::RollupRebuilt)
    ));
    const PATTERN_SAMPLES: &[(&str, &str)] = &[
        ("minimax-m4", "MiniMax-M4"),
        ("glm-5-3", "glm-5.3"),
        ("glm-5-3-flash", "glm-5.3-flash"),
        ("deepseek-v4-1-flash-1017", "deepseek-v4.1-flash-1017"),
        ("deepseek-v4-1-flash-1214", "deepseek-v4.1-flash-1214"),
        ("sensenova-6-9-flash", "sensenova-6.9-flash"),
        ("qwen4-max", "qwen4-max"),
        ("kimi-k3-1-pro", "kimi-k3.1-pro"),
    ];
    let mut pairs = vec![];
    let mut ids = vec![];
    for &(id, text) in app::resources::builtin_plugins() {
        let Some(pricing) = plugin::parse_manifest(text).unwrap().pricing else {
            continue;
        };
        let mut records = vec![];
        for mapping in pricing.model_map {
            let entries: Vec<(String, String)> = if let Some(alias) = mapping.name {
                vec![(alias, mapping.model)]
            } else if mapping.pattern.as_deref() == Some("^sn-(.+?)(?:-p)?$") {
                PATTERN_SAMPLES
                    .iter()
                    .flat_map(|&(stem, canonical)| {
                        [
                            (format!("sn-{stem}"), canonical.to_owned()),
                            (format!("sn-{stem}-p"), canonical.to_owned()),
                        ]
                    })
                    .collect()
            } else {
                continue;
            };
            for (alias, canonical) in entries {
                for name in [&alias, &canonical] {
                    let mut row =
                        synthetic_record(records.len() as u64 + 1, None, name, 10_000, 5_000);
                    row.plugin_id = id.into();
                    row.ts = "2026-12-19T12:00:00Z".parse().unwrap();
                    row.tokens.cache_read = 1_000;
                    records.push((row, DuplicatePolicy::Ignore));
                }
                pairs.push((id, alias, canonical));
            }
        }
        if !records.is_empty() {
            // 在没有价格表时导入已卸载插件的历史，更新后仍应按其映射补价。
            writer
                .sender
                .send(WriteRequest::PluginRegistered {
                    id: id.into(),
                    installed: Some(false),
                })
                .unwrap();
            assert!(matches!(
                writer.signals.recv().unwrap(),
                ChangeSignal::PluginChanged { .. }
            ));
            ids.push(id.to_owned());
            let mut file = synthetic_file();
            file.plugin_id = id.into();
            writer
                .sender
                .send(WriteRequest::Usage { records, file })
                .unwrap();
            assert!(matches!(
                writer.signals.recv().unwrap(),
                ChangeSignal::Usage { .. }
            ));
        }
    }
    let reader = open_read_only(&db).unwrap();
    let unknown: usize = reader
        .query_row(
            "SELECT count(*) FROM usage_events WHERE cost IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(pairs.len() >= 32, "必须覆盖内置插件的显式别名");
    assert_eq!(unknown, pairs.len() * 2);
    // 启用后才装入该插件的 model_map；所有旧行此前都已写入而且确实未定价。
    for id in &ids {
        writer
            .sender
            .send(WriteRequest::PluginRegistered {
                id: id.clone(),
                installed: Some(true),
            })
            .unwrap();
    }
    wait_signals(&writer.signals, ids.len(), |s| {
        matches!(s, ChangeSignal::PluginChanged { .. })
    });

    let report =
        app::pricing_sync::sync_pricing(&dir.0, &db, &writer.sender, &writer.signals).unwrap();
    assert!(report.plugin_price_errors.is_empty());
    let priced: usize = reader
        .query_row(
            "SELECT count(*) FROM usage_events WHERE cost > 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(priced, unknown, "所有历史样本都必须重新得到正金额");
    for (id, alias, canonical) in &pairs {
        let matched: bool = reader
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM usage_events a JOIN usage_events b
             ON b.plugin_id=a.plugin_id AND b.model=?3
             WHERE a.plugin_id=?1 AND a.model=?2 AND a.cost=b.cost
             AND a.currency=b.currency AND a.cost>0)",
                [*id, alias.as_str(), canonical.as_str()],
                |row| row.get(0),
            )
            .unwrap();
        assert!(matched, "{id}: {alias} 的历史金额与币种应等于 {canonical}");
    }
    println!(
        "{} 个插件、{} 个显式别名；补价前 {unknown} 条未知，补价后每对金额与币种均相同",
        ids.len(),
        pairs.len()
    );
    // 手动关闭、卸载和重启不应抹去历史快照。
    let total = || {
        reader
            .query_row("SELECT sum(cost) FROM usage_events", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    let by_total = total();
    for id in &ids {
        writer
            .sender
            .send(WriteRequest::PluginState {
                id: id.clone(),
                patch: model::PluginPatch {
                    enabled: Some(false),
                    approved_digest: None,
                    approved_access: None,
                    extra_roots: None,
                    usage_digest: None,
                    dedup_digest: None,
                },
            })
            .unwrap();
    }
    wait_signals(&writer.signals, ids.len(), |s| {
        matches!(s, ChangeSignal::PluginChanged { .. })
    });
    app::pricing_sync::sync_pricing(&dir.0, &db, &writer.sender, &writer.signals).unwrap();
    assert_eq!(total(), by_total);
    for id in &ids {
        writer
            .sender
            .send(WriteRequest::PluginRegistered {
                id: id.clone(),
                installed: Some(false),
            })
            .unwrap();
    }
    wait_signals(&writer.signals, ids.len(), |s| {
        matches!(s, ChangeSignal::PluginChanged { .. })
    });
    app::pricing_sync::sync_pricing(&dir.0, &db, &writer.sender, &writer.signals).unwrap();
    writer.join().unwrap();
    let restart = spawn_writer(
        open(&db).unwrap(),
        make_pricer(Arc::new(pricing::PriceTable { models: vec![] })),
        TimeZone::UTC,
    )
    .unwrap();
    let stable =
        app::pricing_sync::sync_pricing(&dir.0, &db, &restart.sender, &restart.signals).unwrap();
    assert!(stable.repriced_groups.is_empty());
    assert_eq!(total(), by_total);
    restart.join().unwrap();
}

#[test]
fn disabled_authorized_price_upgrades_history_and_revocation_retains_only_the_snapshot() {
    // 当前授权、安装状态和采集开关由真正的插件注册表读取；每次启动重新安装写线程的计价器。
    let dir = TestDir::new();
    let path = dir.db_path();
    let conn = open(&path).unwrap();
    let user_dir = dir.0.join("plugins");
    let folder = user_dir.join("example-plugin");
    fs::create_dir_all(&folder).unwrap();
    let write_manifest = |prices: &str, detect: &str| {
        fs::write(folder.join("plugin.toml"),format!(
            "[plugin]\napi_version=1\nid='example-plugin'\nname='Example'\nversion='1.0.0'\nkind='agent'\nprices_json='''{prices}'''\n{detect}"
        )).unwrap();
    };
    write_manifest(BUILTIN_V1, "");
    let (list, _) = app::usage::load_plugin_registry(&path, &[], &user_dir).unwrap();
    assert_eq!(list[0].status, plugin::PluginStatus::NeedsApproval);
    let digest = list[0].digests.as_ref().unwrap().access.clone();
    let empty = parse_price_table(r#"{"models":[]}"#).unwrap();
    let start = |db| spawn_writer(db, make_pricer(Arc::new(empty.clone())), TimeZone::UTC).unwrap();
    let sync = |writer: &store::WriterHandle, table| {
        sync_pricing_with_builtin(&dir.0, &path, table, &writer.sender, &writer.signals, 32)
            .unwrap()
    };
    let writer = start(conn);
    sync(&writer, &empty);
    writer
        .sender
        .send(WriteRequest::PluginState {
            id: "example-plugin".into(),
            patch: model::PluginPatch {
                enabled: Some(true),
                approved_digest: Some(Some(digest)),
                approved_access: None,
                extra_roots: None,
                usage_digest: None,
                dedup_digest: None,
            },
        })
        .unwrap();
    writer
        .sender
        .send(WriteRequest::PluginRegistered {
            id: "example-plugin".into(),
            installed: Some(true),
        })
        .unwrap();
    wait_signals(&writer.signals, 2, |s| {
        matches!(s, ChangeSignal::PluginChanged { .. })
    });
    sync(&writer, &empty);
    let record = |key, name| {
        (
            synthetic_record(key, Some("example-cloud"), name, 1_000_000, 100_000),
            DuplicatePolicy::Ignore,
        )
    };
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![record(1, "example-alpha"), record(2, "example-new-alias")],
            file: synthetic_file(),
        })
        .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });
    sync(&writer, &empty);
    let reader = open_read_only(&path).unwrap();
    let amounts = || {
        let mut q = reader
            .prepare("SELECT status,currency,cost,price_model FROM usage_events ORDER BY id")
            .unwrap();
        q.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    let first = amounts();
    assert_eq!(first[0].2, Some(3_000_000_000));
    assert_eq!(first[1].2, None);
    writer
        .sender
        .send(WriteRequest::PluginState {
            id: "example-plugin".into(),
            patch: model::PluginPatch {
                enabled: Some(false),
                approved_digest: None,
                approved_access: None,
                extra_roots: None,
                usage_digest: None,
                dedup_digest: None,
            },
        })
        .unwrap();
    writer
        .sender
        .send(WriteRequest::PluginRegistered {
            id: "example-plugin".into(),
            installed: Some(false),
        })
        .unwrap();
    wait_signals(&writer.signals, 2, |s| {
        matches!(s, ChangeSignal::PluginChanged { .. })
    });
    sync(&writer, &empty);
    assert_eq!(amounts(), first);
    writer.join().unwrap();

    let writer = start(open(&path).unwrap());
    write_manifest(
        &BUILTIN_V2.replace(
            r#""match": ["example-alpha"]"#,
            r#""match": ["example-alpha","example-new-alias"]"#,
        ),
        "",
    );
    sync(&writer, &empty);
    let upgraded = amounts();
    assert_eq!(upgraded[0].2, Some(6_000_000_000));
    assert_eq!(upgraded[1].2, Some(6_000_000_000));
    let (list, rows) = app::usage::load_plugin_registry(&path, &[], &user_dir).unwrap();
    assert_eq!(list[0].status, plugin::PluginStatus::Disabled);
    assert_eq!(rows[0].last_detected, Some(false));

    write_manifest(BUILTIN_V1, "[detect]\ncommands=['new-access']");
    let (list, _) = app::usage::load_plugin_registry(&path, &[], &user_dir).unwrap();
    assert_eq!(list[0].status, plugin::PluginStatus::NeedsReapproval);
    sync(&writer, &empty);
    assert_eq!(amounts(), upgraded);
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![record(3, "example-alpha")],
            file: synthetic_file(),
        })
        .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });
    assert_eq!(
        sync(&writer, &empty).batches,
        0,
        "保留快照后不因旧 price_model 每次重复换价"
    );
    assert_eq!(amounts()[2].2, None, "未授权新清单不能参与新记录的计价");
    let global = parse_price_table(BUILTIN_V1).unwrap();
    sync(&writer, &global);
    assert_eq!(amounts()[0].2, Some(3_000_000_000));
    assert_eq!(amounts()[1].2, Some(6_000_000_000));
    assert_eq!(amounts()[2].2, Some(3_000_000_000));
    writer.join().unwrap();
}

#[test]
fn embedded_priority_is_ignored_and_user_override_is_global() {
    let dir = TestDir::new();
    let path = dir.db_path();
    let conn = open(&path).unwrap();
    let user_dir = dir.0.join("plugins");
    let folder = user_dir.join("example-plugin");
    fs::create_dir_all(&folder).unwrap();
    let write_manifest = |quotes: &str, priority| {
        fs::write(folder.join("plugin.toml"), format!(
            "[plugin]\napi_version=1\nid='example-plugin'\nname='Example'\nversion='1.0.0'\nkind='agent'\nprices_priority={priority}\nprices_json='''{quotes}'''\n"
        )).unwrap();
    };
    let builtin = parse_price_table(BUILTIN_V1).unwrap();
    write_manifest(BUILTIN_V2, true);
    let (list, _) = app::usage::load_plugin_registry(&path, &[], &user_dir).unwrap();
    let access = list[0].digests.as_ref().unwrap().access.clone();
    let writer = spawn_writer(conn, make_pricer(Arc::new(builtin.clone())), TimeZone::UTC).unwrap();
    writer
        .sender
        .send(WriteRequest::PluginState {
            id: "example-plugin".into(),
            patch: model::PluginPatch {
                enabled: Some(true),
                approved_digest: Some(Some(access)),
                approved_access: None,
                extra_roots: None,
                usage_digest: None,
                dedup_digest: None,
            },
        })
        .unwrap();
    wait_signals(
        &writer.signals,
        1,
        |s| matches!(s, ChangeSignal::PluginChanged { id } if id == "example-plugin"),
    );
    let sync = || {
        sync_pricing_with_builtin(&dir.0, &path, &builtin, &writer.sender, &writer.signals, 32)
            .unwrap()
    };
    assert!(sync().plugin_price_errors.is_empty());

    for (n, id) in ["example-plugin", "unrelated-plugin"]
        .into_iter()
        .enumerate()
    {
        let mut file = synthetic_file();
        file.plugin_id = id.into();
        let mut record = synthetic_record(
            n as u64,
            Some("example-cloud"),
            "example-alpha",
            1_000_000,
            100_000,
        );
        record.plugin_id = id.into();
        writer
            .sender
            .send(WriteRequest::Usage {
                records: vec![(record, DuplicatePolicy::Ignore)],
                file,
            })
            .unwrap();
        wait_signals(
            &writer.signals,
            1,
            |s| matches!(s, ChangeSignal::Usage { plugin_id, .. } if plugin_id == id),
        );
    }
    assert!(sync().repriced_groups.is_empty());
    let reader = open_read_only(&path).unwrap();
    let costs = || {
        let mut query = reader
            .prepare("SELECT cost FROM usage_events ORDER BY plugin_id")
            .unwrap();
        query
            .query_map([], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(costs(), [3_000_000_000, 3_000_000_000]);

    let metadata = BUILTIN_V2
        .replace("2026-06-15", "2026-12-22")
        .replace("https://example.com/pricing", "https://example.com/fresh");
    write_manifest(&metadata, true);
    assert_eq!(sync().batches, 0, "核对日期、网址变化不重算");

    write_manifest(&metadata, false);
    assert!(sync().repriced_groups.is_empty());
    assert_eq!(costs(), [3_000_000_000, 3_000_000_000]);

    write_manifest(&metadata, true);
    let manual = parse_price_table(&metadata.replace("4.00", "5.00")).unwrap();
    pricing::save_overrides(overrides_path(&dir.0), &manual).unwrap();
    assert_eq!(sync().repriced_groups.len(), 2);
    assert_eq!(costs(), [7_000_000_000, 7_000_000_000]);
    writer.join().unwrap();
}

#[test]
fn unreadable_price_history_never_runs_reprice_or_replaces_last_good_runtime_pricer() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    app::resources::init(
        &root.join("plugins"),
        &root.join("crates/pricing/data/prices.json"),
    )
    .unwrap();
    let dir = TestDir::new();
    let path = dir.db_path();
    let writer = spawn_writer(
        open(&path).unwrap(),
        make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        TimeZone::UTC,
    )
    .unwrap();
    let send = |key| {
        let record = synthetic_record(key, Some("openai"), "gpt-5.4-mini", 10_000, 1_000);
        writer
            .sender
            .send(WriteRequest::Usage {
                records: vec![(record, DuplicatePolicy::Ignore)],
                file: synthetic_file(),
            })
            .unwrap();
        wait_signals(&writer.signals, 1, |s| {
            matches!(s, ChangeSignal::Usage { .. })
        });
    };
    let startup =
        || app::pricing_sync::sync_pricing(&dir.0, &path, &writer.sender, &writer.signals).unwrap();
    send(1);
    assert!(startup().update_error.is_none());
    let reader = open_read_only(&path).unwrap();
    let old = query_pricing_state(&reader).unwrap();
    let cache_file = dir.0.join(pricing::sources::CACHE_FILE);
    for malformed in [
        "{not-json",
        r#"{"version":99,"history":{"models":[]},"sources":{}}"#,
    ] {
        fs::write(&cache_file, malformed).unwrap();
        let report = app::pricing_sync::sync_pricing_with_progress(
            &dir.0,
            &path,
            &writer.sender,
            &writer.signals,
            |_, _| {},
        )
        .unwrap();
        assert!(report.update_error.is_some());
        assert_eq!(report.batches, 0);
        assert!(report.repriced_groups.is_empty());
        assert_eq!(query_pricing_state(&reader).unwrap(), old);
    }
    // 运行中保留内存里的上一份成功计价器，因此新记录仍按原价。
    send(2);
    // 模拟一次冷启动：没有可验证的历史，禁止拿可能偏低的离线价覆盖现行价。
    let report = startup();
    assert!(report.update_error.is_some());
    assert_eq!(report.batches, 0);
    assert_eq!(query_pricing_state(&reader).unwrap(), old);
    send(3);
    writer.join().unwrap();
    let costs = reader
        .prepare("SELECT cost FROM usage_events ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get::<_, Option<i64>>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(costs.len(), 3);
    assert!(costs[0].is_some());
    assert_eq!(costs[1], costs[0]);
    assert_eq!(costs[2], None);
    assert_eq!(query_pricing_state(&reader).unwrap(), old);
}

#[test]
fn pricing_sync_corrects_only_legacy_records_before_first_date_once() {
    let dir = TestDir::new();
    let path = dir.db_path();
    let conn = open(&path).unwrap();
    let table =
        parse_price_table(&BUILTIN_V1.replace("2026-01-01", "2026-06-15T20:00:00+08:00")).unwrap();
    for (key, value) in billing_table_digests(&table) {
        conn.execute(
            "INSERT INTO pricing_state(model_id,digest) VALUES(?1,?2)",
            [&key, &value],
        )
        .unwrap();
    }
    const SNAPSHOT_COST: i64 = 987_654_321;
    let historical = model::Priced {
        status: PricingStatus::Priced,
        price_model: Some("example-alpha".into()),
        price_from: Some("2026-01-01".parse().unwrap()),
        tier: Some(0),
        cost: Some(Money {
            nano: SNAPSHOT_COST,
            currency: Currency::Usd,
        }),
    };
    let snapshot = historical.clone();
    let old: model::Pricer = Arc::new(move |record| {
        if record.dedup_parts == [json!(3)] {
            return snapshot.clone();
        }
        model::Priced {
            status: PricingStatus::UnpricedVariant,
            price_model: Some("example-alpha".into()),
            price_from: None,
            tier: None,
            cost: None,
        }
    });
    let writer = spawn_writer(conn, old, TimeZone::UTC).unwrap();
    let mut early = synthetic_record(1, Some("example-cloud"), "example-alpha", 5, 4);
    early.ts = "2026-06-15T11:59:59.999Z".parse().unwrap();
    let mut missing_variant = synthetic_record(2, Some("example-cloud"), "example-alpha", 5, 4);
    missing_variant.service_tier = ServiceTier::Priority;
    let mut matched = synthetic_record(3, Some("example-cloud"), "example-alpha", 5, 4);
    matched.ts = "2026-06-15T12:00:00.001Z".parse().unwrap();
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![
                (early, DuplicatePolicy::Ignore),
                (missing_variant, DuplicatePolicy::Ignore),
                (matched, DuplicatePolicy::Ignore),
            ],
            file: synthetic_file(),
        })
        .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });
    let sync = || {
        sync_pricing_with_builtin(&dir.0, &path, &table, &writer.sender, &writer.signals, 32)
            .unwrap()
    };
    let result = sync();
    assert_eq!(result.repriced_groups.len(), 1);
    assert_eq!(result.batches, 1);
    let mut new = synthetic_record(4, Some("example-cloud"), "example-alpha", 5, 4);
    new.ts = "2026-06-15T12:00:00.002Z".parse().unwrap();
    let new_at = new.ts;
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(new, DuplicatePolicy::Ignore)],
            file: synthetic_file(),
        })
        .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });
    let reader = open_read_only(&path).unwrap();
    let statuses: Vec<i64> = reader
        .prepare("SELECT status FROM usage_events ORDER BY ts")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        statuses,
        [
            PricingStatus::NoEffectivePrice as i64,
            PricingStatus::UnpricedVariant as i64,
            PricingStatus::Priced as i64,
            PricingStatus::Priced as i64,
        ]
    );
    let page = query_ledger_page(&reader, &LedgerFilter::default(), None, 10).unwrap();
    let rows = &page.rows;
    let stale = rows
        .iter()
        .find(|r| r.ts == "2026-06-15T12:00:00.001Z".parse::<Timestamp>().unwrap())
        .unwrap();
    assert_eq!(stale.priced, historical);
    let from = rows
        .iter()
        .find(|r| r.ts == new_at)
        .unwrap()
        .priced
        .price_from
        .unwrap();
    assert_eq!(
        from.timestamp(),
        "2026-06-15T12:00:00Z".parse::<Timestamp>().unwrap()
    );
    let stored: String = reader
        .query_row(
            "SELECT price_from FROM usage_events ORDER BY ts DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, "2026-06-15T12:00:00Z");
    let totals = query_usage_totals(
        &reader,
        DateRange {
            start: date(2026, 6, 15),
            end: date(2026, 6, 15),
        },
        None,
    )
    .unwrap();
    assert_eq!(totals.requests, 4);
    assert_eq!(totals.cost.usd_nano, SNAPSHOT_COST + 50_000);
    assert_eq!(
        query_pricing_state(&reader).unwrap()["\0effective-dates-v1"],
        "1"
    );
    assert_eq!(sync().batches, 0);
    writer.join().unwrap();
}

#[test]
fn date_only_history_survives_restart_without_reprice_for_equivalent_offset() {
    let dir = TestDir::new();
    let path = dir.db_path();
    let conn = open(&path).unwrap();
    // 旧版序列化产生的账单摘要，不能用被测实现重新生成测试基线。
    const OLD_DIGEST: &str = "0876e1791bcf3e3b88747a2b4d9dd3d73cffcd405f86df778a2ef2301aad6a02";
    for (id, digest) in [("example-alpha", OLD_DIGEST), ("\0effective-dates-v1", "1")] {
        conn.execute(
            "INSERT INTO pricing_state(model_id,digest) VALUES(?1,?2)",
            [id, digest],
        )
        .unwrap();
    }
    let old_table = parse_price_table(BUILTIN_V1).unwrap();
    let writer = spawn_writer(conn, make_pricer(Arc::new(old_table)), TimeZone::UTC).unwrap();
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(
                synthetic_record(1, Some("example-cloud"), "example-alpha", 1_000_000, 0),
                DuplicatePolicy::Ignore,
            )],
            file: synthetic_file(),
        })
        .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });
    writer.join().unwrap();

    let conn = open(&path).unwrap();
    // 已有历史行和金额是快照；本次升级既不应重新计价，也不能只重写日期文本。
    conn.execute_batch("CREATE TRIGGER protect_historical_usage BEFORE UPDATE ON usage_events BEGIN SELECT RAISE(ABORT, 'unexpected history rewrite'); END;").unwrap();
    let new_table =
        parse_price_table(&BUILTIN_V1.replace("2026-01-01", "2026-01-01T08:00:00+08:00")).unwrap();
    let writer = spawn_writer(
        conn,
        make_pricer(Arc::new(new_table.clone())),
        TimeZone::UTC,
    )
    .unwrap();
    let output = sync_pricing_with_builtin(
        &dir.0,
        &path,
        &new_table,
        &writer.sender,
        &writer.signals,
        32,
    )
    .unwrap();
    assert!(output.repriced_groups.is_empty());
    assert_eq!(output.batches, 0);
    writer.join().unwrap();
    let reader = open_read_only(&path).unwrap();
    let (from, cost): (String, i64) = reader
        .query_row("SELECT price_from,cost FROM usage_events", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(from, "2026-01-01");
    assert_eq!(cost, 2_000_000_000);
    assert_eq!(
        query_pricing_state(&reader).unwrap()["example-alpha"],
        OLD_DIGEST
    );
    let page = query_ledger_page(&reader, &LedgerFilter::default(), None, 10).unwrap();
    assert_eq!(
        page.rows[0].priced.price_from.unwrap().timestamp(),
        "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap()
    );
}

#[test]
fn pricing_sync_switch_and_restart_keep_scheduled_cost_consistent() {
    let dir = TestDir::new();
    let path = dir.db_path();
    let table = parse_price_table(r#"{
      "schedules":[{"id":"office","utc_offset_minutes":0,"peak":[{"days":[1],"start":"09:00","end":"10:00"}],"source_url":"https://example.com/hours","checked":"2026-01-01"}],
      "models":[{"id":"m","name":"Model","provider":"vendor","match":["m"],"currency":"USD","basis":"prompt_total",
      "source_url":"https://example.com/price","checked":"2026-01-01","prices":[{"from":"2026-01-01","input":"2","output":"4","off_peak":{"input":"1","output":"2"},"schedule":"office"}]}]
    }"#).unwrap();
    let start = || {
        spawn_writer(
            open(&path).unwrap(),
            make_pricer(Arc::new(table.clone())),
            TimeZone::UTC,
        )
        .unwrap()
    };
    let writer = start();
    // 周一 12:00 UTC，位于空闲时段。
    writer
        .sender
        .send(WriteRequest::Usage {
            records: vec![(
                synthetic_record(1, Some("vendor"), "m", 1_000_000, 0),
                DuplicatePolicy::Ignore,
            )],
            file: synthetic_file(),
        })
        .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });
    let cost = || {
        open_read_only(&path)
            .unwrap()
            .query_row("SELECT cost FROM usage_events", [], |r| r.get::<_, i64>(0))
            .unwrap()
    };
    for (value, expected) in [(true, 1_000_000_000), (false, 2_000_000_000)] {
        fs::write(
            dir.0.join("settings.toml"),
            format!("[pricing]\npeak_pricing = {value}\n"),
        )
        .unwrap();
        let result =
            sync_pricing_with_builtin(&dir.0, &path, &table, &writer.sender, &writer.signals, 32)
                .unwrap();
        assert_eq!(result.repriced_groups.len(), 1);
        assert_eq!(cost(), expected);
    }
    writer.join().unwrap();
    let writer = start();
    assert_eq!(
        sync_pricing_with_builtin(&dir.0, &path, &table, &writer.sender, &writer.signals, 32)
            .unwrap()
            .batches,
        0
    );
    assert_eq!(cost(), 2_000_000_000);
    writer.join().unwrap();
}

#[test]
fn interrupted_scoped_reprice_resumes_or_reverses_only_necessary_groups() {
    let table = parse_price_table(r#"{
      "schedules":[{"id":"office","utc_offset_minutes":0,"peak":[{"days":[1],"start":"09:00","end":"10:00"}],"source_url":"https://example.com/hours","checked":"2026-01-01"}],
      "models":[{"id":"meter","name":"Meter","provider":"vendor","match":["meter-*"],"currency":"USD","basis":"prompt_total",
      "source_url":"https://example.com/price","checked":"2026-01-01","prices":[{"from":"2026-01-01","input":"2","output":"4","off_peak":{"input":"1","output":"2"},"schedule":"office"}]},
      {"id":"flat","name":"Flat","provider":"vendor","match":["flat"],"currency":"USD","basis":"prompt_total","source_url":"https://example.com/price","checked":"2026-01-01","prices":[{"from":"2026-01-01","input":"7","output":"9"}]}]
    }"#).unwrap();
    let size = app::pricing_sync::DEFAULT_REPRICE_BATCH_SIZE;
    let n = size + 2;
    for (restore_old, interrupt_after) in [(true, 0), (true, 1), (false, 1)] {
        let dir = TestDir::new();
        let path = dir.db_path();
        let start = || {
            spawn_writer(
                open(&path).unwrap(),
                make_pricer(Arc::new(table.clone())),
                TimeZone::UTC,
            )
            .unwrap()
        };
        let set = |on: bool| {
            fs::write(
                dir.0.join("settings.toml"),
                format!("[pricing]\npeak_pricing = {on}\n"),
            )
            .unwrap();
        };
        let totals = || {
            let r = open_read_only(&path).unwrap();
            let sum = |table: &str| {
                r.query_row(&format!("SELECT SUM(cost) FROM {table}"), [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
            };
            (sum("usage_events"), sum("daily_rollup"))
        };
        let name = |i| format!("meter-{i:03}");
        let one = 1_000_000_000_i64;
        let base = (n as i64 + 7) * one;
        let writer = start();
        let mut records = (0..n)
            .map(|i| {
                (
                    synthetic_record(i as u64, Some("vendor"), &name(i), 1_000_000, 0),
                    DuplicatePolicy::Ignore,
                )
            })
            .collect::<Vec<_>>();
        records.push((
            synthetic_record(n as u64, Some("vendor"), "flat", 1_000_000, 0),
            DuplicatePolicy::Ignore,
        ));
        writer
            .sender
            .send(WriteRequest::Usage {
                records,
                file: synthetic_file(),
            })
            .unwrap();
        set(true);
        let sync = |w: &store::WriterHandle| {
            sync_pricing_with_builtin(&dir.0, &path, &table, &w.sender, &w.signals, size).unwrap()
        };
        sync(&writer);
        assert_eq!(totals(), (base, base));
        set(false);
        // 第一批前或第一批提交后均可并发导入。含待重算组、新组及普通无关组。
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sync_pricing_with_builtin_and_progress(
                &dir.0,
                &path,
                &table,
                &writer.sender,
                &writer.signals,
                size,
                |done, total| {
                    assert_eq!(total, 2);
                    if done == interrupt_after {
                        let records = [name(size), name(n), "flat".into()]
                            .iter()
                            .enumerate()
                            .map(|(i, model)| {
                                (
                                    synthetic_record(
                                        100 + i as u64,
                                        Some("vendor"),
                                        model,
                                        1_000_000,
                                        0,
                                    ),
                                    DuplicatePolicy::Ignore,
                                )
                            })
                            .collect();
                        writer
                            .sender
                            .send(WriteRequest::Usage {
                                records,
                                file: synthetic_file(),
                            })
                            .unwrap();
                        wait_signals(&writer.signals, 1, |s| {
                            matches!(s, ChangeSignal::Usage { .. })
                        });
                        std::panic::panic_any("synthetic interruption");
                    }
                },
            )
            .unwrap();
        }));
        assert_eq!(
            interrupted.unwrap_err().downcast_ref::<&str>(),
            Some(&"synthetic interruption")
        );
        writer.join().unwrap();
        let partial = base + (interrupt_after as i64 * size as i64 + 11) * one;
        assert_eq!(totals(), (partial, partial));
        set(restore_old);
        let writer = start();
        let resumed = sync(&writer);
        let actual = resumed
            .repriced_groups
            .iter()
            .map(|g| g.model.clone())
            .collect::<Vec<_>>();
        let expected: Vec<_> = if restore_old {
            (0..interrupt_after as usize * size)
                .chain(std::iter::once(n))
                .map(name)
                .collect()
        } else {
            (size..=n).map(name).collect()
        };
        assert_eq!(actual, expected);
        assert!(!actual.contains(&"flat".into()));
        let full = if restore_old {
            base + 9 * one
        } else {
            base + (n as i64 + 11) * one
        };
        assert_eq!(totals(), (full, full));
        let remaining: i64 = open_read_only(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM reprice_ingest", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, 0);
        assert_eq!(sync(&writer).batches, 0);
        writer.join().unwrap();
    }
}

#[test]
fn qoder_model_maps_reprice_only_its_own_history_at_global_rates() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    app::resources::init(
        &root.join("plugins"),
        &root.join("crates/pricing/data/prices.json"),
    )
    .unwrap();
    let dir = TestDir::new();
    let db = dir.db_path();
    let empty = parse_price_table(r#"{"models":[]}"#).unwrap();
    let writer = spawn_writer(
        open(&db).unwrap(),
        make_pricer(Arc::new(empty)),
        TimeZone::UTC,
    )
    .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::RollupRebuilt)
    });
    writer
        .sender
        .send(WriteRequest::PluginRegistered {
            id: "qoder-cn".into(),
            installed: Some(true),
        })
        .unwrap();
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::PluginChanged { .. })
    });
    let ids = ["dfmodel", "mmodel_latest", "qmodel_latest", "qfmodel"];
    for plugin in ["qoder-cn", "example-plugin"] {
        let mut records = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            let mut row = synthetic_record(i as u64 + 1, None, id, 500_000, 500_000);
            row.plugin_id = plugin.into();
            row.ts = "2026-12-21T02:00:00Z".parse().unwrap();
            if plugin == "qoder-cn" && *id == "mmodel_latest" {
                row.ts = "2026-12-04T16:00:00Z".parse().unwrap();
            }
            row.tokens.cache_read = 100_000;
            records.push((row, DuplicatePolicy::Ignore));
        }
        if plugin == "qoder-cn" {
            let mut early = synthetic_record(10, None, "mmodel_latest", 500_000, 500_000);
            early.plugin_id = plugin.into();
            early.ts = "2026-12-04T15:59:59Z".parse().unwrap();
            records.push((early, DuplicatePolicy::Ignore));
            let mut off = synthetic_record(11, None, "dfmodel", 500_000, 500_000);
            off.plugin_id = plugin.into();
            off.ts = "2026-12-20T02:00:00Z".parse().unwrap();
            off.tokens.cache_read = 100_000;
            records.push((off, DuplicatePolicy::Ignore));
            for (key, model, write_5m, write_1h) in [
                (12, "qmodel_latest", 1_000_000, 0),
                (13, "qfmodel", 1_000_000, 0),
                (14, "qfmodel", 0, 1_000_000),
            ] {
                let mut row = synthetic_record(key, None, model, 0, 0);
                row.plugin_id = plugin.into();
                row.ts = "2026-12-21T02:00:00Z".parse().unwrap();
                row.tokens.cache_write_5m = write_5m;
                row.tokens.cache_write_1h = write_1h;
                records.push((row, DuplicatePolicy::Ignore));
            }
        }
        let mut file = synthetic_file();
        file.plugin_id = plugin.into();
        writer
            .sender
            .send(WriteRequest::Usage { records, file })
            .unwrap();
        wait_signals(&writer.signals, 1, |s| {
            matches!(s, ChangeSignal::Usage { .. })
        });
    }
    let reader = open_read_only(&db).unwrap();
    let unknown: i64 = reader
        .query_row(
            "SELECT count(*) FROM usage_events WHERE cost IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unknown, 13);
    let report =
        app::pricing_sync::sync_pricing(&dir.0, &db, &writer.sender, &writer.signals).unwrap();
    assert!(report.plugin_price_errors.is_empty());
    let priced: i64 = reader.query_row("SELECT count(*) FROM usage_events WHERE plugin_id='qoder-cn' AND cost > 0 AND status=?1", [PricingStatus::Priced as i64], |r| r.get(0)).unwrap();
    assert_eq!(priced, 6);
    let other: i64 = reader
        .query_row(
            "SELECT count(*) FROM usage_events WHERE plugin_id='example-plugin' AND cost IS NULL AND price_model IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(other, 4);
    let cutover = "2026-12-04T16:00:00Z"
        .parse::<Timestamp>()
        .unwrap()
        .as_millisecond();
    for (sql, expected) in [
        (
            "SELECT status FROM usage_events WHERE plugin_id='qoder-cn' AND model='mmodel_latest' AND ts < ?1",
            PricingStatus::UnpricedModel,
        ),
        (
            "SELECT status FROM usage_events WHERE plugin_id='qoder-cn' AND model='mmodel_latest' AND ts >= ?1",
            PricingStatus::Priced,
        ),
    ] {
        let statuses: Vec<i64> = reader
            .prepare(sql)
            .unwrap()
            .query_map([cutover], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!statuses.is_empty());
        assert!(statuses.iter().all(|&status| status == expected as i64));
    }
    for (alias, target, expected) in [
        (
            "dfmodel",
            "deepseek-v4.1-flash-1214",
            vec![375_300_000, 750_600_000],
        ),
        ("mmodel_latest", "MiniMax-M4", vec![1_955_000_000]),
        ("qmodel_latest", "qwen4-max", vec![3_007_500_000]),
        ("qfmodel", "qwen3.8-flash", vec![311_600_000]),
    ] {
        let rows: Vec<(String, i64)> = reader
            .prepare(
                "SELECT price_model, cost FROM usage_events
                 WHERE plugin_id='qoder-cn' AND model=?1 AND cache_read > 0 ORDER BY ts",
            )
            .unwrap()
            .query_map([alias], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rows,
            expected
                .into_iter()
                .map(|cost| (target.to_owned(), cost))
                .collect::<Vec<_>>(),
            "{alias}"
        );
    }
    for (model, column, status, cost) in [
        (
            "qmodel_latest",
            "cache_write_5m",
            PricingStatus::UnpricedComponent,
            None,
        ),
        (
            "qfmodel",
            "cache_write_5m",
            PricingStatus::Priced,
            Some(200_000_000),
        ),
        (
            "qfmodel",
            "cache_write_1h",
            PricingStatus::UnpricedComponent,
            None,
        ),
    ] {
        let sql = format!(
            "SELECT status, cost FROM usage_events WHERE plugin_id='qoder-cn' AND model=?1 AND {column} > 0"
        );
        let actual: (i64, Option<i64>) = reader
            .query_row(&sql, [model], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(actual, (status as i64, cost));
    }
    writer.join().unwrap();
}

#[test]
fn linked_history_tracks_target_changes_and_restores_automatic_matching() {
    let dir = TestDir::new();
    let db = dir.db_path();
    let mut table = parse_price_table(BUILTIN_V1).unwrap();
    let mut target = table.models[0].clone();
    target.id = "example-target".into();
    target.matches = vec![target.id.clone()];
    target.groups[0].tiers[0].input = Some(5_000_000);
    table.models.push(target);
    let writer = spawn_writer(
        open(&db).unwrap(),
        make_pricer(Arc::new(table.clone())),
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
    wait_signals(&writer.signals, 1, |s| {
        matches!(s, ChangeSignal::Usage { .. })
    });
    let sync = |table: &pricing::PriceTable, nano| {
        let report =
            sync_pricing_with_builtin(&dir.0, &db, table, &writer.sender, &writer.signals, 32)
                .unwrap();
        let reader = open_read_only(&db).unwrap();
        let page = query_ledger_page(&reader, &LedgerFilter::default(), None, 10).unwrap();
        assert_eq!(
            page.rows[0].priced.cost,
            Some(Money {
                nano,
                currency: Currency::Usd
            })
        );
        report.repriced_groups
    };
    sync(&table, 3_000_000_000);
    let path = overrides_path(&dir.0);
    fs::write(
        &path,
        r#"{"models":[],"links":[{"model":"example-alpha","target":"example-target"}]}"#,
    )
    .unwrap();
    assert_eq!(sync(&table, 6_000_000_000).len(), 1);
    table.models[1].groups[0].tiers[0].input = Some(7_000_000);
    assert_eq!(sync(&table, 8_000_000_000).len(), 1);
    assert!(sync(&table, 8_000_000_000).is_empty());
    fs::remove_file(path).unwrap();
    assert_eq!(sync(&table, 3_000_000_000).len(), 1);
    writer.join().unwrap();
}
