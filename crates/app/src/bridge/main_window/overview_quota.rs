//! 概览订阅额度块的数据（ui.md §4.4）。不依赖界面类型，不随时间范围与软件选择变化。

use jiff::{Timestamp, Zoned};
use store::QuotaSnapshot;

use crate::bridge::panel_quota::{
    AccountData, Tone, amount_text, quota_groups, remaining_ppm, window_expired, window_label,
};
use crate::rates::ExchangeRates;
use crate::settings::{Currency, QuotaOrder};

/// 5 小时与每周两个通用窗口的时长（分钟）及其按时长生成的标签。
/// 额度引擎只在清单未给标签时生成这种标签，带其他标签的是分模型等专用窗口。
const FIVE_HOUR: (u32, &str) = (300, "5h");
const WEEKLY: (u32, &str) = (10_080, "7d");

/// 满额比例。
const FULL_PPM: u32 = 1_000_000;
/// 剩余不足 10% 用 `low` 色；与电量面板的 LOW_PPM 同值。
const LOW_PPM: u32 = 100_000;
/// 额度条的分块数：每块代表 25%（ui.md §4.4）。
const SEGMENTS: usize = 4;
/// 一个分块的比例。
const SEGMENT_PPM: u32 = FULL_PPM / SEGMENTS as u32;
/// 额度条四档的边界（ui.md §4.4）：剩余 ≥ 75% 为 ok、≥ 50% 为 tier-mid、≥ 25% 为 ahead、其余 low。
const TIER_OK_PPM: u32 = FULL_PPM * 3 / 4;
const TIER_MID_PPM: u32 = FULL_PPM / 2;
const TIER_AHEAD_PPM: u32 = FULL_PPM / 4;

/// 额度条填充色的四档，按剩余比例分（ui.md §4.4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaTier {
    /// 剩余 ≥ 75%，用 ok 色。
    Ok,
    /// 剩余 ≥ 50%，用 tier-mid 色。
    Mid,
    /// 剩余 ≥ 25%，用 ahead 色。
    Ahead,
    /// 剩余 < 25%，用 low 色。
    Low,
}

/// 一个窗口的额度数据。节奏刻度的口径与电量面板一致；额度条按剩余比例分四档。
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaWindow {
    /// 周期，如 `5小时`、`周`。
    pub label: String,
    /// 剩余百分比，如 `62%`；只用于读屏。
    pub percent: String,
    /// 刷新倒计时；没有重置时间或已过期时为 `None`。
    pub countdown: Option<String>,
    /// 4 个分块各自的点亮比例，左起点亮。
    pub fills: Vec<f32>,
    /// 额度条填充色的档位，按剩余比例分档。
    pub tier: QuotaTier,
    /// 颜色档位；回满时间已过的窗口为 `Stale`，额度条用 text-dim。
    pub tone: Tone,
    /// 窗口剩余时间比例；没有重置时间或已过期时为 `None`。
    pub tick: Option<f32>,
}

/// 一个订阅账户组。
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBlockRow {
    pub account_id: i64,
    pub plugin_id: String,
    pub badge_plugin: String,
    /// 字母标文字与分类板颜色序号，与电量面板一致。
    pub badge: String,
    pub color_index: i32,
    pub name: String,
    pub account_name: String,
    /// 无窗口时的多币种余额、固定错误或空占位。
    pub summary: String,
    /// 没有套餐信息时为空。
    pub plan: String,
    pub five_hour: Option<QuotaWindow>,
    pub weekly: Option<QuotaWindow>,
    /// 账户查询出错的原因短语；有值时整组变灰。
    pub error: Option<String>,
}

/// 订阅额度块。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuotaBlock {
    /// 是否有启用的额度账户（与电量面板同一口径）；没有时块内只放“添加账户”按钮。
    pub has_accounts: bool,
    /// 启用账户的可见分组，顺序同电量面板；`has_accounts` 为真而本列表为空时显示 `—`。
    pub rows: Vec<QuotaBlockRow>,
}

