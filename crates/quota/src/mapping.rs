use crate::request::{QuotaError, error};
use jiff::Timestamp;
use model::{Balance, Currency, Decimal, QuotaErrorKind, QuotaReport, QuotaWindow, Unit};
use plugin::{DeltaState, Each, Expr, FieldType, QuotaMapping, Scope, StringExpr, Value, Window};
use serde_json::Value as Json;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug)]
enum Failure {
    Missing,
    Invalid,
}

fn field(
    expr: Option<&Expr>,
    scope: &Scope<'_>,
    kind: FieldType,
    required: bool,
) -> Result<Option<Value>, Failure> {
    let Some(expr) = expr else {
        return if required {
            Err(Failure::Missing)
        } else {
            Ok(None)
        };
    };
    plugin::eval_field(expr, scope, &mut DeltaState::default(), kind, required).map_err(|e| {
        if matches!(e, plugin::EvalError::Missing) {
            Failure::Missing
        } else {
            Failure::Invalid
        }
    })
}
fn string(
    expr: Option<&StringExpr>,
    scope: &Scope<'_>,
    required: bool,
) -> Result<Option<String>, Failure> {
    match expr {
        Some(StringExpr::Literal(value)) => Ok(Some(value.clone())),
        Some(StringExpr::Expr(expr)) => {
            match field(Some(expr), scope, FieldType::String, required)? {
                Some(Value::String(value)) => Ok(Some(value)),
                None => Ok(None),
                _ => Err(Failure::Invalid),
            }
        }
        None if required => Err(Failure::Missing),
        None => Ok(None),
    }
}
fn decimal(
    expr: Option<&Expr>,
    scope: &Scope<'_>,
    required: bool,
) -> Result<Option<Decimal>, Failure> {
    match field(expr, scope, FieldType::Decimal, required)? {
        Some(Value::Decimal(v)) => Ok(Some(v)),
        None => Ok(None),
        _ => Err(Failure::Invalid),
    }
}
fn unit(
    name: Option<&str>,
    currency: Option<&str>,
    default: &str,
    balance: bool,
) -> Result<Unit, Failure> {
    match name.unwrap_or(default) {
        "percent" if !balance => Ok(Unit::Percent),
        "tokens" => Ok(Unit::Tokens),
        "requests" => Ok(Unit::Requests),
        "credits" => Ok(Unit::Credits),
        "money" => match currency {
            Some("USD") => Ok(Unit::Money(Currency::Usd)),
            Some("CNY") => Ok(Unit::Money(Currency::Cny)),
            None => Err(Failure::Missing),
            _ => Err(Failure::Invalid),
        },
        _ => Err(Failure::Invalid),
    }
}
fn nanos(value: Decimal) -> Result<u128, Failure> {
    let mut digits = value.to_string();
    let places = digits.find('.').map_or(0, |point| {
        digits.remove(point);
        digits.len() - point
    });
    digits
        .parse::<u128>()
        .map_err(|_| Failure::Invalid)?
        .checked_mul(10_u128.pow((9 - places) as u32))
        .ok_or(Failure::Invalid)
}
fn ppm(used: Decimal, limit: Decimal) -> Result<u32, Failure> {
    let zero = Decimal::from_integer(0).map_err(|_| Failure::Invalid)?;
    if used < zero || limit <= zero {
        return Err(Failure::Invalid);
    }
    if used >= limit {
        return Ok(1_000_000);
    }
    let mut rem = nanos(used)?;
    let divisor = nanos(limit)?;
    let mut result = 0;
    for _ in 0..6 {
        let mut digit = 0;
        let mut next = 0;
        for _ in 0..10 {
            if next >= divisor - rem {
                next -= divisor - rem;
                digit += 1;
            } else {
                next += rem;
            }
        }
        result = result * 10 + digit;
        rem = next;
    }
    Ok(result + u32::from(rem > divisor - rem || (rem == divisor - rem && result % 2 == 1)))
}
fn label(minutes: u32) -> String {
    if minutes != 0 && minutes.is_multiple_of(1440) {
        format!("{}d", minutes / 1440)
    } else if minutes != 0 && minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}
