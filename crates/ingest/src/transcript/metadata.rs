//! 只继承标准用量声明已指向的模型、强度和会话上下文；不运行用量规则、不缓存其他字段。
use super::{Source, mapping};
use plugin::{Emit, Expr, FileInfo, Scope, Stream, Transcript, eval_condition};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
pub(super) type Values = BTreeMap<String, Value>;
pub(super) fn bytes(values: &Values) -> usize {
    // 只存声明中的小标量；为 BTreeMap 的节点预留整 KiB，不依赖其私有布局。
    std::mem::size_of::<Values>()
        + if values.is_empty() { 0 } else { 1024 }
        + values
            .iter()
            .map(|(k, v)| k.capacity() + v.as_str().map_or(0, str::len))
            .sum::<usize>()
}

#[derive(Clone, Debug, Default)]
pub(super) struct Plan {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub session: Option<String>,
    explicit: BTreeMap<String, usize>,
    rules: Vec<usize>,
}
impl Plan {
    pub fn new(stream: &Stream, transcript: &[Transcript]) -> Self {
        fn single(stream: &Stream, field: impl Fn(&Emit) -> &Option<Expr>) -> Option<String> {
            let all: BTreeSet<_> = stream
                .rule
                .iter()
                .filter_map(|r| r.emit.as_ref())
                .filter_map(|e| field(e).as_ref()?.ctx.as_deref())
                .collect();
            (all.len() == 1).then(|| all.first().expect("one context key").to_string())
        }
        fn context_keys<'a>(value: &'a Expr, keys: &mut BTreeSet<&'a str>) {
            keys.extend(value.ctx.as_deref());
            for alternative in value.first.iter().flatten() {
                context_keys(alternative, keys);
            }
        }
        let mut explicit = BTreeMap::new();
        type EmitField = fn(&Emit) -> &Option<Expr>;
        let fields: [(EmitField, usize); 2] = [(|e| &e.model, 160), (|e| &e.effort, 48)];
        for (field, width) in fields {
            let mut allowed = BTreeSet::new();
            for expr in stream
                .rule
                .iter()
                .filter_map(|r| r.emit.as_ref())
                .filter_map(|e| field(e).as_ref())
            {
                context_keys(expr, &mut allowed);
            }
            let mut wanted = BTreeSet::new();
            for r in transcript.iter().filter(|t| t.stream == stream.id) {
                let expr = if width == 160 { &r.model } else { &r.effort };
                if let Some(expr) = expr {
                    context_keys(expr, &mut wanted);
                }
            }
            explicit.extend(
                wanted
                    .intersection(&allowed)
                    .map(|k| (String::from(*k), width)),
            );
        }
        let mut p = Self {
            model: single(stream, |e| &e.model),
            effort: single(stream, |e| &e.effort),
            session: single(stream, |e| &e.session),
            explicit,
            rules: Vec::new(),
        };
        if p.keys().next().is_some() {
            for (i, r) in stream.rule.iter().enumerate() {
                if r.each.is_none()
                    && r.set
                        .as_ref()
                        .is_some_and(|set| p.keys().any(|(key, _)| set.contains_key(key)))
                {
                    p.rules.push(i);
                }
            }
        }
        p
    }
    pub fn active(&self) -> bool {
        !self.rules.is_empty()
    }
    fn keys(&self) -> impl Iterator<Item = (&str, usize)> {
        self.explicit
            .iter()
            .map(|(key, width)| (key.as_str(), *width))
            .chain(
                [
                    (self.session.as_deref(), 1024),
                    (self.model.as_deref(), 160),
                    (self.effort.as_deref(), 48),
                ]
                .into_iter()
                .filter_map(|(key, width)| {
                    key.filter(|key| !self.explicit.contains_key(*key))
                        .map(|key| (key, width))
                }),
            )
    }
    pub fn observe(&self, s: &Source, record: &Value, values: &mut Arc<Values>) {
        for &i in &self.rules {
            let r = &s.stream().rule[i];
            let scope = Scope {
                record,
                context: Some(values),
                file: Some(FileInfo {
                    path: &s.path,
                    relative: &s.relative,
                }),
                ..Default::default()
            };
            if !r
                .when
                .iter()
                .flatten()
                .all(|condition| eval_condition(condition, &scope).unwrap_or(false))
            {
                continue;
            }
            let Some(set) = &r.set else { continue };
            let updates: Vec<_> = self
                .keys()
                .filter_map(|(key, width)| {
                    let expr = set.get(key)?;
                    let value =
                        mapping::value(expr, &scope)
                            .filter(|s| !s.is_empty())
                            .map(|mut s| {
                                mapping::clip(&mut s, width);
                                Value::String(s)
                            });
                    Some((key, value))
                })
                .collect();
            for (key, v) in updates {
                if values.get(key) == v.as_ref() {
                    continue;
                }
                if let Some(v) = v {
                    Arc::make_mut(values).insert(key.into(), v);
                } else {
                    Arc::make_mut(values).remove(key);
                }
            }
        }
    }
    pub fn apply(&self, values: &Values, session: &str, msg: &mut super::Message) {
        let get = |k: &Option<String>| {
            k.as_ref()
                .and_then(|k| values.get(k))
                .and_then(Value::as_str)
        };
        if get(&self.session).is_some_and(|id| id != session) {
            return;
        }
        if msg.model.is_empty()
            && let Some(v) = get(&self.model)
        {
            msg.model = v.into();
        }
        if msg.effort.is_empty()
            && let Some(v) = get(&self.effort)
        {
            msg.effort = v.into();
        }
    }
}
