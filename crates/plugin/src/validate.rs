//! 清单的静态校验。

mod prompt;

use std::collections::HashSet;
use std::net::IpAddr;

use crate::*;

/// 调用方的版本及同一组中其他清单的标识。
#[derive(Debug, Clone)]
pub struct HostInfo {
    pub api_version: i64,
    pub version: semver::Version,
    pub other_ids: Vec<String>,
}

/// 可独立识别的校验规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    ApiVersion,
    Version,
    MinApp,
    Id,
    DuplicateId,
    Badge,
    Icon,
    Notice,
    Root,
    Detect,
    InputChoices,
    InputDefault,
    CredentialSource,
    CredentialPointer,
    UserEnv,
    Glob,
    Sql,
    Condition,
    Regex,
    Expression,
    DeltaEach,
    Reference,
    Host,
    Command,
    Url,
    OptionalInput,
    QuotaTime,
    Emit,
    PromptPrivacy,
    Each,
    Report,
    StreamFormat,
    LanguageKind,
    LanguageCode,
    LanguageMessage,
    Placeholder,
    PricingSource,
}

/// 占位符：`{}` 按出现顺序取参数，`{N}` 按序号取参数。
enum Slot {
    Next,
    Index(usize),
}

/// 一项校验违规及其在清单中的位置。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{location}: {message}")]
pub struct Violation {
    pub rule: Rule,
    pub location: String,
    pub message: String,
}

struct Validator<'a> {
    manifest: &'a Manifest,
    violations: Vec<Violation>,
}

