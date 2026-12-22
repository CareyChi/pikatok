//! 账本查询首屏计时：对合成数据库执行多种典型筛选，测量 `query_ledger_page` 首屏耗时。
//! 先用 `cargo run -p store --example synthetic_db --release -- <库路径> 1000000 --bulk` 生成数据库，
//! 再运行 `cargo run -p store --example ledger_bench --release -- <库路径> [--runs 5] [--limit 50]`。

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use rusqlite::Connection;
use store::{LedgerFilter, LedgerStatusFilter, open_read_only, query_ledger_page};

const USAGE: &str = "用法：ledger_bench <数据库路径> [--runs N] [--limit N]";
const DEFAULT_RUNS: usize = 5;
const DEFAULT_LIMIT: usize = 50;
const THIRTY_DAYS_SECS: i64 = 30 * 86_400;

struct BenchCase {
    name: &'static str,
    filter: LedgerFilter,
}

struct CaseResult {
    name: &'static str,
    rows: usize,
    has_next: bool,
    median: Duration,
    max: Duration,
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or(USAGE)?);
    if path == Path::new("--help") || path == Path::new("-h") {
        println!("{USAGE}");
        return Ok(());
    }

    let mut runs = None;
    let mut limit = None;
    while let Some(flag) = args.next() {
        let target = match flag.to_str() {
            Some("--runs") => &mut runs,
            Some("--limit") => &mut limit,
            _ => return Err(USAGE.into()),
        };
        if target.is_some() {
            return Err(USAGE.into());
        }
        let value = args.next().ok_or(USAGE)?;
        *target = Some(value.to_str().ok_or(USAGE)?.parse::<usize>()?);
    }

    let runs = runs.unwrap_or(DEFAULT_RUNS);
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    let results = run_benchmark(&path, runs, limit)?;
    print_results(&results, runs, limit);
    Ok(())
}

fn run_benchmark(
    path: &Path,
    runs: usize,
    limit: usize,
) -> Result<Vec<CaseResult>, Box<dyn Error>> {
    if runs == 0 {
        return Err("--runs 必须大于 0".into());
    }
    if limit == 0 {
        return Err("--limit 必须大于 0".into());
    }
    let db = open_read_only(path)?;
    let cases = build_cases(&db)?;

    let mut results = Vec::with_capacity(cases.len());
    for case in cases {
        // 预热一次，避免首条查询受冷缓存或语句准备影响。
        let warmup = query_ledger_page(&db, &case.filter, None, limit)?;
        let mut samples = Vec::with_capacity(runs);
        let mut last_rows = warmup.rows.len();
        let mut last_next = warmup.next_cursor.is_some();

        for _ in 0..runs {
            let start = Instant::now();
            let page = query_ledger_page(&db, &case.filter, None, limit)?;
            samples.push(start.elapsed());
            last_rows = page.rows.len();
            last_next = page.next_cursor.is_some();
        }

        samples.sort_unstable();
        let median = samples[samples.len() / 2];
        let max = *samples.last().expect("runs > 0");
        results.push(CaseResult {
            name: case.name,
            rows: last_rows,
            has_next: last_next,
            median,
            max,
        });
    }
    Ok(results)
}

