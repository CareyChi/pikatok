//! 概览订阅额度块的数据（ui.md §4.2）。不依赖界面类型，不随时间范围与软件选择变化。

use jiff::{Timestamp, Zoned};
use store::QuotaSnapshot;

use crate::bridge::panel_quota::{AccountData, quota_groups, remaining_ppm, window_expired};
use crate::settings::QuotaOrder;

/// 5 小时与每周两个通用窗口的时长（分钟）及其按时长生成的标签。
/// 额度引擎只在清单未给标签时生成这种标签，带其他标签的是分模型等专用窗口。
const FIVE_HOUR: (u32, &str) = (300, "5h");
const WEEKLY: (u32, &str) = (10_080, "7d");

/// 进度条颜色档，对应 `level-*`（ui.md §2.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaLevel {
    /// 剩余不低于 75%。
    High,
    /// 剩余 50% 至不足 75%。
    Mid,
    /// 剩余 25% 至不足 50%。
    Warn,
    /// 剩余不足 25%。
    Low,
}

impl QuotaLevel {
    fn of(remaining_ppm: u32) -> Self {
        match remaining_ppm {
            750_000.. => Self::High,
            500_000.. => Self::Mid,
            250_000.. => Self::Warn,
            _ => Self::Low,
        }
    }
}

/// 一个窗口的进度条。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaBar {
    /// 剩余比例（`0..=1_000_000`），即填充长度。
    pub remaining_ppm: u32,
    /// 周期与剩余百分比，如 `5h 62%`、`周 71%`。
    pub title: String,
    pub level: QuotaLevel,
    /// 刷新倒计时；没有重置时间或已过期时为 `None`。
    pub countdown: Option<String>,
    /// 已过重置时间、尚无新数据，填充用 `text-dim`。
    pub expired: bool,
}

/// 一个订阅账户行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaBlockRow {
    pub plugin_id: String,
    /// 字母标文字与分类板颜色序号，与电量面板一致。
    pub badge: String,
    pub color_index: i32,
    pub name: String,
    /// 没有套餐信息时为空。
    pub plan: String,
    pub five_hour: Option<QuotaBar>,
    pub weekly: Option<QuotaBar>,
    /// 账户查询出错的原因短语；有值时整行变灰。
    pub error: Option<String>,
}

/// 订阅额度块。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuotaBlock {
    /// 是否有启用的额度账户（与电量面板同一口径）；没有时块内只放“添加账户”按钮。
    pub has_accounts: bool,
    /// 有通用窗口的账户，顺序同电量面板；`has_accounts` 为真而本列表为空时显示 `—`。
    pub rows: Vec<QuotaBlockRow>,
}

/// 由 `panel_quota::load_accounts` 读出的账户组装订阅额度块。
pub fn quota_block(accounts: &[AccountData], now: &Zoned, order: QuotaOrder) -> QuotaBlock {
    let at = now.timestamp();
    let rows = quota_groups(accounts, now, order)
        .into_iter()
        .filter_map(|group| {
            let data = accounts
                .iter()
                .find(|data| data.account.id == group.account_id)?;
            let five_hour = bar(&data.snapshots, FIVE_HOUR, at)
                .map(|bar| bar.build(|percent| crate::tr!("5h {}%", percent), at));
            let weekly = bar(&data.snapshots, WEEKLY, at)
                .map(|bar| bar.build(|percent| crate::tr!("周 {}%", percent), at));
            if five_hour.is_none() && weekly.is_none() {
                return None;
            }
            Some(QuotaBlockRow {
                plugin_id: data.account.plugin_id.clone(),
                badge: group.badge,
                color_index: group.color_index,
                name: group.name,
                plan: group.plan,
                five_hour,
                weekly,
                error: Some(group.error).filter(|error| !error.is_empty()),
            })
        })
        .collect();
    QuotaBlock {
        has_accounts: !accounts.is_empty(),
        rows,
    }
}

/// 选中的窗口快照与其已用比例。
struct Selected<'a> {
    snapshot: &'a QuotaSnapshot,
    used_ppm: u32,
}

