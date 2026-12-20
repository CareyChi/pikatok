//! 会话提示词与持久化字段的显式来源冲突检查。

use super::{Rule, Validator};
use crate::{
    Condition, Expr, ExprKey, Rule as StreamRule, Stream, StreamFormat, StringExpr, Window,
};
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub(super) enum Site<'a> {
    Document,
    Record {
        when: &'a [Condition],
        each: Option<&'a str>,
    },
}

#[derive(Clone, Copy)]
enum Segment<'a> {
    Field(&'a str),
    Index,
    Any,
}

struct Source<'a> {
    document: bool,
    path: Vec<Segment<'a>>,
}

impl Source<'_> {
    fn overlaps(&self, other: &Source<'_>, record_root: Option<&[Segment<'_>]>) -> bool {
        fn is_index(value: &str) -> bool {
            value.bytes().all(|b| b.is_ascii_digit())
                && value.parse::<usize>().is_ok()
                && (value.len() == 1 || !value.starts_with('0'))
        }
        if record_root.is_none() && self.document != other.document {
            return false;
        }
        let root = |document| {
            if document {
                &[][..]
            } else {
                record_root.unwrap_or_default()
            }
        };
        root(self.document)
            .iter()
            .chain(&self.path)
            .zip(root(other.document).iter().chain(&other.path))
            .all(|(a, b)| match (a, b) {
                (Segment::Any, _) | (_, Segment::Any) | (Segment::Index, Segment::Index) => true,
                (Segment::Field(a), Segment::Field(b)) => a == b,
                (Segment::Field(a), Segment::Index) | (Segment::Index, Segment::Field(a)) => {
                    is_index(a)
                }
            })
    }
}

fn pointer(path: &str) -> Option<Vec<Segment<'_>>> {
    if path.is_empty() {
        return Some(Vec::new());
    }
    Some(
        path.strip_prefix('/')?
            .split('/')
            .map(Segment::Field)
            .collect(),
    )
}

fn found<'a>(expr: &'a Expr, tail: &[Segment<'a>]) -> Option<(&'a Expr, Vec<Segment<'a>>)> {
    let child = expr.find.as_deref()?;
    let mut path = vec![Segment::Index];
    path.extend(pointer(expr.value.as_deref()?)?);
    path.extend_from_slice(tail);
    Some((child, path))
}

impl<'a> Site<'a> {
    pub(super) fn rule(rule: &'a StreamRule) -> Self {
        Self::Record {
            when: rule.when.as_deref().unwrap_or_default(),
            each: rule.each.as_ref().map(|each| each.path.as_str()),
        }
    }

    pub(super) fn without_each(self) -> Self {
        match self {
            Self::Record { when, .. } => Self::Record { when, each: None },
            Self::Document => self,
        }
    }

    fn source(self, expr: &'a Expr, tail: &[Segment<'a>]) -> Option<Source<'a>> {
        if expr.response.is_some() {
            return None;
        }
        let mut path = match (self, expr.path.as_deref()) {
            (_, Some(path)) => pointer(path)?,
            (
                Self::Record {
                    each: Some(each), ..
                },
                None,
            ) => {
                let mut path = pointer(each)?;
                path.push(Segment::Any);
                path.extend(pointer(expr.item.as_deref()?)?);
                path
            }
            _ => return None,
        };
        path.extend_from_slice(tail);
        Some(Source {
            document: matches!(self, Self::Document),
            path,
        })
    }

    // 只有明确互斥的顶层记录条件才证明同一指针不是同一数据。
    fn disjoint(self, other: Self) -> bool {
        match (self, other) {
            (Site::Record { when: from, .. }, Site::Record { when: to, .. }) => from
                .iter()
                .filter_map(|c| Some((c.path.as_ref()?, c.eq.as_ref()?)))
                .any(|(path, eq)| {
                    to.iter().any(|c| {
                        c.path.as_ref() == Some(path) && c.eq.as_ref().is_some_and(|v| v != eq)
                    })
                }),
            _ => false,
        }
    }
}

#[derive(Default)]
pub(super) struct Sources<'a> {
    aliases: HashSet<&'a str>,
    raw: Vec<(Source<'a>, Site<'a>)>,
    record_root: Option<Vec<Segment<'a>>>,
}

// 这些节点会把原字符串传向结果。map 的键及条件中的值不属于结果。
fn carrying_text(expr: &Expr) -> impl Iterator<Item = &Expr> {
    [&expr.first, &expr.concat]
        .into_iter()
        .flatten()
        .flatten()
        .chain(expr.regex.as_deref())
}

// 其他持久化表达式还可能读取比较用的键或状态表达式。
fn children(expr: &Expr) -> impl Iterator<Item = &Expr> {
    carrying_text(expr)
        .chain(
            [
                &expr.max,
                &expr.sum,
                &expr.sub,
                &expr.mul,
                &expr.div,
                &expr.elapsed,
            ]
            .into_iter()
            .flatten()
            .flatten(),
        )
        .chain(expr.delta.as_deref())
        .chain(expr.find.as_deref())
        .chain(expr.map.as_deref())
        .chain(match &expr.key {
            Some(ExprKey::Expr(key)) => Some(key.as_ref()),
            _ => None,
        })
}

