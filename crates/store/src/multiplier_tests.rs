use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
    Profile, ServiceTier, SwitchLogEntry, TokenCounts, UsageRecord, dedup_key,
};
use rusqlite::Connection;
use serde_json::{Value, json};

use super::TestDir;
use crate::multiplier::{
    query_ledger_page_with_multiplier, query_sessions_page_with_multiplier, scale_nano,
};
use crate::profiles::{append_switch_log, delete_profile, save_profile};
use crate::{
    CurrencyTotals, LedgerFilter, ProfileAttribution, UsageFile, open, query_profile_attribution,
    rebuild_rollup, write_usage,
};

const BASE_MS: i64 = 1_700_000_000_000;
const PLUGIN_A: &str = "plugin-a";
const PLUGIN_B: &str = "plugin-b";
const TARGET_A: &str = "target-a";
/// 只有 `plugin-a` 有对应目标；`plugin-b` 的请求没有切换记录，始终是未知配置。
const TARGETS: [(&str, &str); 1] = [(TARGET_A, PLUGIN_A)];

/// 字段按声明顺序释放：连接必须先于临时目录关闭，否则 Windows 下无法删除数据库文件。
struct Fixture {
    conn: Connection,
    first: i64,
    second: i64,
    _dir: TestDir,
}

fn at(offset_ms: i64) -> Timestamp {
    Timestamp::from_millisecond(BASE_MS + offset_ms).unwrap()
}

/// 模型名 `nano-<n>` 的请求官方等价为 `n` 纳元；`unpriced` 为未计价。
fn price(record: &UsageRecord) -> Priced {
    match record.model.strip_prefix("nano-") {
        Some(nano) => Priced {
            status: PricingStatus::Priced,
            price_model: Some("example-model".into()),
            price_from: Some(date(2026, 1, 1).try_into().unwrap()),
            tier: Some(0),
            cost: Some(Money {
                nano: nano.parse().unwrap(),
                currency: Currency::Usd,
            }),
        },
        None => Priced {
            status: PricingStatus::UnpricedModel,
            price_model: None,
            price_from: None,
            tier: None,
            cost: None,
        },
    }
}

fn pricer() -> Pricer {
    Arc::new(price)
}

fn record(plugin_id: &str, id: &str, offset_ms: i64, model: &str) -> UsageRecord {
    UsageRecord {
        plugin_id: plugin_id.into(),
        stream_id: "main".into(),
        dedup: dedup_key(plugin_id, &[Some(Value::String(id.into()))]).unwrap(),
        dedup_parts: Vec::new(),
        ts: at(offset_ms),
        model: model.into(),
        provider: None,
        service_tier: ServiceTier::Standard,
        session: Some("sess-a".into()),
        session_title: None,
        effort: None,
        cwd: None,
        subagent: false,
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input: 10,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 5,
            reasoning: 0,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    }
}

fn file_state(plugin_id: &str) -> FileState {
    let path = if cfg!(windows) {
        PathBuf::from(format!("C:\\logs\\{plugin_id}\\usage.jsonl"))
    } else {
        PathBuf::from(format!("/logs/{plugin_id}/usage.jsonl"))
    };
    FileState {
        plugin_id: plugin_id.into(),
        stream_id: "main".into(),
        path,
        file_key: format!("key-{plugin_id}"),
        size: 128,
        mtime: at(0),
        offset: 128,
        cursor: None,
        context: serde_json::Map::new(),
        bad_records: 0,
        last_error: None,
        inapplicable: false,
        read_at: at(0),
    }
}

fn profile(name: &str, multiplier_ppm: u32) -> Profile {
    Profile {
        id: 0,
        target: TARGET_A.into(),
        name: name.into(),
        base_url: Some("https://example.com/v1".into()),
        secret_ref: Some("example-secret-entry".into()),
        models: json!({"default": "example-model"}),
        extra: json!({}),
        multiplier_ppm,
        sort: 0,
    }
}