impl Validator<'_> {
    fn error(&mut self, rule: Rule, location: &str, message: &str) {
        self.violations.push(Violation {
            rule,
            location: location.into(),
            message: message.into(),
        });
    }

    fn literal(&mut self, value: &toml::Value, p: &str, rule: Rule) {
        match value {
            toml::Value::Float(_) => self.error(rule, p, "十进制常量须写成字符串"),
            toml::Value::Array(values) => {
                for (i, value) in values.iter().enumerate() {
                    self.literal(value, &format!("{p}[{i}]"), rule);
                }
            }
            toml::Value::Table(values) => {
                for (key, value) in values {
                    self.literal(value, &format!("{p}.{key}"), rule);
                }
            }
            _ => (),
        }
    }

    fn conditions(&mut self, conditions: &[Condition], location: &str) {
        for (i, c) in conditions.iter().enumerate() {
            let p = format!("{location}[{i}]");
            let ops = [
                c.eq.is_some(),
                c.ne.is_some(),
                c.r#in.is_some(),
                c.exists.is_some(),
                c.matches.is_some(),
                c.gt.is_some(),
                c.ge.is_some(),
                c.lt.is_some(),
                c.le.is_some(),
                c.any.is_some(),
                c.not.is_some(),
            ];
            let logic = c.any.is_some() || c.not.is_some();
            let sources = usize::from(c.path.is_some()) + usize::from(c.ctx.is_some());
            if ops.iter().filter(|x| **x).count() != 1 || sources != usize::from(!logic) {
                self.error(
                    Rule::Condition,
                    &p,
                    "条件必须且只能选择一种运算和相应的数据来源",
                );
            }
            for value in [&c.gt, &c.ge, &c.lt, &c.le].into_iter().flatten() {
                if !matches!(value, toml::Value::Integer(_) | toml::Value::Float(_)) {
                    self.error(Rule::Condition, &p, "数值比较的操作数必须是数字");
                }
            }
            for (name, value) in [
                ("eq", &c.eq),
                ("ne", &c.ne),
                ("gt", &c.gt),
                ("ge", &c.ge),
                ("lt", &c.lt),
                ("le", &c.le),
            ] {
                if let Some(value) = value {
                    self.literal(value, &format!("{p}.{name}"), Rule::Condition);
                }
            }
            if let Some(values) = &c.r#in {
                for (i, value) in values.iter().enumerate() {
                    self.literal(value, &format!("{p}.in[{i}]"), Rule::Condition);
                }
            }
            if let Some(pattern) = &c.matches
                && regex::Regex::new(pattern).is_err()
            {
                self.error(Rule::Regex, &format!("{p}.matches"), "正则表达式无效");
            }
            if let Some(any) = &c.any {
                self.conditions(any, &format!("{p}.any"));
            }
            if let Some(not) = &c.not {
                self.conditions(std::slice::from_ref(not.as_ref()), &format!("{p}.not"));
            }
        }
    }

    fn expr(&mut self, e: &Expr, p: &str, in_each: bool) -> bool {
        let previous_violations = self.violations.len();
        let keyed_elapsed = e.elapsed.is_some() && matches!(e.key, Some(ExprKey::Expr(_)));
        let mut constant = e.r#const.is_some()
            || e.first.is_some()
            || e.max.is_some()
            || e.sum.is_some()
            || e.sub.is_some()
            || e.mul.is_some()
            || e.div.is_some()
            || (e.elapsed.is_some() && !keyed_elapsed)
            || e.map.is_some()
            || e.concat.is_some()
            || e.regex.is_some();
        let forms = [
            e.path.is_some(),
            e.ctx.is_some(),
            e.file.is_some(),
            e.item.is_some(),
            matches!(e.key, Some(ExprKey::Flag(_))),
            e.input.is_some(),
            e.r#const.is_some(),
            e.first.is_some(),
            e.max.is_some(),
            e.sum.is_some(),
            e.sub.is_some(),
            e.mul.is_some(),
            e.div.is_some(),
            e.elapsed.is_some(),
            e.delta.is_some(),
            e.find.is_some(),
            e.map.is_some(),
            e.concat.is_some(),
            e.regex.is_some(),
            e.raw_hash.is_some(),
        ];
        let bad_parts = (e.response.is_some() && e.path.is_none())
            || (e.find.is_some() != (e.r#where.is_some() && e.value.is_some()))
            || (e.find.is_none() && (e.r#where.is_some() || e.value.is_some()))
            || (e.map.is_some() != e.table.is_some())
            || (e.regex.is_some() != e.pattern.is_some())
            || (e.group.is_some() && e.regex.is_none())
            || matches!(e.key, Some(ExprKey::Flag(false)))
            || (matches!(e.key, Some(ExprKey::Expr(_))) && e.elapsed.is_none())
            || e.raw_hash == Some(false);
        if let Some(unless) = &e.unless
            && (e.find.is_none() || e.default.is_some() || !unless.item.starts_with('/'))
        {
            self.error(
                Rule::Expression,
                &format!("{p}.unless"),
                "unless 仅用于无默认值的 find，且 item 须为 JSON Pointer",
            );
        }
        if forms.iter().filter(|x| **x).count() != 1 || bad_parts {
            self.error(Rule::Expression, p, "表达式必须且只能使用一种完整写法");
        }
        if in_each && e.delta.is_some() {
            self.error(
                Rule::DeltaEach,
                &format!("{p}.delta"),
                "each 内不能使用 delta",
            );
        }
        if in_each && keyed_elapsed {
            self.error(
                Rule::DeltaEach,
                &format!("{p}.elapsed"),
                "each 内不能使用带 key 的 elapsed",
            );
        }
        if matches!(e.r#as, Some(crate::Conversion::FractionPpm))
            && !(p.starts_with("quota.report.window[")
                && p.split_once("].").is_some_and(|(_, field)| {
                    field == "used_percent" || field.starts_with("used_percent.")
                }))
        {
            self.error(
                Rule::Expression,
                &format!("{p}.as"),
                "fraction_ppm 只用于主动额度窗口的使用比例",
            );
        }
        if e.r#as.is_some() && e.time.is_some() {
            self.error(Rule::Expression, p, "as 和 time 不能同时使用");
        }
        if let Some(pattern) = &e.pattern {
            match regex::Regex::new(pattern) {
                Ok(regex) => {
                    if e.group.is_some_and(|group| {
                        usize::try_from(group).map_or(true, |index| index >= regex.captures_len())
                    }) {
                        self.error(Rule::Regex, &format!("{p}.group"), "正则捕获组索引超出范围");
                    }
                }
                Err(_) => self.error(Rule::Regex, &format!("{p}.pattern"), "正则表达式无效"),
            }
        }
        for (name, value) in [("const", &e.r#const), ("default", &e.default)] {
            if let Some(value) = value {
                self.literal(value, &format!("{p}.{name}"), Rule::Expression);
            }
        }
        if let Some(table) = &e.table {
            for (key, value) in table {
                self.literal(value, &format!("{p}.table.{key}"), Rule::Expression);
            }
        }
        if let Some(id) = &e.input
            && !self
                .manifest
                .input
                .iter()
                .any(|i| i.id == *id && !matches!(i.r#type, InputType::Secret))
        {
            self.error(
                Rule::Reference,
                &format!("{p}.input"),
                "输入不存在或是密钥输入",
            );
        }
        if let Some(id) = &e.response
            && !self
                .manifest
                .quota
                .as_ref()
                .is_some_and(|q| q.has_response(id))
        {
            self.error(Rule::Reference, &format!("{p}.response"), "请求不存在");
        }
        for (name, values) in [
            ("first", &e.first),
            ("max", &e.max),
            ("sum", &e.sum),
            ("sub", &e.sub),
            ("mul", &e.mul),
            ("div", &e.div),
            ("elapsed", &e.elapsed),
            ("concat", &e.concat),
        ] {
            if let Some(values) = values {
                if matches!(name, "sub" | "mul" | "div" | "elapsed") && values.len() != 2 {
                    self.error(
                        Rule::Expression,
                        &format!("{p}.{name}"),
                        "该运算必须有两个操作数",
                    );
                } else if values.is_empty() {
                    self.error(
                        Rule::Expression,
                        &format!("{p}.{name}"),
                        "操作数数组不能为空",
                    );
                }
                for (i, child) in values.iter().enumerate() {
                    let child_path = format!("{p}.{name}[{i}]");
                    constant &= self.expr(child, &child_path, in_each);
                    if name == "elapsed" && child.time.is_none() {
                        self.error(
                            Rule::Expression,
                            &format!("{child_path}.time"),
                            "时间表达式须带 time",
                        );
                    }
                }
            }
        }
        for (name, child) in [
            ("delta", &e.delta),
            ("find", &e.find),
            ("map", &e.map),
            ("regex", &e.regex),
        ] {
            if let Some(child) = child {
                constant &= self.expr(child, &format!("{p}.{name}"), in_each);
            }
        }
        if let Some(ExprKey::Expr(key)) = &e.key {
            constant &= self.expr(key, &format!("{p}.key"), in_each);
        }
        if let Some(conditions) = &e.r#where {
            self.conditions(conditions, &format!("{p}.where"));
        }
        if constant
            && self.violations.len() == previous_violations
            && let Err(error) =
                eval::eval_expr(e, &eval::Scope::default(), &mut eval::DeltaState::default())
        {
            self.error(Rule::Expression, p, &error.to_string());
        }
        constant
    }

    fn opt_expr(&mut self, e: &Option<Expr>, p: &str, each: bool) {
        if let Some(e) = e {
            self.expr(e, p, each);
        }
    }
    fn string_expr(&mut self, e: &StringExpr, p: &str, each: bool) {
        if let StringExpr::Expr(e) = e {
            self.expr(e, p, each);
        }
    }
    fn opt_string_expr(&mut self, e: &Option<StringExpr>, p: &str, each: bool) {
        if let Some(e) = e {
            self.string_expr(e, p, each);
        }
    }

    fn each(&mut self, e: &Each, p: &str, quota: bool) {
        if e.response.is_some() != quota {
            self.error(
                Rule::Each,
                &format!("{p}.response"),
                "response 只用于额度映射的 each，且必须指定",
            );
        }
        if let Some(id) = &e.response
            && !self
                .manifest
                .quota
                .as_ref()
                .is_some_and(|q| q.has_response(id))
        {
            self.error(Rule::Reference, &format!("{p}.response"), "请求不存在");
        }
        if let Some(conditions) = &e.r#where {
            self.conditions(conditions, &format!("{p}.where"));
        }
    }

    fn window(&mut self, w: &Window, p: &str, quota: bool, parent_each: bool) {
        if !quota && w.group.is_some() {
            self.error(
                Rule::Report,
                &format!("{p}.group"),
                "group 仅用于主动额度窗口",
            );
        }
        if let Some(e) = &w.each {
            self.each(e, &format!("{p}.each"), quota);
        }
        let each = parent_each || w.each.is_some();
        self.string_expr(&w.id, &format!("{p}.id"), each);
        for (name, value) in [
            ("label", &w.label),
            ("group", &w.group),
            ("unit", &w.unit),
            ("currency", &w.currency),
        ] {
            self.opt_string_expr(value, &format!("{p}.{name}"), each);
        }
        for (name, value) in [
            ("used_percent", &w.used_percent),
            ("used", &w.used),
            ("limit", &w.limit),
            ("window_minutes", &w.window_minutes),
            ("resets_at", &w.resets_at),
        ] {
            self.opt_expr(value, &format!("{p}.{name}"), each);
        }
        if w.used_percent.is_some() == (w.used.is_some() && w.limit.is_some())
            || w.used.is_some() != w.limit.is_some()
        {
            self.error(Rule::Report, p, "窗口须提供百分比或已用量与上限");
        }
    }

    fn templates(&mut self, text: &str, p: &str, url: bool, body: bool, request_index: usize) {
        let mut rest = text;
        let mut offset = 0;
        while let Some(start) = rest.find("{{") {
            let Some(end) = rest[start + 2..].find("}}") else {
                self.error(Rule::Reference, p, "模板未闭合");
                break;
            };
            let key = &rest[start + 2..start + 2 + end];
            let absolute = offset + start;
            if let Some(id) = key.strip_prefix("input.") {
                if let Some(input) = self.manifest.input.iter().find(|v| v.id == id) {
                    let optional = input.required == Some(false);
                    let url_type = matches!(input.r#type, InputType::Url);
                    if (url || body) && optional {
                        self.error(Rule::OptionalInput, p, "URL 和请求体不能引用可选输入");
                    }
                    if url_type && (!url || absolute != 0) {
                        self.error(Rule::Url, p, "URL 输入只能用于 URL 开头");
                    }
                } else {
                    self.error(Rule::Reference, p, "输入不存在");
                }
            } else if let Some(key) = key.strip_prefix("cred.") {
                let valid = key.split_once('.').is_some_and(|(id, field)| {
                    self.manifest
                        .credential
                        .iter()
                        .any(|c| c.id == id && c.fields.contains_key(field))
                });
                if !valid {
                    self.error(Rule::Reference, p, "凭据字段不存在");
                }
            } else if let Some(key) = key.strip_prefix("response.") {
                let valid = key.split_once(':').is_some_and(|(id, _)| {
                    self.manifest
                        .quota
                        .as_ref()
                        .is_some_and(|q| q.request.iter().take(request_index).any(|r| r.id == id))
                });
                if !valid {
                    self.error(Rule::Reference, p, "响应必须引用更早的请求");
                }
            } else {
                self.error(Rule::Reference, p, "未知模板引用");
            }
            let consumed = start + 2 + end + 2;
            offset += consumed;
            rest = &rest[consumed..];
        }
    }

    fn body(&mut self, value: &toml::Value, p: &str, index: usize) {
        match value {
            toml::Value::String(s) => self.templates(s, p, false, true, index),
            toml::Value::Array(a) => {
                for (i, v) in a.iter().enumerate() {
                    self.body(v, &format!("{p}[{i}]"), index);
                }
            }
            toml::Value::Table(t) => {
                for (k, v) in t {
                    self.body(v, &format!("{p}.{k}"), index);
                }
            }
            _ => (),
        }
    }

    fn language(&mut self, language: &Language) {
        let code_valid = regex::Regex::new(r"^[a-z]{2,3}(-[A-Za-z0-9]{2,8})*$")
            .unwrap()
            .is_match(&language.code);
        if !code_valid {
            self.error(Rule::LanguageCode, "language.code", "语言代码格式无效");
        } else if language.code.eq_ignore_ascii_case("zh-CN") {
            self.error(
                Rule::LanguageCode,
                "language.code",
                "zh-CN 是内置语言，不能由插件提供",
            );
        }
        for (key, value) in &language.messages {
            let location = format!("language.messages.{key}");
            if value.is_empty() {
                self.error(Rule::LanguageMessage, &location, "译文不能为空");
            }
            let Some(source) = placeholders(key) else {
                self.error(Rule::Placeholder, &location, "原文的占位符语法无效");
                continue;
            };
            let Some(target) = placeholders(value) else {
                self.error(Rule::Placeholder, &location, "译文的占位符语法无效");
                continue;
            };
            let next = target
                .iter()
                .filter(|slot| matches!(slot, Slot::Next))
                .count();
            let indexed = target.iter().any(|slot| matches!(slot, Slot::Index(_)));
            if next > 0 && indexed {
                self.error(Rule::Placeholder, &location, "同一条译文不能混用 {} 与 {N}");
            }
            if next > source.len() {
                self.error(Rule::Placeholder, &location, "译文的 {} 多于原文的占位符");
            }
            if target
                .iter()
                .any(|slot| matches!(slot, Slot::Index(n) if *n >= source.len()))
            {
                self.error(
                    Rule::Placeholder,
                    &location,
                    "译文引用的序号超出原文的占位符个数",
                );
            }
        }
    }
}

/// 解析占位符，`{{` 与 `}}` 为字面花括号；语法无效时返回 None。
fn placeholders(text: &str) -> Option<Vec<Slot>> {
    let bytes = text.as_bytes();
    let mut slots = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' if bytes.get(i + 1) == Some(&b'{') => i += 2,
            b'}' if bytes.get(i + 1) == Some(&b'}') => i += 2,
            b'{' => {
                let close = i + 1 + bytes[i + 1..].iter().position(|&b| b == b'}')?;
                let inner = &text[i + 1..close];
                slots.push(if inner.is_empty() {
                    Slot::Next
                } else if inner.bytes().all(|b| b.is_ascii_digit()) {
                    Slot::Index(inner.parse().ok()?)
                } else {
                    return None;
                });
                i = close + 1;
            }
            b'}' => return None,
            _ => i += 1,
        }
    }
    Some(slots)
}

fn host_valid(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    !name.is_empty()
        && name.len() <= 253
        && name.parse::<IpAddr>().is_err()
        && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

// 词法检查只识别字符串、标识符和注释，剔除后检查语句数、起始词、写入关键字和游标；不解析 SQL 语义。
fn sql_valid(sql: &str, binding: &str) -> bool {
    let b = sql.as_bytes();
    let mut clean = String::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\'' || b[i] == b'"' || b[i] == b'`' || b[i] == b'[' {
            let end = if b[i] == b'[' { b']' } else { b[i] };
            i += 1;
            let mut closed = false;
            while i < b.len() {
                if b[i] == end {
                    i += 1;
                    if i < b.len() && b[i] == end && end != b']' {
                        i += 1;
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                return false;
            }
            clean.push(' ');
        } else if i + 1 < b.len() && b[i] == b'-' && b[i + 1] == b'-' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            clean.push(' ');
        } else if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            if i + 1 >= b.len() {
                return false;
            }
            i += 2;
            clean.push(' ');
        } else {
            clean.push(char::from(b[i]));
            i += 1;
        }
    }
    let statement = clean.trim();
    let statement = statement.strip_suffix(';').unwrap_or(statement).trim();
    if statement.contains(';') {
        return false;
    }
    let tokens: Vec<_> = statement
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':')
        .filter(|s| !s.is_empty())
        .collect();
    tokens
        .first()
        .is_some_and(|s| s.eq_ignore_ascii_case("select"))
        && tokens.contains(&binding)
        && !tokens.iter().any(|s| {
            [
                "insert", "update", "delete", "replace", "create", "drop", "alter", "attach",
                "detach", "pragma", "vacuum", "reindex",
            ]
            .iter()
            .any(|w| s.eq_ignore_ascii_case(w))
        })
}

fn marker_path(template: &str, windows: bool) -> Vec<String> {
    let mut text = template.replace('\\', "/");
    if windows {
        text = text
            .to_lowercase()
            .replace("{env:userprofile}", "{home}")
            .replace("{env:localappdata}", "{local_data}")
            .replace("{cache}", "{local_data}")
            .replace("{env:appdata}", "{config}")
            .replace("{data}", "{config}");
    } else {
        text = text
            .replace("{env:HOME}", "{home}")
            .replace("{env:XDG_DATA_HOME}", "{data}")
            .replace("{local_data}", "{data}")
            .replace("{env:XDG_CONFIG_HOME}", "{config}")
            .replace("{env:XDG_CACHE_HOME}", "{cache}");
    }
    let mut parts = Vec::new();
    if text.starts_with('/') {
        parts.push("/".into());
    } else if !text.starts_with('{') && text.as_bytes().get(1) != Some(&b':') {
        parts.push("{home}".into());
    }
    for part in text.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part.to_owned()),
        }
    }
    parts
}

