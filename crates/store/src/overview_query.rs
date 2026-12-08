//! 概览视图的整页读取（dev-ui.md U05；ui.md §4.2）。

use std::collections::BTreeMap;

use model::ModelError;
use rusqlite::{Connection, params};

use crate::{
    DateRange, OverviewSummary, StoreError, UsageTotals, query_overview, query_usage_totals,
};

/// 范围内的未计价请求数，按概览的各分组拆分。分组金额只含已计价请求，
/// 界面据此区分“金额为 0”与“全部未计价”。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewUnpriced {
    pub total: u64,
    /// 其中落在第 2 档及以上的请求数。
    pub high_tier: u64,
    pub by_plugin: BTreeMap<String, u64>,
    pub by_model: BTreeMap<String, u64>,
    /// 键为 `None` 表示未关联工作目录的请求。
    pub by_project: BTreeMap<Option<i64>, u64>,
}

/// 概览一次读取的结果：所选范围与用于比较的上一个范围。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewReport {
    pub summary: OverviewSummary,
    pub unpriced: OverviewUnpriced,
    pub previous: UsageTotals,
    pub previous_unpriced: u64,
}

/// 在同一个读事务内读取概览所需数据，导入进行中各项读数仍来自同一时刻。
///
/// `plugin_id` 为 `None` 时统计全部插件，否则两个范围都只统计该插件。
/// 各语句都只按 `daily_rollup` 主键首列 `day` 的范围读取（插件条件在范围内逐行过滤），
/// 不访问 `usage_events`；读取的行数以两个范围内的维度组合数为上界。
pub fn query_overview_report(
    connection: &Connection,
    range: DateRange,
    previous: DateRange,
    plugin_id: Option<&str>,
) -> Result<OverviewReport, StoreError> {
    let transaction = connection.unchecked_transaction()?;
    Ok(OverviewReport {
        summary: query_overview(&transaction, range, plugin_id)?,
        unpriced: query_unpriced_groups(&transaction, range, plugin_id)?,
        previous: query_usage_totals(&transaction, previous, plugin_id)?,
        previous_unpriced: query_unpriced_groups(&transaction, previous, plugin_id)?.total,
    })
}

fn query_unpriced_groups(
    connection: &Connection,
    range: DateRange,
    plugin_id: Option<&str>,
) -> Result<OverviewUnpriced, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT plugin_id, model, project_id, (tier >= 1), SUM(requests)
         FROM daily_rollup
         WHERE day >= ?1 AND day <= ?2 AND status <> 0 AND (?3 IS NULL OR plugin_id = ?3)
         GROUP BY plugin_id, model, project_id, (tier >= 1)",
    )?;
    let mut rows = statement.query(params![
        range.start.to_string(),
        range.end.to_string(),
        plugin_id
    ])?;
    let mut unpriced = OverviewUnpriced::default();
    while let Some(row) = rows.next()? {
        // `daily_rollup.project_id` 用 0 表示没有项目。
        let project = Some(row.get::<_, i64>(2)?).filter(|&id| id != 0);
        let high_tier: bool = row.get(3)?;
        let requests = u64::try_from(row.get::<_, i64>(4)?)
            .map_err(|_| StoreError::InvalidStoredValue("requests"))?;
        unpriced.total = unpriced
            .total
            .checked_add(requests)
            .ok_or(ModelError::Overflow)?;
        // 以下分项之和不超过总数。
        if high_tier {
            unpriced.high_tier += requests;
        }
        *unpriced.by_plugin.entry(row.get(0)?).or_default() += requests;
        *unpriced.by_model.entry(row.get(1)?).or_default() += requests;
        *unpriced.by_project.entry(project).or_default() += requests;
    }
    Ok(unpriced)
}
