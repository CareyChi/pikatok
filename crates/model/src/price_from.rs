use std::{fmt, str::FromStr};

use jiff::{
    Timestamp,
    civil::Date,
    tz::{Offset, TimeZone},
};

/// 价格的绝对生效时刻。输出沿用旧日期格式，只有非 UTC 零点才输出时刻。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PriceFrom(Timestamp);

#[derive(Debug, thiserror::Error)]
pub enum PriceFromError {
    #[error("价格生效时间须为 YYYY-MM-DD 或含 UTC 偏移的 RFC 3339 时刻")]
    Format,
    #[error("价格生效时刻不支持闰秒")]
    LeapSecond,
    #[error(transparent)]
    Invalid(#[from] jiff::Error),
}

impl PriceFrom {
    pub fn from_timestamp(timestamp: Timestamp) -> Self {
        Self(timestamp)
    }

    pub fn from_date(date: Date) -> Result<Self, jiff::Error> {
        Offset::UTC.to_timestamp(date.at(0, 0, 0, 0)).map(Self)
    }

    pub fn timestamp(self) -> Timestamp {
        self.0
    }

    fn utc_midnight(self) -> bool {
        self.0.as_second() % 86_400 == 0 && self.0.subsec_nanosecond() == 0
    }

    /// 仅展示时换算本地时区；编辑或写入应使用 Display，不丢秒或小数。
    pub fn display_in(self, zone: &TimeZone) -> String {
        if self.utc_midnight() {
            self.to_string()
        } else {
            self.0
                .to_zoned(zone.clone())
                .strftime("%Y-%m-%d %H:%M")
                .to_string()
        }
    }
}

impl From<Timestamp> for PriceFrom {
    fn from(ts: Timestamp) -> Self {
        Self::from_timestamp(ts)
    }
}

impl TryFrom<Date> for PriceFrom {
    type Error = jiff::Error;

    fn try_from(date: Date) -> Result<Self, Self::Error> {
        Self::from_date(date)
    }
}

impl fmt::Display for PriceFrom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.utc_midnight() {
            Offset::UTC.to_datetime(self.0).date().fmt(f)
        } else {
            self.0.fmt(f)
        }
    }
}

impl FromStr for PriceFrom {
    type Err = PriceFromError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Jiff 也接受缺秒、紧凑偏移和时区注解；价格只接受规范声明的两种外形。
        let b = s.as_bytes();
        let digits = |xs: &[u8]| xs.iter().all(u8::is_ascii_digit);
        if b.len() < 10
            || !digits(&b[..4])
            || b[4] != b'-'
            || !digits(&b[5..7])
            || b[7] != b'-'
            || !digits(&b[8..10])
        {
            return Err(PriceFromError::Format);
        }
        if b.len() == 10 {
            return Ok(Self::from_date(s.parse()?)?);
        }
        if b.len() < 20
            || !matches!(b[10], b'T' | b't')
            || !digits(&b[11..13])
            || b[13] != b':'
            || !digits(&b[14..16])
            || b[16] != b':'
            || !digits(&b[17..19])
        {
            return Err(PriceFromError::Format);
        }
        let mut i = 19;
        if b[i] == b'.' {
            i += 1;
            let start = i;
            while b.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            if !(1..=9).contains(&(i - start)) {
                return Err(PriceFromError::Format);
            }
        }
        let offset = &b[i..];
        let signed_offset = offset.len() == 6
            && matches!(offset[0], b'+' | b'-')
            && digits(&offset[1..3])
            && offset[3] == b':'
            && digits(&offset[4..])
            && offset[1..3] <= b"23"[..]
            && offset[4..] <= b"59"[..];
        if !(matches!(offset, [b'Z' | b'z']) || signed_offset) {
            return Err(PriceFromError::Format);
        }
        // Jiff 将 :60 夹到 :59，不能因此无声地提前启用价格。
        if &b[17..19] == b"60" {
            return Err(PriceFromError::LeapSecond);
        }
        Ok(Self(s.parse()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_absolute_time_and_local_presentation_are_separate() {
        let beijing = TimeZone::fixed(Offset::constant(8));
        let midnight: PriceFrom = "2026-08-17".parse().unwrap();
        assert_eq!(midnight, "2026-08-17T08:00:00+08:00".parse().unwrap());
        assert_eq!(midnight.to_string(), "2026-08-17");
        assert_eq!(midnight.display_in(&beijing), "2026-08-17");
        let instant: PriceFrom = "2026-08-17T00:00:23.123456789+08:00".parse().unwrap();
        assert_eq!(instant.to_string(), "2026-08-16T16:00:23.123456789Z");
        assert_eq!(instant.to_string().parse::<PriceFrom>().unwrap(), instant);
        assert_eq!(instant.display_in(&beijing), "2026-08-17 00:00");
        assert!(instant < midnight);
    }

    #[test]
    fn rejects_ambiguous_times_and_non_rfc3339_extensions() {
        for text in [
            "2026-02-30",
            "2026-08-17T00:00:00",
            "2026-08-17T00:00Z",
            "2026-08-17T00:00:00+0800",
            "2026-08-17T00:00:00+24:00",
            "2026-08-17T00:00:00-25:59",
            "2026-08-17T00:00:00+05:60",
            "2026-08-17T00:00:00Z[Asia/Shanghai]",
        ] {
            assert!(text.parse::<PriceFrom>().is_err(), "{text}");
        }
    }

    #[test]
    fn accepts_rfc3339_offset_boundary() {
        let time: PriceFrom = "2026-08-17T00:00:00+23:59".parse().unwrap();
        assert_eq!(time.to_string(), "2026-08-16T00:01:00Z");
    }

    #[test]
    fn rejects_leap_second_instead_of_moving_effective_time_earlier() {
        assert!(matches!(
            "2016-12-31T23:59:60Z".parse::<PriceFrom>(),
            Err(PriceFromError::LeapSecond)
        ));
    }
}
