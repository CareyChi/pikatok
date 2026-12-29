//! 账本模型以插件、可空服务商和原始模型名区分。整小时取 model_hours，仅两端部分小时读请求。

use super::{
    Connection, CurrencyTotals, LedgerStatusFilter, SqlValue, StoreError, TimeZone, Timestamp,
    UsageGroup, UsageGroupKey, UsageRange, UsageTotals, hour_ranges, params_from_iter, push_param,
    read_tokens,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelIdentity {
    pub plugin_id: String,
    pub provider: Option<String>,
    pub model: String,
}

/// 两类来源提供相同的列；先合并不相交的时间片，再由各调用方按所需粒度聚合。
pub(crate) fn model_usage_rows(
    start: i64,
    end: i64,
    plugin: Option<&str>,
    status: LedgerStatusFilter,
) -> (String, Vec<SqlValue>) {
    let [full, left, right] = hour_ranges(start, end);
    let mut values = Vec::new();
    let plugin = plugin.map(|p| push_param(&mut values, SqlValue::Text(p.into())));
    let where_clause = |values: &mut Vec<SqlValue>, key, range: std::ops::Range<i64>, unpriced| {
        let a = push_param(values, range.start.into());
        let b = push_param(values, range.end.into());
        let mut cond = format!("{key} >= {a} AND {key} < {b}");
        if let Some(p) = &plugin {
            cond.push_str(&format!(" AND plugin_id = {p}"));
        }
        if status == LedgerStatusFilter::Unpriced {
            cond.push_str(unpriced);
        }
        cond
    };
    let mut parts = Vec::new();
    if !full.is_empty() {
        let cond = where_clause(&mut values, "bucket", full, " AND unpriced = 1");
        parts.push(format!(
            "SELECT plugin_id, CASE WHEN provider_known THEN provider END, model, effort, unpriced,
                    currency, requests, input, cache_read, cache_write_5m, cache_write_1h, output,
                    reasoning, cost, last_ts, timed_output, timed_duration_ms,
                    timed_first_token_ms, first_token_requests FROM model_hours WHERE {cond}"
        ));
    }
    for edge in [left, right].into_iter().filter(|r| !r.is_empty()) {
        let cond = where_clause(&mut values, "ts", edge, " AND status <> 0");
        parts.push(format!(
            "SELECT plugin_id, provider, model, ifnull(effort,''), status <> 0, ifnull(currency,''),
                    1, input, cache_read, cache_write_5m, cache_write_1h, output, reasoning, ifnull(cost,0), ts,
                    CASE WHEN duration_ms > 0 THEN output ELSE 0 END,
                    CASE WHEN duration_ms > 0 THEN duration_ms ELSE 0 END, ifnull(first_token_ms,0),
                    first_token_ms IS NOT NULL FROM usage_events WHERE {cond}"
        ));
    }
    if parts.is_empty() {
        parts.push("SELECT NULL,NULL,'','',0,'',0,0,0,0,0,0,0,0,0,0,0,0,0 WHERE 0".into());
        values.clear();
    }
    (
        format!(
            "WITH model_rows(plugin_id,provider,model,effort,unpriced,currency,requests,input,
                 cache_read,cache_write_5m,cache_write_1h,output,reasoning,cost,last_ts,timed_output,
                 timed_duration_ms,timed_first_token_ms,first_token_requests) AS ({})", parts.join(" UNION ALL ")
        ),
        values,
    )
}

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
    let (source, values) =
        model_usage_rows(start.as_millisecond(), end.as_millisecond(), plugin, status);
    let sql = format!(
        "{source} SELECT plugin_id,provider,model,SUM(requests),
            SUM(input),SUM(cache_read),SUM(cache_write_5m),SUM(cache_write_1h),SUM(output),SUM(reasoning),
            SUM(CASE WHEN currency='USD' THEN cost ELSE 0 END),SUM(CASE WHEN currency='CNY' THEN cost ELSE 0 END),
            SUM(CASE WHEN unpriced THEN requests ELSE 0 END),MAX(last_ts),SUM(timed_output),SUM(timed_duration_ms),
            SUM(timed_first_token_ms),SUM(first_token_requests)
         FROM model_rows GROUP BY plugin_id,provider,model"
    );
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
            first_token: super::FirstTokenStats::single(
                row.get(16)?,
                row.get(17)?,
                &identity.plugin_id,
            ),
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
