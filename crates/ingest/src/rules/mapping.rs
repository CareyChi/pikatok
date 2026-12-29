use std::{collections::HashSet, fmt};

use jiff::Timestamp;
use model::{
    Currency, Decimal, Granularity, Money, QuotaWindow, RequestTiming, SessionInfo, TokenCounts,
    Unit, UsageRecord,
};
use plugin::{
    DeltaState, Emit, EvalError, Expr, FieldType, Position, RequestTimingEmit, Scope,
    SessionInfoEmit, Stream, StringExpr, Value, Window, eval_expr, eval_field,
};
use serde_json::Value as Json;

use super::{conditions, expand};
use crate::IngestError;

#[derive(Debug)]
pub(super) struct Failure {
    field: String,
    kind: &'static str,
}

impl Failure {
    pub(super) fn new(field: &str, kind: &'static str) -> Self {
        Self {
            field: field.into(),
            kind,
        }
    }

    pub(super) fn eval(field: &str, error: &EvalError) -> Self {
        let kind = match error {
            EvalError::Missing => "Missing",
            EvalError::Type(_) => "Type",
            EvalError::Range => "Range",
            EvalError::Negative => "Negative",
            EvalError::DivisionByZero => "DivisionByZero",
            EvalError::IntegerConversion => "IntegerConversion",
            EvalError::Decimal(_) => "Decimal",
            EvalError::Time(_) => "Time",
            EvalError::Regex(_) => "Regex",
            EvalError::Json(_) => "Json",
            EvalError::Form(_) => "Form",
            EvalError::DeltaInEach => "DeltaInEach",
            EvalError::Delta(_) => "Delta",
            EvalError::DeltaPosition => "DeltaPosition",
            EvalError::EmptyOperands(_) => "EmptyOperands",
            EvalError::ConflictingConversions => "ConflictingConversions",
            EvalError::RegexGroupOutOfRange(_) => "RegexGroupOutOfRange",
            EvalError::FloatConstant => "FloatConstant",
        };
        Self::new(field, kind)
    }

    pub(super) fn manifest(self) -> IngestError {
        IngestError::Manifest(self.to_string())
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.field)
    }
}

pub(super) fn to_json(value: Value) -> Result<Json, EvalError> {
    Ok(match value {
        Value::Integer(value) => {
            Json::Number(serde_json::Number::from_i128(value).ok_or(EvalError::Range)?)
        }
        Value::Decimal(value) => Json::Number(value.to_string().parse()?),
        Value::String(value) => Json::String(value),
        Value::Boolean(value) => Json::Bool(value),
        Value::Json(value) => value,
        Value::Time(_) => return Err(EvalError::Type("JSON 值")),
    })
}

trait Field: Sized {
    const KIND: FieldType;
    fn from_value(value: Value) -> Result<Self, EvalError>;
}

macro_rules! field {
    ($type:ty, $kind:ident, $variant:ident, $convert:expr) => {
        impl Field for $type {
            const KIND: FieldType = FieldType::$kind;

            fn from_value(value: Value) -> Result<Self, EvalError> {
                match value {
                    Value::$variant(value) => ($convert)(value),
                    _ => Err(EvalError::Type(stringify!($variant))),
                }
            }
        }
    };
}

field!(String, String, String, Ok);
field!(bool, Boolean, Boolean, Ok);
field!(Timestamp, Time, Time, Ok);
field!(Decimal, Decimal, Decimal, Ok);
field!(u64, NonNegativeInteger, Integer, |value| u64::try_from(
    value
)
.map_err(|_| EvalError::Range));
field!(u32, NonNegativeInteger, Integer, |value| u32::try_from(
    value
)
.map_err(|_| EvalError::Range));

pub(super) struct Fields<'a, 'd> {
    scope: Scope<'a>,
    delta: &'d mut DeltaState,
    position: Position<'a>,
}

impl<'a, 'd> Fields<'a, 'd> {
    pub(super) fn new(scope: Scope<'a>, delta: &'d mut DeltaState, position: Position<'a>) -> Self {
        Self {
            scope,
            delta,
            position,
        }
    }