/// 由 `panel_quota::load_accounts` 读出的账户组装订阅额度块。
pub fn quota_block(
    accounts: &[AccountData],
    now: &Zoned,
    order: QuotaOrder,
    money: Option<(Currency, Option<ExchangeRates>)>,
) -> QuotaBlock {
    let at = now.timestamp();
    let rows = quota_groups(accounts, now, order)
        .into_iter()
        .filter_map(|group| {
            let data = accounts
                .iter()
                .find(|data| data.account.id == group.account_id)?;
            let key = group.window_group.as_deref();
            let mut first = bar(&data.snapshots, key, FIVE_HOUR, at);
            let mut second = bar(&data.snapshots, key, WEEKLY, at);
            // 同一组只在没有通用窗口时才展示其他窗口。快照按报告顺序读取。
            if first.is_none() && second.is_none() {
                let mut other = data.snapshots.iter().filter_map(|snapshot| {
                    (snapshot.group.as_deref() == key).then_some(Selected {
                        used_ppm: snapshot.used_ppm?,
                        snapshot,
                    })
                });
                first = other.next();
                second = other.next();
            }
            let summary = if first.is_none() && second.is_none() {
                let amounts: Vec<_> = data
                    .snapshots
                    .iter()
                    .filter(|snapshot| snapshot.group.as_deref() == key)
                    .filter_map(|snapshot| {
                        Some(amount_text(snapshot.amount?, snapshot.unit, money))
                    })
                    .collect();
                if !amounts.is_empty() {
                    amounts.join(" · ")
                } else if group.error.is_empty() {
                    crate::bridge::panel::PANEL_EMPTY_VALUE.to_owned()
                } else {
                    group.error.clone()
                }
            } else {
                String::new()
            };
            Some(QuotaBlockRow {
                account_id: group.account_id,
                plugin_id: data.account.plugin_id.clone(),
                badge_plugin: group.badge_plugin,
                badge: group.badge,
                color_index: group.color_index,
                name: group.name,
                account_name: data.account.label.clone(),
                summary,
                plan: group.plan,
                five_hour: first.map(|selected| selected.build(at)),
                weekly: second.map(|selected| selected.build(at)),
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
    group: Option<&str>,
    (minutes, label): (u32, &str),
    now: Timestamp,
) -> Option<Selected<'a>> {
    snapshots
        .iter()
        .filter(|snapshot| {
            snapshot.group.as_deref() == group
                && snapshot.window_minutes == Some(minutes)
                && snapshot.label.as_deref() == Some(label)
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
    fn build(self, now: Timestamp) -> QuotaWindow {
        let remaining = remaining_ppm(self.used_ppm);
        let expired = window_expired(self.snapshot, now);
        // 节奏刻度的位置：窗口剩余时间比例，与电量面板同口径
        let tick = match (self.snapshot.resets_at, self.snapshot.window_minutes) {
            (Some(reset), Some(minutes)) if !expired && minutes > 0 => {
                let left = reset.duration_since(now).as_secs_f32();
                Some((left / (minutes as f32 * 60.0)).clamp(0.0, 1.0))
            }
            _ => None,
        };
        // 颜色档位：已过期最优先，其次剩余不足 10%，再次剩余少于时间剩余比例
        let tone = if expired {
            Tone::Stale
        } else if remaining < LOW_PPM {
            Tone::Low
        } else if tick.is_some_and(|tick| (remaining as f32) < tick * FULL_PPM as f32) {
            Tone::Ahead
        } else {
            Tone::Charge
        };
        QuotaWindow {
            label: window_label(self.snapshot),
            // 百分比向下取整，不高报剩余量。
            percent: format!("{}%", remaining / 10_000),
            countdown: self
                .snapshot
                .resets_at
                .filter(|_| !expired)
                .map(|reset| countdown(reset, now)),
            fills: fills(remaining),
            tier: tier(remaining),
            tone,
            tick,
        }
    }
}

/// 额度条填充色的档位：按剩余比例分四档（ui.md §4.4）。
pub(crate) fn tier(remaining_ppm: u32) -> QuotaTier {
    if remaining_ppm >= TIER_OK_PPM {
        QuotaTier::Ok
    } else if remaining_ppm >= TIER_MID_PPM {
        QuotaTier::Mid
    } else if remaining_ppm >= TIER_AHEAD_PPM {
        QuotaTier::Ahead
    } else {
        QuotaTier::Low
    }
}

/// 4 个分块各自的点亮比例，左起点亮；边界分块按比例部分填充。
pub(crate) fn fills(remaining_ppm: u32) -> Vec<f32> {
    (0..SEGMENTS)
        .map(|segment| {
            remaining_ppm
                .saturating_sub(segment as u32 * SEGMENT_PPM)
                .min(SEGMENT_PPM) as f32
                / SEGMENT_PPM as f32
        })
        .collect()
}

/// 距 `reset`（晚于 `now`）的倒计时：分钟向上取整，省略为零的高位单位。
fn countdown(reset: Timestamp, now: Timestamp) -> String {
    let left = reset.duration_since(now);
    let seconds = left.as_secs() + i64::from(left.subsec_nanos() > 0);
    let total = (seconds + 59) / 60;
    let (days, hours, minutes) = (total / 1_440, total / 60 % 24, total % 60);
    if days > 0 {
        crate::tr!("{}d {}h {}min", days, hours, minutes)
    } else if hours > 0 {
        crate::tr!("{}h {}min", hours, minutes)
    } else {
        crate::tr!("{}min", minutes)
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
            group: None,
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
            group_declarations: Vec::new(),
            all_groups_hidden: false,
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
    fn grouped_windows_remain_two_pairs_instead_of_one_latest_pair() {
        let entry = |key: &str, label: &str, minutes, used| {
            let mut value = window(&format!("{key}-{label}"), label, minutes, used);
            value.group = Some(key.into());
            value
        };
        let rows = quota_block(
            &[account(
                1,
                vec![
                    entry("甲组", "5h", 300, 100_000),
                    entry("乙组", "7d", 10_080, 700_000),
                    entry("乙组", "5h", 300, 200_000),
                    entry("甲组", "7d", 10_080, 600_000),
                    entry("专用组", "专用周额度", 10_080, 110_000),
                ],
            )],
            &now(),
            QuotaOrder::Remaining,
            None,
        )
        .rows;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].five_hour.as_ref().unwrap().label, "专用周额度");
        for (row, (name, five, week)) in rows[1..]
            .iter()
            .zip([("乙组", "80%", "30%"), ("甲组", "90%", "40%")])
        {
            assert_eq!(row.name, name);
            assert_eq!(row.five_hour.as_ref().unwrap().percent, five);
            assert_eq!(row.weekly.as_ref().unwrap().percent, week);
        }
    }

    #[test]
    fn all_accounts_are_listed_in_panel_order_with_general_windows_preferred() {
        let accounts = [
            // 无通用窗口：按报告顺序取专用窗口。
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

        let block = quota_block(&accounts, &now(), QuotaOrder::Remaining, None);
        assert!(block.has_accounts);
        let names: Vec<_> = block.rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["示例账户 1", "示例账户 3", "示例账户 2"]);
        assert_eq!(block.rows[0].five_hour.as_ref().unwrap().label, "Example");
        assert_eq!(block.rows[0].weekly.as_ref().unwrap().label, "1天");
        let first = &block.rows[1];
        assert_eq!(first.plugin_id, "synthetic-plugin");
        assert_eq!(first.plan, "示例套餐");
        assert_eq!(first.error, None);
        let five_hour = first.five_hour.as_ref().unwrap();
        assert_eq!(five_hour.label, "5小时");
        assert_eq!(five_hour.percent, "80%");
        let weekly = first.weekly.as_ref().unwrap();
        assert_eq!(weekly.label, "周");
        assert_eq!(weekly.percent, "70%");
        assert_eq!(block.rows[2].five_hour, None);
        assert_eq!(block.rows[2].weekly.as_ref().unwrap().label, "周");
        assert_eq!(block.rows[2].weekly.as_ref().unwrap().percent, "90%");

        let manual = quota_block(&accounts, &now(), QuotaOrder::Manual, None);
        assert_eq!(manual.rows[0].name, "示例账户 1");
    }

    #[test]
    fn no_accounts_differs_from_an_empty_report() {
        assert_eq!(
            quota_block(&[], &now(), QuotaOrder::Remaining, None),
            QuotaBlock::default()
        );
        let block = quota_block(
            &[account(1, Vec::new())],
            &now(),
            QuotaOrder::Remaining,
            None,
        );
        assert!(block.has_accounts);
        assert_eq!(block.rows.len(), 1);
        assert_eq!(block.rows[0].summary, "—");
        assert_eq!(block.rows[0].account_name, "示例账户 1");
    }

    #[test]
    fn balance_rows_keep_report_order_and_use_the_tray_currency_and_error_phrases() {
        let balance = |id: &str, amount: &str, unit| QuotaSnapshot {
            used_ppm: None,
            amount: Some(amount.parse().unwrap()),
            unit,
            ..window(id, id, 0, 0)
        };
        let mut funded = account(
            1,
            vec![
                balance("balance:z", "2.5", Unit::Money(model::Currency::Usd)),
                balance("balance:a", "1", Unit::Money(model::Currency::Cny)),
                balance("balance:b", "1234", Unit::Credits),
            ],
        );
        funded.state.as_mut().unwrap().error_kind = Some(QuotaErrorKind::Network);
        let mut failed = account(2, vec![]);
        failed.state.as_mut().unwrap().error_kind = Some(QuotaErrorKind::CredentialMissing);
        let mut pending = account(3, vec![]);
        pending.state = None;
        let mut hidden = account(4, vec![]);
        hidden.all_groups_hidden = true;
        let accounts = [funded, failed, pending, hidden];
        let rows = quota_block(
            &accounts,
            &now(),
            QuotaOrder::Manual,
            Some((Currency::Usd, None)),
        )
        .rows;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].account_name, "示例账户 1");
        assert_eq!(rows[0].summary, "$2.50 · ¥1.00 · 1,234 积分");
        assert_eq!(rows[0].error.as_deref(), Some("网络错误"));
        assert_eq!(rows[1].summary, "凭据缺失");
        assert_eq!(rows[1].account_name, "示例账户 2");
        assert_eq!(rows[2].summary, "—");
        assert!(rows[2].error.is_none());
    }

    #[test]
    fn first_two_special_windows_in_report_order_take_precedence_over_balance() {
        let mut open = window("z", "总额度", 0, 150_000);
        open.window_minutes = None;
        let mut entry = account(
            9,
            vec![
                open,
                window("y", "示例模型", 5_000, 600_000),
                window("a", "不展示", 900, 200_000),
                QuotaSnapshot {
                    used_ppm: None,
                    amount: Some("3".parse().unwrap()),
                    unit: Unit::Credits,
                    ..window("balance:abc", "积分", 0, 0)
                },
            ],
        );
        entry.state.as_mut().unwrap().error_kind = Some(QuotaErrorKind::Network);
        let row = quota_block(&[entry], &now(), QuotaOrder::Manual, None)
            .rows
            .remove(0);
        assert!(row.summary.is_empty());
        assert_eq!(row.error.as_deref(), Some("网络错误"));
        let first = row.five_hour.unwrap();
        assert_eq!(
            (first.label.as_str(), first.percent.as_str(), first.tick),
            ("总额度", "85%", None)
        );
        assert!(first.countdown.is_some());
        assert_eq!(row.weekly.unwrap().label, "示例模型");
    }

    #[test]
    fn percent_is_floored_and_never_overstates_remaining() {
        for (used, percent) in [
            (0, "100%"),
            (250_000, "75%"),
            (250_001, "74%"),
            (500_000, "50%"),
            (750_001, "24%"),
            (1_200_000, "0%"),
        ] {
            let accounts = [account(1, vec![window("5h", "5h", 300, used)])];
            let block = quota_block(&accounts, &now(), QuotaOrder::Remaining, None);
            let window = block.rows[0].five_hour.as_ref().unwrap();
            assert_eq!(window.percent, percent, "{used}");
        }
    }

    #[test]
    fn segments_light_up_from_the_left_with_a_partial_boundary_segment() {
        // 剩余 35%：第一段满、第二段四成，其余熄灭
        let accounts = [account(1, vec![window("5h", "5h", 300, 650_000)])];
        let block = quota_block(&accounts, &now(), QuotaOrder::Remaining, None);
        let fills = &block.rows[0].five_hour.as_ref().unwrap().fills;
        assert_eq!(fills.len(), 4);
        assert_eq!(&fills[..], &[1.0, 0.4, 0.0, 0.0]);
    }

    #[test]
    fn segments_follow_the_quarter_boundaries() {
        // 每段 25%：剩余正好落在档位边界时该段整亮
        let cases: [(u32, [f32; 4]); 5] = [
            (0, [1.0, 1.0, 1.0, 1.0]),
            (250_000, [1.0, 1.0, 1.0, 0.0]),
            (500_000, [1.0, 1.0, 0.0, 0.0]),
            (750_000, [1.0, 0.0, 0.0, 0.0]),
            (1_000_000, [0.0, 0.0, 0.0, 0.0]),
        ];
        for (used, expected) in cases {
            let accounts = [account(1, vec![window("5h", "5h", 300, used)])];
            let block = quota_block(&accounts, &now(), QuotaOrder::Remaining, None);
            let fills = &block.rows[0].five_hour.as_ref().unwrap().fills;
            assert_eq!(&fills[..], &expected[..], "{used}");
        }
    }

    #[test]
    fn tone_and_rhythm_match_the_battery_panel() {
        // 剩余 100% 为 charge，剩余 15% 快于时间为 ahead，剩余 5% 为 low
        for (used, tone) in [
            (0, Tone::Charge),
            (850_000, Tone::Ahead),
            (950_000, Tone::Low),
        ] {
            let accounts = [account(1, vec![window("5h", "5h", 300, used)])];
            let block = quota_block(&accounts, &now(), QuotaOrder::Remaining, None);
            let mine = block.rows[0].five_hour.as_ref().unwrap();
            let panel = &quota_groups(&accounts, &now(), QuotaOrder::Remaining)[0].windows[0];

            assert_eq!(mine.tone, tone, "{used}");
            assert_eq!(mine.tone, panel.tone, "{used}");
            assert_eq!(mine.label, panel.label);
            assert_eq!(mine.percent, panel.percent);
            assert_eq!(mine.tick, panel.tick, "{used}");
            // 每个分块按自身宽度（25%）点亮：点亮比例之和除以分块数才是整条的剩余比例，
            // 与电量面板的剩余比例一致
            let ratio: f32 = mine.fills.iter().sum::<f32>() / SEGMENTS as f32;
            let expected = remaining_ppm(used) as f32 / FULL_PPM as f32;
            assert!((ratio - expected).abs() < 0.001, "{used}");
        }
    }

    #[test]
    fn countdown_omits_leading_zero_units_and_rounds_minutes_up() {
        for (seconds, expected) in [
            (1, "1min"),
            (30 * 60, "30min"),
            (59 * 60 + 1, "1h 0min"),
            (2 * 3_600 + 30 * 60, "2h 30min"),
            (86_400, "1d 0h 0min"),
            (5 * 86_400 + 2 * 3_600 + 29 * 60 + 1, "5d 2h 30min"),
        ] {
            assert_eq!(countdown(after(seconds), now().timestamp()), expected);
        }
    }

    #[test]
    fn tier_follows_the_remaining_ratio_boundaries() {
        // 剩余比例的档位边界：100%、75%、50%、25%、0%
        for (used, tier) in [
            (0, QuotaTier::Ok),
            (249_999, QuotaTier::Ok),
            (250_000, QuotaTier::Ok),
            (250_001, QuotaTier::Mid),
            (499_999, QuotaTier::Mid),
            (500_000, QuotaTier::Mid),
            (500_001, QuotaTier::Ahead),
            (749_999, QuotaTier::Ahead),
            (750_000, QuotaTier::Ahead),
            (750_001, QuotaTier::Low),
            (1_000_000, QuotaTier::Low),
            // 用量超过上限时剩余为 0
            (1_200_000, QuotaTier::Low),
        ] {
            let accounts = [account(1, vec![window("5h", "5h", 300, used)])];
            let block = quota_block(&accounts, &now(), QuotaOrder::Remaining, None);
            let mine = block.rows[0].five_hour.as_ref().unwrap();
            assert_eq!(mine.tier, tier, "{used}");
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

        let row = quota_block(&[data], &now(), QuotaOrder::Remaining, None)
            .rows
            .remove(0);
        let five_hour = row.five_hour.unwrap();
        assert_eq!(five_hour.tone, Tone::Stale);
        assert_eq!(five_hour.countdown, None);
        assert_eq!(five_hour.tick, None);
        let weekly = row.weekly.unwrap();
        assert_eq!(weekly.tone, Tone::Charge);
        assert_eq!(weekly.countdown, None);
        assert_eq!(weekly.tick, None);
        assert_eq!(row.error.as_deref(), Some("凭据已过期"));
    }

    #[test]
    fn newest_live_snapshot_wins_for_one_duration() {
        let mut old = window("primary", "7d", 10_080, 100_000);
        old.at = after(-60);
        old.resets_at = Some(after(-30));
        let current = window("secondary", "7d", 10_080, 600_000);
        let accounts = [account(1, vec![old, current])];

        let block = quota_block(&accounts, &now(), QuotaOrder::Remaining, None);
        let weekly = block.rows[0].weekly.as_ref().unwrap();
        assert_eq!(weekly.label, "周");
        assert_eq!(weekly.percent, "40%");
    }
}
