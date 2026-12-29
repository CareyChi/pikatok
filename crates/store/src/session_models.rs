//! 会话表与详情使用同一筛选口径。推理 token 已含在输出中，不重复累计。

use std::collections::HashMap;

use jiff::Timestamp;
use rusqlite::{Connection, params_from_iter, types::Value};

use crate::query::{append_ledger_filters, model_usage_rows, session_usage_rows};
use crate::{LedgerFilter, ModelIdentity, StoreError};

const TOKENS: &str = "input + cache_read + cache_write_5m + cache_write_1h + output";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModel {
    pub model: String,
    /// 本模型有记录的强度中用量最大的一档；同量时优先最近的记录。
    pub effort: Option<String>,
    pub tokens: u64,
    pub requests: u64,
    pub unpriced_requests: u64,
    pub cost: crate::CurrencyTotals,
}

fn predicate(filter: &LedgerFilter) -> (String, Vec<Value>) {
    let mut conditions = Vec::new();
    let mut values = Vec::new();
    append_ledger_filters(filter, &mut conditions, &mut values);
    let clause = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    (clause, values)
}

fn list_filters_only(filter: &LedgerFilter) -> bool {
    filter.model.is_none()
        && filter.models.is_none()
        && filter.model_identities.is_none()
        && filter.project_id.is_none()
        && filter.session.is_none()
        && filter.session_value.is_none()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEffort {
    pub first_token: crate::FirstTokenStats,
    pub identity: ModelIdentity,
    pub effort: String,
    pub tokens: u64,
    pub last_ts: Timestamp,
}

/// 筛选范围内每个模型原名、每个已记录强度一行，按模型、用量、最近时间和强度排序。
pub fn query_model_efforts(
    db: &Connection,
    filter: &LedgerFilter,
) -> Result<Vec<ModelEffort>, StoreError> {
    let (sql, values) = if list_filters_only(filter) {
        let (source, values) = model_usage_rows(
            filter.start.unwrap_or(Timestamp::MIN).as_millisecond(),
            filter
                .end
                .map_or(Timestamp::MAX.as_millisecond() + 1, |t| t.as_millisecond()),
            filter.plugin_id.as_deref(),
            filter.status,
        );
        (format!("{source} SELECT plugin_id, provider, model, effort, SUM({TOKENS}) AS n, MAX(last_ts) AS last_ts,
                   SUM(timed_first_token_ms), SUM(first_token_requests)
            FROM model_rows WHERE effort <> '' GROUP BY plugin_id, provider, model, effort
            ORDER BY plugin_id, provider, model, n DESC, last_ts DESC, effort"), values)
    } else {
        let (clause, values) = predicate(filter);
        (format!("SELECT plugin_id, provider, model, effort, SUM({TOKENS}) AS n, MAX(ts) AS last_ts,
                   SUM(ifnull(first_token_ms,0)), COUNT(first_token_ms)
            FROM usage_events u {clause} AND effort <> ''
            GROUP BY plugin_id, provider, model, effort ORDER BY plugin_id, provider, model, n DESC, last_ts DESC, effort"), values)
    };
    let mut stmt = db.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(values))?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        result.push(ModelEffort {
            first_token: crate::FirstTokenStats::single(
                row.get(6)?,
                row.get(7)?,
                &row.get::<_, String>(0)?,
            ),
            identity: ModelIdentity {
                plugin_id: row.get(0)?,
                provider: row.get(1)?,
                model: row.get(2)?,
            },
            effort: row.get(3)?,
            tokens: row.get(4)?,
            last_ts: Timestamp::from_millisecond(row.get(5)?)?,
        });
    }
    Ok(result)
}

/// 所选会话的模型按总 token 降序，仅在展开详情时查询。两个模型同量时按原名排序。
pub fn query_session_models(
    db: &Connection,
    filter: &LedgerFilter,
) -> Result<Vec<SessionModel>, StoreError> {
    let (clause, values) = predicate(filter);
    let sql = format!(
        "WITH levels AS (
           SELECT model, effort, SUM({TOKENS}) AS n, MAX(ts) AS last_ts,
                  COUNT(*) AS requests, SUM(status <> 0) AS unpriced,
                  COALESCE(SUM(CASE WHEN currency = 'USD' THEN cost ELSE 0 END), 0) AS usd,
                  COALESCE(SUM(CASE WHEN currency = 'CNY' THEN cost ELSE 0 END), 0) AS cny
           FROM usage_events u {clause} GROUP BY model, effort
         ), ranked AS (
           SELECT model, effort, SUM(n) OVER (PARTITION BY model) AS total,
                  SUM(requests) OVER (PARTITION BY model) AS requests,
                  SUM(unpriced) OVER (PARTITION BY model) AS unpriced,
                  SUM(usd) OVER (PARTITION BY model) AS usd,
                  SUM(cny) OVER (PARTITION BY model) AS cny,
                  ROW_NUMBER() OVER (PARTITION BY model
                    ORDER BY effort IS NULL, n DESC, last_ts DESC, effort) AS rank
           FROM levels
         )
         SELECT model, effort, total, requests, unpriced, usd, cny FROM ranked WHERE rank = 1 ORDER BY total DESC, model"
    );
    Ok(db
        .prepare_cached(&sql)?
        .query_map(params_from_iter(values), |r| {
            Ok(SessionModel {
                model: r.get(0)?,
                effort: r.get(1)?,
                tokens: r.get(2)?,
                requests: r.get(3)?,
                unpriced_requests: r.get(4)?,
                cost: crate::CurrencyTotals {
                    usd_nano: r.get(5)?,
                    cny_nano: r.get(6)?,
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// 键为 (插件, 会话)，双空键表示合并的未知会话。
pub type SessionPrimaryModels = HashMap<(Option<String>, Option<String>), String>;

/// 侧栏一次查出所有会话的主模型，避免每行一次查询。常用日期/插件/计价筛选复用小时汇总。
pub fn query_session_primary_models(
    db: &Connection,
    filter: &LedgerFilter,
) -> Result<SessionPrimaryModels, StoreError> {
    let (source, values) = if list_filters_only(filter) {
        let (rows, values) = session_usage_rows(
            filter.start.unwrap_or(Timestamp::MIN).as_millisecond(),
            filter
                .end
                .map_or(Timestamp::MAX.as_millisecond() + 1, |t| t.as_millisecond()),
            filter.plugin_id.as_deref(),
            filter.status,
        );
        (
            format!(
                "{rows}, per_model AS (SELECT plugin_id, session, model, SUM({TOKENS}) n FROM session_rows GROUP BY plugin_id,session, model)"
            ),
            values,
        )
    } else {
        let (clause, values) = predicate(filter);
        (
            format!(
                "WITH per_model(plugin_id,session,model,n) AS (SELECT CASE WHEN session IS NOT NULL THEN plugin_id END AS p, session, model, SUM({TOKENS}) n FROM usage_events u {clause} GROUP BY p,session, model)"
            ),
            values,
        )
    };
    let sql = format!("{source}, ranked AS (
          SELECT plugin_id,session, model, ROW_NUMBER() OVER (PARTITION BY plugin_id,session ORDER BY n DESC, model) rank
          FROM per_model)
        SELECT plugin_id, session, model FROM ranked WHERE rank = 1");
    Ok(db
        .prepare_cached(&sql)?
        .query_map(params_from_iter(values), |r| {
            Ok(((r.get(0)?, r.get(1)?), r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LedgerStatusFilter;
    use rusqlite::params;

    #[test]
    fn model_ranks_match_sidebar_across_null_sessions_filters_and_hour_edges() {
        let db = Connection::open_in_memory().unwrap();
        for migration in crate::MIGRATIONS {
            db.execute_batch(migration).unwrap();
        }
        db.execute_batch("INSERT INTO files (id,plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at)
                          VALUES (1,'fictional','demo','fictional.jsonl','key',0,0,0,0,0,0)").unwrap();
        let mut next = 0;
        let mut add = |s: Option<&str>,
                       m: &str,
                       e: Option<&str>,
                       ts: i64,
                       n: i64,
                       unpriced: bool| {
            next += 1;
            db.execute("INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,effort,session,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,cost,currency)
             VALUES ('fictional',1,?1,?2,?3,?4,?5,0,0,?6,1,2,3,4,4,?7,?8,?9)",
             params![next,ts,m,e,s,n,unpriced,(!unpriced).then_some(n),(!unpriced).then_some(if n == 30 { "CNY" } else { "USD" })]).unwrap();
        };
        add(Some("s"), "a", Some("low"), 1, 500, false); // 范围之前
        add(Some("s"), "a", Some("low"), 1_000, 20, false);
        add(Some("s"), "a", Some("high"), 3_600_000, 40, true);
        add(Some("s"), "a", None, 7_200_010, 30, false);
        add(Some("s"), "b", Some("medium"), 8_000_000, 100, true);
        add(Some("s"), "a", Some("mid"), 8_100_000, 500, false); // 恰在右端
        add(None, "c", None, 3_600_000, 1, false);
        add(Some("T"), "z", None, 4_000_000, 2, false);
        add(Some("T"), "d", None, 4_100_000, 2, false);
        let base = LedgerFilter {
            start: Some(Timestamp::from_millisecond(1_000).unwrap()),
            end: Some(Timestamp::from_millisecond(8_100_000).unwrap()),
            plugin_id: Some("fictional".into()),
            ..Default::default()
        };
        let fetch = |f: &LedgerFilter| query_session_models(&db, f).unwrap();
        let scope = |s: Option<&str>, f: &LedgerFilter| LedgerFilter {
            session_value: Some(s.map(String::from)),
            ..f.clone()
        };
        let models = fetch(&scope(Some("s"), &base));
        assert_eq!(
            models,
            [
                SessionModel {
                    model: "a".into(),
                    effort: Some("high".into()),
                    tokens: 120,
                    requests: 3,
                    unpriced_requests: 1,
                    cost: crate::CurrencyTotals {
                        usd_nano: 20,
                        cny_nano: 30
                    }
                },
                SessionModel {
                    model: "b".into(),
                    effort: Some("medium".into()),
                    tokens: 110,
                    requests: 1,
                    unpriced_requests: 1,
                    cost: crate::CurrencyTotals::default()
                }
            ]
        );
        let tz = jiff::tz::TimeZone::UTC;
        let range =
            crate::UsageRange::between(base.start.unwrap(), base.end.unwrap(), &tz).unwrap();
        let groups = crate::query_usage_groups(
            &db,
            crate::UsageDimension::Session,
            range,
            &tz,
            Some("fictional"),
            LedgerStatusFilter::All,
        )
        .unwrap();
        let group = groups
            .iter()
            .find(|g| g.key == crate::UsageGroupKey::Session(Some("s".into())))
            .unwrap();
        assert_eq!(
            models.iter().map(|m| m.requests).sum::<u64>(),
            group.totals.requests
        );
        assert_eq!(
            models.iter().map(|m| m.unpriced_requests).sum::<u64>(),
            group.unpriced_requests
        );
        assert_eq!(
            models.iter().map(|m| m.cost.usd_nano).sum::<i64>(),
            group.totals.cost.usd_nano
        );
        assert_eq!(
            models.iter().map(|m| m.cost.cny_nano).sum::<i64>(),
            group.totals.cost.cny_nano
        );
        for filter in [
            base.clone(),
            LedgerFilter {
                status: LedgerStatusFilter::Unpriced,
                ..base.clone()
            },
            LedgerFilter {
                models: Some(vec!["a".into(), "d".into()]),
                ..base.clone()
            },
            LedgerFilter::default(),
        ] {
            let sidebar = query_session_primary_models(&db, &filter).unwrap();
            for key in [None, Some("s"), Some("T")] {
                assert_eq!(
                    sidebar.get(&(key.map(|_| "fictional".to_owned()), key.map(String::from))),
                    fetch(&scope(key, &filter)).first().map(|m| &m.model)
                );
            }
        }
        assert_eq!(fetch(&scope(None, &base))[0].effort, None);
        assert_eq!(
            query_session_primary_models(&db, &base).unwrap()
                [&(Some("fictional".into()), Some("T".into()))],
            "d"
        );
    }
}