    fn at<'s>(scope: &Scope<'a>, position: Position<'a>, field: &'s str) -> Scope<'s>
    where
        'a: 's,
    {
        Scope {
            position: Some(Position { field, ..position }),
            ..*scope
        }
    }

    fn field<T: Field>(
        &mut self,
        field: &str,
        expr: Option<&Expr>,
        required: bool,
    ) -> Result<Option<T>, Failure> {
        let Some(expr) = expr else {
            return if required {
                Err(Failure::new(field, "Missing"))
            } else {
                Ok(None)
            };
        };
        let scope = Self::at(&self.scope, self.position, field);
        eval_field(expr, &scope, self.delta, T::KIND, required)
            .and_then(|value| value.map(T::from_value).transpose())
            .map_err(|error| Failure::eval(field, &error))
    }

    // 普通用量的可选计时不是记账依据；无效或 SQLite INTEGER 无法表示时仅省略该项。
    fn usage_ms(&mut self, field: &str, expr: Option<&Expr>) -> Option<u64> {
        self.field::<u64>(field, expr, false)
            .ok()
            .flatten()
            .filter(|&ms| i64::try_from(ms).is_ok())
    }

    fn required<T: Field>(&mut self, field: &str, expr: Option<&Expr>) -> Result<T, Failure> {
        self.field(field, expr, true)?
            .ok_or_else(|| Failure::new(field, "Missing"))
    }

    fn time(&mut self, field: &str, expr: Option<&Expr>) -> Result<Timestamp, Failure> {
        let time = self.required(field, expr)?;
        if expr.is_some_and(|expr| expr.time.is_none()) {
            return Err(Failure::new(field, "Form"));
        }
        Ok(time)
    }

    fn string_expr(
        &mut self,
        field: &str,
        expr: Option<&StringExpr>,
    ) -> Result<Option<String>, Failure> {
        match expr {
            Some(StringExpr::Literal(text)) => Ok(Some(text.clone())),
            Some(StringExpr::Expr(expr)) => self.field(field, Some(expr), false),
            None => Ok(None),
        }
    }

    fn dedup(&mut self, exprs: Option<&[Expr]>) -> Result<Vec<Option<Json>>, Failure> {
        let Some(exprs) = exprs.filter(|exprs| !exprs.is_empty()) else {
            return Err(Failure::new("emit.dedup", "Missing"));
        };
        let mut parts = Vec::with_capacity(exprs.len());
        let mut failure = None;
        for (index, expr) in exprs.iter().enumerate() {
            let field = format!("emit.dedup[{index}]");
            let scope = Self::at(&self.scope, self.position, &field);
            let part = eval_expr(expr, &scope, self.delta).and_then(|value| {
                value
                    .map(|value| match value {
                        Value::Time(time) => Ok(Json::String(time.to_string())),
                        value => to_json(value),
                    })
                    .transpose()
            });
            match part {
                Ok(Some(value)) if !value.is_null() => parts.push(Some(value)),
                Ok(_) => failure = Some(Failure::new(&field, "Missing")),
                Err(error) => failure = Some(Failure::eval(&field, &error)),
            }
        }
        failure.map_or(Ok(parts), Err)
    }

    pub(super) fn emit(
        &mut self,
        emit: &Emit,
        plugin_id: &str,
        stream: &Stream,
    ) -> Result<UsageRecord, Failure> {
        // 各字段先求值，使其他字段失败时同一规则的 delta 仍能更新。
        let ts = self.time("emit.timestamp", emit.timestamp.as_ref());
        let model = self.required("emit.model", emit.model.as_ref());
        let effort = self.field::<String>("emit.effort", emit.effort.as_ref(), false);
        let parts = self.dedup(emit.dedup.as_deref());
        let input = self.required("emit.input", emit.input.as_ref());
        let output = self.required("emit.output", emit.output.as_ref());
        let cache_read = self.field("emit.cache_read", emit.cache_read.as_ref(), false);
        let cache_write_5m = self.field("emit.cache_write_5m", emit.cache_write_5m.as_ref(), false);
        let cache_write_1h = self.field("emit.cache_write_1h", emit.cache_write_1h.as_ref(), false);
        let reasoning = self.field("emit.reasoning", emit.reasoning.as_ref(), false);
        let session = self.field("emit.session", emit.session.as_ref(), false);
        let session_title =
            self.field::<String>("emit.session_title", emit.session_title.as_ref(), false);
        let cwd = self.field("emit.cwd", emit.cwd.as_ref(), false);
        let provider = self.field("emit.provider", emit.provider.as_ref(), false);
        let tier = self.field::<String>("emit.service_tier", emit.service_tier.as_ref(), false);
        let subagent = self.field("emit.subagent", emit.subagent.as_ref(), false);
        let duration_ms = self.usage_ms("emit.duration_ms", emit.duration_ms.as_ref());
        let first_token_ms = self
            .usage_ms("emit.first_token_ms", emit.first_token_ms.as_ref())
            .filter(|&first| duration_ms.is_none_or(|total| first <= total));
        let cost = self.field("emit.reported_cost", emit.reported_cost.as_ref(), false);
        let currency = self.field::<String>(
            "emit.reported_currency",
            emit.reported_currency.as_ref(),
            false,
        );

        let parts = parts?;
        let dedup =
            model::dedup_key(plugin_id, &parts).map_err(|_| Failure::new("emit.dedup", "Dedup"))?;
        let dedup_parts = parts.into_iter().flatten().collect();
        let tokens = TokenCounts {
            input: input?,
            output: output?,
            cache_read: cache_read?.unwrap_or_default(),
            cache_write_5m: cache_write_5m?.unwrap_or_default(),
            cache_write_1h: cache_write_1h?.unwrap_or_default(),
            reasoning: reasoning?.unwrap_or_default(),
        };
        if tokens.reasoning > tokens.output {
            return Err(Failure::new("emit.reasoning", "Range"));
        }
        let service_tier = tier?
            .as_deref()
            .unwrap_or("standard")
            .parse()
            .map_err(|_| Failure::new("emit.service_tier", "Type"))?;
        let reported_cost = match (
            cost?,
            currency?
                .as_deref()
                .map_or(Some(Currency::Usd), parse_currency),
        ) {
            (Some(cost), Some(currency)) => Some(money(cost, currency)?),
            _ => None,
        };

        Ok(UsageRecord {
            plugin_id: plugin_id.into(),
            stream_id: stream.id.clone(),
            dedup,
            dedup_parts,
            ts: ts?,
            model: model?,
            effort: effort?.filter(|value| !value.trim().is_empty()),
            provider: provider?,
            service_tier,
            session: session?,
            session_title: session_title?.as_deref().and_then(normalize_session_title),
            cwd: cwd?,
            subagent: subagent?.unwrap_or_default(),
            granularity: stream.granularity.unwrap_or(Granularity::Request),
            tokens,
            reported_cost,
            duration_ms,
            first_token_ms,
        })
    }

    pub(super) fn request_timing(
        &mut self,
        emit: &RequestTimingEmit,
        plugin_id: &str,
    ) -> Result<RequestTiming, Failure> {
        let parts = self.dedup(Some(&emit.dedup))?;
        let dedup = model::dedup_key(plugin_id, &parts)
            .map_err(|_| Failure::new("request_timing.dedup", "Dedup"))?;
        let duration_ms: u64 =
            self.required("request_timing.duration_ms", Some(&emit.duration_ms))?;
        let first_token_ms: Option<u64> = self.field(
            "request_timing.first_token_ms",
            emit.first_token_ms.as_ref(),
            false,
        )?;
        if duration_ms == 0
            || duration_ms > i64::MAX as u64
            || first_token_ms.is_some_and(|first| first > duration_ms)
        {
            return Err(Failure::new("request_timing.duration_ms", "Range"));
        }
        Ok(RequestTiming {
            plugin_id: plugin_id.into(),
            dedup,
            duration_ms,
            first_token_ms,
        })
    }

    pub(super) fn session_info(
        &mut self,
        emit: &SessionInfoEmit,
        plugin_id: &str,
    ) -> Result<Option<SessionInfo>, Failure> {
        // 名称表达式可读取本行与已有变量，但不向用量的 delta/elapsed 检查点写入基准或关联键。
        let mut scratch = DeltaState::default();
        let mut fields = Fields::new(Scope { ..self.scope }, &mut scratch, self.position);
        fields.project_session_info(emit, plugin_id)
    }

    fn project_session_info(
        &mut self,
        emit: &SessionInfoEmit,
        plugin_id: &str,
    ) -> Result<Option<SessionInfo>, Failure> {
        let session = self.required::<String>("session_info.session", Some(&emit.session))?;
        if session.trim().is_empty() {
            return Err(Failure::new("session_info.session", "Missing"));
        }
        let prompt = self
            .field::<String>("session_info.prompt", emit.prompt.as_ref(), false)?
            .as_deref()
            .and_then(model::prompt_preview);
        let title = self
            .field::<String>("session_info.title", emit.title.as_ref(), false)?
            .filter(|s| !s.trim().is_empty())
            .as_deref()
            .and_then(normalize_session_title);
        let parent = self
            .field::<String>("session_info.parent", emit.parent.as_ref(), false)?
            .filter(|s| !s.trim().is_empty());
        if title.is_none() && prompt.is_none() && parent.is_none() {
            return Ok(None);
        }
        let time = self.field::<Timestamp>("session_info.time", emit.time.as_ref(), false)?;
        Ok(Some(SessionInfo {
            plugin_id: plugin_id.into(),
            session,
            title,
            prompt,
            parent,
            time,
        }))
    }

    pub(super) fn quota(
        &mut self,
        windows: &[Window],
        at: Option<&Expr>,
    ) -> Result<(Vec<QuotaWindow>, Timestamp), Failure> {
        let at = self.time("quota_time", at);
        let mut output = Vec::new();
        let mut ids = HashSet::new();
        let mut failure = None;
        for (index, window) in windows.iter().enumerate() {
            let mut visit = |scope| {
                let mut fields = Fields::new(scope, self.delta, self.position);
                let result = match &window.each {
                    Some(each) => match conditions(each.r#where.as_deref(), &fields.scope) {
                        Ok(true) => fields.window(index, window).map(Some),
                        Ok(false) => Ok(None),
                        Err(error) => {
                            Err(Failure::eval(&format!("quota[{index}].each.where"), &error))
                        }
                    },
                    None => fields.window(index, window).map(Some),
                };
                match result {
                    Ok(Some(window)) => {
                        if ids.insert(window.id.clone()) {
                            output.push(window);
                        } else {
                            failure =
                                Some(Failure::new(&format!("quota[{index}].id"), "bad_response"));
                        }
                    }
                    Ok(None) => {}
                    Err(error) if window.optional == Some(true) && error.kind == "Missing" => {}
                    Err(error) => failure = Some(error),
                }
            };
            let scope = Scope { ..self.scope };
            if let Some(each) = &window.each {
                if let Err(error) = expand(each, &scope, visit) {
                    failure = Some(error);
                }
            } else {
                visit(scope);
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok((output, at?))
    }

    fn window(&mut self, index: usize, window: &Window) -> Result<QuotaWindow, Failure> {
        let field = |name| format!("quota[{index}].{name}");
        let id = self.string_expr(&field("id"), Some(&window.id));
        let label = self.string_expr(&field("label"), window.label.as_ref());
        let unit = self.string_expr(&field("unit"), window.unit.as_ref());
        let currency = self.string_expr(&field("currency"), window.currency.as_ref());
        let percent = self.field(&field("used_percent"), window.used_percent.as_ref(), false);
        let used = self.field::<Decimal>(&field("used"), window.used.as_ref(), false);
        let limit = self.field::<Decimal>(&field("limit"), window.limit.as_ref(), false);
        let window_minutes = self.field(
            &field("window_minutes"),
            window.window_minutes.as_ref(),
            false,
        );
        let resets_at = self.field(&field("resets_at"), window.resets_at.as_ref(), false);

        // 先传播求值错误，再判断可选窗口是否缺少必需值。
        let (id, label, unit, currency) = (id?, label?, unit?, currency?);
        let (percent, used, limit) = (percent?, used?, limit?);
        let (window_minutes, resets_at) = (window_minutes?, resets_at?);
        let id = id.ok_or_else(|| Failure::new(&field("id"), "Missing"))?;
        let unit = match unit.as_deref().unwrap_or("percent") {
            "percent" => Unit::Percent,
            "tokens" => Unit::Tokens,
            "requests" => Unit::Requests,
            "credits" => Unit::Credits,
            "money" => {
                let name = currency
                    .as_deref()
                    .ok_or_else(|| Failure::new(&field("currency"), "Missing"))?;
                Unit::Money(
                    parse_currency(name).ok_or_else(|| Failure::new(&field("currency"), "Type"))?,
                )
            }
            _ => return Err(Failure::new(&field("unit"), "Type")),
        };
        let zero = Decimal::from_integer(0)
            .map_err(|error| Failure::eval(&field("used_percent"), &error.into()))?;
        let used_ppm = if window.used_percent.is_some() {
            let percent = percent.ok_or_else(|| Failure::new(&field("used_percent"), "Missing"))?;
            if percent < zero {
                return Err(Failure::new(&field("used_percent"), "Negative"));
            }
            percent_ppm(percent).map_err(|error| Failure::eval(&field("used_percent"), &error))?
        } else {
            let used = used.ok_or_else(|| Failure::new(&field("used"), "Missing"))?;
            let limit = limit.ok_or_else(|| Failure::new(&field("limit"), "Missing"))?;
            if used < zero {
                return Err(Failure::new(&field("used"), "Negative"));
            }
            if limit <= zero {
                return Err(Failure::new(&field("limit"), "Range"));
            }
            if used >= limit {
                1_000_000
            } else {
                ratio_ppm(used, limit).map_err(|error| Failure::eval(&field("used"), &error))?
            }
        };
        Ok(QuotaWindow {
            group: None,
            id,
            label: label.or_else(|| window_minutes.map(window_label)),
            used_ppm,
            used,
            limit,
            unit,
            window_minutes,
            resets_at,
        })
    }
}

fn normalize_session_title(title: &str) -> Option<String> {
    if title.is_empty() {
        None
    } else {
        Some(title.chars().take(200).collect())
    }
}

fn window_label(minutes: u32) -> String {
    if minutes != 0 && minutes.is_multiple_of(1440) {
        format!("{}d", minutes / 1440)
    } else if minutes != 0 && minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{minutes}m")
    }
}

