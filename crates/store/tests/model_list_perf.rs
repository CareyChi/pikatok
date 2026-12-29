//! 模型维度两条查询的对照；显式 release 计时不纳入通常测试时间。
//! cargo test -j 4 --release --locked -p store --test model_list_perf -- --ignored --nocapture

use std::{
    collections::BTreeMap,
    error::Error,
    hint::black_box,
    time::{Duration, Instant},
};

use jiff::{Timestamp, tz::TimeZone};
use model::TokenCounts;
use rusqlite::{Connection, params};
use store::{
    CurrencyTotals, LedgerFilter, LedgerStatusFilter, ModelEffort, ModelIdentity, UsageDimension,
    UsageGroup, UsageGroupKey, UsageRange, UsageTotals, query_model_efforts, query_usage_groups,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
type Lists = (Vec<UsageGroup>, Vec<ModelEffort>);

const DAY: i64 = 86_400_000;
const START: i64 = 1_735_689_600_000;
const STEP: i64 = 40_000;

// 固定生成顺序；连续区段模拟一次会话的模型/强度，不按请求随机打散同一身份。
// 保留混合币种、未计价、缺失/空服务商、无强度、无耗时和有推理输出的请求。
fn fill(db: &mut Connection, n: i64, first: i64) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch(
        "WITH p(i) AS (VALUES(1),(2),(3)) INSERT INTO files
         (id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
         SELECT i,'paper-'||i,'s','fixture-'||i,'file-'||i,0,0,0,0,0,0 FROM p",
    )?;
    tx.execute(
        "WITH RECURSIVE seq(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM seq WHERE i+1<?1)
         INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,provider,effort,session,
             subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,
             reasoning,duration_ms,currency,cost,status)
         SELECT 'paper-'||(1+i/71%3),1+i/71%3,CAST(i AS BLOB),?2+i*?3,'m-'||(i/113%5),
             CASE i/209%4 WHEN 0 THEN NULL WHEN 1 THEN '' ELSE 'p-'||(i/209%4) END,
             CASE i/47%4 WHEN 0 THEN NULL WHEN 1 THEN '' WHEN 2 THEN 'low' ELSE 'high' END,
             's-'||(i/71),0,0,i%5312+112,i%1201,i%301,i%17,i%733+35,i%29,
             CASE i%11 WHEN 0 THEN NULL WHEN 1 THEN 0 ELSE i%2100+1 END,
             CASE WHEN i%37=0 THEN NULL WHEN i/113%2=0 THEN 'CNY' ELSE 'USD' END,
             CASE WHEN i%37=0 THEN NULL ELSE i%777777+17 END,i%37=0 FROM seq",
        params![n, first, STEP],
    )?;
    tx.commit()?;
    Ok(())
}

fn identity(row: &rusqlite::Row<'_>) -> rusqlite::Result<ModelIdentity> {
    Ok(ModelIdentity {
        plugin_id: row.get(0)?,
        provider: row.get(1)?,
        model: row.get(2)?,
    })
}

// d2d4e8e 的两条全客户端时间范围查询：直接聚合明细。与新实现独立，
// 在同库执行且都构造生产返回类型；不只对 COUNT 或单项 checksum。
fn baseline(db: &Connection, start: i64, end: i64) -> Result<Lists> {
    detail_reference(db, start, end, "", false)
}