fn build_cases(db: &Connection) -> Result<Vec<BenchCase>, Box<dyn Error>> {
    let (max_ts_ms, plugin_id, model, project_id): (Option<i64>, Option<String>, Option<String>, Option<i64>) =
        db.query_row(
            "SELECT MAX(ts),
                    (SELECT plugin_id FROM usage_events ORDER BY ts DESC, id DESC LIMIT 1),
                    (SELECT model FROM usage_events ORDER BY ts DESC, id DESC LIMIT 1),
                    (SELECT project_id FROM usage_events WHERE project_id IS NOT NULL ORDER BY ts DESC, id DESC LIMIT 1)
             FROM usage_events",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;

    let max_ts_ms = max_ts_ms.ok_or("数据库中没有用量记录")?;
    let end = Timestamp::from_millisecond(max_ts_ms.saturating_add(1))?;
    let start_30d = Timestamp::from_second(end.as_second() - THIRTY_DAYS_SECS)?;
    let plugin_id = plugin_id.ok_or("数据库中缺少 plugin_id")?;
    let model = model.ok_or("数据库中缺少 model")?;

    let mut cases = vec![
        BenchCase {
            name: "全部（无筛选）",
            filter: LedgerFilter::default(),
        },
        BenchCase {
            name: "近 30 天",
            filter: LedgerFilter {
                start: Some(start_30d),
                end: Some(end),
                ..LedgerFilter::default()
            },
        },
        BenchCase {
            name: "按插件",
            filter: LedgerFilter {
                plugin_id: Some(plugin_id.clone()),
                ..LedgerFilter::default()
            },
        },
        BenchCase {
            name: "按模型",
            filter: LedgerFilter {
                model: Some(model.clone()),
                ..LedgerFilter::default()
            },
        },
    ];

    if let Some(project_id) = project_id {
        cases.push(BenchCase {
            name: "按项目",
            filter: LedgerFilter {
                project_id: Some(Some(project_id)),
                ..LedgerFilter::default()
            },
        });
    }

    cases.push(BenchCase {
        name: "仅未计价",
        filter: LedgerFilter {
            status: LedgerStatusFilter::Unpriced,
            ..LedgerFilter::default()
        },
    });
    cases.push(BenchCase {
        name: "组合（近 30 天 + 插件 + 模型）",
        filter: LedgerFilter {
            start: Some(start_30d),
            end: Some(end),
            plugin_id: Some(plugin_id),
            model: Some(model),
            ..LedgerFilter::default()
        },
    });

    Ok(cases)
}

fn print_results(results: &[CaseResult], runs: usize, limit: usize) {
    println!("账本首屏查询（每项 {runs} 次，单页上限 {limit} 行）：");
    let mut worst_median = Duration::ZERO;
    for item in results {
        worst_median = worst_median.max(item.median);
        let more = if item.has_next {
            "有下一页"
        } else {
            "末页"
        };
        println!(
            "  {:<28} 返回 {:>2} 行（{}）  中位 {:>6.2} ms  最大 {:>6.2} ms",
            item.name,
            item.rows,
            more,
            item.median.as_secs_f64() * 1000.0,
            item.max.as_secs_f64() * 1000.0,
        );
    }
    println!(
        "最慢场景中位耗时：{:.2} ms",
        worst_median.as_secs_f64() * 1000.0
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::Arc;

    use jiff::{civil::date, tz::TimeZone};
    use model::{
        Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
        ServiceTier, TokenCounts, UsageRecord, WriteRequest, dedup_key,
    };
    use serde_json::Value;
    use store::{open, rebuild_rollup, spawn_writer};

    #[test]
    fn benchmark_covers_all_filter_cases() -> Result<(), Box<dyn Error>> {
        let now = Timestamp::now();
        let path = std::env::temp_dir().join(format!(
            "pikatok-ledger-bench-{}-{}.sqlite3",
            std::process::id(),
            now.as_nanosecond()
        ));
        struct TempDb(PathBuf);
        impl Drop for TempDb {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
                let _ = fs::remove_file(self.0.with_extension("sqlite3-wal"));
                let _ = fs::remove_file(self.0.with_extension("sqlite3-shm"));
            }
        }
        let guard = TempDb(path.clone());

        let mut db = open(&guard.0)?;
        let zone = TimeZone::get("UTC")?;
        rebuild_rollup(&mut db, None, &zone)?;
        let pricer: Pricer = Arc::new(|record| {
            if record.model == "paper-unknown" {
                Priced {
                    status: PricingStatus::UnpricedModel,
                    price_model: None,
                    price_from: None,
                    tier: None,
                    cost: None,
                }
            } else {
                let tier = u8::from(record.tokens.input > 100_000);
                Priced {
                    status: PricingStatus::Priced,
                    price_model: Some(record.model.clone()),
                    price_from: Some(date(2025, 1, 1).try_into().unwrap()),
                    tier: Some(tier),
                    cost: Some(Money {
                        nano: 1_000,
                        currency: Currency::Usd,
                    }),
                }
            }
        });
        let writer = spawn_writer(db, pricer, zone)?;
        let file = FileState {
            plugin_id: "paper-north".into(),
            stream_id: "requests".into(),
            path: guard.0.with_file_name("paper-north.jsonl"),
            file_key: "paper-north".into(),
            size: 0,
            mtime: now,
            offset: 0,
            cursor: None,
            context: Default::default(),
            bad_records: 0,
            last_error: None,
            inapplicable: false,
            read_at: now,
        };
        let records = (0..120u64)
            .map(|row| {
                let model = if row % 4 == 0 {
                    "paper-unknown"
                } else {
                    "paper-kite"
                };
                let input = if row % 3 == 0 { 150_000 } else { 1_024 };
                let key = Value::from(row);
                let dedup = dedup_key(&file.plugin_id, &[Some(key.clone())]).unwrap();
                (
                    UsageRecord {
                        plugin_id: file.plugin_id.clone(),
                        stream_id: file.stream_id.clone(),
                        dedup,
                        dedup_parts: vec![key],
                        ts: Timestamp::from_second(now.as_second() - (row as i64) * 60).unwrap(),
                        model: model.into(),
                        provider: Some("paper-observatory".into()),
                        service_tier: ServiceTier::Standard,
                        session: Some(format!("session-{}", row / 5)),
                        session_title: None,
                        effort: None,
                        cwd: Some("/synthetic/project-01".into()),
                        subagent: false,
                        granularity: Granularity::Request,
                        tokens: TokenCounts {
                            input,
                            cache_read: 0,
                            cache_write_5m: 0,
                            cache_write_1h: 0,
                            output: 64,
                            reasoning: 0,
                        },
                        reported_cost: None,
                        duration_ms: None,
                        first_token_ms: None,
                    },
                    DuplicatePolicy::Ignore,
                )
            })
            .collect();
        writer.sender.send(WriteRequest::Usage { records, file })?;
        writer.join()?;

        let results = run_benchmark(&guard.0, 2, 20)?;
        assert_eq!(results.len(), 8);
        assert!(results.iter().all(|item| item.rows > 0));
        assert!(run_benchmark(&guard.0, 0, 20).is_err());
        assert!(run_benchmark(&guard.0, 2, 0).is_err());
        Ok(())
    }
}
