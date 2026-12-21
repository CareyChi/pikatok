use std::cmp::Ordering;

use model::Decimal;
use serde::{Deserialize, Serialize};

use super::{EvalError, Value};

/// 合法的 token 数与金额远小于此长度。
const MAX_PLAIN_NUMBER_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(super) enum Number {
    Integer(i128),
    Decimal(Decimal),
}

impl Number {
    pub(super) fn decimal(self) -> Result<Decimal, EvalError> {
        match self {
            Self::Integer(value) => Ok(Decimal::from_integer(value)?),
            Self::Decimal(value) => Ok(value),
        }
    }

    pub(super) fn is_negative(self) -> Result<bool, EvalError> {
        Ok(self.compare(Self::Integer(0))?.is_lt())
    }

    pub(super) fn compare(self, rhs: Self) -> Result<Ordering, EvalError> {
        match (self, rhs) {
            (Self::Integer(a), Self::Integer(b)) => Ok(a.cmp(&b)),
            (Self::Decimal(a), Self::Decimal(b)) => Ok(a.cmp(&b)),
            _ => compare_json_numbers(&self.text(), &rhs.text()),
        }
    }

    pub(super) fn add(self, rhs: Self) -> Result<Self, EvalError> {
        match (self, rhs) {
            (Self::Integer(a), Self::Integer(b)) => {
                Ok(Self::Integer(a.checked_add(b).ok_or(EvalError::Range)?))
            }
            _ => Ok(Self::Decimal(self.decimal()?.checked_add(rhs.decimal()?)?)),
        }
    }

    pub(super) fn sub(self, rhs: Self) -> Result<Self, EvalError> {
        match (self, rhs) {
            (Self::Integer(a), Self::Integer(b)) => {
                Ok(Self::Integer(a.checked_sub(b).ok_or(EvalError::Range)?))
            }
            _ => Ok(Self::Decimal(self.decimal()?.checked_sub(rhs.decimal()?)?)),
        }
    }

    fn text(self) -> String {
        match self {
            Self::Integer(value) => value.to_string(),
            Self::Decimal(value) => value.to_string(),
        }
    }
}

impl TryFrom<Value> for Number {
    type Error = EvalError;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Integer(value) => Ok(Self::Integer(value)),
            Value::Decimal(value) => Ok(Self::Decimal(value)),
            Value::Json(serde_json::Value::Number(value)) => {
                let text = value.to_string();
                if text.contains(['.', 'e', 'E']) {
                    Ok(Self::Decimal(decimal_from_json(&text)?))
                } else {
                    Ok(Self::Integer(text.parse().map_err(|_| EvalError::Range)?))
                }
            }
            _ => Err(EvalError::Type("数字")),
        }
    }
}

impl From<Number> for Value {
    fn from(value: Number) -> Self {
        match value {
            Number::Integer(value) => Self::Integer(value),
            Number::Decimal(value) => Self::Decimal(value),
        }
    }
}

/// 以有效数字和小数点位置比较，避免分配由指数决定长度的缓冲区。
struct Scientific {
    sign: i8,
    point: i128,
    digits: String,
}

impl Scientific {
    fn parse(text: &str) -> Result<Self, EvalError> {
        let (sign, text) = text.strip_prefix('-').map_or((1, text), |text| (-1, text));
        let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        let trimmed = digits.trim_start_matches('0');
        if trimmed.is_empty() {
            return Ok(Self {
                sign: 0,
                point: 0,
                digits: String::new(),
            });
        }
        let exponent: i128 = exponent.parse().map_err(|_| EvalError::Range)?;
        let point = exponent
            .checked_add(whole.len() as i128 - (digits.len() - trimmed.len()) as i128)
            .ok_or(EvalError::Range)?;
        Ok(Self {
            sign,
            point,
            digits: trimmed.trim_end_matches('0').to_owned(),
        })
    }

    fn compare(&self, rhs: &Self) -> Ordering {
        self.sign.cmp(&rhs.sign).then_with(|| {
            let magnitude = self
                .point
                .cmp(&rhs.point)
                .then_with(|| self.digits.cmp(&rhs.digits));
            if self.sign < 0 {
                magnitude.reverse()
            } else {
                magnitude
            }
        })
    }
}

pub(super) fn compare_json_numbers(a: &str, b: &str) -> Result<Ordering, EvalError> {
    Ok(Scientific::parse(a)?.compare(&Scientific::parse(b)?))
}

