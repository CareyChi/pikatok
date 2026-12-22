//! 填充 C07 用量数据库。运行 `cargo run -p store --example synthetic_db --` 查看参数。

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use jiff::{Timestamp, civil::date, tz::TimeZone};
use model::{
    Currency, DuplicatePolicy, FileState, Granularity, Money, Priced, Pricer, PricingStatus,
    ServiceTier, TokenCounts, UsageRecord, WriteRequest, dedup_key,
};
use serde_json::Value;
use store::{ChangeSignal, WriterHandle, open, open_read_only, rebuild_rollup, spawn_writer};

const USAGE: &str = "用法：synthetic_db <新数据库路径> <请求数> [--bulk]";
const PLUGINS: [&str; 4] = ["paper-north", "paper-east", "paper-south", "paper-west"];
const MODELS: [&str; 4] = ["paper-kite", "paper-moon", "paper-star", "paper-unknown"];
const INPUTS: [u64; 7] = [1024, 99_999, 100_000, 100_001, 199_999, 200_000, 200_001];
const BATCH_SIZE: u64 = 1000;
const BULK_BATCH_SIZE: u64 = 64_000;
const HISTORY_DAYS: u64 = 541;
const REQUESTS_PER_GROUP: u64 = 32;

struct Population {
    inserted: u64,
    rolled_up: u64,
    rollup_rows: u64,
    rebuild_time: Option<Duration>,
}

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or(USAGE)?);
    if path == Path::new("--help") || path == Path::new("-h") {
        println!("{USAGE}");
        return Ok(());
    }
    let count = args.next().ok_or(USAGE)?;
    let bulk = match args.next() {
        Some(arg) if arg == "--bulk" => true,
        None => false,
        _ => return Err(USAGE.into()),
    };
    if args.next().is_some() {
        return Err(USAGE.into());
    }
    let count = count.to_str().ok_or(USAGE)?.parse()?;
    let start = Instant::now();
    let Population {
        inserted,
        rolled_up,
        rollup_rows,
        rebuild_time,
    } = populate(&path, count, Timestamp::now(), &TimeZone::system(), bulk)?;
    let bytes = fs::metadata(path)?.len();
    println!(
        "{inserted} 条请求，日汇总 {rollup_rows} 行（合计 {rolled_up} 条请求），{bytes} 字节，耗时 {:?}",
        start.elapsed()
    );
    if let Some(rebuild_time) = rebuild_time {
        println!("重建索引耗时 {rebuild_time:?}");
    }
    Ok(())
}

