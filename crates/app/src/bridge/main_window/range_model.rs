//! 概览时间范围的选择与解析（ui.md §4.1；dev-ui.md U26）。

use std::collections::BTreeSet;

use jiff::{
    SignedDuration, Timestamp, ToSpan,
    civil::{Date, DateTime},
    tz::TimeZone,
};
use store::{DateRange, StoreError, UsageRange};

use crate::settings::{Overview, OverviewRange};

/// 时间范围行的选中项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeSelection {
    Today,
    Last24Hours,
    Last7Days,
    Last30Days,
    ThisMonth,
    All,
    /// 本地时间，精确到分钟；`end` 为 `None` 表示终点为现在。
    Custom {
        start: DateTime,
        end: Option<DateTime>,
    },
}

/// 一次刷新共用的选项与时刻；后台查询不得自行重新取时。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeSnapshot {
    pub selection: RangeSelection,
    pub at: Timestamp,
}

impl RangeSnapshot {
    pub fn watches(self, days: &BTreeSet<Date>) -> bool {
        match self.resolve(|| Ok(None)) {
            Ok(ResolvedRange { watched_days, .. }) => days
                .range(watched_days.start..=watched_days.end)
                .next()
                .is_some(),
            Err(_) => true,
        }
    }

    pub fn should_refresh(self, signal: &store::ChangeSignal) -> bool {
        use store::ChangeSignal;
        match signal {
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => self.watches(days),
            ChangeSignal::FileReset { .. }
            | ChangeSignal::PluginChanged { .. }
            | ChangeSignal::PricerApplied
            | ChangeSignal::Repriced
            | ChangeSignal::RollupRebuilt => true,
            _ => false,
        }
    }

    pub fn resolve(
        self,
        first_day: impl FnOnce() -> Result<Option<Date>, StoreError>,
    ) -> Result<ResolvedRange, StoreError> {
        let first = if self.selection == RangeSelection::All {
            first_day()?
        } else {
            None
        };
        self.selection.resolve(self.at, &TimeZone::system(), first)
    }
}

/// 小时查询边界。图表区间按绝对时间从 start 每次前进一小时。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HourRange {
    pub start: Timestamp,
    pub end: Timestamp,
    pub count: usize,
    pub rolling: bool,
}

/// 按某一时刻解析出的范围。时刻或本地日期变化后须重新解析。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedRange {
    /// 仅今天和近 24 小时按小时绘制。
    pub hours: Option<HourRange>,
    /// 各用量查询的范围；账本分页用 [`UsageRange::bounds`]。
    pub range: UsageRange,
    /// 紧邻的上一个等长范围；`None` 表示不显示增减。
    pub previous: Option<UsageRange>,
    /// 所选范围覆盖的本地日期，用作图表横轴。
    pub days: DateRange,
    /// 用量变更落在这些日期内时须重载（含比较范围）。
    pub watched_days: DateRange,
}

impl RangeSelection {
    /// 设置中的选中项；自定义起止不完整时为 `None`（读入的设置已校验过完整性）。
    pub fn from_settings(overview: &Overview) -> Option<Self> {
        Some(match overview.range {
            OverviewRange::Today => Self::Today,
            OverviewRange::Last24Hours => Self::Last24Hours,
            OverviewRange::Last7Days => Self::Last7Days,
            OverviewRange::Last30Days => Self::Last30Days,
            OverviewRange::ThisMonth => Self::ThisMonth,
            OverviewRange::All => Self::All,
            OverviewRange::Custom => Self::Custom {
                start: overview.custom_start?,
                end: if overview.custom_end_now {
                    None
                } else {
                    Some(overview.custom_end?)
                },
            },
        })
    }

    /// 写入设置；非自定义选项不改动已保存的自定义起止。
    pub fn write_to(self, overview: &mut Overview) {
        overview.range = match self {
            Self::Today => OverviewRange::Today,
            Self::Last24Hours => OverviewRange::Last24Hours,
            Self::Last7Days => OverviewRange::Last7Days,
            Self::Last30Days => OverviewRange::Last30Days,
            Self::ThisMonth => OverviewRange::ThisMonth,
            Self::All => OverviewRange::All,
            Self::Custom { start, end } => {
                overview.custom_start = Some(start);
                overview.custom_end = end;
                overview.custom_end_now = end.is_none();
                OverviewRange::Custom
            }
        };
    }

    /// 按当前时刻与本机时区解析；`first_day` 只在“全部”时读取。
    pub fn resolve_now(
        self,
        first_day: impl FnOnce() -> Result<Option<Date>, StoreError>,
    ) -> Result<ResolvedRange, StoreError> {
        RangeSnapshot {
            selection: self,
            at: Timestamp::now(),
        }
        .resolve(first_day)
    }