/// 不打开或读取日志文件，按路径分段而非字符串前缀核对已声明的数据根。
fn inside_data_root(marker: &str, roots: &[Root]) -> bool {
    let windows = marker_path(marker, true);
    let unix = marker_path(marker, false);
    roots.iter().any(|root| {
        let env = root.env.as_ref().map(|name| format!("{{env:{name}}}"));
        let common = root
            .path
            .as_ref()
            .or(root.json_file.as_ref())
            .or(root.toml_file.as_ref())
            .or(env.as_ref());
        common
            .into_iter()
            .chain(root.windows.as_ref())
            .any(|r| windows.starts_with(&marker_path(r, true)))
            || common
                .into_iter()
                .chain(root.linux.as_ref())
                .chain(root.macos.as_ref())
                .any(|r| unix.starts_with(&marker_path(r, false)))
    })
}

/// 返回清单的全部静态违规项。
pub fn validate(manifest: &Manifest, host: &HostInfo) -> Vec<Violation> {
    let mut v = Validator {
        manifest,
        violations: Vec::new(),
    };
    let info = &manifest.plugin;
    if let Some(pricing) = &manifest.pricing {
        if let Err(error) = pricing::ModelMap::validate(&pricing.model_map) {
            v.error(Rule::PricingSource, "pricing.model_map", &error);
        }
        for (i, rule) in pricing.schedule.iter().enumerate() {
            if let Err(error) = rule.validate() {
                v.error(
                    Rule::PricingSource,
                    &format!("pricing.schedule[{i}]"),
                    error,
                );
            }
        }
        let mut ids = HashSet::new();
        for (i, source) in pricing.source.iter().enumerate() {
            let location = format!("pricing.source[{i}]");
            if !ids.insert(source.id.as_str()) {
                v.error(Rule::PricingSource, &location, "来源标识重复");
            }
            if let Err(error) = source.validate() {
                v.error(Rule::PricingSource, &location, &error.to_string());
            }
        }
    }
    if let Some(d) = &manifest.detect {
        use crate::schema;
        use regex::Regex;
        use std::sync::LazyLock;
        static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(schema::NAME).unwrap());
        static PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(schema::PATH).unwrap());
        static NON_FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(schema::NON_FILE).unwrap());
        static APP: LazyLock<Regex> = LazyLock::new(|| Regex::new(schema::APP).unwrap());
        static DESKTOP: LazyLock<Regex> = LazyLock::new(|| Regex::new(schema::DESKTOP).unwrap());
        if !matches!(info.kind, PluginKind::Agent)
            || d.commands.is_empty()
                && d.paths.is_empty()
                && d.windows_apps.is_empty()
                && d.linux_desktop.is_empty()
            || d.commands
                .iter()
                .any(|s| !NAME.is_match(s) || matches!(s.as_str(), "." | ".."))
            || d.linux_desktop.iter().any(|s| !DESKTOP.is_match(s))
            || d.paths.iter().any(|s| {
                !PATH.is_match(s) || NON_FILE.is_match(s) || inside_data_root(s, &manifest.root)
            })
            || d.windows_apps.iter().any(|s| !APP.is_match(s))
        {
            v.error(
                Rule::Detect,
                "detect",
                "安装检测仅用于 agent，须声明至少一种有效的命令名、安装特征文件、应用名或 desktop 文件名；特征文件不能在数据根内",
            );
        }
    }
    if info.api_version != host.api_version {
        v.error(Rule::ApiVersion, "plugin.api_version", "插件接口版本不匹配");
    }
    if semver::Version::parse(&info.version).is_err() {
        v.error(Rule::Version, "plugin.version", "插件版本不是语义版本");
    }
    if let Some(min) = &info.min_app {
        match semver::Version::parse(min) {
            Ok(min) if min.cmp_precedence(&host.version).is_gt() => {
                v.error(Rule::MinApp, "plugin.min_app", "需要更新本体");
            }
            Err(_) => v.error(Rule::MinApp, "plugin.min_app", "最低本体版本不是语义版本"),
            _ => (),
        }
    }
    if !regex::Regex::new(r"^[a-z0-9][a-z0-9-]{1,39}$")
        .unwrap()
        .is_match(&info.id)
    {
        v.error(Rule::Id, "plugin.id", "插件标识格式无效");
    }
    if host.other_ids.contains(&info.id) {
        v.error(Rule::DuplicateId, "plugin.id", "插件标识重复");
    }
    if info.badge.as_ref().is_some_and(|s| {
        s.is_empty()
            || s.len() > 2
            || !s
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    }) {
        v.error(
            Rule::Badge,
            "plugin.badge",
            "字母标必须是 1 至 2 个大写 ASCII 字母或数字",
        );
    }
    if let Some(icon) = &info.icon
        && let Err(error) = decode_icon(icon)
    {
        v.error(Rule::Icon, "plugin.icon", &error.to_string());
    }
    if info.notice.as_ref().is_some_and(|s| s.trim().is_empty()) {
        v.error(Rule::Notice, "plugin.notice", "特别提示不能为空");
    }
    for (i, root) in manifest.root.iter().enumerate() {
        let p = format!("root[{i}]");
        if !root.valid_source() {
            v.error(
                Rule::Root,
                &p,
                "根目录须有唯一来源；配置文件必须有指针；仅变量或配置文件可指定相对路径基准",
            );
        }
    }
    let mut input_ids = HashSet::new();
    for (i, input) in manifest.input.iter().enumerate() {
        let p = format!("input[{i}]");
        if !input_ids.insert(&input.id) {
            v.error(Rule::DuplicateId, &format!("{p}.id"), "输入标识重复");
        }
        if matches!(input.r#type, InputType::Choice) != input.choices.is_some() {
            v.error(
                Rule::InputChoices,
                &format!("{p}.choices"),
                "仅 choice 必须声明 choices",
            );
        }
        if let Some(choices) = &input.choices {
            let mut seen = HashSet::new();
            if choices.iter().any(|x| !seen.insert(x)) {
                v.error(Rule::InputChoices, &format!("{p}.choices"), "选项重复");
            }
        }
        if let Some(default) = &input.default {
            let valid = match (&input.r#type, default) {
                (InputType::Number, InputDefault::Integer(_))
                | (InputType::Text | InputType::Url, InputDefault::String(_)) => true,
                (InputType::Choice, InputDefault::String(s)) => {
                    input.choices.as_ref().is_some_and(|c| c.contains(s))
                }
                _ => false,
            };
            if !valid {
                v.error(
                    Rule::InputDefault,
                    &format!("{p}.default"),
                    "输入缺省值类型或选项无效",
                );
            }
        }
    }
    let mut credential_ids = HashSet::new();
    for (i, credential) in manifest.credential.iter().enumerate() {
        let p = format!("credential[{i}]");
        if !credential_ids.insert(&credential.id) {
            v.error(Rule::DuplicateId, &format!("{p}.id"), "凭据标识重复");
        }
        for (j, source) in credential.from.iter().enumerate() {
            let count = [
                source.root_file.is_some(),
                source.path.is_some(),
                source.keychain_service.is_some(),
            ]
            .into_iter()
            .filter(|x| *x)
            .count();
            if count != 1
                || (source.keychain_account.is_some() && source.keychain_service.is_none())
            {
                v.error(
                    Rule::CredentialSource,
                    &format!("{p}.from[{j}]"),
                    "凭据来源须选择一种写法",
                );
            }
            if let Some(ids) = &source.exclude_roots {
                let field = format!("{p}.from[{j}].exclude_roots");
                if source.root_file.is_none() {
                    v.error(
                        Rule::CredentialSource,
                        &field,
                        "exclude_roots 仅用于 root_file",
                    );
                }
                for (k, id) in ids.iter().enumerate() {
                    if !manifest
                        .root
                        .iter()
                        .any(|root| root.id.as_ref() == Some(id))
                    {
                        v.error(
                            Rule::Reference,
                            &format!("{field}[{k}]"),
                            "根目录标识不存在",
                        );
                    }
                }
            }
        }
        for (field, pointer) in &credential.fields {
            let invalid = match credential.format {
                CredentialFormat::Json => {
                    pointer.is_empty()
                        || !pointer.starts_with('/')
                        || pointer
                            .split('/')
                            .any(|part| part.to_ascii_lowercase().contains("refresh"))
                }
                CredentialFormat::Text => !pointer.is_empty(),
            };
            if invalid {
                v.error(
                    Rule::CredentialPointer,
                    &format!("{p}.fields.{field}"),
                    "凭据指针无效或包含刷新令牌字段",
                );
            }
        }
        v.opt_expr(&credential.expires_at, &format!("{p}.expires_at"), false);
        if credential
            .expires_at
            .as_ref()
            .is_some_and(|e| e.time.is_none())
        {
            v.error(
                Rule::Expression,
                &format!("{p}.expires_at.time"),
                "过期时间须带 time",
            );
        }
    }
    let env_name = regex::Regex::new(r"^[A-Z][A-Z0-9_]*$").unwrap();
    let mut env_names = HashSet::new();
    for (i, var) in manifest.user_env.iter().enumerate() {
        let p = format!("user_env[{i}]");
        if !env_name.is_match(&var.name) {
            v.error(
                Rule::UserEnv,
                &format!("{p}.name"),
                "变量名须以大写字母开头，只含大写字母、数字与下划线",
            );
        }
        if !env_names.insert(&var.name) {
            v.error(Rule::DuplicateId, &format!("{p}.name"), "变量名重复");
        }
        if var.value.is_empty() {
            v.error(Rule::UserEnv, &format!("{p}.value"), "变量值不能为空");
        }
        if var.clear_prompt.trim().is_empty() {
            v.error(
                Rule::UserEnv,
                &format!("{p}.clear_prompt"),
                "关闭询问语不能为空",
            );
        }
    }
    let mut stream_ids = HashSet::new();
    for (i, stream) in manifest.stream.iter().enumerate() {
        let p = format!("stream[{i}]");
        if !stream_ids.insert(&stream.id) {
            v.error(Rule::DuplicateId, &format!("{p}.id"), "数据流标识重复");
        }
        for (name, globs) in [
            ("globs", Some(&stream.globs)),
            ("exclude", stream.exclude.as_ref()),
        ] {
            if let Some(globs) = globs {
                for (j, glob) in globs.iter().enumerate() {
                    if globset::Glob::new(glob).is_err() {
                        v.error(Rule::Glob, &format!("{p}.{name}[{j}]"), "glob 无效");
                    }
                }
            }
        }
        let timing = stream.kind == Some(StreamKind::RequestTiming);
        if timing {
            if !matches!(stream.format, StreamFormat::Sqlite | StreamFormat::Jsonl)
                || stream.roots.as_ref().is_some_and(Vec::is_empty)
            {
                v.error(
                    Rule::StreamFormat,
                    &p,
                    "独立请求计时须使用 SQLite 或 JSONL；若指定专属根则不能为空",
                );
            }
            if matches!(stream.format, StreamFormat::Jsonl)
                && (stream.query.is_some()
                    || stream.cursor.is_some()
                    || stream.json_columns.is_some()
                    || stream.compression.is_some())
            {
                v.error(
                    Rule::StreamFormat,
                    &p,
                    "JSONL 请求计时流不能声明 SQLite 查询、游标、JSON 列或压缩",
                );
            }
            if !stream.rule.iter().any(|rule| rule.request_timing.is_some()) {
                v.error(Rule::Emit, &p, "独立请求计时流须声明计时映射");
            }
        }
        if let Some(roots) = &stream.roots {
            for (j, id) in roots.iter().enumerate() {
                if !timing && manifest.is_timing_root(id) {
                    v.error(
                        Rule::Reference,
                        &format!("{p}.roots[{j}]"),
                        "普通流不能读取计时专属根",
                    );
                }
                if !manifest.root.iter().any(|r| r.id.as_ref() == Some(id)) {
                    v.error(
                        Rule::Reference,
                        &format!("{p}.roots[{j}]"),
                        "根目录标识不存在",
                    );
                }
            }
        }
        if matches!(stream.format, StreamFormat::Sqlite) {
            if stream
                .query
                .as_ref()
                .is_none_or(|s| !sql_valid(s, ":cursor"))
            {
                v.error(
                    Rule::Sql,
                    &format!("{p}.query"),
                    "查询须为单条只读 SELECT 并包含 :cursor",
                );
            }
            if stream.cursor.is_none() {
                v.error(
                    Rule::StreamFormat,
                    &format!("{p}.cursor"),
                    "SQLite 数据流须指定游标",
                );
            }
        }
        if matches!(stream.format, StreamFormat::Json) && stream.records.is_none() {
            v.error(
                Rule::StreamFormat,
                &format!("{p}.records"),
                "JSON 数据流须指定记录指针",
            );
        }
        let prompts = prompt::Sources::new(stream);
        if let Some(cursor) = &stream.cursor
            && matches!(stream.format, StreamFormat::Sqlite)
            && prompts.uses_cursor(cursor)
        {
            v.error(
                Rule::PromptPrivacy,
                &format!("{p}.cursor"),
                "提示词来源不能用作 SQLite 游标",
            );
        }
        if let Some(context) = &stream.document_context {
            for (name, e) in context {
                let location = format!("{p}.document_context.{name}");
                v.expr(e, &location, false);
                prompts.check_set(&mut v, &location, name, e, prompt::Site::Document);
            }
        }
        for (j, rule) in stream.rule.iter().enumerate() {
            let p = format!("{p}.rule[{j}]");
            let site = prompt::Site::rule(rule);
            if let Some(conditions) = &rule.when {
                v.conditions(conditions, &format!("{p}.when"));
            }
            if let Some(set) = &rule.set {
                for (name, e) in set {
                    let location = format!("{p}.set.{name}");
                    v.expr(e, &location, false);
                    prompts.check_set(&mut v, &location, name, e, site.without_each());
                }
            }
            if let Some(each) = &rule.each {
                v.each(each, &format!("{p}.each"), false);
            }
            let each = rule.each.is_some();
            if timing
                && (rule.emit.is_some()
                    || rule.session_info.is_some()
                    || rule.quota.is_some()
                    || rule.quota_time.is_some()
                    || rule.on_duplicate.is_some())
            {
                v.error(
                    Rule::Emit,
                    &p,
                    "计时流不能产出用量、会话或额度，也不能设置重复策略",
                );
            }
            if let Some(mapping) = &rule.request_timing {
                let p = format!("{p}.request_timing");
                if !timing {
                    v.error(Rule::Emit, &p, "普通数据流不能产出独立请求计时");
                }
                if mapping.dedup.is_empty() {
                    v.error(Rule::Emit, &format!("{p}.dedup"), "去重键不能为空");
                }
                for (k, e) in mapping.dedup.iter().enumerate() {
                    v.expr(e, &format!("{p}.dedup[{k}]"), each);
                }
                v.expr(&mapping.duration_ms, &format!("{p}.duration_ms"), each);
                v.opt_expr(
                    &mapping.first_token_ms,
                    &format!("{p}.first_token_ms"),
                    each,
                );
            }
            if let Some(emit) = &rule.emit {
                let p = format!("{p}.emit");
                for (name, expr) in [
                    ("timestamp", &emit.timestamp),
                    ("model", &emit.model),
                    ("effort", &emit.effort),
                    ("input", &emit.input),
                    ("output", &emit.output),
                    ("cache_read", &emit.cache_read),
                    ("cache_write_5m", &emit.cache_write_5m),
                    ("cache_write_1h", &emit.cache_write_1h),
                    ("reasoning", &emit.reasoning),
                    ("session", &emit.session),
                    ("session_title", &emit.session_title),
                    ("cwd", &emit.cwd),
                    ("provider", &emit.provider),
                    ("service_tier", &emit.service_tier),
                    ("subagent", &emit.subagent),
                    ("duration_ms", &emit.duration_ms),
                    ("first_token_ms", &emit.first_token_ms),
                    ("reported_cost", &emit.reported_cost),
                    ("reported_currency", &emit.reported_currency),
                ] {
                    if expr.is_none() && ["timestamp", "model", "input", "output"].contains(&name) {
                        v.error(Rule::Emit, &format!("{p}.{name}"), "缺少必填字段");
                    }
                    let location = format!("{p}.{name}");
                    v.opt_expr(expr, &location, each);
                    prompts.check(&mut v, &location, expr.as_ref(), site);
                }
                if emit.timestamp.as_ref().is_some_and(|e| e.time.is_none()) {
                    v.error(
                        Rule::Emit,
                        &format!("{p}.timestamp.time"),
                        "时间表达式须带 time",
                    );
                }
                if let Some(dedup) = &emit.dedup {
                    if dedup.is_empty() {
                        v.error(Rule::Emit, &format!("{p}.dedup"), "去重键不能为空");
                    }
                    for (k, e) in dedup.iter().enumerate() {
                        let location = format!("{p}.dedup[{k}]");
                        v.expr(e, &location, each);
                        prompts.check(&mut v, &location, Some(e), site);
                    }
                } else {
                    v.error(Rule::Emit, &format!("{p}.dedup"), "缺少去重键");
                }
            }
            if let Some(info) = &rule.session_info {
                let p = format!("{p}.session_info");
                v.expr(&info.session, &format!("{p}.session"), each);
                prompts.check(&mut v, &format!("{p}.session"), Some(&info.session), site);
                for (name, expr) in [
                    ("title", &info.title),
                    ("prompt", &info.prompt),
                    ("parent", &info.parent),
                    ("time", &info.time),
                ] {
                    let location = format!("{p}.{name}");
                    v.opt_expr(expr, &location, each);
                    if name != "prompt" {
                        prompts.check(&mut v, &location, expr.as_ref(), site);
                    }
                }
                if info.time.as_ref().is_some_and(|expr| expr.time.is_none()) {
                    v.error(Rule::Emit, &format!("{p}.time"), "时间表达式须带 time");
                }
            }
            if rule.quota.is_some() && rule.quota_time.as_ref().is_none_or(|e| e.time.is_none()) {
                v.error(
                    Rule::QuotaTime,
                    &format!("{p}.quota_time"),
                    "被动额度须指定带 time 的获取时间",
                );
            }
            v.opt_expr(&rule.quota_time, &format!("{p}.quota_time"), each);
            if let Some(windows) = &rule.quota {
                prompts.check(
                    &mut v,
                    &format!("{p}.quota_time"),
                    rule.quota_time.as_ref(),
                    site,
                );
                for (k, w) in windows.iter().enumerate() {
                    let location = format!("{p}.quota[{k}]");
                    v.window(w, &location, false, each);
                    prompts.check_window(&mut v, &location, w, site);
                }
            }
        }
    }
    for (i, rule) in manifest.transcript.iter().enumerate() {
        let p = format!("transcript[{i}]");
        let stream = manifest.stream.iter().find(|s| s.id == rule.stream);
        if stream.is_none_or(|s| s.kind == Some(StreamKind::RequestTiming)) {
            v.error(Rule::Reference, &p, "会话来源须引用已有普通数据流");
        }
        if let Some(query) = &rule.query
            && (!stream.is_some_and(|s| matches!(s.format, StreamFormat::Sqlite))
                || !sql_valid(query, ":session"))
        {
            v.error(Rule::Sql, &p, "会话查询须为带 :session 的单条只读 SELECT");
        }
        if let Some(glob) = &rule.siblings {
            let parts: Vec<_> = glob.split('/').collect();
            if parts.len() != 2
                || parts
                    .iter()
                    .any(|p| p.is_empty() || *p == "." || *p == ".." || p.contains([':', '\\']))
                || parts[0].contains(['*', '?', '['])
                || globset::Glob::new(glob).is_err()
            {
                v.error(
                    Rule::Glob,
                    &p,
                    "会话同级消息必须声明索引旁子目录中的文件模式",
                );
            }
        }
        if let Some(conditions) = &rule.when {
            v.conditions(conditions, &p);
        }
        if let Some(each) = &rule.each {
            v.each(each, &p, false);
        }
        for (name, expr) in rule.fields() {
            v.opt_expr(expr, &format!("{p}.{name}"), rule.each.is_some());
        }
    }
    for stream in &manifest.stream {
        let rules: Vec<_> = manifest
            .transcript
            .iter()
            .filter(|r| r.stream == stream.id)
            .collect();
        if rules.is_empty() {
            continue;
        }
        let journals: Vec<_> = rules.iter().filter_map(|r| r.journal.as_ref()).collect();
        if !journals.is_empty()
            && (journals.len() != 1
                || !matches!(stream.format, StreamFormat::Jsonl)
                || stream.compression.is_some()
                || journals.iter().any(|j| {
                    [&j.key, &j.patch, &j.rewind, &j.updates, &j.remove]
                        .iter()
                        .any(|s| s.is_empty())
                        || j.snapshot.is_some() != j.records.is_some()
                        || [
                            j.snapshot.as_deref(),
                            j.records.as_deref(),
                            j.order.as_deref(),
                        ]
                        .into_iter()
                        .flatten()
                        .any(str::is_empty)
                }))
        {
            v.error(
                Rule::StreamFormat,
                "transcript.journal",
                "消息修订只适用于一个明确声明的明文 JSONL 流",
            );
        }
        if matches!(stream.format, StreamFormat::Sqlite)
            && rules.iter().filter(|r| r.query.is_some()).count() != 1
        {
            v.error(
                Rule::Sql,
                "transcript.query",
                "每个 SQLite 会话流必须有且只有一条查询",
            );
        }
        if rules
            .iter()
            .filter_map(|r| r.siblings.as_ref())
            .collect::<HashSet<_>>()
            .len()
            > 1
            || rules.iter().any(|r| r.siblings.is_some())
                && !matches!(stream.format, StreamFormat::Json)
        {
            v.error(
                Rule::Glob,
                "transcript.siblings",
                "索引型 JSON 流只能有一个会话文件模式",
            );
        }
        if rules
            .iter()
            .any(|r| r.json_columns.is_some() && r.query.is_none())
        {
            v.error(
                Rule::Sql,
                "transcript.json_columns",
                "JSON 列必须与会话查询一起声明",
            );
        }
    }
    if let Some(quota) = &manifest.quota {
        if quota.request.is_empty() && quota.command.is_empty() {
            v.error(Rule::Report, "quota", "须声明至少一个额度来源");
        }
        if !quota.request.is_empty()
            && quota.hosts.is_empty()
            && !manifest
                .input
                .iter()
                .any(|i| matches!(i.r#type, InputType::Url))
        {
            v.error(Rule::Host, "quota.hosts", "未声明主机或 URL 输入");
        }
        for (i, host) in quota.hosts.iter().enumerate() {
            if !host_valid(host) {
                v.error(Rule::Host, &format!("quota.hosts[{i}]"), "主机名或端口无效");
            }
        }
        if quota.refresh_secs.is_some_and(|n| n < 60) {
            v.error(Rule::Report, "quota.refresh_secs", "刷新间隔不能小于 60 秒");
        }
        let mut groups = HashSet::new();
        for (i, group) in quota.group.iter().enumerate() {
            let p = format!("quota.group[{i}]");
            if group.name.trim().is_empty() || !groups.insert(&group.name) {
                v.error(
                    Rule::DuplicateId,
                    &format!("{p}.name"),
                    "分组名不能为空或重复",
                );
            }
            if group.default_visible == Some(false)
                && group
                    .toggle_label
                    .as_ref()
                    .is_none_or(|label| label.trim().is_empty())
            {
                v.error(
                    Rule::Report,
                    &format!("{p}.toggle_label"),
                    "默认隐藏的分组须有开关文案",
                );
            }
            if group.badge_plugin.as_ref().is_some_and(|id| {
                !regex::Regex::new(r"^[a-z0-9][a-z0-9-]{1,39}$")
                    .unwrap()
                    .is_match(id)
            }) {
                v.error(
                    Rule::Report,
                    &format!("{p}.badge_plugin"),
                    "角标插件标识无效",
                );
            }
        }
        let mut ids = HashSet::new();
        for (i, request) in quota.request.iter().enumerate() {
            let p = format!("quota.request[{i}]");
            if !ids.insert(&request.id) {
                v.error(Rule::DuplicateId, &format!("{p}.id"), "请求标识重复");
            }
            let url_input = manifest.input.iter().any(|x| {
                matches!(x.r#type, InputType::Url)
                    && request.url.starts_with(&format!("{{{{input.{}}}}}", x.id))
            });
            if !url_input && !request.url.starts_with("https://") {
                v.error(
                    Rule::Url,
                    &format!("{p}.url"),
                    "静态 URL 须以 https:// 开头",
                );
            }
            v.templates(&request.url, &format!("{p}.url"), true, false, i);
            for (name, map) in [("query", &request.query), ("headers", &request.headers)] {
                if let Some(map) = map {
                    for (key, template) in map {
                        let p = format!("{p}.{name}.{key}");
                        let text = match template {
                            Template::Plain(s) => s,
                            Template::Conditional(c) => {
                                if !manifest.input.iter().any(|x| x.id == c.if_input) {
                                    v.error(
                                        Rule::Reference,
                                        &format!("{p}.if_input"),
                                        "输入不存在",
                                    );
                                }
                                &c.value
                            }
                        };
                        v.templates(text, &p, false, false, i);
                    }
                }
            }
            if let Some(body) = &request.body {
                for (key, value) in body {
                    v.body(value, &format!("{p}.body.{key}"), i);
                }
            }
        }
        for (i, command) in quota.command.iter().enumerate() {
            let p = format!("quota.command[{i}]");
            if command.id.trim().is_empty() {
                v.error(Rule::Id, &format!("{p}.id"), "命令标识不能为空");
            }
            if !ids.insert(&command.id) {
                v.error(Rule::DuplicateId, &format!("{p}.id"), "额度来源标识重复");
            }
            if !command.valid_program() {
                v.error(
                    Rule::Command,
                    &format!("{p}.program"),
                    "只能使用程序名，不能使用路径",
                );
            } else if !command.valid_args() {
                v.error(
                    Rule::Command,
                    &format!("{p}.args"),
                    "只允许无模板、无控制字符的固定参数",
                );
            } else if !command.is_supported() {
                v.error(Rule::Command, &p, "本体未授权此程序与参数组合");
            }
        }
        if let Some(errors) = &quota.error {
            for (i, error) in errors.iter().enumerate() {
                let p = format!("quota.error[{i}]");
                if error
                    .request
                    .as_ref()
                    .is_some_and(|id| !quota.has_response(id))
                {
                    v.error(Rule::Reference, &format!("{p}.request"), "请求不存在");
                }
                if let Some(conditions) = &error.when {
                    v.conditions(conditions, &format!("{p}.when"));
                }
                v.opt_expr(&error.message, &format!("{p}.message"), false);
            }
        }
        v.opt_expr(&quota.report.plan, "quota.report.plan", false);
        if quota.report.window.as_ref().is_none_or(Vec::is_empty)
            && quota.report.balance.as_ref().is_none_or(Vec::is_empty)
        {
            v.error(Rule::Report, "quota.report", "报告须有窗口或余额");
        }
        if let Some(windows) = &quota.report.window {
            for (i, w) in windows.iter().enumerate() {
                v.window(w, &format!("quota.report.window[{i}]"), true, false);
            }
        }
        if let Some(balances) = &quota.report.balance {
            for (i, b) in balances.iter().enumerate() {
                let p = format!("quota.report.balance[{i}]");
                if let Some(each) = &b.each {
                    v.each(each, &format!("{p}.each"), true);
                }
                let each = b.each.is_some();
                v.string_expr(&b.id, &format!("{p}.id"), each);
                for (name, value) in [
                    ("label", &b.label),
                    ("unit", &b.unit),
                    ("currency", &b.currency),
                ] {
                    v.opt_string_expr(value, &format!("{p}.{name}"), each);
                }
                v.expr(&b.amount, &format!("{p}.amount"), each);
                v.opt_expr(&b.total, &format!("{p}.total"), each);
            }
        }
    }
    let is_language = matches!(manifest.plugin.kind, PluginKind::Language);
    match (is_language, manifest.language.is_some()) {
        (true, false) => v.error(
            Rule::LanguageKind,
            "plugin.kind",
            "语言插件须声明 [language] 段",
        ),
        (false, true) => v.error(
            Rule::LanguageKind,
            "language",
            "只有语言插件可以声明 [language] 段",
        ),
        _ => (),
    }
    if is_language {
        for (present, location) in [
            (!manifest.root.is_empty(), "root"),
            (!manifest.input.is_empty(), "input"),
            (!manifest.credential.is_empty(), "credential"),
            (!manifest.user_env.is_empty(), "user_env"),
            (!manifest.stream.is_empty(), "stream"),
            (!manifest.transcript.is_empty(), "transcript"),
            (manifest.quota.is_some(), "quota"),
        ] {
            if present {
                v.error(
                    Rule::LanguageKind,
                    location,
                    "语言插件不能声明数据接入或额度接入",
                );
            }
        }
    }
    if let Some(language) = &manifest.language {
        v.language(language);
    }
    v.violations
}
