//! `pricing_state` 表与重算所需的只读查询。

use std::collections::BTreeMap;

use model::{RepriceGroup, RepricePlan};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;

/// 请求表中去重后的（服务商，原始模型名，当前命中的价格模型 id，插件 id）组合及其请求数。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PricingCombo {
    pub provider: Option<String>,
    pub model: String,
    pub price_model: Option<String>,
    pub plugin_id: String,
    pub requests: u64,
}

pub(crate) const PRICING_COMBOS_SQL: &str =
    "SELECT provider, model, price_model, plugin_id, COUNT(*)
     FROM usage_events
     GROUP BY provider, model, price_model, plugin_id
     ORDER BY provider, model, price_model, plugin_id";

/// 列出当前库内去重的 `(provider, model, price_model, plugin_id)` 组合及其请求数。
///
/// 走 `usage_events_provider_model_price` 覆盖索引，不扫描数据行。
pub fn query_pricing_combos(connection: &Connection) -> Result<Vec<PricingCombo>, StoreError> {
    let mut statement = connection.prepare_cached(PRICING_COMBOS_SQL)?;
    let mut rows = statement.query([])?;
    let mut combos = Vec::new();
    while let Some(row) = rows.next()? {
        let count = row.get::<_, i64>(4)?;
        let requests =
            u64::try_from(count).map_err(|_| StoreError::InvalidStoredValue("requests"))?;
        combos.push(PricingCombo {
            provider: row.get(0)?,
            model: row.get(1)?,
            price_model: row.get(2)?,
            plugin_id: row.get(3)?,
            requests,
        });
    }
    Ok(combos)
}

/// 插件、服务商、原始模型名、旧状态 2 的最早 UTC 毫秒。
pub type LegacyVariantMinimum = (String, Option<String>, String, i64);

/// 一次性状态迁移候选；不读取已计价请求。status <> 0 显式使用未计价部分索引。
pub fn legacy_variant_minima(
    connection: &Connection,
) -> Result<Vec<LegacyVariantMinimum>, StoreError> {
    let mut stmt = connection.prepare(
        "SELECT plugin_id, provider, model, MIN(ts) FROM usage_events
         WHERE status <> 0 AND status = 2 GROUP BY plugin_id, provider, model",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// 读取 `pricing_state` 中记录的全部价格模型条目摘要（`model_id` → `digest`）。
pub fn query_pricing_state(
    connection: &Connection,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut statement = connection
        .prepare_cached("SELECT model_id, digest FROM pricing_state ORDER BY model_id")?;
    let mut rows = statement.query([])?;
    let mut state = BTreeMap::new();
    while let Some(row) = rows.next()? {
        state.insert(row.get(0)?, row.get(1)?);
    }
    Ok(state)
}

/// 在当前事务内以新的生效摘要全量替换 `pricing_state` 表内容。
pub(crate) fn replace_pricing_state(
    tx: &Transaction<'_>,
    digests: &BTreeMap<String, String>,
) -> Result<(), StoreError> {
    tx.execute("DELETE FROM pricing_state", [])?;
    let mut insert =
        tx.prepare_cached("INSERT INTO pricing_state (model_id, digest) VALUES (?1, ?2)")?;
    for (model_id, digest) in digests {
        insert.execute(params![model_id, digest])?;
    }
    Ok(())
}

/// 目标指纹与逐组进度；None 表示列入过计划但尚未被任何中间策略改写。
#[derive(Default)]
pub struct RepriceJournal {
    pub target: Option<String>,
    pub stale_ingest: bool,
    pub applied: BTreeMap<RepriceGroup, Option<String>>,
}

pub fn query_reprice_journal(
    connection: &Connection,
    active_target: &str,
) -> Result<RepriceJournal, StoreError> {
    let target = connection
        .query_row("SELECT target FROM reprice_run WHERE id=1", [], |r| {
            r.get(0)
        })
        .optional()?;
    let mut stmt = connection.prepare_cached(
        "SELECT plugin_id, CASE WHEN has_provider THEN provider END, model, applied FROM reprice_work",
    )?;
    let applied = stmt
        .query_map([], |r| {
            Ok((
                RepriceGroup {
                    plugin_id: r.get(0)?,
                    provider: r.get(1)?,
                    model: r.get(2)?,
                },
                r.get(3)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    let stale_ingest = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM reprice_ingest WHERE target <> ?1)",
        [active_target],
        |r| r.get(0),
    )?;
    Ok(RepriceJournal {
        target,
        applied,
        stale_ingest,
    })
}

/// 中间批记下目标及已应用的组；只抛弃从未动过的旧候选，保留历次中断的实际写入。
pub(crate) fn checkpoint(
    tx: &Transaction<'_>,
    plan: Option<&RepricePlan>,
    groups: &[RepriceGroup],
    complete: bool,
) -> Result<(), StoreError> {
    if complete {
        tx.execute("DELETE FROM reprice_work", [])?;
        tx.execute("DELETE FROM reprice_run", [])?;
        return Ok(());
    }
    if let Some(plan) = plan {
        tx.execute(
            "INSERT INTO reprice_run(id,target) VALUES(1,?1)
                    ON CONFLICT(id) DO UPDATE SET target=excluded.target",
            [&plan.target],
        )?;
        tx.execute("DELETE FROM reprice_work WHERE applied IS NULL", [])?;
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO reprice_work(plugin_id,provider,has_provider,model)
                                            VALUES (?1,?2,?3,?4)",
        )?;
        for g in &plan.pending {
            insert.execute(params![
                g.plugin_id,
                g.provider.as_deref().unwrap_or(""),
                g.provider.is_some(),
                g.model
            ])?;
        }
    }
    let mut done = tx.prepare_cached("UPDATE reprice_work SET applied=(SELECT target FROM reprice_run WHERE id=1)
                                      WHERE plugin_id=?1 AND provider=?2 AND has_provider=?3 AND model=?4")?;
    for g in groups {
        done.execute(params![
            g.plugin_id,
            g.provider.as_deref().unwrap_or(""),
            g.provider.is_some(),
            g.model
        ])?;
    }
    Ok(())
}