/// 取某一时长的通用窗口。同一时长有多个项目时（来源改过项目标识后旧快照仍在），
/// 取未过期且最新写入的一个。
fn bar<'a>(
    snapshots: &'a [QuotaSnapshot],
    (minutes, label): (u32, &str),
    now: Timestamp,
) -> Option<Selected<'a>> {
    snapshots
        .iter()
        .filter(|snapshot| {
            snapshot.window_minutes == Some(minutes) && snapshot.label.as_deref() == Some(label)
        })
        .filter_map(|snapshot| {
            Some(Selected {
                used_ppm: snapshot.used_ppm?,
                snapshot,
            })
        })
        .max_by_key(|selected| {
            (
                !window_expired(selected.snapshot, now),
                selected.snapshot.at,
            )
        })
}

impl Selected<'_> {
    fn build(self, title: impl FnOnce(u32) -> String, now: Timestamp) -> QuotaBar {
        let remaining = remaining_ppm(self.used_ppm);
        let expired = window_expired(self.snapshot, now);
        QuotaBar {
            remaining_ppm: remaining,
            // 百分比向下取整，不高报剩余量；颜色档用未取整的值。
            title: title(remaining / 10_000),
            level: QuotaLevel::of(remaining),
            countdown: self
                .snapshot
                .resets_at
                .filter(|_| !expired)
                .map(|reset| countdown(reset, now)),
            expired,
        }
    }
}