    /// 这些日期的用量变更是否须重读（按当前时刻解析，与最早记录日期无关）。
    /// 解析失败时返回 `true`，错误由随后的读取报告。
    pub fn watches(self, days: &BTreeSet<Date>) -> bool {
        RangeSnapshot {
            selection: self,
            at: Timestamp::now(),
        }
        .watches(days)
    }

    /// `tz` 须为日汇总所用时区；`first_day` 为最早记录的本地日期
    /// （[`store::query_first_usage_day`]），只有“全部”使用。
    pub fn resolve(
        self,
        now: Timestamp,
        tz: &TimeZone,
        first_day: Option<Date>,
    ) -> Result<ResolvedRange, StoreError> {
        let today = now.to_zoned(tz.clone()).date();
        let start_day = match self {
            Self::Today => today,
            Self::Last24Hours => return resolve_rolling(now, tz),
            Self::Last7Days => today.saturating_sub(6.days()),
            Self::Last30Days => today.saturating_sub(29.days()),
            Self::ThisMonth => today.first_of_month(),
            Self::All => {
                let days = DateRange {
                    start: first_day.map_or(today, |day| day.min(today)),
                    end: today,
                };
                return Ok(ResolvedRange {
                    hours: None,
                    range: days.into(),
                    previous: None,
                    days,
                    // 补录的更早记录会前移起点。
                    watched_days: DateRange {
                        start: Date::MIN,
                        end: today,
                    },
                });
            }
            Self::Custom { start, end } => return resolve_custom(start, end, now, tz),
        };
        let days = DateRange {
            start: start_day,
            end: today,
        };
        // 上一周期：紧邻之前的同样天数。
        let previous_end = days.start.saturating_sub(1.day());
        let previous = DateRange {
            start: previous_end.saturating_sub((days.end - days.start).get_days().days()),
            end: previous_end,
        };
        let hours = if self == Self::Today {
            let start = today.at(0, 0, 0, 0).to_zoned(tz.clone())?.timestamp();
            let count = (now.duration_since(start).as_secs() / 3600 + 1) as usize;
            let next_day = today
                .tomorrow()?
                .at(0, 0, 0, 0)
                .to_zoned(tz.clone())?
                .timestamp();
            let end = start
                .checked_add(SignedDuration::from_hours(count as i64))?
                .min(next_day);
            Some(HourRange {
                start,
                end,
                count,
                rolling: false,
            })
        } else {
            None
        };
        Ok(ResolvedRange {
            hours,
            range: days.into(),
            previous: Some(previous.into()),
            days,
            watched_days: DateRange {
                start: previous.start,
                end: days.end,
            },
        })
    }
}

fn resolve_rolling(now: Timestamp, tz: &TimeZone) -> Result<ResolvedRange, StoreError> {
    let minute = now.as_millisecond().div_euclid(60_000) * 60_000;
    let anchor = Timestamp::from_millisecond(minute)?;
    let length = SignedDuration::from_hours(24);
    let start = anchor.checked_sub(length)?;
    let previous_start = start.checked_sub(length)?;
    // 锚点所在分钟整个纳入，额外的这一分钟只属于最后一根柱，不拉长比较周期。
    let end = anchor.checked_add(SignedDuration::from_mins(1))?;
    let days = DateRange {
        start: start.to_zoned(tz.clone()).date(),
        end: anchor.to_zoned(tz.clone()).date(),
    };
    Ok(ResolvedRange {
        hours: Some(HourRange {
            start,
            end,
            count: 24,
            rolling: true,
        }),
        range: UsageRange::between(start, end, tz)?,
        previous: Some(UsageRange::between(previous_start, start, tz)?),
        days,
        watched_days: DateRange {
            start: previous_start.to_zoned(tz.clone()).date(),
            end: days.end,
        },
    })
}