pub(super) fn decimal_from_json(text: &str) -> Result<Decimal, EvalError> {
    if !text.contains(['e', 'E']) {
        if let Some((whole, fraction)) = text.split_once('.') {
            let fraction = fraction.trim_end_matches('0');
            if fraction.is_empty() {
                return Ok(whole.parse()?);
            }
            if fraction.len() <= 9 {
                return Ok(text[..whole.len() + 1 + fraction.len()].parse()?);
            }
        }
        return Ok(text.parse()?);
    }
    let number = Scientific::parse(text)?;
    let scale = (number.digits.len() as i128)
        .checked_sub(number.point)
        .ok_or(EvalError::Range)?;
    if number.point > 30 || scale > 9 {
        return Err(EvalError::Range);
    }
    Ok(number.plain()?.parse()?)
}

/// 将额度比例一次性舍入到 ppm，不经固定小数位中间值，以保留半值两侧的差异。
pub(super) fn fraction_ppm_from_json(text: &str) -> Result<i128, EvalError> {
    let Scientific {
        sign,
        point,
        digits,
    } = Scientific::parse(text)?;
    if sign == 0 {
        return Ok(0);
    }
    if sign < 0 || point > 1 || (point == 1 && digits != "1") {
        return Err(EvalError::Range);
    }
    if point == 1 {
        return Ok(1_000_000);
    }
    if point < -6 {
        return Ok(0);
    }

    let zeroes = usize::try_from(-point).map_err(|_| EvalError::Range)?;
    let mut decimal_digits =
        std::iter::repeat_n(0_u8, zeroes).chain(digits.bytes().map(|digit| digit - b'0'));
    let mut ppm = 0_i128;
    for _ in 0..6 {
        ppm = ppm * 10 + i128::from(decimal_digits.next().unwrap_or_default());
    }
    let guard = decimal_digits.next().unwrap_or_default();
    let round_up =
        guard > 5 || (guard == 5 && (ppm % 2 == 1 || decimal_digits.any(|digit| digit != 0)));
    Ok(ppm + i128::from(round_up))
}

pub(super) fn plain_json_number(text: &str) -> Result<String, EvalError> {
    Scientific::parse(text)?.plain()
}

impl Scientific {
    fn plain(self) -> Result<String, EvalError> {
        let Self {
            sign,
            point,
            digits,
        } = self;
        if sign == 0 {
            return Ok("0".to_owned());
        }
        let position = usize::try_from(point.unsigned_abs()).map_err(|_| EvalError::Range)?;
        let capacity = if point <= 0 {
            position
                .checked_add(digits.len())
                .and_then(|len| len.checked_add(2))
        } else if position < digits.len() {
            digits.len().checked_add(1)
        } else {
            Some(position)
        }
        .and_then(|length| length.checked_add(usize::from(sign < 0)))
        .filter(|&length| length <= MAX_PLAIN_NUMBER_LEN)
        .ok_or(EvalError::Range)?;
        let mut plain = String::new();
        plain
            .try_reserve_exact(capacity)
            .map_err(|_| EvalError::Range)?;
        if sign < 0 {
            plain.push('-');
        }
        if point <= 0 {
            plain.push_str("0.");
            plain.extend(std::iter::repeat_n('0', position));
            plain.push_str(&digits);
        } else {
            let point = position;
            if point >= digits.len() {
                plain.push_str(&digits);
                plain.extend(std::iter::repeat_n('0', point - digits.len()));
            } else {
                plain.push_str(&digits[..point]);
                plain.push('.');
                plain.push_str(&digits[point..]);
            }
        }
        Ok(plain)
    }
}

pub(super) fn integer_from_json(text: &str) -> Result<i128, EvalError> {
    let Scientific {
        sign,
        point,
        digits,
    } = Scientific::parse(text)?;
    if sign == 0 {
        return Ok(0);
    }
    if point < digits.len() as i128 {
        return Err(EvalError::IntegerConversion);
    }
    if point > i128::MAX.ilog10() as i128 + 1 {
        return Err(EvalError::Range);
    }
    let mut plain = String::new();
    if sign < 0 {
        plain.push('-');
    }
    plain.push_str(&digits);
    plain.extend(std::iter::repeat_n('0', point as usize - digits.len()));
    plain.parse().map_err(|_| EvalError::Range)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_fraction_rounds_once_at_the_exact_ppm_boundary() {
        for (source, expected) in [
            ("0", 0),
            ("1.000000000000", 1_000_000),
            ("0.999999999993", 1_000_000),
            ("0.199999499999", 199_999),
            ("0.2000005", 200_000),
            ("0.200000500001", 200_001),
            ("0.2000015", 200_002),
            ("5e-7", 0),
            ("5.0000001e-7", 1),
            ("2e-1000", 0),
        ] {
            assert_eq!(
                fraction_ppm_from_json(source).unwrap(),
                expected,
                "{source}"
            );
        }
        for invalid in ["-0.00000000001", "1.000000000001", "2", "1.1e10"] {
            assert!(
                matches!(fraction_ppm_from_json(invalid), Err(EvalError::Range)),
                "{invalid}"
            );
        }
    }
}