// extra 仅取自本测试的静态 SQL 片段，不接收业务输入。
fn detail_reference(
    db: &Connection,
    start: i64,
    end: i64,
    extra: &str,
    single_plugin: bool,
) -> Result<Lists> {
    let mut q = db.prepare_cached(&format!(
        "SELECT u.plugin_id,u.provider,u.model,COUNT(*),SUM(u.input),SUM(u.cache_read),
          SUM(u.cache_write_5m),SUM(u.cache_write_1h),SUM(u.output),SUM(u.reasoning),
          SUM(CASE WHEN u.currency='USD' THEN u.cost ELSE 0 END),
          SUM(CASE WHEN u.currency='CNY' THEN u.cost ELSE 0 END),SUM(u.status<>0),MAX(u.ts),
          SUM(CASE WHEN u.duration_ms>0 THEN u.output ELSE 0 END),
          SUM(CASE WHEN u.duration_ms>0 THEN u.duration_ms ELSE 0 END)
         FROM usage_events u WHERE u.ts>=?1 AND u.ts<?2 {extra} GROUP BY u.plugin_id,u.provider,u.model",
    ))?;
    let mut rows = q.query([start, end])?;
    let mut groups = Vec::new();
    while let Some(r) = rows.next()? {
        let id = identity(r)?;
        let tokens = TokenCounts {
            input: r.get(4)?,
            cache_read: r.get(5)?,
            cache_write_5m: r.get(6)?,
            cache_write_1h: r.get(7)?,
            output: r.get(8)?,
            reasoning: r.get(9)?,
        };
        let sum = [
            tokens.input,
            tokens.cache_read,
            tokens.cache_write_5m,
            tokens.cache_write_1h,
            tokens.output,
            tokens.reasoning,
        ]
        .into_iter()
        .map(u128::from)
        .sum();
        groups.push(UsageGroup {
            plugin_tokens: if single_plugin {
                BTreeMap::new()
            } else {
                BTreeMap::from([(id.plugin_id.clone(), sum)])
            },
            first_token: Default::default(),
            key: UsageGroupKey::Model(id),
            session_title: None,
            session_plugin: None,
            session_is_child: false,
            totals: UsageTotals {
                requests: r.get(3)?,
                tokens,
                cost: CurrencyTotals {
                    usd_nano: r.get(10)?,
                    cny_nano: r.get(11)?,
                },
            },
            unpriced_requests: r.get(12)?,
            last_ts: Timestamp::from_millisecond(r.get(13)?)?,
            timed_output: r.get(14)?,
            timed_duration_ms: r.get(15)?,
        });
    }
    let mut q = db.prepare_cached(&format!(
        "SELECT plugin_id,provider,model,effort,
             SUM(input+cache_read+cache_write_5m+cache_write_1h+output) AS n, MAX(ts) AS last_ts
         FROM usage_events u WHERE u.ts>=?1 AND u.ts<?2 {extra} AND effort<>''
         GROUP BY plugin_id,provider,model,effort
         ORDER BY plugin_id,provider,model,n DESC,last_ts DESC,effort",
    ))?;
    let mut rows = q.query([start, end])?;
    let mut levels = Vec::new();
    while let Some(r) = rows.next()? {
        levels.push(ModelEffort {
            first_token: Default::default(),
            identity: identity(r)?,
            effort: r.get(3)?,
            tokens: r.get(4)?,
            last_ts: Timestamp::from_millisecond(r.get(5)?)?,
        });
    }
    Ok((groups, levels))
}

fn actual(db: &Connection, start: i64, end: i64) -> Result<Lists> {
    let start = Timestamp::from_millisecond(start)?;
    let end = Timestamp::from_millisecond(end)?;
    let tz = TimeZone::UTC;
    let range = UsageRange::between(start, end, &tz)?;
    Ok((
        query_usage_groups(
            db,
            UsageDimension::Model,
            range,
            &tz,
            None,
            LedgerStatusFilter::All,
        )?,
        query_model_efforts(
            db,
            &LedgerFilter {
                start: Some(start),
                end: Some(end),
                ..LedgerFilter::default()
            },
        )?,
    ))
}

// 分组由 UI 二次排序，接口不保证顺序；强度排序则是接口约定，逐项比较不重排。
fn equivalent(mut expected: Lists, mut got: Lists) {
    expected.0.sort_by(|a, b| a.key.cmp(&b.key));
    got.0.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(expected, got);
}