/// 自定义范围为 `[开始, 结束)`，上一周期为开始之前的等长时间。
///
/// 终点为现在时查询取到当天结束，解析之后到达的请求无需重新解析即可计入；比较长度仍按
/// 开始到现在计算。
fn resolve_custom(
    start: DateTime,
    end: Option<DateTime>,
    now: Timestamp,
    tz: &TimeZone,
) -> Result<ResolvedRange, StoreError> {
    let instant = |value: DateTime| value.to_zoned(tz.clone()).map(|zoned| zoned.timestamp());
    let start_at = instant(start)?;
    let (length_end, query_end) = match end {
        Some(end) => {
            let end = instant(end)?;
            (end, end)
        }
        None => {
            let tomorrow = now.to_zoned(tz.clone()).date().tomorrow()?;
            (now, instant(tomorrow.at(0, 0, 0, 0))?)
        }
    };
    let previous_start = start_at.checked_sub(length_end.duration_since(start_at))?;
    let local_day = |value: Timestamp| value.to_zoned(tz.clone()).date();
    let last_day = local_day(query_end.checked_sub(SignedDuration::from_millis(1))?);
    let days = DateRange {
        start: start.date(),
        end: last_day.max(start.date()),
    };
    Ok(ResolvedRange {
        hours: None,
        range: UsageRange::between(start_at, query_end, tz)?,
        previous: Some(UsageRange::between(previous_start, start_at, tz)?),
        days,
        watched_days: DateRange {
            start: local_day(previous_start).min(days.start),
            end: days.end,
        },
    })
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn shanghai() -> TimeZone {
        TimeZone::get("Asia/Shanghai").unwrap()
    }

    fn at(value: &str) -> Timestamp {
        value.parse().unwrap()
    }

    fn days(start: Date, end: Date) -> DateRange {
        DateRange { start, end }
    }

    fn between(start: &str, end: &str, tz: &TimeZone) -> UsageRange {
        UsageRange::between(at(start), at(end), tz).unwrap()
    }

    /// 本地 2026-12-09 02:14:30。
    const NOW: &str = "2026-12-08T18:14:30Z";

    #[test]
    fn today_includes_each_elapsed_hour_but_keeps_a_full_day_for_totals() {
        let tz = TimeZone::get("Asia/Kolkata").unwrap();
        let day = date(2026, 12, 20);
        for (hh, mm, count) in [(0, 5, 1), (10, 25, 11), (23, 59, 24)] {
            let now = day
                .at(hh, mm, 37, 0)
                .to_zoned(tz.clone())
                .unwrap()
                .timestamp();
            let result = RangeSelection::Today.resolve(now, &tz, None).unwrap();
            let hours = result.hours.unwrap();
            assert_eq!(hours.start, at("2026-12-19T18:30:00Z"));
            assert_eq!(hours.count, count);
            assert_eq!(
                hours.end,
                hours.start + SignedDuration::from_hours(count as i64)
            );
            assert_eq!(result.range, days(day, day).into());
        }
    }

    #[test]
    fn rolling_minutes_compare_exactly_twenty_four_hours_including_across_dst() {
        let tz = TimeZone::get("America/New_York").unwrap();
        for (value, expected_start, expected_end, previous, watched) in [
            (
                "2026-03-08T14:25:59.999Z",
                "2026-03-07T14:25:00Z",
                "2026-03-08T14:26:00Z",
                "2026-03-06T14:25:00Z",
                days(date(2026, 3, 6), date(2026, 3, 8)),
            ),
            (
                "2026-11-01T15:25:23Z",
                "2026-10-31T15:25:00Z",
                "2026-11-01T15:26:00Z",
                "2026-10-30T15:25:00Z",
                days(date(2026, 10, 30), date(2026, 11, 1)),
            ),
        ] {
            let r = RangeSelection::Last24Hours
                .resolve(at(value), &tz, None)
                .unwrap();
            let h = r.hours.unwrap();
            assert_eq!(
                (h.start, h.end, h.count),
                (at(expected_start), at(expected_end), 24)
            );
            assert_eq!(r.range, between(expected_start, expected_end, &tz));
            assert_eq!(r.previous, Some(between(previous, expected_start, &tz)));
            assert_eq!(r.watched_days, watched);
        }
    }

    #[test]
    fn dst_day_length_uses_elapsed_time_not_the_local_hour_number() {
        let tz = TimeZone::get("America/New_York").unwrap();
        for (value, count) in [("2026-03-09T03:59:00Z", 23), ("2026-11-02T04:59:00Z", 25)] {
            let r = RangeSelection::Today.resolve(at(value), &tz, None).unwrap();
            assert_eq!(r.hours.unwrap().count, count);
        }
    }

    #[test]
    fn presets_compare_with_the_preceding_days_of_equal_length() {
        let tz = shanghai();
        let today = date(2026, 12, 9);
        for (selection, start, previous) in [
            (
                RangeSelection::Today,
                today,
                days(date(2026, 12, 8), date(2026, 12, 8)),
            ),
            (
                RangeSelection::Last7Days,
                date(2026, 12, 3),
                days(date(2026, 11, 26), date(2026, 12, 2)),
            ),
            (
                RangeSelection::Last30Days,
                date(2026, 11, 10),
                days(date(2026, 10, 11), date(2026, 11, 9)),
            ),
            (
                RangeSelection::ThisMonth,
                date(2026, 12, 1),
                days(date(2026, 11, 22), date(2026, 11, 30)),
            ),
        ] {
            let resolved = selection.resolve(at(NOW), &tz, None).unwrap();
            assert_eq!(resolved.days, days(start, today), "{selection:?}");
            assert_eq!(resolved.range, days(start, today).into(), "{selection:?}");
            assert_eq!(resolved.previous, Some(previous.into()), "{selection:?}");
            assert_eq!(resolved.watched_days, days(previous.start, today));
        }
    }

    #[test]
    fn all_starts_at_the_first_record_and_has_no_comparison() {
        let tz = shanghai();
        let today = date(2026, 12, 9);
        let first = date(2025, 3, 4);
        let resolved = RangeSelection::All
            .resolve(at(NOW), &tz, Some(first))
            .unwrap();
        assert_eq!(resolved.days, days(first, today));
        assert_eq!(resolved.range, days(first, today).into());
        assert_eq!(resolved.previous, None);
        assert_eq!(resolved.watched_days, days(Date::MIN, today));

        let empty = RangeSelection::All.resolve(at(NOW), &tz, None).unwrap();
        assert_eq!(empty.days, days(today, today));
    }

    #[test]
    fn custom_range_is_exact_to_the_minute() {
        let tz = shanghai();
        let selection = RangeSelection::Custom {
            start: date(2026, 12, 7).at(18, 30, 0, 0),
            end: Some(date(2026, 12, 9).at(0, 0, 0, 0)),
        };
        let resolved = selection.resolve(at(NOW), &tz, None).unwrap();
        assert_eq!(
            resolved.range,
            between("2026-12-07T10:30:00Z", "2026-12-08T16:00:00Z", &tz)
        );
        // 长 29.5 小时，上一周期从本地 12-06 13:00 起。
        assert_eq!(
            resolved.previous,
            Some(between("2026-12-06T05:00:00Z", "2026-12-07T10:30:00Z", &tz))
        );
        // 终点恰为零点时不含结束那一天。
        assert_eq!(resolved.days, days(date(2026, 12, 7), date(2026, 12, 8)));
        assert_eq!(
            resolved.watched_days,
            days(date(2026, 12, 6), date(2026, 12, 8))
        );
    }

    #[test]
    fn end_now_follows_the_current_time() {
        let tz = shanghai();
        let selection = RangeSelection::Custom {
            start: date(2026, 12, 8).at(22, 14, 0, 0),
            end: None,
        };
        let resolved = selection.resolve(at(NOW), &tz, None).unwrap();
        // 查询取到当天结束；比较长度为开始到现在的 4 小时 30 秒。
        assert_eq!(
            resolved.range,
            between("2026-12-08T14:14:00Z", "2026-12-09T16:00:00Z", &tz)
        );
        assert_eq!(
            resolved.previous,
            Some(between("2026-12-08T10:13:30Z", "2026-12-08T14:14:00Z", &tz))
        );
        assert_eq!(resolved.days, days(date(2026, 12, 8), date(2026, 12, 9)));

        let next_day = selection
            .resolve(at("2026-12-09T18:00:00Z"), &tz, None)
            .unwrap();
        assert_eq!(next_day.days, days(date(2026, 12, 8), date(2026, 12, 10)));
        assert_eq!(
            next_day.range,
            between("2026-12-08T14:14:00Z", "2026-12-10T16:00:00Z", &tz)
        );
    }

    #[test]
    fn local_days_follow_daylight_saving_changes() {
        let tz = TimeZone::get("America/Los_Angeles").unwrap();
        // 本地 2026-03-08 只有 23 小时。
        let selection = RangeSelection::Custom {
            start: date(2026, 3, 8).at(0, 0, 0, 0),
            end: Some(date(2026, 3, 9).at(0, 0, 0, 0)),
        };
        let resolved = selection
            .resolve(at("2026-03-10T00:00:00Z"), &tz, None)
            .unwrap();
        assert_eq!(
            resolved.range,
            days(date(2026, 3, 8), date(2026, 3, 8)).into()
        );
        assert_eq!(
            resolved.previous,
            Some(between("2026-03-07T09:00:00Z", "2026-03-08T08:00:00Z", &tz))
        );
        // 当地 03-08 23:30 仍是 03-08。
        let today = RangeSelection::Today
            .resolve(at("2026-03-09T06:30:00Z"), &tz, None)
            .unwrap();
        assert_eq!(today.days, days(date(2026, 3, 8), date(2026, 3, 8)));
    }

    #[test]
    fn selection_round_trips_through_settings() {
        let mut overview = Overview::default();
        assert_eq!(
            RangeSelection::from_settings(&overview),
            Some(RangeSelection::Last7Days)
        );
        let custom = RangeSelection::Custom {
            start: date(2026, 11, 10).at(0, 0, 0, 0),
            end: None,
        };
        custom.write_to(&mut overview);
        assert!(overview.custom_end_now);
        assert_eq!(RangeSelection::from_settings(&overview), Some(custom));

        RangeSelection::All.write_to(&mut overview);
        assert_eq!(
            RangeSelection::from_settings(&overview),
            Some(RangeSelection::All)
        );
        assert_eq!(
            overview.custom_start,
            Some(date(2026, 11, 10).at(0, 0, 0, 0))
        );
    }
}