fn stateful(expr: &Expr) -> bool {
    expr.delta.is_some()
        || (expr.elapsed.is_some() && matches!(expr.key, Some(ExprKey::Expr(_))))
        || children(expr).any(stateful)
}

impl<'a> Sources<'a> {
    pub(super) fn new(stream: &'a Stream) -> Self {
        let record_root = if matches!(stream.format, StreamFormat::Json) {
            stream.records.as_deref().and_then(|path| {
                let mut root = pointer(path)?;
                if !path.is_empty() {
                    root.push(Segment::Index);
                }
                Some(root)
            })
        } else {
            None
        };
        let mut sources = Self {
            record_root,
            ..Self::default()
        };
        for r in &stream.rule {
            if let Some(expr) = r
                .session_info
                .as_ref()
                .and_then(|info| info.prompt.as_ref())
            {
                sources.collect(expr, Site::rule(r), &[]);
            }
        }
        if sources.aliases.is_empty() {
            return sources;
        }
        let assignments = stream
            .document_context
            .iter()
            .flatten()
            .map(|(name, expr)| (name, expr, Site::Document))
            .chain(stream.rule.iter().flat_map(|r| {
                r.set
                    .iter()
                    .flatten()
                    .map(move |(name, expr)| (name, expr, Site::rule(r).without_each()))
            }));
        let mut expanded = HashSet::new();
        loop {
            let mut changed = false;
            for (index, (name, expr, site)) in assignments.clone().enumerate() {
                if sources.aliases.contains(name.as_str()) && expanded.insert(index) {
                    sources.collect(expr, site, &[]);
                    changed = true;
                }
            }
            if !changed {
                return sources;
            }
        }
    }

    fn collect(&mut self, expr: &'a Expr, site: Site<'a>, tail: &[Segment<'a>]) {
        if let Some(alias) = &expr.ctx {
            self.aliases.insert(alias);
        }
        if let Some(source) = site.source(expr, tail) {
            self.raw.push((source, site));
        }
        if let Some((child, path)) = found(expr, tail) {
            self.collect(child, site, &path);
        }
        for child in carrying_text(expr) {
            self.collect(child, site, tail);
        }
    }

    pub(super) fn uses_cursor(&self, name: &str) -> bool {
        if self.raw.is_empty() {
            return false;
        }
        let name = name.replace('~', "~0").replace('/', "~1");
        let target = Source {
            document: false,
            path: vec![Segment::Field(&name)],
        };
        self.raw
            .iter()
            .any(|(source, _)| source.overlaps(&target, self.record_root.as_deref()))
    }

    fn conflicts<'b>(&self, expr: &'b Expr, site: Site<'b>, tail: &[Segment<'b>]) -> bool {
        if self.aliases.is_empty() && self.raw.is_empty() {
            return false;
        }
        if expr
            .ctx
            .as_deref()
            .is_some_and(|name| self.aliases.contains(name))
            || site.source(expr, tail).is_some_and(|target| {
                self.raw.iter().any(|(source, origin)| {
                    source.overlaps(&target, self.record_root.as_deref()) && !origin.disjoint(site)
                })
            })
        {
            return true;
        }
        if let Some((child, path)) = found(expr, tail) {
            return self.conflicts(child, site, &path);
        }
        children(expr).any(|child| self.conflicts(child, site, tail))
    }

    pub(super) fn check(
        &self,
        v: &mut Validator<'_>,
        location: &str,
        expr: Option<&Expr>,
        site: Site<'_>,
    ) {
        if expr.is_some_and(|expr| self.conflicts(expr, site, &[])) {
            v.error(
                Rule::PromptPrivacy,
                location,
                "提示词来源或其上下文别名不能用于其他持久化字段",
            );
        }
    }

    pub(super) fn check_set(
        &self,
        v: &mut Validator<'_>,
        location: &str,
        name: &str,
        expr: &Expr,
        site: Site<'_>,
    ) {
        if self.aliases.contains(name) {
            if stateful(expr) {
                v.error(
                    Rule::PromptPrivacy,
                    location,
                    "提示词上下文不能使用 delta 或带 key 的 elapsed",
                );
            }
        } else {
            self.check(v, location, Some(expr), site);
        }
    }

    pub(super) fn check_window(
        &self,
        v: &mut Validator<'_>,
        p: &str,
        window: &'a Window,
        site: Site<'a>,
    ) {
        if self.aliases.is_empty() && self.raw.is_empty() {
            return;
        }
        let site = match (site, &window.each) {
            (Site::Record { when, each: None }, Some(each)) => Site::Record {
                when,
                each: Some(&each.path),
            },
            _ => site,
        };
        for (name, expr) in [
            ("id", Some(&window.id)),
            ("label", window.label.as_ref()),
            ("unit", window.unit.as_ref()),
            ("currency", window.currency.as_ref()),
        ] {
            if let Some(StringExpr::Expr(expr)) = expr {
                self.check(v, &format!("{p}.{name}"), Some(expr), site);
            }
        }
        for (name, expr) in [
            ("used_percent", &window.used_percent),
            ("used", &window.used),
            ("limit", &window.limit),
            ("window_minutes", &window.window_minutes),
            ("resets_at", &window.resets_at),
        ] {
            self.check(v, &format!("{p}.{name}"), expr.as_ref(), site);
        }
    }
}