fn parse_currency(value: &str) -> Option<Currency> {
    match value {
        "USD" => Some(Currency::Usd),
        "CNY" => Some(Currency::Cny),
        _ => None,
    }
}

fn money(cost: Decimal, currency: Currency) -> Result<Money, Failure> {
    let nanos = Decimal::from_integer(1_000_000_000)
        .and_then(|scale| cost.checked_mul(scale))
        .and_then(Decimal::to_integer)
        .ok()
        .and_then(|nanos| i64::try_from(nanos).ok())
        .ok_or_else(|| Failure::new("emit.reported_cost", "Range"))?;
    Ok(Money {
        nano: nanos,
        currency,
    })
}

fn percent_ppm(value: Decimal) -> Result<u32, EvalError> {
    let scaled = value
        .min(Decimal::from_integer(100)?)
        .checked_mul(Decimal::from_integer(10_000)?)?;
    let nanos = scaled
        .checked_mul(Decimal::from_integer(1_000_000_000)?)?
        .to_integer()?;
    let whole = nanos / 1_000_000_000;
    let fraction = nanos % 1_000_000_000;
    let round_up = fraction > 500_000_000 || (fraction == 500_000_000 && whole % 2 == 1);
    u32::try_from(whole + i128::from(round_up)).map_err(|_| EvalError::Range)
}

fn ratio_ppm(used: Decimal, limit: Decimal) -> Result<u32, EvalError> {
    // 两个值都按 9 位小数取整数，公共倍率在比值中抵消。
    let mut remainder = nonnegative_nanos(used)?;
    let divisor = nonnegative_nanos(limit)?;
    let mut ppm = 0;
    for _ in 0..6 {
        // 每次取一位商，逐次相加并约去除数，避免直接乘十溢出。
        let mut digit = 0;
        let mut next = 0;
        for _ in 0..10 {
            if next >= divisor - remainder {
                next -= divisor - remainder;
                digit += 1;
            } else {
                next += remainder;
            }
        }
        ppm = ppm * 10 + digit;
        remainder = next;
    }
    let round_up =
        remainder > divisor - remainder || (remainder == divisor - remainder && ppm % 2 == 1);
    Ok(ppm + u32::from(round_up))
}

fn nonnegative_nanos(value: Decimal) -> Result<u128, EvalError> {
    let mut digits = value.to_string();
    let places = digits.find('.').map_or(0, |point| {
        digits.remove(point);
        (digits.len() - point) as u32
    });
    let digits = digits.parse::<u128>().map_err(|_| EvalError::Range)?;
    Ok(digits * 10_u128.pow(9 - places))
}
