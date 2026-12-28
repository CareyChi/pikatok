//! 分时单价与插件范围。固定 UTC 偏移；不读取本机时区。
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use jiff::{Timestamp, civil::Date, tz::TimeZone};
use model::{Granularity, UsageRecord};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{PriceGroup, PriceModel, PriceTier};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PeakWindow {
    pub days: Vec<u8>,
    pub start: String,
    pub end: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub id: String,
    pub utc_offset_minutes: i16,
    pub peak: Vec<PeakWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holidays: Option<String>,
    pub source_url: String,
    pub checked: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginSchedule {
    pub models: Vec<String>,
    pub provider: Option<String>,
    pub flat: Option<bool>,
    pub utc_offset_minutes: Option<i16>,
    pub peak: Option<Vec<PeakWindow>>,
    pub holidays: Option<String>,
    pub off_peak_percent: Option<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Holidays {
    id: String,
    years: BTreeMap<String, Vec<String>>,
    source_urls: Vec<String>,
    checked: String,
}
struct Calendar {
    id: String,
    days: BTreeSet<i64>,
    digest: [u8; 32],
}
impl Calendar {
    fn parse(src: &str) -> Result<Self, &'static str> {
        let file: Holidays = serde_json::from_str(src).map_err(|_| "节假日表格式无效")?;
        if file.id.is_empty()
            || file.source_urls.is_empty()
            || file.checked.parse::<Date>().is_err()
        {
            return Err("节假日表缺少有效来源或日期");
        }
        let mut days = BTreeSet::new();
        for (year, values) in file.years {
            let year = year.parse::<i16>().map_err(|_| "节假日年份无效")?;
            for value in values {
                let date = value.parse::<Date>().map_err(|_| "节假日日期无效")?;
                if date.year() != year {
                    return Err("节假日年份与日期不符");
                }
                let d = date
                    .at(0, 0, 0, 0)
                    .to_zoned(TimeZone::UTC)
                    .map_err(|_| "节假日日期无效")?
                    .timestamp()
                    .as_second()
                    .div_euclid(86400);
                if !days.insert(d) {
                    return Err("节假日重复");
                }
            }
        }
        let mut h = Sha256::new();
        for day in &days {
            h.update(day.to_be_bytes());
        }
        Ok(Self {
            id: file.id,
            days,
            digest: h.finalize().into(),
        })
    }
}
static HOLIDAYS: LazyLock<Calendar> = LazyLock::new(|| {
    Calendar::parse(include_str!("../data/holidays.json")).expect("随包节假日表无效")
});

fn hm(s: &str, endpoint: bool) -> Option<u16> {
    let [a, b, b':', c, d] = *<&[u8; 5]>::try_from(s.as_bytes()).ok()? else {
        return None;
    };
    if ![a, b, c, d].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hour = u16::from(a - b'0') * 10 + u16::from(b - b'0');
    let min = u16::from(c - b'0') * 10 + u16::from(d - b'0');
    (hour < 24 && min < 60 || endpoint && hour == 24 && min == 0).then_some(hour * 60 + min)
}
fn check_windows(
    offset: i16,
    windows: &[PeakWindow],
    holidays: Option<&str>,
) -> Result<(), &'static str> {
    if !(-1439..=1439).contains(&offset) || windows.is_empty() {
        return Err("UTC 偏移或高峰时段无效");
    }
    if holidays.is_some_and(|id| id != HOLIDAYS.id) {
        return Err("未知节假日表");
    }
    for w in windows {
        if w.days.is_empty()
            || w.days.iter().any(|d| !(1..=7).contains(d))
            || hm(&w.start, false)
                .zip(hm(&w.end, true))
                .is_none_or(|(a, b)| a >= b)
        {
            return Err("高峰日期或起止时间无效");
        }
    }
    Ok(())
}
impl Schedule {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_with_source(true)
    }

    pub(crate) fn validate_with_source(
        &self,
        require_source_url: bool,
    ) -> Result<(), &'static str> {
        if self.id.is_empty()
            || (require_source_url && self.source_url.is_empty())
            || self.checked.parse::<Date>().is_err()
        {
            return Err("时段表 id、来源或核对日期无效");
        }
        check_windows(
            self.utc_offset_minutes,
            &self.peak,
            self.holidays.as_deref(),
        )
    }
    /// Provenance is not part of the pricing rule. Compare the complete union
    /// of peak windows; with a holiday calendar the local-day boundary matters.
    pub(crate) fn same_billing_windows(&self, other: &Self) -> bool {
        let holidays = self.holidays.is_some();
        self == other
            || (self.holidays == other.holidays
                && (!holidays || self.utc_offset_minutes == other.utc_offset_minutes)
                && normalized_windows(self.utc_offset_minutes, &self.peak, holidays)
                    == normalized_windows(other.utc_offset_minutes, &other.peak, holidays))
    }

    pub(crate) fn billing_hash(&self, h: &mut Sha256) {
        hash_windows(
            h,
            self.utc_offset_minutes,
            &self.peak,
            self.holidays.as_deref(),
        );
    }
}
impl PluginSchedule {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.models.is_empty()
            || self
                .models
                .iter()
                .any(|s| s.is_empty() || s.find('*').is_some_and(|i| i != s.len() - 1))
            || self.provider.as_ref().is_some_and(|s| s.trim().is_empty())
        {
            return Err("插件时段规则模型或服务商无效");
        }
        if self.flat.is_some() {
            return if self.flat == Some(true)
                && self.utc_offset_minutes.is_none()
                && self.peak.is_none()
                && self.holidays.is_none()
                && self.off_peak_percent.is_none()
            {
                Ok(())
            } else {
                Err("flat 与时段折扣互斥")
            };
        }
        if !self
            .off_peak_percent
            .is_some_and(|p| (1..=100).contains(&p))
        {
            return Err("空闲价百分比应为 1 至 100");
        }
        check_windows(
            self.utc_offset_minutes.ok_or("缺少 UTC 偏移")?,
            self.peak.as_deref().ok_or("缺少高峰时段")?,
            self.holidays.as_deref(),
        )
    }
    fn rank(
        &self,
        provider: Option<&str>,
        name: &str,
        matched: &PriceModel,
    ) -> Option<(bool, bool, usize)> {
        if self
            .provider
            .as_deref()
            .is_some_and(|p| !provider.is_some_and(|v| v.eq_ignore_ascii_case(p)))
        {
            return None;
        }
        let names = [name, matched.id.as_str()];
        self.models
            .iter()
            .filter_map(|rule| {
                let prefix = rule.strip_suffix('*');
                let rule = prefix.unwrap_or(rule);
                names
                    .iter()
                    .any(|s| {
                        if prefix.is_some() {
                            s.get(..rule.len())
                                .is_some_and(|head| head.eq_ignore_ascii_case(rule))
                        } else {
                            s.eq_ignore_ascii_case(rule)
                        }
                    })
                    .then_some((
                        self.provider.is_some(),
                        prefix.is_none(),
                        prefix.map_or(0, str::len),
                    ))
            })
            .max()
    }
}

