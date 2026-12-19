mod mapping;

use memchr::memmem::Finder;
use std::{collections::BTreeMap, sync::Arc};

use jiff::Timestamp;
use model::{DuplicatePolicy, QuotaWindow, UsageRecord};
use plugin::{
    Condition, DeltaState, Each, EvalError, Expr, FileInfo, Position, Rule, Scope, Stream,
    eval_condition, eval_expr,
};
use serde_json::{Map, Value as Json};

use crate::{IngestError, Item};
use mapping::{Failure, Fields, to_json};

#[derive(Debug, Default)]
pub struct FileContext {
    pub vars: BTreeMap<String, Json>,
    pub delta: DeltaState,
}

impl FileContext {
    pub fn from_state(map: &Map<String, Json>) -> Result<Self, IngestError> {
        let vars: BTreeMap<String, Json> = match map.get("vars") {
            Some(value) if value.is_object() => serde_json::from_value(value.clone())?,
            Some(_) => return Err(IngestError::Manifest("类型不符：vars".into())),
            None => BTreeMap::new(),
        };
        for (name, value) in &vars {
            check_var(name, value).map_err(Failure::manifest)?;
        }
        let delta = match map.get("delta") {
            Some(value) if value.is_object() => serde_json::from_value(value.clone())
                .map_err(|_| IngestError::Manifest("类型不符：delta".into()))?,
            Some(_) => return Err(IngestError::Manifest("类型不符：delta".into())),
            None => DeltaState::default(),
        };
        Ok(Self { vars, delta })
    }

    pub fn to_state(&self) -> Map<String, Json> {
        // 基准由有界整数与序列化为字符串的 Decimal 组成。
        let delta = serde_json::to_value(&self.delta).expect("delta 基准可序列化为 JSON");
        Map::from_iter([
            (
                "vars".into(),
                Json::Object(self.vars.clone().into_iter().collect()),
            ),
            ("delta".into(), delta),
        ])
    }
}

#[derive(Debug, Default)]
pub struct Output {
    pub records: Vec<(UsageRecord, DuplicatePolicy)>,
    pub quota: Vec<(Vec<QuotaWindow>, Timestamp)>,
    pub bad_records: u64,
    pub last_error: Option<String>,
}

impl Output {
    fn fail(&mut self, error: &Failure, failed: &mut bool) {
        self.bad_records += u64::from(!*failed);
        *failed = true;
        self.last_error = Some(error.to_string());
    }
}

pub struct StreamRunner {
    plugin_id: String,
    stream: Stream,
    prefilter: Option<Prefilter>,
}

impl StreamRunner {
    pub fn new(plugin_id: &str, stream: &Stream) -> Result<Self, IngestError> {
        let mut static_vars = Vec::new();
        let mut literals = Some(Vec::new());
        for rule in &stream.rule {
            if let Some(vars) = &rule.set
                && rule.when.is_none()
                && rule.emit.is_none()
                && rule.quota.is_none()
                && rule.each.is_none()
                && vars.iter().all(|(key, expr)| {
                    file_only(expr)
                        && stream
                            .rule
                            .iter()
                            .filter(|r| r.set.as_ref().is_some_and(|s| s.contains_key(key)))
                            .count()
                            == 1
                })
            {
                static_vars.extend(vars.keys().cloned());
                continue;
            }
            literals = literals.zip(rule_literals(rule)).map(|(mut all, one)| {
                all.push(one);
                all
            });
        }
        let prefilter = literals.map(|rules| Prefilter::new(rules, static_vars));
        Ok(Self {
            plugin_id: plugin_id.into(),
            stream: stream.clone(),
            prefilter,
        })
    }

    pub fn prefilter(&self) -> Option<Prefilter> {
        self.prefilter.clone()
    }