fn populate(
    path: &Path,
    count: u64,
    now: Timestamp,
    zone: &TimeZone,
    bulk: bool,
) -> Result<Population, Box<dyn Error>> {
    if count == 0 || count > i64::MAX as u64 {
        return Err("请求数必须介于 1 和 SQLite 整数上限之间".into());
    }
    let path = std::path::absolute(path)?;
    // 独占创建目标，避免向现有数据库写入合成数据。
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    let mut db = open(&path)?;
    rebuild_rollup(&mut db, None, zone)?;
    let pricer: Pricer = Arc::new(synthetic_price);
    let writer = spawn_writer(db, pricer.clone(), zone.clone())?;
    let operation = fill(&writer, &path, count, now, &pricer, bulk);
    writer.join()?;
    let rebuild_time = operation?;
    let validation_start = Instant::now();
    let db = open_read_only(&path)?;
    let inserted = db.query_row("SELECT COUNT(*) FROM usage_events", [], |row| row.get(0))?;
    let (rolled_up, rollup_rows) = db.query_row(
        "SELECT SUM(requests), COUNT(*) FROM daily_rollup",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if inserted != count || rolled_up != count {
        return Err(
            format!("期望 {count} 条请求，实际 {inserted} 条，日汇总 {rolled_up} 条").into(),
        );
    }
    if bulk {
        println!("计数校验耗时 {:?}", validation_start.elapsed());
    }
    Ok(Population {
        inserted,
        rolled_up,
        rollup_rows,
        rebuild_time,
    })
}

fn fill(
    writer: &WriterHandle,
    path: &Path,
    count: u64,
    now: Timestamp,
    pricer: &Pricer,
    bulk: bool,
) -> Result<Option<Duration>, Box<dyn Error>> {
    if bulk {
        let timer = Instant::now();
        writer.sender.send(WriteRequest::DropIndexes)?;
        wait_for_index_request(writer, pricer)?;
        println!("删除索引耗时 {:?}", timer.elapsed());
    }
    let plugin_count = PLUGINS.len() as u64;
    let batch_size = if bulk { BULK_BATCH_SIZE } else { BATCH_SIZE };
    let mut generation_time = Duration::ZERO;
    let mut write_time = Duration::ZERO;
    let mut in_flight = None;
    let import_start = Instant::now();

    for (index, plugin) in PLUGINS.iter().enumerate() {
        let index = index as u64;
        let plugin_rows = count / plugin_count + u64::from(index < count % plugin_count);
        // 这些记录直接写库，来源路径仅用于归属，没有实际文件或字节偏移。
        let file = FileState {
            plugin_id: (*plugin).into(),
            stream_id: "requests".into(),
            path: path.with_file_name(format!("{plugin}.jsonl")),
            file_key: (*plugin).into(),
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

        for start in (0..plugin_rows).step_by(batch_size as usize) {
            let end = (start + batch_size).min(plugin_rows);
            let timer = Instant::now();
            let records = (start..end)
                .map(|row| sample(&file, row, now).map(|record| (record, DuplicatePolicy::Ignore)))
                .collect::<Result<Vec<_>, _>>()?;
            generation_time += timer.elapsed();
            // 生成下一批时写线程可提交上一批，通道中最多保留一个待确认的批次。
            if let Some(sent_at) = in_flight {
                wait_for_usage(writer)?;
                write_time += Instant::now() - sent_at;
            }
            in_flight = Some(Instant::now());
            writer.sender.send(WriteRequest::Usage {
                records,
                file: file.clone(),
            })?;
        }
    }
    if let Some(sent_at) = in_flight {
        wait_for_usage(writer)?;
        write_time += sent_at.elapsed();
    }

    if bulk {
        println!(
            "生成记录耗时 {generation_time:?}，发送至确认累计 {write_time:?}，导入阶段耗时 {:?}",
            import_start.elapsed()
        );
    }

    let rebuild_time = if bulk {
        let start = Instant::now();
        writer.sender.send(WriteRequest::EnsureIndexes)?;
        wait_for_index_request(writer, pricer)?;
        Some(start.elapsed())
    } else {
        None
    };
    Ok(rebuild_time)
}

fn wait_for_usage(writer: &WriterHandle) -> Result<(), Box<dyn Error>> {
    if !matches!(writer.signals.recv()?, ChangeSignal::Usage { .. }) {
        return Err("写线程未返回用量变更信号".into());
    }
    Ok(())
}

fn wait_for_index_request(writer: &WriterHandle, pricer: &Pricer) -> Result<(), Box<dyn Error>> {
    // 索引请求不发信号，同通道上后续请求的完成信号用于分段计时。
    writer
        .sender
        .send(WriteRequest::SetPricer(pricer.clone()))?;
    if writer.signals.recv()? != ChangeSignal::PricerApplied {
        return Err("写线程未返回计价函数生效信号".into());
    }
    Ok(())
}

fn sample(file: &FileState, row: u64, now: Timestamp) -> Result<UsageRecord, Box<dyn Error>> {
    // 同一组请求共享日期和业务维度，避免每条请求生成一个日汇总键。
    let group = row / REQUESTS_PER_GROUP;
    let model = MODELS[(group % MODELS.len() as u64) as usize];
    let input = INPUTS[(group % INPUTS.len() as u64) as usize];
    let root = if cfg!(windows) {
        "X:/synthetic"
    } else {
        "/synthetic"
    };
    let project = group % 17;
    let seconds_ago = (group % HISTORY_DAYS) * 86_400 + row % REQUESTS_PER_GROUP;
    let key = Value::from(row);
    let dedup = dedup_key(&file.plugin_id, &[Some(key.clone())])?;
    Ok(UsageRecord {
        plugin_id: file.plugin_id.clone(),
        stream_id: file.stream_id.clone(),
        dedup,
        dedup_parts: vec![key],
        ts: Timestamp::from_second(now.as_second() - seconds_ago as i64)?,
        model: model.into(),
        provider: Some("paper-observatory".into()),
        service_tier: if group.is_multiple_of(13) {
            ServiceTier::Fast
        } else {
            ServiceTier::Standard
        },
        session: Some(format!("paper-session-{}", row / 8)),
        session_title: None,
        effort: None,
        cwd: Some(format!("{root}/project-{project:02}")),
        subagent: row.is_multiple_of(11),
        granularity: Granularity::Request,
        tokens: TokenCounts {
            input,
            cache_read: if group.is_multiple_of(5) { 16 } else { 0 },
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 32 + row % 256,
            reasoning: 16,
        },
        reported_cost: None,
        duration_ms: None,
        first_token_ms: None,
    })
}

fn synthetic_price(record: &UsageRecord) -> Priced {
    let input = record.tokens.input;
    let tier = u8::from(input > 100_000) + u8::from(input > 200_000);
    let (status, tier) = if record.model == MODELS[3] {
        (PricingStatus::UnpricedModel, None)
    } else if record.service_tier == ServiceTier::Fast {
        (PricingStatus::UnpricedVariant, None)
    } else if record.model == MODELS[2] && tier == 2 {
        (PricingStatus::TierUnmatched, None)
    } else if record.model == MODELS[1] && record.tokens.cache_read > 0 {
        (PricingStatus::UnpricedComponent, Some(tier))
    } else {
        (PricingStatus::Priced, Some(tier))
    };
    let matched = !matches!(
        status,
        PricingStatus::UnpricedModel | PricingStatus::UnpricedVariant
    );
    Priced {
        status,
        price_model: (status != PricingStatus::UnpricedModel).then(|| record.model.clone()),
        price_from: matched.then(|| date(2025, 1, 1).try_into().unwrap()),
        tier,
        cost: tier
            .filter(|_| status == PricingStatus::Priced)
            .map(|tier| Money {
                nano: ((input + record.tokens.cache_read + 2 * record.tokens.output)
                    * (u64::from(tier) + 1)) as i64,
                currency: if record.model == MODELS[1] {
                    Currency::Cny
                } else {
                    Currency::Usd
                },
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn populates_exact_count_and_diverse_rollups() -> Result<(), Box<dyn Error>> {
        let now = Timestamp::now();
        let path = std::env::temp_dir().join(format!(
            "pikatok-synthetic-db-{}-{}.sqlite3",
            std::process::id(),
            now.as_nanosecond()
        ));
        struct TestDb(PathBuf);
        impl Drop for TestDb {
            fn drop(&mut self) {
                fs::remove_file(&self.0).unwrap();
            }
        }
        let zone = TimeZone::get("UTC")?;
        let Population {
            inserted,
            rolled_up,
            rollup_rows,
            rebuild_time,
        } = populate(&path, 4005, "2026-12-07T12:00:00Z".parse()?, &zone, false)?;
        let database = TestDb(path);
        assert_eq!((inserted, rolled_up, rebuild_time), (4005, 4005, None));
        assert!((100..250).contains(&rollup_rows), "{rollup_rows}");
        assert!(populate(&database.0, 1, now, &zone, false).is_err());
        let db = open_read_only(&database.0)?;
        let dimensions = db.query_row(
            "SELECT COUNT(DISTINCT plugin_id), COUNT(DISTINCT model), COUNT(DISTINCT project_id),
                    COUNT(DISTINCT tier), COUNT(DISTINCT status), COUNT(DISTINCT currency)
             FROM daily_rollup WHERE status IN (0, 1, 2, 3, 4)",
            [],
            |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, u32>(2)?,
                    row.get::<_, u32>(3)?,
                    row.get::<_, u32>(4)?,
                    row.get::<_, u32>(5)?,
                ))
            },
        )?;
        assert_eq!(dimensions, (4, 4, 17, 4, 5, 3));
        Ok(())
    }

    #[test]
    fn zero_requests_are_rejected_before_writing() {
        assert!(
            populate(
                Path::new("unused-synthetic.sqlite3"),
                0,
                Timestamp::UNIX_EPOCH,
                &TimeZone::UTC,
                false
            )
            .is_err()
        );
    }
}
