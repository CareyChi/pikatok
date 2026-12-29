//! 提供 SQLite 存储、数据迁移与用量写入。

mod accounts;
mod multiplier;
mod overview_query;
mod pricing_state;
mod profiles;
mod query;
mod quota;
mod quota_history;
mod request_timing;
mod rollup;
mod session_models;
mod session_names;
mod write;
mod writer;

pub use accounts::{query_accounts, query_quota_group_visibility};
pub use multiplier::{
    MultipliedLedgerPage, MultipliedLedgerRow, MultipliedSessionPage, MultipliedSessionSummary,
    query_ledger_page_with_multiplier, query_sessions_page_with_multiplier,
};
pub use overview_query::{OverviewReport, OverviewUnpriced};
pub use pricing_state::{
    LegacyVariantMinimum, PricingCombo, RepriceJournal, legacy_variant_minima,
    query_pricing_combos, query_pricing_state, query_reprice_journal,
};
pub use profiles::{
    ProfileAttribution, query_latest_switch, query_profile_attribution, query_profiles,
};
pub use query::{
    CurrencyTotals, DailySeriesPoint, DateRange, FirstTokenStats, HourlySeriesPoint, LedgerCursor,
    LedgerFilter, LedgerPage, LedgerRow, LedgerStatusFilter, ModelIdentity, OverviewSummary,
    PanelSummary, PluginBreakdown, SessionCursor, SessionPage, SessionSummary, StreamStats,
    UnpricedModelCount, UnpricedSummary, UsageDimension, UsageGroup, UsageGroupKey, UsageRange,
    UsageTotals, local_date_range_bounds, query_daily_series, query_first_usage_day,
    query_hourly_series, query_ledger_page, query_overview, query_overview_range_report,
    query_panel_summary, query_rollup_plugin_ids, query_sessions_page, query_stream_stats,
    query_unpriced_models, query_unpriced_summary, query_update_notice, query_usage_groups,
    query_usage_plugin_ids, query_usage_totals,
};
pub use quota::{
    QuotaSnapshot, QuotaState, query_alert_sent, query_quota_snapshots, query_quota_state,
};
pub use quota_history::query_balance_days_left;
pub use rollup::rebuild_rollup;
pub use session_models::{
    ModelEffort, SessionModel, SessionPrimaryModels, query_model_efforts, query_session_models,
    query_session_primary_models,
};
pub use session_names::{PromptBackfillFile, pending_prompt_files};
pub use write::{UsageFile, WriteStats, reprice, reprice_with_state, reset_file, write_usage};
pub use writer::{ChangeSignal, WriterHandle, register_plugin, spawn_writer};

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use rusqlite::Connection;
use rusqlite::OpenFlags;
use thiserror::Error;

const MIGRATIONS: &[&str] = &[
    include_str!("migration_1.sql"),
    include_str!("migration_2.sql"),
    include_str!("migration_3.sql"),
    include_str!("migration_4.sql"),
    include_str!("migration_5.sql"),
    include_str!("migration_6.sql"),
    include_str!("migration_7.sql"),
    include_str!("migration_8.sql"),
    include_str!("migration_9.sql"),
    include_str!("migration_10.sql"),
    include_str!("migration_11.sql"),
    include_str!("migration_12.sql"),
    include_str!("migration_13.sql"),
    include_str!("migration_14.sql"),
    include_str!("migration_15.sql"),
    include_str!("migration_16.sql"),
    include_str!("migration_17.sql"),
    include_str!("migration_18.sql"),
];
const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
const WAL_SIZE_LIMIT: u64 = 16 * 1024 * 1024;

