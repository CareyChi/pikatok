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

use model::{
    Currency, Granularity, PricingStatus, ServiceTier, TokenCounts, UsageRecord, WriteRequest,
};
use pricing::{
    OVERRIDES_FILE, PriceError, PriceMatcher, PriceTable, RequestCombo, load_overrides,
    merge_overrides, parse_overrides, parse_price_table, plan_reprice, price, save_overrides,
    table_digests,
};

const BUILTIN: &str = r#"
{"models": [
  {
   "id": "alpha",
   "name": "Display alpha",
   "provider": "example",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["alpha", "alpha-*"],
   "source_url": "https://example.com/pricing",
   "checked": "2026-01-01",
   "prices": [
    {"from": "2025-01-01", "service_tier": "standard", "prompt_max": 200000, "input": "3.00", "output": "15.00", "cache_read": "0.30"},
    {"from": "2025-01-01", "service_tier": "standard", "input": "6.00", "output": "22.50", "cache_read": "0.60"},
    {"from": "2025-06-01", "service_tier": "priority", "input": "5.00", "output": "20.00"}
   ]
  },
  {
   "id": "beta",
   "name": "Display beta",
   "provider": "example",
   "currency": "CNY",
   "basis": "input_only",
   "match": ["beta"],
   "source_url": "https://example.com/pricing",
   "checked": "2026-01-01",
   "prices": [
    {"from": "2025-01-01", "service_tier": "standard", "input": "1.50", "output": "4.00"}
   ]
  }
]}
"#;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-pricing-overrides-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn overrides_path(&self) -> PathBuf {
        self.0.join(OVERRIDES_FILE)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn override_roundtrip_preserves_subminute_time_and_legacy_dates() {
    let dir = TempDir::new();
    let path = dir.overrides_path();
    let table =
        parse_overrides(&BUILTIN.replace("2025-06-01", "2025-06-01T12:12:01.999+08:00")).unwrap();
    save_overrides(&path, &table).unwrap();
    let saved = fs::read_to_string(&path).unwrap();
    assert!(saved.contains("2025-06-01T04:12:01.999Z"));
    assert!(saved.contains("\"2025-01-01\""));
    assert_eq!(load_overrides(&path).unwrap(), Some(table));
}

fn record(provider: Option<&str>, model: &str, input: u64, output: u64) -> UsageRecord {
    UsageRecord {
        plugin_id: "example".into(),
        stream_id: "usage".into(),
        dedup: [0; 32],
        dedup_parts: Vec::new(),
        ts: "2026-02-01T00:00:00Z".parse().unwrap(),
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

#[test]
fn load_overrides_returns_none_when_missing_and_roundtrips_saved_file() {
    let dir = TempDir::new();
    let path = dir.overrides_path();
    assert_eq!(load_overrides(&path).unwrap(), None);

    let input = r#"
{"models": [
  {
   "id": "custom-cny",
   "name": "Display custom-cny",
   "provider": "example",
   "currency": "CNY",
   "basis": "input_only",
   "match": ["custom-cny", "example/custom-*"],
   "source_url": "https://example.com/custom",
   "checked": "2026-03-15",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "prompt_max": 32000, "output_max": 200, "input": "0.000001", "output": "2.5"},
    {"from": "2026-01-01", "service_tier": "standard", "prompt_max": 32000, "input": "0.075", "output": "3.75", "cache_read": "0", "cache_write_5m": "1.25", "cache_write_1h": "2"},
    {"from": "2026-01-01", "service_tier": "standard", "input": "10", "output": "20"}
   ]
  }
]}
"#;
    let parsed = parse_overrides(input).unwrap();
    save_overrides(&path, &parsed).unwrap();

    let reloaded = load_overrides(&path).unwrap().expect("覆盖文件应存在");
    assert_eq!(reloaded, parsed);
    assert_eq!(reloaded.models[0].name, "Display custom-cny");
    assert_eq!(table_digests(&reloaded), table_digests(&parsed));

    let empty = PriceTable { models: Vec::new() };
    save_overrides(&path, &empty).unwrap();
    assert_eq!(load_overrides(&path).unwrap(), Some(empty));
}