    pub fn document_context(
        &self,
        doc: &Json,
        ctx: &mut FileContext,
        file: FileInfo<'_>,
    ) -> Result<(), IngestError> {
        if let Some(vars) = &self.stream.document_context {
            // 文档上下文在首条记录前建立，失败时保留原上下文。
            let mut staged = FileContext {
                vars: ctx.vars.clone(),
                delta: Self::restore_delta(ctx)?,
            };
            staged.delta.begin_record();
            for (name, expr) in vars {
                let position = self.position(0, "document_context");
                set_var(
                    name,
                    expr,
                    &Scope {
                        record: doc,
                        file: Some(file),
                        ..Scope::default()
                    },
                    position,
                    &mut staged,
                )
                .map_err(Failure::manifest)?;
            }
            *ctx = staged;
        }
        Ok(())
    }

    fn restore_delta(ctx: &FileContext) -> Result<DeltaState, IngestError> {
        Ok(serde_json::from_value(serde_json::to_value(&ctx.delta)?)?)
    }

    fn position<'a>(&'a self, rule: usize, field: &'a str) -> Position<'a> {
        Position {
            stream: &self.stream.id,
            rule,
            field,
        }
    }

    pub fn process(
        &self,
        item: &Item<'_>,
        file: FileInfo<'_>,
        ctx: &mut FileContext,
        out: &mut Output,
    ) {
        ctx.delta.begin_record();
        let scope = Scope {
            record: item.value,
            raw_line: item.raw,
            file: Some(file),
            ..Scope::default()
        };
        let mut failed = false;
        for (index, rule) in self.stream.rule.iter().enumerate() {
            let when = conditions(
                rule.when.as_deref(),
                &Scope {
                    context: Some(&ctx.vars),
                    ..scope
                },
            );
            match when {
                Ok(false) => continue,
                Err(error) => {
                    out.fail(&Failure::eval("when", &error), &mut failed);
                    continue;
                }
                Ok(true) => {}
            }
            if let Some(vars) = &rule.set {
                for (name, expr) in vars {
                    if let Err(error) =
                        set_var(name, expr, &scope, self.position(index, "set"), ctx)
                    {
                        out.fail(&error, &mut failed);
                    }
                }
            }
            let scope = Scope {
                context: Some(&ctx.vars),
                ..scope
            };
            let mut execute = |scope, out: &mut Output, failed: &mut bool| {
                let fields = Fields::new(scope, &mut ctx.delta, self.position(index, ""));
                self.execute(rule, fields, out, failed);
            };
            if let Some(each) = &rule.each {
                let result = expand(each, &scope, |element| {
                    let mut element_failed = false;
                    match conditions(each.r#where.as_deref(), &element) {
                        Ok(true) => execute(element, out, &mut element_failed),
                        Ok(false) => {}
                        Err(error) => {
                            out.fail(&Failure::eval("each.where", &error), &mut element_failed);
                        }
                    }
                });
                if let Err(error) = result {
                    out.fail(&error, &mut failed);
                }
            } else {
                execute(scope, out, &mut failed);
            }
        }
    }

    fn execute(
        &self,
        rule: &Rule,
        mut fields: Fields<'_, '_>,
        out: &mut Output,
        failed: &mut bool,
    ) {
        if let Some(emit) = &rule.emit {
            match fields.emit(emit, &self.plugin_id, &self.stream) {
                Ok(record) => out
                    .records
                    .push((record, rule.on_duplicate.unwrap_or(DuplicatePolicy::Ignore))),
                Err(error) => out.fail(&error, failed),
            }
        }
        if let Some(windows) = &rule.quota {
            match fields.quota(windows, rule.quota_time.as_ref()) {
                Ok((windows, at)) if !windows.is_empty() => out.quota.push((windows, at)),
                Ok(_) => {}
                Err(error) => out.fail(&error, failed),
            }
        }
    }
}

fn check_var(name: &str, value: &Json) -> Result<(), Failure> {
    match value {
        Json::Array(_) | Json::Object(_) => Err(Failure::new(name, "Type")),
        Json::String(text) if text.len() > 1024 => Err(Failure::new(name, "Range")),
        _ => Ok(()),
    }
}