/// 数据库连接、迁移与写入错误。
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("数据库版本 {found} 高于支持的版本 {supported}")]
    NewerVersion { found: i64, supported: i64 },
    #[error("数据库操作失败: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("备份文件操作失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("备份路径不是有效的 UTF-8: {0:?}")]
    InvalidBackupPath(PathBuf),
    #[error("时间转换失败: {0}")]
    Time(#[from] jiff::Error),
    #[error("领域值无效: {0}")]
    Model(#[from] model::ModelError),
    #[error("文件状态 JSON 序列化失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("文件路径必须为有效的 UTF-8 绝对路径")]
    InvalidFilePath,
    #[error("记录的插件或数据流与所属文件不符")]
    FileScopeMismatch,
    #[error("每批最多写入 1000 条用量记录（批量导入模式 64000 条），实际为 {0} 条")]
    BatchTooLarge(usize),
    #[error("计价状态与金额不一致")]
    InvalidPrice,
    #[error("计价金额不能为负数")]
    NegativePrice,
    #[error("数据库中的 {0} 无效")]
    InvalidStoredValue(&'static str),
    #[error("现有汇总与请求不一致")]
    InconsistentRollup,
    #[error("日汇总需要 IANA 时区")]
    UnnamedTimeZone,
    #[error("尚未记录日汇总时区，需要全量重建")]
    RollupTimeZoneUnset,
    #[error("日汇总时区由 {stored} 变为 {requested}，需要全量重建")]
    RollupTimeZoneChanged { stored: String, requested: String },
    #[error("无法启动写线程: {0}")]
    WriterSpawn(#[source] std::io::Error),
    #[error("写线程发生 panic")]
    WriterPanicked,
}

/// 打开写连接并执行必要的迁移。备份目录位于数据库文件的同级目录。
pub fn open(path: impl AsRef<Path>) -> Result<Connection, StoreError> {
    let path = path.as_ref();
    if path.exists() {
        let connection = open_checked_read_only(path, MIGRATIONS.len() as i64)?;
        drop(connection);
    }
    let mut connection = Connection::open(path)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    migrate(&mut connection, path, MIGRATIONS)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    connection.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)?;
    ensure_indexes(&mut connection)?;
    // 读取方占用时仍可打开；写线程进入空闲后会检查遗留的大日志。
    truncate_wal_busy(&connection)?;
    Ok(connection)
}

/// 返回检查点的 busy 列；不让收缩占用正常写入的锁等待时间。
fn truncate_wal_busy(connection: &Connection) -> Result<bool, StoreError> {
    connection.busy_timeout(Duration::ZERO)?;
    let busy = connection.query_row("PRAGMA main.wal_checkpoint(TRUNCATE)", [], |row| row.get(0));
    connection.busy_timeout(BUSY_TIMEOUT)?;
    Ok(busy?)
}

/// 旧版批量维护接口。新导入不调用它；来源与非空标题索引始终保留。
pub fn drop_secondary_indexes(connection: &mut Connection) -> Result<(), StoreError> {
    let transaction = connection.transaction()?;
    for definition in index_definitions() {
        let name = index_name(definition);
        transaction.execute_batch(&format!("DROP INDEX IF EXISTS {name};"))?;
    }
    transaction.commit()?;
    Ok(())
}

/// 补齐用量表的二级索引；重复调用不会改变已有索引。
pub fn ensure_indexes(connection: &mut Connection) -> Result<(), StoreError> {
    let transaction = connection.transaction()?;
    for definition in all_index_definitions() {
        transaction.execute_batch(&definition.replacen(
            "CREATE INDEX ",
            "CREATE INDEX IF NOT EXISTS ",
            1,
        ))?;
    }
    transaction.commit()?;
    Ok(())
}

const COMBO_INDEX: &str = "usage_events_provider_model_price";

fn index_definitions() -> impl Iterator<Item = &'static str> {
    MIGRATIONS[0]
        .split(';')
        .map(str::trim)
        .filter(|line| line.starts_with("CREATE INDEX ") && index_name(line) != COMBO_INDEX)
        .chain(
            MIGRATIONS[14]
                .split(';')
                .map(str::trim)
                .filter(|sql| sql.starts_with("CREATE INDEX ")),
        )
}

fn all_index_definitions() -> impl Iterator<Item = &'static str> {
    index_definitions().chain(
        MIGRATIONS[8]
            .split(';')
            .map(str::trim)
            .filter(|sql| sql.starts_with("CREATE INDEX ")),
    )
}

fn index_name(definition: &str) -> &str {
    definition
        .split_whitespace()
        .nth(2)
        .expect("索引定义包含名称")
}

fn restore_missing_indexes(connection: &mut Connection) -> Result<(), StoreError> {
    let present = {
        let mut query = connection.prepare("SELECT name FROM pragma_index_list('usage_events')")?;
        query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?
    };
    if all_index_definitions().any(|definition| !present.contains(index_name(definition))) {
        ensure_indexes(connection)?;
    }
    Ok(())
}

/// 打开只读连接；数据库版本高于当前程序时返回错误。
pub fn open_read_only(path: impl AsRef<Path>) -> Result<Connection, StoreError> {
    open_checked_read_only(path.as_ref(), MIGRATIONS.len() as i64)
}

fn open_checked_read_only(path: &Path, supported: i64) -> Result<Connection, StoreError> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    check_version(&connection, supported)?;
    Ok(connection)
}

fn check_version(connection: &Connection, supported: i64) -> Result<i64, StoreError> {
    let found = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if found > supported {
        return Err(StoreError::NewerVersion { found, supported });
    }
    Ok(found)
}

fn migrate(
    connection: &mut Connection,
    path: &Path,
    migrations: &[&str],
) -> Result<(), StoreError> {
    let version = check_version(connection, migrations.len() as i64)?;
    if version == migrations.len() as i64 {
        return Ok(());
    }
    let has_schema: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name NOT LIKE 'sqlite_%')",
        [],
        |row| row.get(0),
    )?;
    if version != 0 || has_schema {
        backup(connection, path, version)?;
    }
    for (index, sql) in migrations.iter().enumerate().skip(version as usize) {
        let transaction = connection.transaction()?;
        transaction.execute_batch(sql)?;
        if index + 1 == 18 {
            rollup::backfill_first_token_days(&transaction)?;
        }
        transaction.pragma_update(None, "user_version", (index + 1) as i64)?;
        transaction.commit()?;
    }
    Ok(())
}

fn backup(connection: &Connection, path: &Path, version: i64) -> Result<(), StoreError> {
    let directory = path
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join("backups");
    fs::create_dir_all(&directory)?;
    let destination = directory.join(format!("pikatok-v{version}.db"));
    let temp = directory.join(format!("pikatok-v{version}.db.tmp"));
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let temp_text = temp
        .to_str()
        .ok_or_else(|| StoreError::InvalidBackupPath(temp.clone()))?;
    if let Err(error) = connection.execute("VACUUM INTO ?1", [temp_text]) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    fs::rename(&temp, &destination)?;
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        if entry.path() != destination
            && name
                .to_str()
                .and_then(|name| name.strip_prefix("pikatok-v"))
                .and_then(|name| name.strip_suffix(".db"))
                .is_some_and(|version| {
                    !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit())
                })
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod purge_tests;
#[cfg(test)]
mod reprice_tests;
#[cfg(test)]
mod tests;
