use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, thiserror::Error)]
pub enum DedupError {
    #[error("第 {index} 个去重组成部分缺失或为 null")]
    Missing { index: usize },
    #[error("JSON 数字无法规范化或过大：{input}")]
    Number { input: String },
    #[error("JSON 序列化失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("分配数字规范化空间失败：{0}")]
    Allocation(#[from] std::collections::TryReserveError),
}

pub fn dedup_key(plugin_id: &str, parts: &[Option<Value>]) -> Result<[u8; 32], DedupError> {
    let mut json = String::from("[");
    json.push_str(&serde_json::to_string(plugin_id)?);
    for (index, part) in parts.iter().enumerate() {
        let value = part
            .as_ref()
            .filter(|v| !v.is_null())
            .ok_or(DedupError::Missing { index })?;
        json.push(',');
        canonical(value, &mut json)?;
    }
    json.push(']');
    Ok(Sha256::digest(json.as_bytes()).into())
}
fn canonical(value: &Value, out: &mut String) -> Result<(), DedupError> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
        Value::Number(v) => out.push_str(&number(&v.to_string())?),
        Value::String(v) => out.push_str(&serde_json::to_string(v)?),
        Value::Array(values) => {
            out.push('[');
            for (i, value) in values.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(value, out)?;
            }
            out.push(']');
        }
        Value::Object(values) => {
            out.push('{');
            let mut keys: Vec<_> = values.keys().collect();
            keys.sort_unstable();
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key)?);
                out.push(':');
                canonical(&values[*key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}
pub(crate) fn number(input: &str) -> Result<String, DedupError> {
    let number_error = || DedupError::Number {
        input: input.into(),
    };
    let (negative, input) = input
        .strip_prefix('-')
        .map_or((false, input), |v| (true, v));
    let (mantissa, exponent) = input.split_once(['e', 'E']).unwrap_or((input, "0"));
    let exponent: i64 = exponent.parse().map_err(|_| number_error())?;
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return Ok("0".to_string());
    }
    let trailing = trimmed.len() - trimmed.trim_end_matches('0').len();
    let significant = &trimmed[..trimmed.len() - trailing];
    let point = i64::try_from(whole.len())
        .map_err(|_| number_error())?
        .checked_add(exponent)
        .and_then(|n| n.checked_sub(i64::try_from(digits.len() - trimmed.len()).ok()?))
        .ok_or_else(&number_error)?;
    let mut result = String::new();
    let needed = if point <= 0 {
        usize::try_from(-point.checked_sub(1).ok_or_else(&number_error)?)
            .map_err(|_| number_error())?
            .checked_add(significant.len())
            .and_then(|n| n.checked_add(2))
            .ok_or_else(&number_error)?
    } else {
        usize::try_from(point)
            .map_err(|_| number_error())?
            .max(significant.len())
            .checked_add(1)
            .ok_or_else(&number_error)?
    };
    result.try_reserve(
        needed
            .checked_add(usize::from(negative))
            .ok_or_else(&number_error)?,
    )?;
    if negative {
        result.push('-');
    }
    if point <= 0 {
        result.push_str("0.");
        result.extend(std::iter::repeat_n(
            '0',
            usize::try_from(-point).map_err(|_| number_error())?,
        ));
        result.push_str(significant);
    } else {
        let point = usize::try_from(point).map_err(|_| number_error())?;
        if point >= significant.len() {
            result.push_str(significant);
            result.extend(std::iter::repeat_n('0', point - significant.len()));
        } else {
            result.push_str(&significant[..point]);
            result.push('.');
            result.push_str(&significant[point..]);
        }
    }
    Ok(result)
}