/// 目标 A 的切换时间线：
/// 2000 切到 `first`（500 000 = 0.5 倍）→ 4000 切到 `second`（600 000 = 0.6 倍）
/// → 6000 外部修改 → 8000 切回 `first`。
fn fixture() -> Fixture {
    let dir = TestDir::new();
    let mut conn = open(dir.db()).unwrap();
    let tz = TimeZone::get("Asia/Shanghai").unwrap();
    rebuild_rollup(&mut conn, None, &tz).unwrap();
    let first = save_profile(&mut conn, &profile("示例一", 500_000)).unwrap();
    let second = save_profile(&mut conn, &profile("示例二", 600_000)).unwrap();
    for (offset_ms, profile_id) in [
        (2_000, Some(first)),
        (4_000, Some(second)),
        (6_000, None),
        (8_000, Some(first)),
    ] {
        append_switch_log(
            &conn,
            &SwitchLogEntry {
                target: TARGET_A.into(),
                profile_id,
                ts: at(offset_ms),
                hash_before: format!("before-{offset_ms}"),
                hash_after: format!("after-{offset_ms}"),
                written_keys: vec!["env.EXAMPLE_FLAG".into()],
            },
        )
        .unwrap();
    }

    let plugin_a = [
        record(PLUGIN_A, "a1", 1_500, "nano-1000"), // 切换前：未知配置
        record(PLUGIN_A, "a2", 2_500, "nano-1000"), // 示例一：1000 × 0.5
        record(PLUGIN_A, "a3", 3_000, "nano-3"),    // 示例一：3 × 0.5 = 1.5，取偶数 2
        record(PLUGIN_A, "a4", 4_500, "nano-1000"), // 示例二：1000 × 0.6
        record(PLUGIN_A, "a5", 5_000, "unpriced"),  // 未计价
        record(PLUGIN_A, "a6", 6_500, "nano-1000"), // 外部修改：未知配置
        record(PLUGIN_A, "a7", 8_500, "nano-7"),    // 示例一：7 × 0.5 = 3.5，取偶数 4
        record(PLUGIN_A, "a8", 8_600, "nano-1"),    // 示例一：1 × 0.5 = 0.5，取偶数 0
        record(PLUGIN_A, "a9", 8_700, "nano-1"),    // 同上
        record(PLUGIN_A, "a10", 8_800, "nano-1"),   // 同上
    ];
    let batch_a: Vec<_> = plugin_a
        .into_iter()
        .map(|record| (record, DuplicatePolicy::Ignore))
        .collect();
    write_usage(
        &mut conn,
        &batch_a,
        UsageFile::State(&file_state(PLUGIN_A)),
        &pricer(),
        &tz,
    )
    .unwrap();
    let batch_b = vec![(
        record(PLUGIN_B, "b1", 2_500, "nano-1000"),
        DuplicatePolicy::Ignore,
    )];
    write_usage(
        &mut conn,
        &batch_b,
        UsageFile::State(&file_state(PLUGIN_B)),
        &pricer(),
        &tz,
    )
    .unwrap();
    Fixture {
        conn,
        first,
        second,
        _dir: dir,
    }
}

