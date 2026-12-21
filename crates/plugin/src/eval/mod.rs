mod condition;
mod number;

use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{Arc, LazyLock, Mutex},
};

use jiff::Timestamp;
use model::{Decimal, DecimalError};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};

use crate::{Conversion, Expr, ExprKey, FilePart, TimeFormat};

pub use condition::eval_condition;
use number::{Number, fraction_ppm_from_json, integer_from_json, plain_json_number};

fn compiled_regex(pattern: &str) -> Result<Arc<Regex>, EvalError> {
    // 清单模式按字符串复用，生命周期与进程一致。
    static CACHE: LazyLock<Mutex<HashMap<String, Arc<Regex>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut cache = CACHE.lock().expect("正则缓存锁已中毒");
    if let Some(regex) = cache.get(pattern) {
        return Ok(Arc::clone(regex));
    }
    let regex = Arc::new(Regex::new(pattern)?);
    cache.insert(pattern.to_owned(), Arc::clone(&regex));
    Ok(regex)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Integer(i128),
    Decimal(Decimal),
    String(String),
    Boolean(bool),
    Json(Json),
    Time(Timestamp),
}

#[derive(Debug, Clone, Copy)]
pub enum FieldType {
    Integer,
    NonNegativeInteger,
    Decimal,
    String,
    Boolean,
    Time,
}

