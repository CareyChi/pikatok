mod mapping;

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
        let literals: Option<Vec<_>> = stream.rule.iter().map(rule_literals).collect();
        Ok(Self {
            plugin_id: plugin_id.into(),
            stream: stream.clone(),
            prefilter: literals.map(|rules| Prefilter {
                rules: rules.into(),
            }),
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

#[derive(Clone)]
pub struct Prefilter {
    rules: Arc<[Vec<String>]>,
}

impl Prefilter {
    pub fn accepts(&self, raw: &[u8]) -> bool {
        // 合法 JSON 也可以用 Unicode 转义写出普通 ASCII 字符。
        self.rules
            .iter()
            .any(|rule| rule.iter().all(|literal| contains(raw, literal.as_bytes())))
            || (!self.rules.is_empty() && contains(raw, br"\u"))
    }
}

fn contains(raw: &[u8], needle: &[u8]) -> bool {
    raw.windows(needle.len()).any(|window| window == needle)
}

fn rule_literals(rule: &Rule) -> Option<Vec<String>> {
    let literals: Vec<_> = rule
        .when
        .as_ref()?
        .iter()
        .filter_map(|condition| {
            if condition.any.is_some()
                || condition.not.is_some()
                || condition.ctx.is_some()
                || condition.path.is_none()
                || condition.exists.is_some()
            {
                return None;
            }
            let literal = condition.eq.as_ref()?.as_str()?;
            literal
                .bytes()
                .all(|byte| {
                    byte.is_ascii()
                        && !byte.is_ascii_control()
                        && !matches!(byte, b'"' | b'\\' | b'/')
                })
                .then(|| format!("\"{literal}\""))
        })
        .collect();
    (!literals.is_empty()).then_some(literals)
}