fn is_peak(offset: i16, windows: &[PeakWindow], holidays: Option<&str>, ts: Timestamp) -> bool {
    let local_sec = ts.as_second() + i64::from(offset) * 60;
    let day = local_sec.div_euclid(86400);
    if holidays.is_some() && HOLIDAYS.days.contains(&day) {
        return false;
    }
    let weekday = ((day + 3).rem_euclid(7) + 1) as u8;
    let minute = (local_sec.rem_euclid(86400) / 60) as u16;
    windows.iter().any(|w| {
        w.days.contains(&weekday)
            && hm(&w.start, false)
                .zip(hm(&w.end, true))
                .is_some_and(|(a, b)| (a..b).contains(&minute))
    })
}
fn normalized_windows(offset: i16, windows: &[PeakWindow], holidays: bool) -> Vec<(i16, i16)> {
    const DAY: i16 = 1440;
    const WEEK: i16 = 7 * DAY;
    // Without holidays only the UTC week matters. With holidays the equivalent
    // windows must use the same local calendar dates.
    let shift = if holidays { 0 } else { offset };
    let mut entries = Vec::new();
    for w in windows {
        let Some((start, end)) = hm(&w.start, false)
            .zip(hm(&w.end, true))
            .filter(|(a, b)| a < b)
        else {
            continue;
        };
        for d in w.days.iter().copied().filter(|d| (1..=7).contains(d)) {
            let start_utc = ((i16::from(d) - 1) * DAY + start as i16 - shift).rem_euclid(WEEK);
            let end_utc = start_utc + (end - start) as i16;
            entries.push((start_utc, end_utc.min(WEEK)));
            if end_utc > WEEK {
                entries.push((0, end_utc - WEEK));
            }
        }
    }
    entries.sort_unstable();
    let mut union: Vec<(i16, i16)> = Vec::new();
    for (start, end) in entries {
        if let Some((_, stop)) = union.last_mut()
            && start <= *stop
        {
            *stop = (*stop).max(end);
        } else {
            union.push((start, end));
        }
    }
    union
}