/// 分页读取全部请求，返回 `(插件, 相对偏移毫秒) → 倍率金额（纳元）`，重复行会失败。
fn ledger(
    conn: &Connection,
    attribution: &ProfileAttribution,
) -> BTreeMap<(String, i64), Option<i64>> {
    let mut rows = BTreeMap::new();
    let mut cursor = None;
    loop {
        let page = query_ledger_page_with_multiplier(
            conn,
            &LedgerFilter::default(),
            cursor,
            3,
            attribution,
        )
        .unwrap();
        for item in page.rows {
            let key = (
                item.row.plugin_id.clone(),
                item.row.ts.as_millisecond() - BASE_MS,
            );
            let previous = rows.insert(key, item.multiplied.map(|money| money.nano));
            assert!(previous.is_none(), "请求行重复");
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    rows
}

#[test]
fn scaling_rounds_half_to_even_in_nano() {
    let cases = [
        (0, 600_000, 0),
        (1, 500_000, 0),
        (3, 500_000, 2),
        (5, 500_000, 2),
        (1, 600_000, 1),
        (7, 600_000, 4),
        (1_000, 600_000, 600),
        (1_000_000_000, 1_000_000, 1_000_000_000),
        (2_000_001, 500_000, 1_000_000),
        (2_000_003, 500_000, 1_000_002),
        (-3, 500_000, -2),
        (-1, 500_000, 0),
    ];
    for (nano, multiplier_ppm, expected) in cases {
        assert_eq!(
            scale_nano(nano, multiplier_ppm).unwrap(),
            expected,
            "{nano} × {multiplier_ppm}"
        );
    }
    assert!(scale_nano(i64::MAX, u32::MAX).is_err());
}

#[test]
fn requests_take_the_profile_active_at_their_time() {
    let fixture = fixture();
    let attribution = query_profile_attribution(&fixture.conn, &TARGETS).unwrap();
    let got = ledger(&fixture.conn, &attribution);
    let expected: BTreeMap<(String, i64), Option<i64>> = BTreeMap::from([
        ((PLUGIN_A.to_owned(), 1_500), None),
        ((PLUGIN_A.to_owned(), 2_500), Some(500)),
        ((PLUGIN_A.to_owned(), 3_000), Some(2)),
        ((PLUGIN_A.to_owned(), 4_500), Some(600)),
        ((PLUGIN_A.to_owned(), 5_000), None),
        ((PLUGIN_A.to_owned(), 6_500), None),
        ((PLUGIN_A.to_owned(), 8_500), Some(4)),
        ((PLUGIN_A.to_owned(), 8_600), Some(0)),
        ((PLUGIN_A.to_owned(), 8_700), Some(0)),
        ((PLUGIN_A.to_owned(), 8_800), Some(0)),
        ((PLUGIN_B.to_owned(), 2_500), None),
    ]);
    assert_eq!(got, expected);
}

#[test]
fn sessions_sum_per_request_amounts_and_count_the_rest() {
    let fixture = fixture();
    let attribution = query_profile_attribution(&fixture.conn, &TARGETS).unwrap();
    let page = query_sessions_page_with_multiplier(
        &fixture.conn,
        &LedgerFilter::default(),
        None,
        10,
        &attribution,
    )
    .unwrap();
    assert_eq!(page.rows.len(), 2);

    let session_a = page
        .rows
        .iter()
        .find(|row| row.summary.plugin_id == PLUGIN_A)
        .unwrap();
    assert_eq!(session_a.summary.totals.requests, 10);
    // 官方等价只合计已计价请求，未计价的 a5 不计入。
    assert_eq!(session_a.summary.totals.cost.usd_nano, 4_013);
    assert_eq!(session_a.summary.unpriced_requests, 1);
    // 逐条换算后求和：a8、a9、a10 各为 0（若先合计 3 纳元再换算会得到 2）。
    // a1、a6 为未知配置，a5 未计价，三者没有倍率金额。
    assert_eq!(
        session_a.multiplied,
        CurrencyTotals {
            usd_nano: 500 + 2 + 600 + 4,
            cny_nano: 0,
        }
    );
    assert_eq!(session_a.without_multiplier, 3);

    let session_b = page
        .rows
        .iter()
        .find(|row| row.summary.plugin_id == PLUGIN_B)
        .unwrap();
    assert_eq!(session_b.multiplied, CurrencyTotals::default());
    assert_eq!(session_b.without_multiplier, 1);
}

#[test]
fn deleted_profiles_become_unknown_and_edits_recalculate_history() {
    let mut fixture = fixture();
    delete_profile(&fixture.conn, fixture.second).unwrap();
    let attribution = query_profile_attribution(&fixture.conn, &TARGETS).unwrap();
    assert_eq!(
        ledger(&fixture.conn, &attribution).get(&(PLUGIN_A.to_owned(), 4_500)),
        Some(&None)
    );

    // 倍率只保存当前值：修改示例一后，历史请求按新倍率重算（0.4 倍）。
    let edited = Profile {
        id: fixture.first,
        ..profile("示例一", 400_000)
    };
    assert_eq!(
        save_profile(&mut fixture.conn, &edited).unwrap(),
        fixture.first
    );
    let attribution = query_profile_attribution(&fixture.conn, &TARGETS).unwrap();
    let got = ledger(&fixture.conn, &attribution);
    assert_eq!(got.get(&(PLUGIN_A.to_owned(), 2_500)), Some(&Some(400)));
    // 3 × 0.4 = 1.2 → 1
    assert_eq!(got.get(&(PLUGIN_A.to_owned(), 3_000)), Some(&Some(1)));
    // 7 × 0.4 = 2.8 → 3
    assert_eq!(got.get(&(PLUGIN_A.to_owned(), 8_500)), Some(&Some(3)));
    assert_eq!(got.get(&(PLUGIN_A.to_owned(), 4_500)), Some(&None));
}
