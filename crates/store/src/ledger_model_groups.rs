//! 日汇总不含服务商，账本模型维度从各请求的原始身份聚合，不能从原名反推来源。

use super::{
    Connection, CurrencyTotals, LedgerFilter, LedgerStatusFilter, SqlValue, StoreError, TimeZone,
    Timestamp, UsageGroup, UsageGroupKey, UsageRange, UsageTotals, append_ledger_filters,
    params_from_iter, push_param, read_tokens,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelIdentity {
    pub plugin_id: String,
    pub provider: Option<String>,
    pub model: String,
}

/// 按时间或插件+时间索引只读范围内 N 条请求，只向上层返回 D 个完整身份（D ≤ N）。
/// 金额以原币种分开累计，最近时间在同次聚合读取，不逐组回表。
pub(super) fn query_model_groups(
    db: &Connection,
    range: UsageRange,
    tz: &TimeZone,
    plugin: Option<&str>,
    status: LedgerStatusFilter,
) -> Result<Vec<UsageGroup>, StoreError> {
    let (start, end) = range.bounds(tz)?;
    if start == end {
        return Ok(Vec::new());
    }
    let filter = LedgerFilter {
        start: Some(start),
        end: Some(end),
        plugin_id: plugin.map(str::to_owned),
        status,
        ..Default::default()
    };
    let (mut conditions, mut values) = (Vec::new(), Vec::new());
    append_ledger_filters(&filter, &mut conditions, &mut values);
    let sql = format!("SELECT u.plugin_id,u.provider,u.model,COUNT(*),
            SUM(u.input),SUM(u.cache_read),SUM(u.cache_write_5m),SUM(u.cache_write_1h),SUM(u.output),SUM(u.reasoning),
            SUM(CASE WHEN u.currency='USD' THEN u.cost ELSE 0 END),SUM(CASE WHEN u.currency='CNY' THEN u.cost ELSE 0 END),
            SUM(u.status<>0),MAX(u.ts),
            SUM(CASE WHEN u.duration_ms>0 THEN u.output ELSE 0 END),SUM(CASE WHEN u.duration_ms>0 THEN u.duration_ms ELSE 0 END)
        FROM usage_events u WHERE {} GROUP BY u.plugin_id,u.provider,u.model",conditions.join(" AND "));
    let mut statement = db.prepare_cached(&sql)?;
    let mut rows = statement.query(params_from_iter(values))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let identity = ModelIdentity {
            plugin_id: row.get(0)?,
            provider: row.get(1)?,
            model: row.get(2)?,
        };
        let tokens = read_tokens(row, 4)?;
        let mut plugin_tokens = std::collections::BTreeMap::new();
        if plugin.is_none() {
            let total = [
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
            plugin_tokens.insert(identity.plugin_id.clone(), total);
        }
        out.push(UsageGroup {
            plugin_tokens,
            key: UsageGroupKey::Model(identity),
            session_title: None,
            session_plugin: None,
            session_is_child: false,
            totals: UsageTotals {
                requests: row.get(3)?,
                tokens,
                cost: CurrencyTotals {
                    usd_nano: row.get(10)?,
                    cny_nano: row.get(11)?,
                },
            },
            unpriced_requests: row.get(12)?,
            last_ts: Timestamp::from_millisecond(row.get(13)?)?,
            timed_output: row.get(14)?,
            timed_duration_ms: row.get(15)?,
        });
    }
    Ok(out)
}

pub(super) fn append_identities(
    ids: &[ModelIdentity],
    conditions: &mut Vec<String>,
    values: &mut Vec<SqlValue>,
) {
    match ids {
        [] => conditions.push("0".into()),
        [id] => conditions.push(identity_predicate(id, values)),
        _ => {
            // 整组身份作为一张小表，不把同名原始模型、插件、服务商拆成三个独立筛选条件。
            // 文本列中的空字符串与 NULL 必须区分；整数 0 不等于任一文本服务商。
            let set = serde_json::Value::Array(
                ids.iter()
                    .map(|id| serde_json::json!([id.plugin_id, id.provider, id.model]))
                    .collect(),
            );
            let param = push_param(values, SqlValue::Text(set.to_string()));
            conditions.push(format!(
                "(u.model,u.plugin_id,ifnull(u.provider,0)) IN
                (SELECT value->>2,value->>0,ifnull(value->>1,0) FROM json_each({param}))"
            ));
        }
    }
}

/// 一元加号只禁用插件及服务商的选索引资格，值比较与 NULL 语义不变。
pub(super) fn identity_predicate(id: &ModelIdentity, values: &mut Vec<SqlValue>) -> String {
    let raw = push_param(values, SqlValue::Text(id.model.clone()));
    let plugin = push_param(values, SqlValue::Text(id.plugin_id.clone()));
    let provider = push_param(
        values,
        id.provider.clone().map_or(SqlValue::Null, SqlValue::Text),
    );
    format!("u.model = {raw} AND +u.plugin_id = {plugin} AND +u.provider IS {provider}")
}