fn hash_windows(h: &mut Sha256, offset: i16, windows: &[PeakWindow], holidays: Option<&str>) {
    h.update([holidays.is_some() as u8]);
    if holidays.is_some() {
        h.update(offset.to_be_bytes());
        h.update(HOLIDAYS.digest);
    }
    let windows = normalized_windows(offset, windows, holidays.is_some());
    h.update((windows.len() as u64).to_be_bytes());
    for (start, end) in windows {
        h.update(start.to_be_bytes());
        h.update(end.to_be_bytes());
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitPrices {
    pub input: Option<i64>,
    pub output: Option<i64>,
    pub cache_read: Option<i64>,
    pub cache_write_5m: Option<i64>,
    pub cache_write_1h: Option<i64>,
}
impl UnitPrices {
    pub(crate) fn peak(t: &PriceTier) -> Self {
        Self {
            input: t.input,
            output: t.output,
            cache_read: t.cache_read,
            cache_write_5m: t.cache_write_5m,
            cache_write_1h: t.cache_write_1h,
        }
    }
    pub(crate) fn present(&self) -> [Option<i64>; 5] {
        [
            self.input,
            self.output,
            self.cache_read,
            self.cache_write_5m,
            self.cache_write_1h,
        ]
    }
    pub(crate) fn covers(&self, peak: &PriceTier) -> bool {
        Self::peak(peak)
            .present()
            .iter()
            .zip(self.present())
            .all(|(p, o)| p.is_none() || o.is_some())
    }
    fn percentage(&self, percent: u8) -> Self {
        let apply = |p: Option<i64>| {
            p.map(|p| {
                let n = i128::from(p) * i128::from(percent);
                let q = n / 100;
                let r = n % 100;
                (q + i128::from(r > 50 || r == 50 && q % 2 != 0)) as i64
            })
        };
        Self {
            input: apply(self.input),
            output: apply(self.output),
            cache_read: apply(self.cache_read),
            cache_write_5m: apply(self.cache_write_5m),
            cache_write_1h: apply(self.cache_write_1h),
        }
    }
}
#[derive(Debug, Clone)]
pub struct PricingPolicy {
    pub peak_pricing: bool,
    pub plugin_rules: BTreeMap<String, Vec<PluginSchedule>>,
}
impl Default for PricingPolicy {
    fn default() -> Self {
        Self {
            peak_pricing: true,
            plugin_rules: BTreeMap::new(),
        }
    }
}
impl PricingPolicy {
    fn rule(
        &self,
        plugin: &str,
        provider: Option<&str>,
        name: &str,
        matched: &PriceModel,
    ) -> Option<&PluginSchedule> {
        self.plugin_rules
            .get(plugin)?
            .iter()
            .enumerate()
            .filter_map(|(i, r)| Some((r.rank(provider, name, matched)?, std::cmp::Reverse(i), r)))
            .max_by_key(|(rank, i, _)| (*rank, *i))
            .map(|(_, _, r)| r)
    }
    /// 仅给存在时段价的组合补充运行策略摘要。无关插件、型号与服务商不重算。
    pub fn context_digest(
        &self,
        plugin: &str,
        provider: Option<&str>,
        name: &str,
        matched: &PriceModel,
    ) -> Option<String> {
        let rule = self.rule(plugin, provider, name, matched);
        let has_schedule = matched.groups.iter().any(|g| g.schedule.is_some());
        if !has_schedule && rule.is_none_or(|r| r.flat == Some(true)) {
            return None;
        }
        let mut h = Sha256::new();
        if rule.is_some_and(|r| r.flat == Some(true)) || !self.peak_pricing {
            h.update(b"peak-only");
        } else if let Some(r) = rule {
            h.update(b"plugin");
            h.update([r.off_peak_percent?]);
            hash_windows(
                &mut h,
                r.utc_offset_minutes?,
                r.peak.as_ref()?,
                r.holidays.as_deref(),
            );
        } else {
            h.update(b"scheduled");
        }
        Some(format!("{:x}", h.finalize()))
    }
    pub(crate) fn effective(
        &self,
        record: &UsageRecord,
        model: &PriceModel,
        group: &PriceGroup,
        tier: &PriceTier,
    ) -> (UnitPrices, Option<&'static str>) {
        let peak = UnitPrices::peak(tier);
        let rule = self.rule(
            &record.plugin_id,
            record.provider.as_deref(),
            &record.model,
            model,
        );
        let scheduled = rule.is_some() || group.schedule.is_some();
        if !self.peak_pricing
            || record.granularity == Granularity::Aggregate
            || rule.is_some_and(|r| r.flat == Some(true))
        {
            return (peak, scheduled.then_some("peak"));
        }
        if let Some(r) = rule
            && let (Some(offset), Some(windows), Some(percent)) =
                (r.utc_offset_minutes, r.peak.as_ref(), r.off_peak_percent)
        {
            return if is_peak(offset, windows, r.holidays.as_deref(), record.ts) {
                (peak, Some("peak"))
            } else {
                (peak.percentage(percent), Some("off_peak"))
            };
        }
        if let (Some(s), Some(off)) = (&group.schedule, &tier.off_peak) {
            if is_peak(
                s.utc_offset_minutes,
                &s.peak,
                s.holidays.as_deref(),
                record.ts,
            ) {
                (peak, Some("peak"))
            } else {
                (off.clone(), Some("off_peak"))
            }
        } else {
            (peak, None)
        }
    }
}
