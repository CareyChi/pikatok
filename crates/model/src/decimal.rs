use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};
use std::{fmt, str::FromStr};

const SCALE: i128 = 1_000_000_000;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Decimal(i128);
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecimalError {
    #[error("无效的十进制数 {input:?}：须为最多 9 位小数的十进制数")]
    Invalid { input: String },
    #[error("十进制数 {input:?} 超出定点数范围")]
    ParseOverflow { input: String },
    #[error("十进制数溢出")]
    Overflow,
    #[error("不能转换为整数")]
    Fractional,
    #[error("除数为零")]
    DivisionByZero,
}
impl Serialize for Decimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}
impl<'de> Deserialize<'de> for Decimal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let text = match value {
            serde_json::Value::Number(number) => {
                let text = number.to_string();
                if text.contains(['e', 'E']) {
                    crate::dedup::number(&text).map_err(D::Error::custom)?
                } else {
                    text
                }
            }
            serde_json::Value::String(text) => text,
            _ => return Err(D::Error::custom("十进制值必须是数字或数字字符串")),
        };
        text.parse().map_err(D::Error::custom)
    }
}
impl FromStr for Decimal {
    type Err = DecimalError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (negative, digits) = match s.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, s),
        };
        let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
        if whole.is_empty()
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || (digits.contains('.') && fraction.is_empty())
            || fraction.len() > 9
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(DecimalError::Invalid { input: s.into() });
        }
        let mut value = 0_i128;
        for b in whole
            .bytes()
            .chain(fraction.bytes())
            .chain(std::iter::repeat_n(b'0', 9 - fraction.len()))
        {
            let digit = i128::from(b - b'0');
            value = if negative {
                value.checked_mul(10).and_then(|n| n.checked_sub(digit))
            } else {
                value.checked_mul(10).and_then(|n| n.checked_add(digit))
            }
            .ok_or_else(|| DecimalError::ParseOverflow { input: s.into() })?;
        }
        Ok(Self(value))
    }
}
impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let n = self.0.unsigned_abs();
        if self.0 < 0 {
            write!(f, "-")?;
        }
        write!(f, "{}", n / SCALE as u128)?;
        let remainder = n % SCALE as u128;
        if remainder != 0 {
            let fraction = format!("{remainder:09}");
            write!(f, ".{}", fraction.trim_end_matches('0'))?;
        }
        Ok(())
    }
}
impl Decimal {
    pub fn from_integer(n: i128) -> Result<Self, DecimalError> {
        Ok(Self(n.checked_mul(SCALE).ok_or(DecimalError::Overflow)?))
    }
    pub fn to_integer(self) -> Result<i128, DecimalError> {
        if self.0 % SCALE != 0 {
            return Err(DecimalError::Fractional);
        }
        Ok(self.0 / SCALE)
    }
    pub fn checked_add(self, rhs: Self) -> Result<Self, DecimalError> {
        Ok(Self(
            self.0.checked_add(rhs.0).ok_or(DecimalError::Overflow)?,
        ))
    }
    pub fn checked_sub(self, rhs: Self) -> Result<Self, DecimalError> {
        Ok(Self(
            self.0.checked_sub(rhs.0).ok_or(DecimalError::Overflow)?,
        ))
    }
    pub fn checked_mul(self, rhs: Self) -> Result<Self, DecimalError> {
        let a = self.0.unsigned_abs();
        let b = rhs.0.unsigned_abs();
        let scale = SCALE as u128;
        let whole = (a / scale)
            .checked_mul(b)
            .and_then(|v| v.checked_add((a % scale).checked_mul(b / scale)?))
            .ok_or(DecimalError::Overflow)?;
        let tail = (a % scale) * (b % scale);
        let value = whole
            .checked_add(tail / scale)
            .ok_or(DecimalError::Overflow)?;
        Self::rounded(value, tail % scale, scale, (self.0 < 0) ^ (rhs.0 < 0))
    }
    pub fn checked_div(self, rhs: Self) -> Result<Self, DecimalError> {
        let divisor = rhs.0.unsigned_abs();
        if divisor == 0 {
            return Err(DecimalError::DivisionByZero);
        }
        let dividend = self.0.unsigned_abs();
        let mut value = (dividend / divisor)
            .checked_mul(SCALE as u128)
            .ok_or(DecimalError::Overflow)?;
        let mut rem = dividend % divisor;
        for place in [
            100_000_000_u128,
            10_000_000,
            1_000_000,
            100_000,
            10_000,
            1_000,
            100,
            10,
            1,
        ] {
            let mut next = 0;
            let mut digit = 0;
            for _ in 0..10 {
                if next >= divisor - rem {
                    next -= divisor - rem;
                    digit += 1;
                } else {
                    next += rem;
                }
            }
            rem = next;
            value = value
                .checked_add(digit * place)
                .ok_or(DecimalError::Overflow)?;
        }
        Self::rounded(value, rem, divisor, (self.0 < 0) ^ (rhs.0 < 0))
    }
    fn rounded(
        mut value: u128,
        remainder: u128,
        divisor: u128,
        negative: bool,
    ) -> Result<Self, DecimalError> {
        if remainder > divisor - remainder || (remainder == divisor - remainder && value % 2 == 1) {
            value = value.checked_add(1).ok_or(DecimalError::Overflow)?;
        }
        let signed = if negative {
            if value == 1_u128 << 127 {
                i128::MIN
            } else {
                -i128::try_from(value).map_err(|_| DecimalError::Overflow)?
            }
        } else {
            i128::try_from(value).map_err(|_| DecimalError::Overflow)?
        };
        Ok(Self(signed))
    }
}
