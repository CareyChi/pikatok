//! 配置、切换记录，以及请求到配置的归属。

use std::collections::BTreeMap;

use jiff::Timestamp;
use model::{Profile, SwitchLogEntry};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::StoreError;

/// 按排序值和配置 id 读取全部配置。
pub fn query_profiles(connection: &Connection) -> Result<Vec<Profile>, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT id, target, name, base_url, secret_ref, models, extra, multiplier_ppm, sort
         FROM profiles ORDER BY sort, id",
    )?;
    let mut rows = statement.query([])?;
    let mut profiles = Vec::new();
    while let Some(row) = rows.next()? {
        profiles.push(Profile {
            id: row.get(0)?,
            target: row.get(1)?,
            name: row.get(2)?,
            base_url: row.get(3)?,
            secret_ref: row.get(4)?,
            models: serde_json::from_str(&row.get::<_, String>(5)?)?,
            extra: serde_json::from_str(&row.get::<_, String>(6)?)?,
            multiplier_ppm: row.get(7)?,
            sort: row.get(8)?,
        });
    }
    Ok(profiles)
}

/// 读取某目标最后追加的一条切换记录；按写入顺序，不受系统时钟回拨影响。
pub fn query_latest_switch(
    connection: &Connection,
    target: &str,
) -> Result<Option<SwitchLogEntry>, StoreError> {
    let row = connection
        .query_row(
            "SELECT profile_id, ts, hash_before, hash_after, written_keys
             FROM switch_log WHERE target = ?1 ORDER BY id DESC LIMIT 1",
            [target],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    row.map(|(profile_id, ts, hash_before, hash_after, written_keys)| {
        Ok(SwitchLogEntry {
            target: target.to_owned(),
            profile_id,
            ts: Timestamp::from_millisecond(ts)?,
            hash_before,
            hash_after,
            written_keys: serde_json::from_str(&written_keys)?,
        })
    })
    .transpose()
}

/// 请求按发生时刻归属配置所需的切换时间线。
#[derive(Debug, Clone, Default)]
pub struct ProfileAttribution {
    profiles: BTreeMap<i64, Profile>,
    /// 插件 id 到按时间升序的（毫秒时间, 配置 id）。
    timelines: BTreeMap<String, Vec<(i64, Option<i64>)>>,
}

impl ProfileAttribution {
    /// 返回该插件的请求在 `ts` 时生效的配置；切换时刻本身归属新配置。
    ///
    /// 以下情况为 `None`（未知配置）：插件没有对应目标、请求早于首次切换、
    /// 当时最后一条记录是外部修改、配置已删除。
    pub fn profile_at(&self, plugin_id: &str, ts: Timestamp) -> Option<&Profile> {
        let timeline = self.timelines.get(plugin_id)?;
        let after = timeline.partition_point(|(at, _)| *at <= ts.as_millisecond());
        let (_, profile_id) = timeline[..after].last()?;
        self.profiles.get(&(*profile_id)?)
    }
}

/// 读取归属时间线。`targets` 为（目标, 插件 id）对应，由调用方提供。
pub fn query_profile_attribution(
    connection: &Connection,
    targets: &[(&str, &str)],
) -> Result<ProfileAttribution, StoreError> {
    let mut statement = connection.prepare_cached(
        "SELECT ts, profile_id FROM switch_log WHERE target = ?1 ORDER BY ts, id",
    )?;
    let mut timelines = BTreeMap::new();
    for &(target, plugin_id) in targets {
        let timeline = statement
            .query_map([target], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        timelines.insert(plugin_id.to_owned(), timeline);
    }
    let profiles = query_profiles(connection)?
        .into_iter()
        .map(|profile| (profile.id, profile))
        .collect();
    Ok(ProfileAttribution {
        profiles,
        timelines,
    })
}

/// id 为 0 时新建；否则更新，目标不可更改。
pub(crate) fn save_profile(
    connection: &mut Connection,
    profile: &Profile,
) -> Result<i64, StoreError> {
    let models = serde_json::to_string(&profile.models)?;
    let extra = serde_json::to_string(&profile.extra)?;
    let sql = if profile.id == 0 {
        "INSERT INTO profiles
         (name, base_url, secret_ref, models, extra, multiplier_ppm, sort, target, id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULLIF(?9, 0)) RETURNING id"
    } else {
        "UPDATE profiles
         SET name = ?1, base_url = ?2, secret_ref = ?3, models = ?4, extra = ?5,
             multiplier_ppm = ?6, sort = ?7
         WHERE target = ?8 AND id = ?9 RETURNING id"
    };
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let id = transaction.query_row(
        sql,
        params![
            profile.name,
            profile.base_url,
            profile.secret_ref,
            models,
            extra,
            profile.multiplier_ppm,
            profile.sort,
            profile.target,
            profile.id,
        ],
        |row| row.get(0),
    )?;
    transaction.commit()?;
    Ok(id)
}

pub(crate) fn delete_profile(connection: &Connection, id: i64) -> Result<(), StoreError> {
    connection.execute("DELETE FROM profiles WHERE id = ?1", [id])?;
    Ok(())
}

pub(crate) fn append_switch_log(
    connection: &Connection,
    entry: &SwitchLogEntry,
) -> Result<(), StoreError> {
    connection.execute(
        "INSERT INTO switch_log
         (target, profile_id, ts, hash_before, hash_after, written_keys)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            entry.target,
            entry.profile_id,
            entry.ts.as_millisecond(),
            entry.hash_before,
            entry.hash_after,
            serde_json::to_string(&entry.written_keys)?,
        ],
    )?;
    Ok(())
}