#[test]
fn save_overrides_rejects_invalid_table_without_clobbering_existing_file() {
    let dir = TempDir::new();
    let path = dir.overrides_path();
    let valid = parse_price_table(BUILTIN).unwrap();
    save_overrides(&path, &valid).unwrap();
    let before = fs::read_to_string(&path).unwrap();

    let mut invalid = valid.clone();
    invalid.models[0].groups[0].tiers[0].input = Some(-1);
    let err = save_overrides(&path, &invalid).unwrap_err();
    assert!(matches!(
        err,
        PriceError::InvalidValue { field: "input", .. }
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[test]
fn merge_overrides_replaces_whole_model_and_appends_new_models() {
    let builtin = parse_price_table(BUILTIN).unwrap();
    let overrides = parse_overrides(
        r#"
{"models": [
  {
   "id": "alpha",
   "name": "Display alpha",
   "provider": "example",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["alpha-new"],
   "source_url": "https://example.com/override",
   "checked": "2026-03-01",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "prompt_max": 200000, "input": "4.00", "output": "16.00"},
    {"from": "2026-01-01", "service_tier": "standard", "input": "8.00", "output": "24.00"}
   ]
  },
  {
   "id": "gamma",
   "name": "Display gamma",
   "provider": "example",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["alpha", "gamma"],
   "source_url": "https://example.com/gamma",
   "checked": "2026-03-01",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "input": "1.00", "output": "2.00"}
   ]
  }
]}
"#,
    )
    .unwrap();

    let merged = merge_overrides(&builtin, &overrides).unwrap();
    assert_eq!(merged.models.len(), 3);
    assert_eq!(merged.models[0].id, "alpha");
    assert_eq!(merged.models[1].id, "beta");
    assert_eq!(merged.models[2].id, "gamma");

    // 整体替换：内置 alpha 的 priority 组已被覆盖移除，不再存在。
    assert_eq!(merged.models[0].groups.len(), 1);
    assert_eq!(
        merged.models[0].groups[0].service_tier,
        ServiceTier::Standard
    );

    // 验证整单跳档与替换后的新价格：alpha-new 在 200000 落第 0 档，200001 整单落第 1 档。
    let matcher = PriceMatcher::new(Arc::new(merged));
    let at_boundary = price(&record(None, "alpha-new", 200_000, 1_000), &matcher);
    assert_eq!(at_boundary.status, PricingStatus::Priced);
    assert_eq!(at_boundary.tier, Some(0));
    assert_eq!(at_boundary.cost.unwrap().nano, 816_000_000);

    let above_boundary = price(&record(None, "alpha-new", 200_001, 1_000), &matcher);
    assert_eq!(above_boundary.status, PricingStatus::Priced);
    assert_eq!(above_boundary.tier, Some(1));
    assert_eq!(above_boundary.cost.unwrap().nano, 1_624_008_000);

    // 旧 alpha 的 match "alpha" 已释放给新增模型 gamma，无冲突且命中 gamma。
    let gamma_priced = price(&record(None, "alpha", 1_000_000, 500_000), &matcher);
    assert_eq!(gamma_priced.status, PricingStatus::Priced);
    assert_eq!(gamma_priced.price_model.as_deref(), Some("gamma"));
    assert_eq!(gamma_priced.cost.unwrap().currency, Currency::Usd);
    assert_eq!(gamma_priced.cost.unwrap().nano, 2_000_000_000);
}

#[test]
fn merge_overrides_rejects_match_conflict_against_unreplaced_builtin() {
    let builtin = parse_price_table(BUILTIN).unwrap();
    let conflicting = parse_overrides(
        r#"
{"models": [
  {
   "id": "conflict-model",
   "name": "Display conflict-model",
   "provider": "example",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["BETA"],
   "source_url": "https://example.com/conflict",
   "checked": "2026-03-01",
   "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "input": "1.00", "output": "2.00"}
   ]
  }
]}
"#,
    )
    .unwrap();

    let err = merge_overrides(&builtin, &conflicting).unwrap_err();
    assert!(matches!(
        err,
        PriceError::MatchConflict {
            ref id,
            ref other_id,
            ..
        } if id == "conflict-model" && other_id == "beta"
    ));
}

