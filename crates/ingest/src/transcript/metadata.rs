//! 只继承标准用量声明已指向的模型、强度和会话上下文；不运行用量规则、不缓存其他字段。
use super::{Source, mapping};
use plugin::{Emit, Expr, FileInfo, Scope, Stream, eval_condition};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
pub(super) type Values = BTreeMap<String, Value>;
pub(super) fn bytes(values: &Values) -> usize {
    // 最多三个标量；为 BTreeMap 的节点预留整 KiB，不依赖其私有布局。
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
    rules: Vec<usize>,
}
impl Plan {
    pub fn new(stream: &Stream) -> Self {
        fn single(stream: &Stream, field: impl Fn(&Emit) -> &Option<Expr>) -> Option<String> {
            let all: BTreeSet<_> = stream
                .rule
                .iter()
                .filter_map(|r| r.emit.as_ref())
                .filter_map(|e| field(e).as_ref()?.ctx.as_deref())
                .collect();
            (all.len() == 1).then(|| all.first().expect("one context key").to_string())
        }
        let mut p = Self {
            model: single(stream, |e| &e.model),
            effort: single(stream, |e| &e.effort),
            session: single(stream, |e| &e.session),
            rules: Vec::new(),
        };
        if p.keys().next().is_some() {
            for (i, r) in stream.rule.iter().enumerate() {
                if r.each.is_none()
                    && r.set
                        .as_ref()
                        .is_some_and(|set| p.keys().any(|k| set.contains_key(k)))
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
    fn keys(&self) -> impl Iterator<Item = &str> {
        [
            self.session.as_deref(),
            self.model.as_deref(),
            self.effort.as_deref(),
        ]
        .into_iter()
        .flatten()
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
                .filter_map(|key| {
                    let expr = set.get(key)?;
                    let value =
                        mapping::value(expr, &scope)
                            .filter(|s| !s.is_empty())
                            .map(|mut s| {
                                mapping::clip(
                                    &mut s,
                                    if Some(key) == self.effort.as_deref() {
                                        48
                                    } else if Some(key) == self.session.as_deref() {
                                        1024
                                    } else {
                                        160
                                    },
                                );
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