#[test]
fn detail_reference_matches_model_list_after_mutations() -> Result<()> {
    let mut db = store::open(":memory:")?;
    // 午夜到次日午夜（+05:30），两端各有半小时；部分记录在前一天。
    let tz = TimeZone::get("Asia/Kolkata")?;
    let start = START - (5 * 60 + 30) * 60_000;
    let end = start + DAY;
    fill(&mut db, 2300, start - 30 * 60_000)?;
    let check = |db: &Connection| -> Result<()> {
        let from = Timestamp::from_millisecond(start)?;
        let to = Timestamp::from_millisecond(end)?;
        let range = UsageRange::between(from, to, &tz)?;
        for (p, status, clause) in [
            (None, LedgerStatusFilter::All, ""),
            (
                Some("paper-2"),
                LedgerStatusFilter::All,
                "AND u.plugin_id='paper-2'",
            ),
            (None, LedgerStatusFilter::Unpriced, "AND u.status<>0"),
            (
                Some("paper-2"),
                LedgerStatusFilter::Unpriced,
                "AND u.plugin_id='paper-2' AND u.status<>0",
            ),
        ] {
            let filter = LedgerFilter {
                start: Some(from),
                end: Some(to),
                plugin_id: p.map(str::to_owned),
                status,
                ..Default::default()
            };
            let got = (
                query_usage_groups(db, UsageDimension::Model, range, &tz, p, status)?,
                query_model_efforts(db, &filter)?,
            );
            equivalent(detail_reference(db, start, end, clause, p.is_some())?, got);
        }
        Ok(())
    };
    check(&db)?;
    // 对一块已有明细：重新计价、改币种、由未计价转为已计价；无需重建即可看到变化。
    assert!(
        db.execute(
            "UPDATE usage_events SET currency='USD',cost=88209,status=0 WHERE status<>0 AND id<415",
            []
        )? > 0
    );
    check(&db)?;
    // 空串与 NULL 服务商互换，同时改变强度、计时以及小时边界。
    assert!(
        db.execute(
            "UPDATE usage_events SET provider=CASE WHEN provider IS NULL THEN '' ELSE NULL END,
        effort='ultra',duration_ms=1250,ts=ts+541001 WHERE id BETWEEN 165 AND 317",
            []
        )? > 0
    );
    check(&db)?;
    // 来源移除与同一批记录按新信息重读，包含组的最后一条；分别检查两次。
    db.execute_batch(
        "CREATE TEMP TABLE reread AS SELECT * FROM usage_events WHERE file_id=2;
        DELETE FROM usage_events WHERE file_id=2;",
    )?;
    check(&db)?;
    db.execute_batch(
        "UPDATE reread SET output=output+7; INSERT INTO usage_events SELECT * FROM reread;",
    )?;
    check(&db)?;
    // 这些筛选不能从 model_hours 判定；按直接明细独立核对强度与顺序。
    db.execute_batch(
        "INSERT INTO projects(id,path) VALUES (23,'/synthetic/23');
                     UPDATE usage_events SET project_id=23 WHERE id BETWEEN 165 AND 317;",
    )?;
    let from = Timestamp::from_millisecond(start)?;
    let to = Timestamp::from_millisecond(end)?;
    let f = LedgerFilter {
        start: Some(from),
        end: Some(to),
        ..Default::default()
    };
    for (filter, sql) in [
        (
            LedgerFilter {
                project_id: Some(Some(23)),
                ..f.clone()
            },
            "AND u.project_id=23",
        ),
        (
            LedgerFilter {
                session: Some("s-3".into()),
                ..f.clone()
            },
            "AND u.session='s-3'",
        ),
        (
            LedgerFilter {
                model_identities: Some(vec![ModelIdentity {
                    plugin_id: "paper-2".into(),
                    provider: None,
                    model: "m-0".into(),
                }]),
                ..f
            },
            "AND u.plugin_id='paper-2' AND u.provider IS NULL AND u.model='m-0'",
        ),
    ] {
        let expected = detail_reference(&db, start, end, sql, false)?.1;
        assert!(!expected.is_empty(), "{sql}");
        assert_eq!(query_model_efforts(&db, &filter)?, expected);
    }
    Ok(())
}

fn timed(run: impl FnOnce() -> Result<Lists>) -> Result<Duration> {
    let t = Instant::now();
    let lists = run()?;
    let elapsed = t.elapsed();
    black_box(lists);
    Ok(elapsed)
}

#[test]
#[ignore = "显式 release 下计时 13 万合成请求"]
fn compare_130k_model_queries() -> Result<()> {
    if cfg!(debug_assertions) {
        return Err("此计时须使用 release".into());
    }
    // 隔离同库内存数据，不写任何用户库、临时库或文件缓存。
    let mut db = store::open(":memory:")?;
    db.execute_batch("PRAGMA temp_store=MEMORY")?;
    let n = 130_000;
    fill(&mut db, n, START)?;
    let buckets: usize = db.query_row("SELECT COUNT(*) FROM model_hours", [], |r| r.get(0))?;
    let end = START + n * STEP;
    println!(
        "fixture: {n} events, {buckets} model_hours rows; combined groups+efforts, warm median of 7"
    );
    for (label, start) in [("all", START), ("30d", end - 30 * DAY)] {
        equivalent(baseline(&db, start, end)?, actual(&db, start, end)?);
        let mut old = Vec::new();
        let mut new = Vec::new();
        for i in 0..7 {
            if i % 2 == 0 {
                old.push(timed(|| baseline(&db, start, end))?);
                new.push(timed(|| actual(&db, start, end))?);
            } else {
                new.push(timed(|| actual(&db, start, end))?);
                old.push(timed(|| baseline(&db, start, end))?);
            }
        }
        old.sort_unstable();
        new.sort_unstable();
        println!(
            "{label}: old={:.3}ms, new={:.3}ms",
            old[3].as_secs_f64() * 1e3,
            new[3].as_secs_f64() * 1e3
        );
    }
    Ok(())
}
