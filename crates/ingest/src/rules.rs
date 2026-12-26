mod mapping;

use memchr::memmem::Finder;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use jiff::Timestamp;
use model::{DuplicatePolicy, QuotaWindow, RequestTiming, SessionInfo, UsageRecord};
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
    pub session_info: Vec<SessionInfo>,
    pub request_timing: Vec<RequestTiming>,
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

    fn rule_error(&mut self, rule: &Rule, error: &Failure, failed: &mut bool) {
        if (rule.session_info.is_some() || rule.request_timing.is_some())
            && rule.emit.is_none()
            && rule.quota.is_none()
        {
            self.last_error = Some(error.to_string());
        } else {
            self.fail(error, failed);
        }
    }
}

pub struct StreamRunner {
    plugin_id: String,
    stream: Stream,
    prefilter: Option<Prefilter>,
    metadata_only: bool,
    // set / document_context 中直接作为 prompt 使用的字符串只能跨行保存其短名。
    prompt_vars: BTreeSet<String>,
}

impl StreamRunner {
    pub fn new(plugin_id: &str, stream: &Stream) -> Result<Self, IngestError> {
        let mut static_vars = Vec::new();
        let mut literals = Some(Vec::new());
        for rule in &stream.rule {
            if let Some(vars) = &rule.set
                && rule.when.is_none()
                && rule.emit.is_none()
                && rule.session_info.is_none()
                && rule.request_timing.is_none()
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
            prompt_vars: prompt_context_keys(stream),
            metadata_only: stream
                .rule
                .iter()
                .any(|r| r.session_info.is_some() || r.request_timing.is_some())
                && stream
                    .rule
                    .iter()
                    .all(|r| r.emit.is_none() && r.quota.is_none()),
        })
    }

    pub fn prefilter(&self) -> Option<Prefilter> {
        self.prefilter.clone()
    }

    pub(crate) fn metadata_only(&self) -> bool {
        self.metadata_only
    }

    /// 旧清单的检查点可能保留了本版才用于 prompt 的变量；恢复和中间批均不能再写回原串。
    pub(crate) fn restore_checkpoint(
        &self,
        saved: &mut Map<String, Json>,
    ) -> Result<FileContext, IngestError> {
        if let Some(vars) = saved.get_mut("vars").and_then(Json::as_object_mut) {
            for name in &self.prompt_vars {
                if let Some(value) = vars.get_mut(name) {
                    shorten_prompt(value);
                }
            }
        }
        FileContext::from_state(saved)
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
                    self.prompt_vars.contains(name),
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
                    out.rule_error(rule, &Failure::eval("when", &error), &mut failed);
                    continue;
                }
                Ok(true) => {}
            }
            if let Some(vars) = &rule.set {
                for (name, expr) in vars {
                    if let Err(error) = set_var(
                        name,
                        expr,
                        &scope,
                        self.position(index, "set"),
                        ctx,
                        self.prompt_vars.contains(name),
                    ) {
                        out.rule_error(rule, &error, &mut failed);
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
                            out.rule_error(
                                rule,
                                &Failure::eval("each.where", &error),
                                &mut element_failed,
                            );
                        }
                    }
                });
                if let Err(error) = result {
                    out.rule_error(rule, &error, &mut failed);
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
        if let Some(info) = &rule.session_info {
            match fields.session_info(info, &self.plugin_id) {
                Ok(Some(info)) => out.session_info.push(info),
                Ok(None) => {}
                Err(error) => {
                    // 诊断指出声明中的字段，不记录字段值，也不将会话信息算作未识别用量。
                    out.last_error = Some(error.to_string());
                }
            }
        }
        if let Some(timing) = &rule.request_timing {
            match fields.request_timing(timing, &self.plugin_id) {
                Ok(value) => out.request_timing.push(value),
                Err(error) => out.last_error = Some(error.to_string()),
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
    prompt: bool,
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
    // prompt 的间接来源也不得借助 keyed elapsed 等把正文留在持久的用量状态。
    let value = if prompt {
        eval_expr(expr, &scope, &mut DeltaState::default())
    } else {
        eval_expr(expr, &scope, &mut ctx.delta)
    };
    let mut value = value
        .and_then(|value| value.map(to_json).transpose())
        .map_err(|error| Failure::eval(&field, &error))?
        .unwrap_or(Json::Null);
    if prompt {
        shorten_prompt(&mut value);
    }
    check_var(&field, &value)?;
    ctx.vars.insert(name.into(), value);
    Ok(())
}

fn shorten_prompt(value: &mut Json) {
    if let Json::String(text) = value {
        *value = model::prompt_preview(text).map_or(Json::Null, Json::String);
    }
}

/// 只沿会把字符串本身送入提示词的边回溯；条件、map 的查表键等并非正文。
fn prompt_context_keys(stream: &Stream) -> BTreeSet<String> {
    fn refs(expr: &Expr, keys: &mut BTreeSet<String>) {
        if let Some(key) = &expr.ctx {
            keys.insert(key.clone());
        }
        for list in [&expr.first, &expr.concat].into_iter().flatten() {
            for item in list {
                refs(item, keys);
            }
        }
        if let Some(inner) = expr.regex.as_deref() {
            refs(inner, keys);
        }
    }
    let mut keys = BTreeSet::new();
    for expr in stream
        .rule
        .iter()
        .filter_map(|r| r.session_info.as_ref()?.prompt.as_ref())
    {
        refs(expr, &mut keys);
    }
    loop {
        let before = keys.len();
        for (key, src) in stream
            .document_context
            .iter()
            .chain(stream.rule.iter().filter_map(|r| r.set.as_ref()))
            .flatten()
        {
            if keys.contains(key) {
                refs(src, &mut keys);
            }
        }
        if before == keys.len() {
            return keys;
        }
    }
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