fn window(mapping: &Window, scope: &Scope<'_>) -> Result<QuotaWindow, Failure> {
    let group = match mapping.group.as_ref() {
        None => None,
        Some(expr) => Some(
            string(Some(expr), scope, true)
                .map_err(|_| Failure::Invalid)?
                .filter(|name| !name.trim().is_empty())
                .ok_or(Failure::Invalid)?,
        ),
    };
    let id = string(Some(&mapping.id), scope, true)?.ok_or(Failure::Missing)?;
    let unit = unit(
        string(mapping.unit.as_ref(), scope, false)?.as_deref(),
        string(mapping.currency.as_ref(), scope, false)?.as_deref(),
        "percent",
        false,
    )?;
    let used = decimal(mapping.used.as_ref(), scope, false)?;
    let limit = decimal(mapping.limit.as_ref(), scope, false)?;
    let used_ppm = if mapping.used_percent.is_some() {
        let percent =
            decimal(mapping.used_percent.as_ref(), scope, true)?.ok_or(Failure::Missing)?;
        ppm(
            percent,
            Decimal::from_integer(100).map_err(|_| Failure::Invalid)?,
        )?
    } else {
        ppm(
            used.ok_or(Failure::Missing)?,
            limit.ok_or(Failure::Missing)?,
        )?
    };
    let window_minutes = match field(
        mapping.window_minutes.as_ref(),
        scope,
        FieldType::NonNegativeInteger,
        false,
    )? {
        Some(Value::Integer(v)) => Some(u32::try_from(v).map_err(|_| Failure::Invalid)?),
        None => None,
        _ => return Err(Failure::Invalid),
    };
    let resets_at = match field(mapping.resets_at.as_ref(), scope, FieldType::Time, false)? {
        Some(Value::Time(v)) => Some(v),
        None => None,
        _ => return Err(Failure::Invalid),
    };
    Ok(QuotaWindow {
        group,
        id,
        label: string(mapping.label.as_ref(), scope, false)?.or_else(|| window_minutes.map(label)),
        used_ppm,
        used,
        limit,
        unit,
        window_minutes,
        resets_at,
    })
}
fn balance(mapping: &plugin::Balance, scope: &Scope<'_>) -> Result<Balance, Failure> {
    Ok(Balance {
        id: string(Some(&mapping.id), scope, true)?.ok_or(Failure::Missing)?,
        label: string(mapping.label.as_ref(), scope, false)?,
        amount: decimal(Some(&mapping.amount), scope, true)?.ok_or(Failure::Missing)?,
        total: decimal(mapping.total.as_ref(), scope, false)?,
        unit: unit(
            string(mapping.unit.as_ref(), scope, false)?.as_deref(),
            string(mapping.currency.as_ref(), scope, false)?.as_deref(),
            "money",
            true,
        )?,
    })
}
type Item<'a> = (Option<&'a Json>, Option<&'a str>);

fn expand<'a>(each: Option<&Each>, scope: &Scope<'a>) -> Result<Vec<Item<'a>>, Failure> {
    let Some(each) = each else {
        return Ok(vec![(None, None)]);
    };
    let source = each
        .response
        .as_ref()
        .and_then(|id| scope.responses.and_then(|r| r.get(id)))
        .and_then(|value| value.pointer(&each.path))
        .ok_or(Failure::Missing)?;
    let items: Vec<_> = match source {
        Json::Array(values) => values.iter().map(|value| (Some(value), None)).collect(),
        Json::Object(values) => values
            .iter()
            .map(|(key, value)| (Some(value), Some(key.as_str())))
            .collect(),
        _ => return Err(Failure::Invalid),
    };
    let mut result = Vec::new();
    for (item, key) in items {
        let item_scope = Scope {
            item,
            key,
            ..*scope
        };
        let mut accepted = true;
        for condition in each.r#where.as_deref().unwrap_or_default() {
            if !plugin::eval_condition(condition, &item_scope).map_err(|_| Failure::Invalid)? {
                accepted = false;
                break;
            }
        }
        if accepted {
            result.push((item, key));
        }
    }
    Ok(result)
}
pub(crate) fn map_report(
    mapping: &QuotaMapping,
    responses: &BTreeMap<String, Json>,
    inputs: &BTreeMap<String, Json>,
    now: Timestamp,
) -> Result<QuotaReport, QuotaError> {
    fn invalid(_: Failure) -> QuotaError {
        error(QuotaErrorKind::BadResponse, "额度映射失败")
    }
    let null = Json::Null;
    let scope = Scope {
        record: &null,
        responses: Some(responses),
        inputs: Some(inputs),
        ..Default::default()
    };
    let plan =
        match field(mapping.plan.as_ref(), &scope, FieldType::String, false).map_err(invalid)? {
            Some(Value::String(v)) => Some(v),
            None => None,
            _ => return Err(invalid(Failure::Invalid)),
        };
    let mut windows = Vec::new();
    let mut balances = Vec::new();
    let mut ids = HashSet::new();
    for mapping in mapping.window.as_deref().unwrap_or_default() {
        let items = match expand(mapping.each.as_ref(), &scope) {
            Err(Failure::Missing) if mapping.optional == Some(true) => continue,
            result => result.map_err(invalid)?,
        };
        for (item, key) in items {
            let scope = Scope { item, key, ..scope };
            let value = match window(mapping, &scope) {
                Err(Failure::Missing) if mapping.optional == Some(true) => continue,
                result => result.map_err(invalid)?,
            };
            if !ids.insert(value.id.clone()) {
                return Err(invalid(Failure::Invalid));
            }
            windows.push(value);
        }
    }
    ids.clear();
    for mapping in mapping.balance.as_deref().unwrap_or_default() {
        let items = match expand(mapping.each.as_ref(), &scope) {
            Err(Failure::Missing) if mapping.optional == Some(true) => continue,
            result => result.map_err(invalid)?,
        };
        for (item, key) in items {
            let scope = Scope { item, key, ..scope };
            let value = match balance(mapping, &scope) {
                Err(Failure::Missing) if mapping.optional == Some(true) => continue,
                result => result.map_err(invalid)?,
            };
            if !ids.insert(value.id.clone()) {
                return Err(invalid(Failure::Invalid));
            }
            balances.push(value);
        }
    }
    Ok(QuotaReport {
        plan,
        windows,
        balances,
        fetched_at: now,
    })
}