/// 距 `reset`（晚于 `now`）的倒计时：分钟向上取整，省略为零的高位单位。
fn countdown(reset: Timestamp, now: Timestamp) -> String {
    let left = reset.duration_since(now);
    let seconds = left.as_secs() + i64::from(left.subsec_nanos() > 0);
    let total = (seconds + 59) / 60;
    let (days, hours, minutes) = (total / 1_440, total / 60 % 24, total % 60);
    if days > 0 {
        crate::tr!("{}d {}h {}min 后刷新", days, hours, minutes)
    } else if hours > 0 {
        crate::tr!("{}h {}min 后刷新", hours, minutes)
    } else {
        crate::tr!("{}min 后刷新", minutes)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use jiff::{SignedDuration, civil::date, tz::TimeZone};
    use model::{Account, QuotaErrorKind, Unit};
    use store::QuotaState;

    use super::*;
    use crate::bridge::main_window::plugin_meta::PluginMeta;

    fn now() -> Zoned {
        date(2026, 12, 7)
            .at(12, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap()
    }

    fn after(seconds: i64) -> Timestamp {
        now().timestamp() + SignedDuration::from_secs(seconds)
    }

    fn window(item: &str, label: &str, minutes: u32, used_ppm: u32) -> QuotaSnapshot {
        QuotaSnapshot {
            item: item.into(),
            at: after(-600),
            label: Some(label.into()),
            used_ppm: Some(used_ppm),
            used: None,
            limit: None,
            unit: Unit::Percent,
            window_minutes: Some(minutes),
            resets_at: Some(after(3_600)),
            amount: None,
            total: None,
        }
    }

    fn account(id: i64, snapshots: Vec<QuotaSnapshot>) -> AccountData {
        AccountData {
            account: Account {
                id,
                plugin_id: "synthetic-plugin".into(),
                auto: false,
                label: format!("示例账户 {id}"),
                inputs: BTreeMap::new(),
                secret_refs: BTreeMap::new(),
                refresh_secs: None,
                enabled: true,
                sort: i32::try_from(id).unwrap(),
            },
            meta: PluginMeta {
                name: "示例插件".into(),
                badge: "AA".into(),
            },
            state: Some(QuotaState {
                plan: Some("示例套餐".into()),
                fetched_at: Some(after(-300)),
                error_kind: None,
                error_message: None,
                error_at: None,
            }),
            snapshots,
            days_left: BTreeMap::new(),
        }
    }

    #[test]
    fn only_general_windows_are_listed_in_panel_order() {
        let accounts = [
            // 只有分模型周窗口与其他时长的窗口：不出现。
            account(
                1,
                vec![
                    window("model", "Example", 10_080, 990_000),
                    window("day", "1d", 1_440, 990_000),
                ],
            ),
            account(2, vec![window("7d", "7d", 10_080, 100_000)]),
            // 分模型窗口不进条，但按电量面板口径参与排序。
            account(
                3,
                vec![
                    window("5h", "5h", 300, 200_000),
                    window("7d", "7d", 10_080, 300_000),
                    window("model", "Example", 10_080, 950_000),
                ],
            ),
        ];

        let block = quota_block(&accounts, &now(), QuotaOrder::Remaining);
        assert!(block.has_accounts);
        let names: Vec<_> = block.rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["示例账户 3", "示例账户 2"]);
        let first = &block.rows[0];
        assert_eq!(first.plugin_id, "synthetic-plugin");
        assert_eq!(first.plan, "示例套餐");
        assert_eq!(first.error, None);
        assert_eq!(first.five_hour.as_ref().unwrap().title, "5h 80%");
        assert_eq!(first.weekly.as_ref().unwrap().title, "周 70%");
        assert_eq!(block.rows[1].five_hour, None);
        assert_eq!(block.rows[1].weekly.as_ref().unwrap().title, "周 90%");

        let manual = quota_block(&accounts, &now(), QuotaOrder::Manual);
        assert_eq!(manual.rows[0].name, "示例账户 2");
    }

    #[test]
    fn no_accounts_differs_from_no_general_windows() {
        assert_eq!(
            quota_block(&[], &now(), QuotaOrder::Remaining),
            QuotaBlock::default()
        );
        let block = quota_block(&[account(1, Vec::new())], &now(), QuotaOrder::Remaining);
        assert!(block.has_accounts);
        assert!(block.rows.is_empty());
    }

    #[test]
    fn level_uses_unrounded_remaining() {
        for (used, level, title) in [
            (0, QuotaLevel::High, "5h 100%"),
            (250_000, QuotaLevel::High, "5h 75%"),
            (250_001, QuotaLevel::Mid, "5h 74%"),
            (500_000, QuotaLevel::Mid, "5h 50%"),
            (500_001, QuotaLevel::Warn, "5h 49%"),
            (750_000, QuotaLevel::Warn, "5h 25%"),
            (750_001, QuotaLevel::Low, "5h 24%"),
            (1_200_000, QuotaLevel::Low, "5h 0%"),
        ] {
            let accounts = [account(1, vec![window("5h", "5h", 300, used)])];
            let block = quota_block(&accounts, &now(), QuotaOrder::Remaining);
            let bar = block.rows[0].five_hour.as_ref().unwrap();
            assert_eq!((bar.level, bar.title.as_str()), (level, title), "{used}");
        }
    }

    #[test]
    fn countdown_omits_leading_zero_units_and_rounds_minutes_up() {
        for (seconds, text) in [
            (1, "1min 后刷新"),
            (30 * 60, "30min 后刷新"),
            (59 * 60 + 1, "1h 0min 后刷新"),
            (2 * 3_600 + 30 * 60, "2h 30min 后刷新"),
            (86_400, "1d 0h 0min 后刷新"),
            (5 * 86_400 + 2 * 3_600 + 29 * 60 + 1, "5d 2h 30min 后刷新"),
        ] {
            assert_eq!(countdown(after(seconds), now().timestamp()), text);
        }
    }

    #[test]
    fn expired_and_missing_reset_have_no_countdown_and_errors_are_kept() {
        let mut expired = window("5h", "5h", 300, 400_000);
        expired.resets_at = Some(after(0));
        let mut open_ended = window("7d", "7d", 10_080, 400_000);
        open_ended.resets_at = None;
        let mut data = account(1, vec![expired, open_ended]);
        data.state.as_mut().unwrap().error_kind = Some(QuotaErrorKind::CredentialExpired);

        let row = quota_block(&[data], &now(), QuotaOrder::Remaining)
            .rows
            .remove(0);
        let five_hour = row.five_hour.unwrap();
        assert!(five_hour.expired);
        assert_eq!(five_hour.countdown, None);
        let weekly = row.weekly.unwrap();
        assert!(!weekly.expired);
        assert_eq!(weekly.countdown, None);
        assert_eq!(row.error.as_deref(), Some("凭据已过期"));
    }

    #[test]
    fn newest_live_snapshot_wins_for_one_duration() {
        let mut old = window("primary", "7d", 10_080, 100_000);
        old.at = after(-60);
        old.resets_at = Some(after(-30));
        let current = window("secondary", "7d", 10_080, 600_000);
        let accounts = [account(1, vec![old, current])];

        let block = quota_block(&accounts, &now(), QuotaOrder::Remaining);
        assert_eq!(block.rows[0].weekly.as_ref().unwrap().title, "周 40%");
    }
}