#[test]
fn plan_reprice_selects_changed_and_newly_matched_and_skips_unchanged() {
    let builtin = parse_price_table(BUILTIN).unwrap();
    let stored = table_digests(&builtin);

    // 覆盖：修改 alpha 价格；新增 delta 匹配原先未定价的 "delta-v1"；beta 不变。
    let overrides = parse_overrides(
        r#"
{"models": [
  {
   "id": "alpha",
   "name": "Display alpha",
   "provider": "example",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["alpha", "alpha-*"],
   "source_url": "https://example.com/pricing",
   "checked": "2026-02-01",
   "prices": [
    {"from": "2025-01-01", "service_tier": "standard", "input": "4.00", "output": "18.00"}
   ]
  },
  {
   "id": "delta",
   "name": "Display delta",
   "provider": "example",
   "currency": "USD",
   "basis": "prompt_total",
   "match": ["delta-*"],
   "source_url": "https://example.com/delta",
   "checked": "2026-02-01",
   "prices": [
    {"from": "2025-01-01", "service_tier": "standard", "input": "2.00", "output": "6.00"}
   ]
  }
]}
"#,
    )
    .unwrap();
    let merged = merge_overrides(&builtin, &overrides).unwrap();

    let combos = vec![
        // alpha 摘要已变 → 需重算
        RequestCombo {
            provider: Some("example".into()),
            model: "alpha-1".into(),
            price_model: Some("alpha".into()),
        },
        // beta 摘要未变且 price_model 未变 → 不重算
        RequestCombo {
            provider: None,
            model: "beta".into(),
            price_model: Some("beta".into()),
        },
        // 原先未定价，现匹配 delta → 需重算
        RequestCombo {
            provider: None,
            model: "delta-v1".into(),
            price_model: None,
        },
        // 原先未定价，现仍未匹配 → 不重算
        RequestCombo {
            provider: None,
            model: "still-unknown".into(),
            price_model: None,
        },
        // 同一组合有两条不同 price_model → 去重只出现一次
        RequestCombo {
            provider: None,
            model: "delta-v1".into(),
            price_model: Some("stale".into()),
        },
    ];

    let plan = plan_reprice(&merged, &stored, &combos);
    assert!(plan.state_changed);
    assert_eq!(
        plan.groups,
        vec![
            (None, "delta-v1".into()),
            (Some("example".into()), "alpha-1".into()),
        ]
    );

    // 验证原先未定价的 delta-v1 按新表计价为 Priced。
    let matcher = PriceMatcher::new(Arc::new(merged.clone()));
    let delta_priced = price(&record(None, "delta-v1", 1_000_000, 1_000_000), &matcher);
    assert_eq!(delta_priced.status, PricingStatus::Priced);
    assert_eq!(delta_priced.price_model.as_deref(), Some("delta"));
    assert_eq!(delta_priced.cost.unwrap().nano, 8_000_000_000);

    // 分批生成 WriteRequest::Reprice：仅最后一批携带 digests。
    let requests = plan.to_requests(1);
    assert_eq!(requests.len(), 2);
    assert!(matches!(
        &requests[0],
        WriteRequest::Reprice { groups, digests: None }
            if groups == &vec![(None, "delta-v1".to_owned())]
    ));
    assert!(matches!(
        &requests[1],
        WriteRequest::Reprice { groups, digests: Some(digests) }
            if groups == &vec![(Some("example".to_owned()), "alpha-1".to_owned())]
                && digests == &plan.digests
    ));

    // 重算完成后用新 digests 再次比对（模拟下次启动）：计划为空。
    let post_combos = vec![
        RequestCombo {
            provider: Some("example".into()),
            model: "alpha-1".into(),
            price_model: Some("alpha".into()),
        },
        RequestCombo {
            provider: None,
            model: "beta".into(),
            price_model: Some("beta".into()),
        },
        RequestCombo {
            provider: None,
            model: "delta-v1".into(),
            price_model: Some("delta".into()),
        },
        RequestCombo {
            provider: None,
            model: "still-unknown".into(),
            price_model: None,
        },
    ];
    let second_plan = plan_reprice(&merged, &plan.digests, &post_combos);
    assert!(second_plan.is_empty());
    assert!(second_plan.to_requests(10).is_empty());
}

