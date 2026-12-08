//! 首次导入计时：对合成日志目录走完整的导入路径（用量线程、写线程、重建索引）。
//! 先用 `cargo run -p ingest --example synthetic_log --release -- <目录> --bytes N` 生成日志，再运行
//! `cargo run -p app --example import_bench --release -- <日志目录>`。数据库放在系统临时目录，结束删除。

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use app::usage::{UsageConfig, spawn_usage};
use jiff::tz::TimeZone;
use plugin::Environment;

const MANIFEST: &str = include_str!("../../ingest/tests/fixtures/synthetic/plugin.toml");

fn main() -> Result<(), Box<dyn Error>> {
    let logs = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("用法：import_bench <日志目录>")?,
    );
    let work = std::env::temp_dir().join(format!("pikatok-import-bench-{}", std::process::id()));
    fs::create_dir(&work)?;
    let result = run(&logs, &work);
    fs::remove_dir_all(&work)?;
    result
}

fn run(logs: &Path, work: &Path) -> Result<(), Box<dyn Error>> {
    let db_path = work.join("pikatok.db");
    let connection = store::open(&db_path)?;
    let prices = Path::new(env!("CARGO_MANIFEST_DIR")).join("../pricing/data/prices.json");
    let table = Arc::new(pricing::builtin_price_table(&prices)?);
    let writer = store::spawn_writer(connection, pricing::make_pricer(table), TimeZone::system())?;

    let mut env = Environment::current()?;
    env.variables.insert(
        "PIKATOK_SYNTHETIC_LOG_DIR".into(),
        logs.to_str().ok_or("日志目录不是有效的 UTF-8")?.into(),
    );
    let start = Instant::now();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: vec![("paper-observatory".into(), MANIFEST.into())],
        user_plugin_dir: work.join("plugins"),
        env,
        sender: writer.sender.clone(),
        passive: None,
    })?;
    let report = usage.ready.recv()?;
    let read_done = start.elapsed();
    usage.stop()?;
    writer.join()?;
    let total = start.elapsed();

    let db = store::open_read_only(&db_path)?;
    let requests: i64 = db.query_row("SELECT count(*) FROM usage_events", [], |row| row.get(0))?;
    let indexes: i64 = db.query_row(
        "SELECT count(*) FROM pragma_index_list('usage_events')",
        [],
        |row| row.get(0),
    )?;
    println!(
        "读取 {} 个文件，{requests} 条请求，{indexes} 个索引；读取侧完成 {read_done:?}，含写入与重建索引共 {total:?}",
        report.scan.files_read
    );
    for (plugin, error) in &report.reread_failures {
        println!("重读失败 {plugin}: {error}");
    }
    for failure in &report.scan.failures {
        println!("读取失败 {}: {}", failure.path.display(), failure.error);
    }
    Ok(())
}