fn set_var(
    name: &str,
    expr: &Expr,
    scope: &Scope<'_>,
    position: Position<'_>,
    ctx: &mut FileContext,
) -> Result<(), Failure> {
    let field = format!("{}.{}", position.field, name);
    let scope = Scope {
        context: Some(&ctx.vars),
        position: Some(Position {
            field: &field,
            ..position
        }),
        ..*scope
    };
    let value = eval_expr(expr, &scope, &mut ctx.delta)
        .and_then(|value| value.map(to_json).transpose())
        .map_err(|error| Failure::eval(&field, &error))?
        .unwrap_or(Json::Null);
    check_var(&field, &value)?;
    ctx.vars.insert(name.into(), value);
    Ok(())
}

fn conditions(conditions: Option<&[Condition]>, scope: &Scope<'_>) -> Result<bool, EvalError> {
    for condition in conditions.into_iter().flatten() {
        if !eval_condition(condition, scope)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn expand<'a>(
    each: &Each,
    scope: &Scope<'a>,
    mut visit: impl FnMut(Scope<'a>),
) -> Result<(), Failure> {
    let parent = scope.item.unwrap_or(scope.record);
    match parent.pointer(&each.path) {
        None | Some(Json::Null) => {}
        Some(Json::Array(items)) => {
            for item in items {
                visit(Scope {
                    item: Some(item),
                    key: None,
                    ..*scope
                });
            }
        }
        Some(Json::Object(items)) => {
            for (key, item) in items {
                visit(Scope {
                    item: Some(item),
                    key: Some(key),
                    ..*scope
                });
            }
        }
        Some(_) => return Err(Failure::new("each.path", "Type")),
    }
    Ok(())
}

/// 文件位置及其正则捕获在同一文件中不变。只有独占上下文键、且该键已成功求值时才允许跳过。
fn file_only(expr: &Expr) -> bool {
    expr.file.is_some() || expr.regex.as_deref().is_some_and(file_only)
}

#[derive(Clone)]
pub struct Prefilter {
    rules: Arc<[Vec<Finder<'static>>]>,
    unicode_escape: Finder<'static>,
    static_vars: Arc<[String]>,
}

impl Prefilter {
    fn new(rules: Vec<Vec<String>>, static_vars: Vec<String>) -> Self {
        let literal = |s: &str| Finder::new(s.as_bytes()).into_owned();
        Self {
            rules: rules
                .into_iter()
                .map(|rule| rule.iter().map(|s| literal(s)).collect())
                .collect(),
            unicode_escape: literal(r"\u"),
            static_vars: static_vars.into(),
        }
    }

    pub(crate) fn ready(&self, ctx: &FileContext) -> bool {
        self.static_vars
            .iter()
            .all(|var| ctx.vars.contains_key(var))
    }

    pub fn accepts(&self, raw: &[u8]) -> bool {
        self.rules
            .iter()
            .any(|rule| rule.iter().all(|literal| literal.find(raw).is_some()))
            || (!self.rules.is_empty() && self.unicode_escape.find(raw).is_some())
    }
}

fn rule_literals(rule: &Rule) -> Option<Vec<String>> {
    let quoted = |s: &str| {
        (!s.is_empty()
            && s.bytes().all(|b| {
                b.is_ascii() && !b.is_ascii_control() && !matches!(b, b'"' | b'\\' | b'/')
            }))
        .then(|| format!("\"{s}\""))
    };
    let literals: Vec<_> = rule
        .when
        .as_ref()?
        .iter()
        .filter_map(|c| {
            if c.any.is_some() || c.not.is_some() || c.ctx.is_some() {
                return None;
            }
            let path = c.path.as_ref()?;
            if let Some(literal) = c.eq.as_ref().and_then(|v| v.as_str()).and_then(quoted) {
                return Some(literal);
            }
            if c.exists == Some(true) || c.r#in.is_some() {
                // 数组下标不是 JSON 键；JSON Pointer 的 ~ 和 / 转义不对应原始字节。
                return path
                    .split('/')
                    .rev()
                    .filter(|p| {
                        !p.is_empty() && !p.contains('~') && !p.bytes().all(|b| b.is_ascii_digit())
                    })
                    .find_map(quoted);
            }
            None
        })
        .collect();
    (!literals.is_empty()).then_some(literals)
}