#[test]
fn plan_reprice_detects_builtin_upgrade_and_removed_model() {
    let v1 = parse_price_table(BUILTIN).unwrap();
    let stored = table_digests(&v1);

    // 模拟程序升级：beta 涨价，且新增了模型但数据库中尚无该模型请求。
    let v2 =
        parse_price_table(&BUILTIN.replace(r#""input": "1.50""#, r#""input": "2.00""#)).unwrap();
    let plan = plan_reprice(
        &v2,
        &stored,
        &[
            RequestCombo {
                provider: None,
                model: "alpha".into(),
                price_model: Some("alpha".into()),
            },
            RequestCombo {
                provider: None,
                model: "beta".into(),
                price_model: Some("beta".into()),
            },
        ],
    );
    assert!(plan.state_changed);
    assert_eq!(plan.groups, vec![(None, "beta".into())]);

    // 模拟覆盖移除后原先匹配的模型不再匹配 → 需重算标为未定价。
    let empty_table = PriceTable { models: Vec::new() };
    let removed_plan = plan_reprice(
        &empty_table,
        &stored,
        &[RequestCombo {
            provider: None,
            model: "beta".into(),
            price_model: Some("beta".into()),
        }],
    );
    assert!(removed_plan.state_changed);
    assert_eq!(removed_plan.groups, vec![(None, "beta".into())]);

    // 数据库无请求但 pricing_state 为空时，to_requests 仍产出一条仅更新 digests 的请求。
    let initial = plan_reprice(&v1, &BTreeMap::new(), &[]);
    assert!(!initial.is_empty());
    assert!(initial.groups.is_empty());
    let reqs = initial.to_requests(10);
    assert_eq!(reqs.len(), 1);
    assert!(matches!(
        &reqs[0],
        WriteRequest::Reprice { groups, digests: Some(digests) }
            if groups.is_empty() && digests == &stored
    ));
}

#[test]
fn checked_follow_changes_are_atomic_and_reject_chains_and_stale_writes() {
    use pricing::{ModelLink, OverrideData};
    let dir = TempDir::new();
    let path = dir.overrides_path();
    let builtin = parse_price_table(BUILTIN).unwrap();
    let legacy = r#"{"models":[]}"#;
    fs::write(&path, legacy).unwrap();
    let mut data = OverrideData::load(&path).unwrap().unwrap();
    assert!(data.links.is_empty());
    let link = |model: &str, target: &str| ModelLink {
        model: model.into(),
        target: target.into(),
    };
    let effective = || {
        let disk = OverrideData::load(&path).unwrap().unwrap();
        let matcher = PriceMatcher::new(Arc::new(merge_overrides(&builtin, &disk.prices).unwrap()))
            .with_links(&disk)
            .unwrap();
        matcher
            .find(None, "alias")
            .map(|(m, _)| (m.id.clone(), m.groups[0].tiers[0].input))
    };
    data.set_link(link("alias", "alpha")).unwrap();
    let first = data.save_checked(&path, Some(legacy)).unwrap();
    assert_eq!(effective(), Some(("alpha".into(), Some(3_000_000))));
    assert!(data.set_link(link("alpha", "beta")).is_err());
    assert!(data.set_link(link("beta", "ALIAS")).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), first);
    data.set_link(link("alias", "beta")).unwrap();
    let second = data.save_checked(&path, Some(&first)).unwrap();
    assert_eq!(effective(), Some(("beta".into(), Some(1_500_000))));
    data.unlink("ALIAS");
    assert!(data.save_checked(&path, Some(&first)).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), second);
    let third = data.save_checked(&path, Some(&second)).unwrap();
    assert_eq!(effective(), None);
    let mut price = builtin.models[1].clone();
    price.id = "alias".into();
    price.matches = vec!["alias".into()];
    data.set_link(link("alias", "alpha")).unwrap();
    data.set_price(price);
    let fourth = data.save_checked(&path, Some(&third)).unwrap();
    assert!(OverrideData::load(&path).unwrap().unwrap().links.is_empty());
    assert_eq!(effective(), Some(("alias".into(), Some(1_500_000))));
    data.set_link(link("alias", "alpha")).unwrap();
    data.save_checked(&path, Some(&fourth)).unwrap();
    assert!(
        OverrideData::load(&path)
            .unwrap()
            .unwrap()
            .prices
            .models
            .is_empty()
    );
    assert_eq!(effective(), Some(("alpha".into(), Some(3_000_000))));
}

#[test]
fn stale_write_keeps_the_previous_override() {
    let dir = TempDir::new();
    let path = dir.overrides_path();
    let old = r#"{"models":[]}"#;
    fs::write(&path, old).unwrap();
    let next = pricing::OverrideData::parse(
        r#"{"models":[],"links":[{"model":"alias","target":"beta"}]}"#,
    )
    .unwrap();
    assert!(next.save_checked(&path, None).is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), old);
}