#[derive(Debug, thiserror::Error)]
pub enum EvalError {
    #[error("必填字段缺失或为 null")]
    Missing,
    #[error("值的类型不符，应为{0}")]
    Type(&'static str),
    #[error("数值超出范围")]
    Range,
    #[error("值不能为负数")]
    Negative,
    #[error("除数为零")]
    DivisionByZero,
    #[error("不能转换为整数")]
    IntegerConversion,
    #[error("十进制求值失败：{0}")]
    Decimal(#[from] DecimalError),
    #[error("时间解析失败：{0}")]
    Time(#[from] jiff::Error),
    #[error("正则无效：{0}")]
    Regex(#[from] regex::Error),
    #[error("JSON 转换失败：{0}")]
    Json(#[from] serde_json::Error),
    #[error("缺少运算所需的清单字段：{0}")]
    Form(&'static str),
    #[error("each 内不能使用 delta")]
    DeltaInEach,
    #[error("delta 操作数求值失败：{0}")]
    Delta(#[source] Arc<Self>),
    #[error("delta 需要稳定的清单位置")]
    DeltaPosition,
    #[error("{0} 的操作数数组不能为空")]
    EmptyOperands(&'static str),
    #[error("as 和 time 不能同时使用")]
    ConflictingConversions,
    #[error("正则捕获组索引超出范围：{0}")]
    RegexGroupOutOfRange(u64),
    #[error("表达式不接受 TOML 浮点数常量")]
    FloatConstant,
}

#[derive(Debug, Clone, Copy)]
pub struct FileInfo<'a> {
    pub path: &'a Path,
    pub relative: &'a Path,
}

/// 字段的根位置。求值器附加子表达式路径，形成完整的 delta 基准键。
#[derive(Debug, Clone, Copy)]
pub struct Position<'a> {
    pub stream: &'a str,
    pub rule: usize,
    pub field: &'a str,
}

#[derive(Debug, Default)]
pub struct Scope<'a> {
    pub record: &'a Json,
    /// JSONL 使用不含行尾换行符的原始字节。其他来源使用规范 JSON。
    pub raw_line: Option<&'a [u8]>,
    pub context: Option<&'a BTreeMap<String, Json>>,
    pub file: Option<FileInfo<'a>>,
    /// 存在时表示正在遍历 each，数组元素也必须设置 item。
    pub item: Option<&'a Json>,
    pub key: Option<&'a str>,
    /// 只传入非 secret 的账户输入。
    pub inputs: Option<&'a BTreeMap<String, Json>>,
    pub responses: Option<&'a BTreeMap<String, Json>>,
    pub position: Option<Position<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
enum ElapsedKey {
    String(String),
    Number(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ElapsedEntry {
    key: ElapsedKey,
    start: Option<Timestamp>,
    last_used_start: Option<Timestamp>,
}

/// 每个文件单独维护。开始处理下一条记录前调用 begin_record。
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DeltaState {
    baselines: BTreeMap<String, Number>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    elapsed: BTreeMap<String, ElapsedEntry>,
    #[serde(skip)]
    cache: BTreeMap<String, Result<Option<Number>, Arc<EvalError>>>,
    #[serde(skip)]
    elapsed_cache: BTreeMap<String, Result<Option<i128>, Arc<EvalError>>>,
}

impl DeltaState {
    pub fn begin_record(&mut self) {
        self.cache.clear();
        self.elapsed_cache.clear();
    }
}

pub fn eval_expr(
    expr: &Expr,
    scope: &Scope<'_>,
    state: &mut DeltaState,
) -> Result<Option<Value>, EvalError> {
    let root = scope.position.map(|position| {
        format!(
            "{}:{}:{}:{}:{}",
            position.stream.len(),
            position.stream,
            position.rule,
            position.field.len(),
            position.field
        )
    });
    let mut evaluator = Evaluator { scope, state };
    let path = root.as_deref().unwrap_or("");
    evaluator.prepare_deltas(expr, path)?;
    evaluator.eval(expr, path)?.map(materialize).transpose()
}

pub fn eval_field(
    expr: &Expr,
    scope: &Scope<'_>,
    state: &mut DeltaState,
    kind: FieldType,
    required: bool,
) -> Result<Option<Value>, EvalError> {
    let Some(value) = eval_expr(expr, scope, state)? else {
        return if required {
            Err(EvalError::Missing)
        } else {
            Ok(None)
        };
    };
    let value = match (kind, value) {
        (FieldType::NonNegativeInteger, Value::Integer(n)) if n < 0 => {
            return Err(EvalError::Negative);
        }
        (FieldType::Integer | FieldType::NonNegativeInteger, value @ Value::Integer(_))
        | (FieldType::String, value @ Value::String(_))
        | (FieldType::Boolean, value @ Value::Boolean(_))
        | (FieldType::Time, value @ Value::Time(_)) => value,
        (FieldType::Decimal, value) => Value::Decimal(to_decimal(value)?),
        (FieldType::Integer | FieldType::NonNegativeInteger, _) => {
            return Err(EvalError::Type("整数"));
        }
        (FieldType::String, _) => return Err(EvalError::Type("字符串")),
        (FieldType::Boolean, _) => return Err(EvalError::Type("布尔值")),
        (FieldType::Time, _) => return Err(EvalError::Type("时间")),
    };
    Ok(Some(value))
}

fn json_value(value: &Json) -> Value {
    match value {
        Json::Bool(value) => Value::Boolean(*value),
        Json::String(value) => Value::String(value.clone()),
        value => Value::Json(value.clone()),
    }
}

fn materialize(value: Value) -> Result<Value, EvalError> {
    match value {
        Value::Json(Json::Number(_)) => Ok(Number::try_from(value)?.into()),
        value => Ok(value),
    }
}

fn from_json(value: Option<&Json>) -> Result<Option<Value>, EvalError> {
    match value {
        Some(value) => Ok(Some(json_value(value))),
        None => Ok(None),
    }
}

fn literal(value: &toml::Value) -> Result<Json, EvalError> {
    Ok(match value {
        toml::Value::Float(_) => return Err(EvalError::FloatConstant),
        toml::Value::Array(values) => {
            Json::Array(values.iter().map(literal).collect::<Result<_, _>>()?)
        }
        toml::Value::Table(values) => Json::Object(
            values
                .iter()
                .map(|(key, value)| Ok((key.clone(), literal(value)?)))
                .collect::<Result<_, EvalError>>()?,
        ),
        value => serde_json::to_value(value)?,
    })
}

fn to_decimal(value: Value) -> Result<Decimal, EvalError> {
    match value {
        Value::String(value) => Ok(value.parse()?),
        value => Number::try_from(value)?.decimal(),
    }
}

fn scalar_text(value: Value) -> Result<String, EvalError> {
    match materialize(value)? {
        Value::String(value) => Ok(value),
        Value::Integer(value) => Ok(value.to_string()),
        Value::Decimal(value) => Ok(value.to_string()),
        _ => Err(EvalError::Type("字符串或数字")),
    }
}

fn convert(value: Value, conversion: &Conversion) -> Result<Value, EvalError> {
    match conversion {
        Conversion::Int => match value {
            Value::Integer(_) => Ok(value),
            Value::Json(Json::Number(value)) => {
                Ok(Value::Integer(integer_from_json(&value.to_string())?))
            }
            Value::Decimal(value) => Ok(Value::Integer(value.to_integer()?)),
            Value::String(value) => Ok(Value::Integer(
                value.parse().map_err(|_| EvalError::IntegerConversion)?,
            )),
            _ => Err(EvalError::Type("整数、整数字符串或无小数部分的数字")),
        },
        Conversion::Decimal => Ok(Value::Decimal(to_decimal(value)?)),
        Conversion::String => Ok(Value::String(decimal_text(value)?)),
        Conversion::FractionPpm => {
            let text = match value {
                Value::Json(Json::Number(number)) => number.to_string(),
                Value::Integer(integer) => integer.to_string(),
                Value::Decimal(decimal) => decimal.to_string(),
                _ => return Err(EvalError::Type("0 到 1 的数字")),
            };
            Ok(Value::Integer(fraction_ppm_from_json(&text)?))
        }
    }
}

fn elapsed_key(value: Value) -> Result<ElapsedKey, EvalError> {
    match value {
        Value::String(value) => Ok(ElapsedKey::String(value)),
        Value::Integer(value) => Ok(ElapsedKey::Number(value.to_string())),
        Value::Decimal(value) => Ok(ElapsedKey::Number(value.to_string())),
        Value::Json(Json::Number(value)) => {
            Ok(ElapsedKey::Number(plain_json_number(&value.to_string())?))
        }
        _ => Err(EvalError::Type("字符串或数字")),
    }
}

fn decimal_text(value: Value) -> Result<String, EvalError> {
    match value {
        Value::Json(Json::Number(value)) => plain_json_number(&value.to_string()),
        value => scalar_text(value),
    }
}

fn parse_time(value: Value, format: &TimeFormat) -> Result<Value, EvalError> {
    let time = match (format, materialize(value)?) {
        (TimeFormat::Rfc3339, Value::String(value)) => value.parse()?,
        (TimeFormat::UnixS, Value::Integer(value)) => {
            Timestamp::from_second(i64::try_from(value).map_err(|_| EvalError::Range)?)?
        }
        (TimeFormat::UnixMs, Value::Integer(value)) => {
            Timestamp::from_millisecond(i64::try_from(value).map_err(|_| EvalError::Range)?)?
        }
        (TimeFormat::Rfc3339, _) => return Err(EvalError::Type("RFC 3339 字符串")),
        _ => return Err(EvalError::Type("Unix 时间整数")),
    };
    Ok(Value::Time(time))
}

struct Evaluator<'a, 'scope> {
    scope: &'a Scope<'scope>,
    state: &'a mut DeltaState,
}

impl Evaluator<'_, '_> {
    fn prepare_deltas(&mut self, expr: &Expr, path: &str) -> Result<(), EvalError> {
        for (name, values) in [
            ("first", &expr.first),
            ("max", &expr.max),
            ("sum", &expr.sum),
            ("sub", &expr.sub),
            ("mul", &expr.mul),
            ("div", &expr.div),
            ("elapsed", &expr.elapsed),
            ("concat", &expr.concat),
        ] {
            if let Some(values) = values {
                for (index, child) in values.iter().enumerate() {
                    self.prepare_deltas(child, &format!("{path}/{name}/{index}"))?;
                }
            }
        }
        for (name, child) in [
            ("find", &expr.find),
            ("map", &expr.map),
            ("regex", &expr.regex),
            ("delta", &expr.delta),
        ] {
            if let Some(child) = child {
                self.prepare_deltas(child, &format!("{path}/{name}"))?;
            }
        }
        if let Some(ExprKey::Expr(key)) = &expr.key {
            self.prepare_deltas(key, &format!("{path}/key"))?;
        }
        if let Some(child) = &expr.delta {
            if self.scope.item.is_some() {
                return Err(EvalError::DeltaInEach);
            }
            if self.scope.position.is_none() {
                return Err(EvalError::DeltaPosition);
            }
            if let Some(result) = self.state.cache.get(path) {
                return result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| EvalError::Delta(error.clone()));
            }
            let result = self.compute_delta(child, path).map_err(Arc::new);
            let outcome = result
                .as_ref()
                .map(|_| ())
                .map_err(|error| EvalError::Delta(error.clone()));
            self.state.cache.insert(path.to_owned(), result);
            return outcome;
        }
        if let Some(values) = &expr.elapsed
            && let Some(ExprKey::Expr(key_expr)) = &expr.key
        {
            if self.scope.item.is_some() {
                return Err(EvalError::DeltaInEach);
            }
            if self.scope.position.is_none() {
                return Err(EvalError::DeltaPosition);
            }
            if let Some(result) = self.state.elapsed_cache.get(path) {
                return result
                    .as_ref()
                    .map(|_| ())
                    .map_err(|error| EvalError::Delta(error.clone()));
            }
            let result = self
                .compute_keyed_elapsed(values, key_expr, path)
                .map_err(Arc::new);
            let outcome = result
                .as_ref()
                .map(|_| ())
                .map_err(|error| EvalError::Delta(error.clone()));
            self.state.elapsed_cache.insert(path.to_owned(), result);
            return outcome;
        }
        Ok(())
    }

    fn compute_keyed_elapsed(
        &mut self,
        values: &[Expr],
        key_expr: &Expr,
        path: &str,
    ) -> Result<Option<i128>, EvalError> {
        let [start_expr, end_expr] = values else {
            return Err(EvalError::Form("两个操作数"));
        };
        if start_expr.time.is_none() || end_expr.time.is_none() {
            return Err(EvalError::Form("time"));
        }
        let Some(key_value) = self.eval(key_expr, &format!("{path}/key"))? else {
            return Ok(None);
        };
        let key = elapsed_key(key_value)?;

        let same_key = self
            .state
            .elapsed
            .get(path)
            .is_some_and(|entry| entry.key == key);

        let (effective_start, next_entry) = if same_key {
            let start = self.state.elapsed.get(path).and_then(|entry| entry.start);
            (start, None)
        } else {
            let input_start = match self.eval(start_expr, &format!("{path}/elapsed/0"))? {
                Some(Value::Time(time)) => Some(time),
                Some(_) => return Err(EvalError::Type("时间")),
                None => None,
            };
            let prev_used = self
                .state
                .elapsed
                .get(path)
                .and_then(|entry| entry.last_used_start);
            let (start, last_used_start) = match input_start {
                Some(s) if Some(s) != prev_used => (Some(s), Some(s)),
                _ => (None, prev_used),
            };
            (
                start,
                Some(ElapsedEntry {
                    key,
                    start,
                    last_used_start,
                }),
            )
        };

        let end = match self.eval(end_expr, &format!("{path}/elapsed/1"))? {
            Some(Value::Time(time)) => Some(time),
            Some(_) => return Err(EvalError::Type("时间")),
            None => None,
        };

        if let Some(entry) = next_entry {
            self.state.elapsed.insert(path.to_owned(), entry);
        }

        let (Some(start), Some(end)) = (effective_start, end) else {
            return Ok(None);
        };
        if end < start {
            return Ok(None);
        }
        Ok(Some(
            (end.as_nanosecond() - start.as_nanosecond()) / 1_000_000,
        ))
    }

    fn compute_delta(&mut self, child: &Expr, path: &str) -> Result<Option<Number>, EvalError> {
        let Some(current) = self.eval(child, &format!("{path}/delta"))? else {
            return Ok(None);
        };
        let current = Number::try_from(current)?;
        if current.is_negative()? {
            return Err(EvalError::Negative);
        }
        let increment = match self.state.baselines.get(path).copied() {
            Some(previous) if current.compare(previous)?.is_ge() => current.sub(previous)?,
            _ => current,
        };
        self.state.baselines.insert(path.to_owned(), current);
        Ok(Some(increment))
    }

    fn eval(&mut self, expr: &Expr, path: &str) -> Result<Option<Value>, EvalError> {
        if expr.r#as.is_some() && expr.time.is_some() {
            return Err(EvalError::ConflictingConversions);
        }
        let value = match (self.base(expr, path)?, &expr.default) {
            (None | Some(Value::Json(Json::Null)), Some(default)) => {
                Some(json_value(&literal(default)?))
            }
            (Some(Value::Json(Json::Null)), None)
                if !matches!(
                    expr.r#as,
                    Some(Conversion::String | Conversion::FractionPpm)
                ) =>
            {
                None
            }
            (value, _) => value,
        };
        let Some(value) = value else {
            return Ok(None);
        };
        let value = if let Some(conversion) = &expr.r#as {
            convert(value, conversion)?
        } else if let Some(format) = &expr.time {
            parse_time(value, format)?
        } else {
            value
        };
        Ok(Some(value))
    }

    fn base(&mut self, expr: &Expr, path: &str) -> Result<Option<Value>, EvalError> {
        let scope = self.scope;
        if let Some(pointer) = &expr.path {
            let record = match &expr.response {
                Some(id) => scope.responses.and_then(|responses| responses.get(id)),
                None => Some(scope.record),
            };
            return from_json(record.and_then(|value| value.pointer(pointer)));
        }
        if let Some(key) = &expr.ctx {
            return from_json(scope.context.and_then(|context| context.get(key)));
        }
        if let Some(key) = &expr.input {
            return from_json(scope.inputs.and_then(|inputs| inputs.get(key)));
        }
        if let Some(pointer) = &expr.item {
            return from_json(scope.item.and_then(|item| item.pointer(pointer)));
        }
        if matches!(expr.key, Some(ExprKey::Flag(true))) {
            return Ok(scope.key.map(|key| Value::String(key.to_owned())));
        }
        if let Some(part) = &expr.file {
            return file_part(scope.file, part);
        }
        if let Some(value) = &expr.r#const {
            return Ok(Some(json_value(&literal(value)?)));
        }
        if let Some(values) = &expr.first {
            if values.is_empty() {
                return Err(EvalError::EmptyOperands("first"));
            }
            for (index, child) in values.iter().enumerate() {
                if let Some(value) = self.eval(child, &format!("{path}/first/{index}"))? {
                    return Ok(Some(value));
                }
            }
            return Ok(None);
        }
        for (op, values) in [
            (Arithmetic::Max, &expr.max),
            (Arithmetic::Sum, &expr.sum),
            (Arithmetic::Sub, &expr.sub),
            (Arithmetic::Mul, &expr.mul),
            (Arithmetic::Div, &expr.div),
        ] {
            if let Some(values) = values {
                return self.arithmetic(&op, values, path);
            }
        }
        if let Some(values) = &expr.elapsed {
            if matches!(expr.key, Some(ExprKey::Expr(_))) {
                let result = self
                    .state
                    .elapsed_cache
                    .get(path)
                    .ok_or(EvalError::DeltaPosition)?;
                return result
                    .as_ref()
                    .map(|value| value.map(Value::Integer))
                    .map_err(|error| EvalError::Delta(error.clone()));
            }
            return self.elapsed(values, path);
        }
        if expr.delta.is_some() {
            let result = self.state.cache.get(path).ok_or(EvalError::DeltaPosition)?;
            return result
                .as_ref()
                .map(|value| value.map(Value::from))
                .map_err(|error| EvalError::Delta(error.clone()));
        }
        if let Some(child) = &expr.find {
            return self.find(expr, child, path);
        }
        if let Some(child) = &expr.map {
            let Some(value) = self.eval(child, &format!("{path}/map"))? else {
                return Ok(None);
            };
            let key = scalar_text(value)?;
            return match expr.table.as_ref().and_then(|table| table.get(&key)) {
                Some(value) => Ok(Some(json_value(&literal(value)?))),
                None => Ok(None),
            };
        }
        if let Some(values) = &expr.concat {
            if values.is_empty() {
                return Err(EvalError::EmptyOperands("concat"));
            }
            let mut result = String::new();
            for (index, child) in values.iter().enumerate() {
                let Some(value) = self.eval(child, &format!("{path}/concat/{index}"))? else {
                    return Ok(None);
                };
                result.push_str(&decimal_text(value)?);
            }
            return Ok(Some(Value::String(result)));
        }
        if let Some(child) = &expr.regex {
            let pattern = expr.pattern.as_deref().ok_or(EvalError::Form("pattern"))?;
            let regex = compiled_regex(pattern)?;
            let group = expr.group.unwrap_or(0);
            let index = usize::try_from(group)
                .ok()
                .filter(|&index| index < regex.captures_len())
                .ok_or(EvalError::RegexGroupOutOfRange(group))?;
            let Some(value) = self.eval(child, &format!("{path}/regex"))? else {
                return Ok(None);
            };
            let Value::String(text) = value else {
                return Err(EvalError::Type("字符串"));
            };
            return Ok(regex
                .captures(&text)
                .and_then(|captures| captures.get(index))
                .map(|capture| Value::String(capture.as_str().to_owned())));
        }
        if expr.raw_hash == Some(true) {
            let digest = match scope.raw_line {
                Some(line) => Sha256::digest(line),
                None => {
                    let mut record = scope.record.clone();
                    record.sort_all_objects();
                    Sha256::digest(serde_json::to_vec(&record)?)
                }
            };
            return Ok(Some(Value::String(format!("{digest:x}"))));
        }
        Err(EvalError::Form("表达式主体"))
    }

    fn find(&mut self, expr: &Expr, child: &Expr, path: &str) -> Result<Option<Value>, EvalError> {
        let Some(value) = self.eval(child, &format!("{path}/find"))? else {
            return Ok(None);
        };
        let Value::Json(Json::Array(values)) = value else {
            return Err(EvalError::Type("数组"));
        };
        let conditions = expr.r#where.as_deref().ok_or(EvalError::Form("where"))?;
        let pointer = expr.value.as_deref().ok_or(EvalError::Form("value"))?;
        for value in &values {
            if condition::all(conditions, self.scope, value)? {
                if let Some(unless) = &expr.unless
                    && let Some(Json::Number(raw)) = value.pointer(&unless.item)
                    && number::compare_json_numbers(&raw.to_string(), &unless.eq.to_string())?
                        .is_eq()
                {
                    return Ok(None);
                }
                return from_json(value.pointer(pointer));
            }
        }
        Ok(None)
    }

    fn arithmetic(
        &mut self,
        op: &Arithmetic,
        values: &[Expr],
        path: &str,
    ) -> Result<Option<Value>, EvalError> {
        let name = op.name();
        if matches!(op, Arithmetic::Sub | Arithmetic::Mul | Arithmetic::Div) && values.len() != 2 {
            return Err(EvalError::Form("两个操作数"));
        }
        if values.is_empty() {
            return Err(EvalError::EmptyOperands(name));
        }
        let mut result: Option<Number> = None;
        for (index, child) in values.iter().enumerate() {
            let Some(value) = self.eval(child, &format!("{path}/{name}/{index}"))? else {
                if matches!(op, Arithmetic::Max) {
                    continue;
                }
                return Ok(None);
            };
            let value = match value {
                Value::String(text) => Number::Decimal(text.parse()?),
                value => Number::try_from(value)?,
            };
            result = Some(match result {
                None => value,
                Some(previous) => match op {
                    Arithmetic::Max => {
                        if value.compare(previous)?.is_gt() {
                            value
                        } else {
                            previous
                        }
                    }
                    Arithmetic::Sum => previous.add(value)?,
                    Arithmetic::Sub => previous.sub(value)?,
                    Arithmetic::Mul => {
                        Number::Decimal(previous.decimal()?.checked_mul(value.decimal()?)?)
                    }
                    Arithmetic::Div => {
                        if value.compare(Number::Integer(0))?.is_eq() {
                            return Err(EvalError::DivisionByZero);
                        }
                        Number::Decimal(previous.decimal()?.checked_div(value.decimal()?)?)
                    }
                },
            });
        }
        Ok(result.map(Value::from))
    }

    fn elapsed(&mut self, values: &[Expr], path: &str) -> Result<Option<Value>, EvalError> {
        let [start_expr, end_expr] = values else {
            return Err(EvalError::Form("两个操作数"));
        };
        if start_expr.time.is_none() || end_expr.time.is_none() {
            return Err(EvalError::Form("time"));
        }
        let Some(start) = self.eval(start_expr, &format!("{path}/elapsed/0"))? else {
            return Ok(None);
        };
        let Value::Time(start) = start else {
            return Err(EvalError::Type("时间"));
        };
        let Some(end) = self.eval(end_expr, &format!("{path}/elapsed/1"))? else {
            return Ok(None);
        };
        let Value::Time(end) = end else {
            return Err(EvalError::Type("时间"));
        };
        if end < start {
            return Ok(None);
        }
        let diff_ms = (end.as_nanosecond() - start.as_nanosecond()) / 1_000_000;
        Ok(Some(Value::Integer(diff_ms)))
    }
}

enum Arithmetic {
    Max,
    Sum,
    Sub,
    Mul,
    Div,
}

impl Arithmetic {
    fn name(&self) -> &'static str {
        match self {
            Self::Max => "max",
            Self::Sum => "sum",
            Self::Sub => "sub",
            Self::Mul => "mul",
            Self::Div => "div",
        }
    }
}

fn file_part(info: Option<FileInfo<'_>>, part: &FilePart) -> Result<Option<Value>, EvalError> {
    let Some(info) = info else {
        return Ok(None);
    };
    let value = match part {
        FilePart::Path => Some(info.path.as_os_str()),
        FilePart::Rel => Some(info.relative.as_os_str()),
        FilePart::Name => info.path.file_name(),
        FilePart::Stem => info.path.file_stem(),
        FilePart::Parent => info.path.parent().map(Path::as_os_str),
    };
    value
        .map(|value| {
            let text = value.to_str().ok_or(EvalError::Type("UTF-8 文件路径"))?;
            let text = if matches!(part, FilePart::Rel) {
                text.replace(std::path::MAIN_SEPARATOR, "/")
            } else {
                text.to_owned()
            };
            Ok(Value::String(text))
        })
        .transpose()
}
