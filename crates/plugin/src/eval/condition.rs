use std::cmp::Ordering;

use serde_json::Value as Json;

use crate::Condition;

use super::{EvalError, Scope, compiled_regex, literal, number::compare_json_numbers};

pub fn eval_condition(cond: &Condition, scope: &Scope<'_>) -> Result<bool, EvalError> {
    evaluate(cond, scope, scope.item.unwrap_or(scope.record))
}

pub(super) fn all(
    conditions: &[Condition],
    scope: &Scope<'_>,
    record: &Json,
) -> Result<bool, EvalError> {
    for condition in conditions {
        if !evaluate(condition, scope, record)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn evaluate(cond: &Condition, scope: &Scope<'_>, record: &Json) -> Result<bool, EvalError> {
    if let Some(any) = &cond.any {
        for condition in any {
            if evaluate(condition, scope, record)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(not) = &cond.not {
        return Ok(!evaluate(not, scope, record)?);
    }
    let value = if let Some(path) = &cond.path {
        record.pointer(path)
    } else if let Some(key) = &cond.ctx {
        scope.context.and_then(|context| context.get(key))
    } else {
        return Err(EvalError::Form("path 或 ctx"));
    };
    if let Some(expected) = cond.exists {
        return Ok(value.is_some_and(|value| !value.is_null()) == expected);
    }
    if let Some(expected) = &cond.eq {
        return matches_value(value, expected);
    }
    if let Some(expected) = &cond.ne {
        return Ok(!matches_value(value, expected)?);
    }
    if let Some(choices) = &cond.r#in {
        for expected in choices {
            if matches_value(value, expected)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if let Some(pattern) = &cond.matches {
        let regex = compiled_regex(pattern)?;
        return Ok(value
            .and_then(Json::as_str)
            .is_some_and(|text| regex.is_match(text)));
    }
    for (operator, expected) in [
        (Ordering::is_gt as fn(Ordering) -> bool, &cond.gt),
        (Ordering::is_ge, &cond.ge),
        (Ordering::is_lt, &cond.lt),
        (Ordering::is_le, &cond.le),
    ] {
        if let Some(expected) = expected {
            let Some(Json::Number(actual)) = value else {
                return Ok(false);
            };
            let Json::Number(expected) = literal(expected)? else {
                return Ok(false);
            };
            return Ok(operator(compare_json_numbers(
                &actual.to_string(),
                &expected.to_string(),
            )?));
        }
    }
    Err(EvalError::Form("条件运算"))
}

fn matches_value(actual: Option<&Json>, expected: &toml::Value) -> Result<bool, EvalError> {
    match actual {
        Some(actual) => equal(actual, &literal(expected)?),
        None => Ok(false),
    }
}

fn equal(a: &Json, b: &Json) -> Result<bool, EvalError> {
    match (a, b) {
        (Json::Number(a), Json::Number(b)) => {
            Ok(compare_json_numbers(&a.to_string(), &b.to_string())?.is_eq())
        }
        (Json::Array(a), Json::Array(b)) if a.len() == b.len() => {
            for (a, b) in a.iter().zip(b) {
                if !equal(a, b)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Json::Object(a), Json::Object(b)) if a.len() == b.len() => {
            for (key, a) in a {
                let Some(b) = b.get(key) else {
                    return Ok(false);
                };
                if !equal(a, b)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(a == b),
    }
}
