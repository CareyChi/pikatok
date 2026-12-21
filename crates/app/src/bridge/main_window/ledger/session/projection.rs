//! 读取器的轮次投影。追加时只重算最后一轮和新轮次，不复制整个列表。
use super::{MainWindow, SessionData, SessionRow, SessionTurn};
use crate::session_detail::{Item, Turn, turns};
use plugin::MessageKind;
use slint::{ComponentHandle, Model, ModelRc, SharedString, StyledText, VecModel};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

pub(super) struct Mark {
    pub row: usize,
    source: usize,
    directory_start: usize,
}
#[derive(Default)]
pub(super) struct Projection {
    pub items: Vec<Item>,
    pub rows: Rc<VecModel<SessionRow>>,
    pub toc: Rc<VecModel<SessionTurn>>,
    pub marks: Vec<Mark>,
    pub matches: Vec<usize>,
    pub hit: usize,
    pub full: HashMap<usize, String>,
    pub full_errors: HashMap<usize, String>,
    pub filter: i32,
    pub all: bool,
    pub animating: Option<i32>,
    pub find: String,
    pub process: HashMap<i32, bool>,
    defaults: HashMap<i32, bool>,
    details: HashMap<i32, bool>,
}
fn row(kind: i32, turn: i32, item: usize, text: impl Into<SharedString>) -> SessionRow {
    SessionRow {
        kind,
        turn,
        item: item as i32,
        text: text.into(),
        ..Default::default()
    }
}
fn one_line(s: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut count = 0;
    for word in s.split_whitespace() {
        if count == limit {
            break;
        }
        if count > 0 {
            out.push(' ');
            count += 1;
        }
        for c in word.chars() {
            if count == limit {
                return out;
            }
            out.push(c);
            count += 1;
        }
    }
    out
}
/// 模型和强度取同一条助手记录，不能把两个调用的元数据拼成一对。
fn assistant_metadata<'a>(
    assistants: impl Iterator<Item = (&'a str, &'a str)>,
    fallback_models: impl Iterator<Item = &'a str>,
) -> (&'a str, &'a str) {
    let mut model_only = None;
    let mut effort_only = None;
    for (model, effort) in assistants {
        let (model, effort) = (model.trim(), effort.trim());
        match (model.is_empty(), effort.is_empty()) {
            (false, false) => return (model, effort),
            (false, true) => {
                model_only.get_or_insert(model);
            }
            (true, false) => {
                effort_only.get_or_insert(effort);
            }
            (true, true) => {}
        }
    }
    if let Some(model) =
        model_only.or_else(|| fallback_models.map(str::trim).find(|m| !m.is_empty()))
    {
        (model, "")
    } else {
        ("", effort_only.unwrap_or_default())
    }
}

fn clock(s: &str) -> String {
    if let Ok(ts) = s.parse::<jiff::Timestamp>() {
        let dt = ts.to_zoned(jiff::tz::TimeZone::system());
        format!("{:02}:{:02}", dt.hour(), dt.minute())
    } else {
        s.to_owned()
    }
}
fn first_item(t: &Turn) -> Option<usize> {
    t.users
        .iter()
        .chain(&t.assistant)
        .chain(&t.events)
        .copied()
        .chain(t.steps.iter().flat_map(|s| [s.call, s.result]).flatten())
        .min()
}
#[derive(PartialEq, Eq, Hash)]
struct Identity<'a> {
    kind: u8,
    plugin: &'a str,
    time: &'a str,
    turn: &'a str,
    tool: &'a str,
    model: &'a str,
    text: &'a str,
    args: &'a str,
    name: &'a str,
}
fn identity(i: &Item) -> Identity<'_> {
    let m = i.message.as_ref();
    Identity {
        kind: i.kind as u8,
        plugin: i.plugin_id(),
        time: &i.time,
        model: &i.model,
        text: &i.text,
        turn: m.map_or("", |m| m.turn.as_str()),
        tool: m.map_or("", |m| m.tool_id.as_str()),
        name: m.map_or("", |m| m.tool_name.as_str()),
        args: m.map_or("", |m| m.tool_args.as_str()),
    }
}
fn same_outcome(a: &Item, b: &Item) -> bool {
    match (&a.message, &b.message) {
        (Some(a), Some(b)) => {
            a.effort == b.effort
                && a.duration_ms == b.duration_ms
                && a.failed == b.failed
                && a.exit_code == b.exit_code
                && a.added == b.added
                && a.removed == b.removed
                && a.chars == b.chars
                && a.lines == b.lines
                && a.truncated == b.truncated
                && a.injected == b.injected
                && a.tool_summary == b.tool_summary
        }
        (None, None) => true,
        _ => false,
    }
}
fn set_at<T: Clone + PartialEq + 'static>(m: &VecModel<T>, n: usize, v: T) {
    if n >= m.row_count() {
        m.push(v);
    } else if m.row_data(n).as_ref() != Some(&v) {
        m.set_row_data(n, v);
    }
}
fn trim<T: Clone + 'static>(m: &VecModel<T>, len: usize) {
    while m.row_count() > len {
        m.remove(m.row_count() - 1);
    }
}
fn rich(text: &str) -> StyledText {
    StyledText::from_markdown(text).unwrap_or_else(|_| StyledText::from_plain_text(text))
}
impl Projection {
    pub fn replace(&mut self, next: Vec<Item>, win: &MainWindow) {
        let old_len = self.items.len();
        let d = win.global::<SessionData>();
        if next.len() >= old_len
            && self
                .items
                .iter()
                .zip(&next)
                .all(|(a, b)| identity(a) == identity(b) && same_outcome(a, b))
        {
            self.items = next;
            if self.items.len() > old_len {
                self.append(win);
            }
            return;
        }
        let anchor_index = d.get_top_row().max(0) as usize;
        let anchor = self.rows.row_data(anchor_index);
        let inset = d.get_top_inset();
        let mut positions = HashMap::new();
        {
            let mut fresh: HashMap<_, std::collections::VecDeque<usize>> = HashMap::new();
            for (i, v) in next.iter().enumerate() {
                fresh.entry(identity(v)).or_default().push_back(i);
            }
            for (old, v) in self.items.iter().enumerate() {
                if let Some(new) = fresh.get_mut(&identity(v)).and_then(|s| s.pop_front()) {
                    positions.insert(old, new);
                }
            }
        }
        let process: Vec<_> = self
            .process
            .drain()
            .filter_map(|(turn, v)| {
                self.marks
                    .get(turn as usize)
                    .and_then(|m| positions.get(&m.source))
                    .map(|id| (*id, v))
            })
            .collect();
        let anchor = anchor.and_then(|r| {
            let old = if matches!(r.kind, 2 | 7 | 12) {
                self.marks.get(r.turn as usize)?.source
            } else {
                r.item as usize
            };
            Some((r.kind, *positions.get(&old)?))
        });
        self.details = std::mem::take(&mut self.details)
            .into_iter()
            .filter_map(|(old, v)| positions.get(&(old as usize)).map(|&new| (new as i32, v)))
            .collect();
        self.full.clear();
        self.full_errors.clear();
        self.defaults.clear();
        self.marks.clear();
        self.animating = None;
        self.items = next;
        // 以第一条仍在文件中的消息为轮次锚点；新文件只在同轮内容真的变化时重排。
        if !process.is_empty() {
            let mut pending: HashMap<_, _> = process.into_iter().collect();
            for (i, t) in turns(&self.items).iter().enumerate() {
                if let Some(first) = first_item(t)
                    && let Some(value) = pending.remove(&first)
                {
                    self.process.insert(i as i32, value);
                }
            }
        }
        self.render(win);
        if !d.get_follow_tail()
            && let Some((kind, id)) = anchor
        {
            let turn = self
                .marks
                .partition_point(|m| m.source <= id)
                .saturating_sub(1);
            let index = self
                .rows
                .iter()
                .enumerate()
                .find(|(_, r)| {
                    r.turn == turn as i32
                        && r.kind == kind
                        && (matches!(kind, 2 | 7 | 12) || r.item as usize == id)
                })
                .map(|(i, _)| i)
                .or_else(|| self.marks.get(turn).map(|m| m.row));
            if let Some(idx) = index {
                d.set_align_row(idx as i32);
                d.set_align_inset(inset);
                d.set_align_seq(d.get_align_seq().wrapping_add(1));
            }
        }
    }
    pub fn toggle(&mut self, kind: i32, turn: i32, item: i32) {
        if kind == 2 {
            let prev = self
                .process
                .get(&turn)
                .or(self.defaults.get(&turn))
                .copied()
                .unwrap_or(self.all);
            self.process.insert(turn, !prev);
        } else if kind == 3 || kind == 4 {
            let default = self.details.get(&item).copied().unwrap_or_else(|| {
                self.rows
                    .iter()
                    .find(|r| r.turn == turn && r.item == item && r.kind == kind)
                    .is_some_and(|r| r.expanded)
            });
            self.details.insert(item, !default);
        }
    }
    pub fn append(&mut self, win: &MainWindow) {
        let start = self.marks.len().saturating_sub(1);
        self.project(start, win);
    }
    pub fn render(&mut self, win: &MainWindow) {
        self.project(0, win);
    }
    fn project(&mut self, start: usize, win: &MainWindow) {
        self.project_rows(start);
        self.set_hits(win);
    }
    pub fn directory_slot(&self, turn: i32) -> i32 {
        let Some(m) = usize::try_from(turn).ok().and_then(|i| self.marks.get(i)) else {
            return -1;
        };
        if self.toc.row_count() == 0 {
            -1
        } else if self
            .toc
            .row_data(m.directory_start)
            .is_some_and(|t| t.turn == turn)
        {
            m.directory_start as i32
        } else {
            m.directory_start.saturating_sub(1) as i32
        }
    }
    fn project_rows(&mut self, start: usize) {
        let base = self.marks.get(start).map_or(0, |m| m.source);
        let mut pos = self.marks.get(start).map_or(0, |m| m.row);
        let mut directory = self.marks.get(start).map_or(0, |m| m.directory_start);
        self.marks.truncate(start);
        self.matches.retain(|m| *m < pos);
        let grouped = turns(&self.items[base..]);
        for (delta, t) in grouped.iter().enumerate() {
            let nth = start + delta;
            let first = first_item(t).unwrap_or(0);
            self.marks.push(Mark {
                source: base + first,
                row: pos,
                directory_start: directory,
            });
            let (stack, toc, default) = self.render_turn(nth as i32, base, t);
            self.defaults.insert(nth as i32, default);
            for mut r in stack {
                if !self.find.is_empty()
                    && [r.text.as_str(), r.extra.as_str(), r.meta.as_str()]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&self.find))
                {
                    r.matched = true;
                    self.matches.push(pos);
                }
                set_at(&self.rows, pos, r);
                pos += 1;
            }
            // 仅有 /clear 等事件的轮是时间线锚点，不冒充一次对话。
            if t.user.is_some() || !t.assistant.is_empty() || !t.steps.is_empty() {
                set_at(&self.toc, directory, toc);
                directory += 1;
            }
        }
        trim(&self.rows, pos);
        trim(&self.toc, directory);
        if self.hit >= self.matches.len() {
            self.hit = 0;
        }
    }
    fn text(&self, id: usize) -> &str {
        self.full
            .get(&id)
            .map(String::as_str)
            .unwrap_or(&self.items[id].text)
    }
    fn whole(&self, id: usize) -> bool {
        self.full.contains_key(&id) || self.items[id].message.as_ref().is_none_or(|m| !m.truncated)
    }
    fn render_turn(&self, num: i32, base: usize, t: &Turn) -> (Vec<SessionRow>, SessionTurn, bool) {
        let mut out = Vec::new();
        let user = t.user.map(|n| base + n);
        let reply = t.assistant.last().map(|n| base + n);
        let mut changes = HashSet::new();
        let mut commands = 0;
        let mut duration = 0i64;
        for step in &t.steps {
            let a = step.call.map(|i| &self.items[base + i]);
            let r = step
                .result
                .and_then(|i| self.items[base + i].message.as_ref());
            let m = a.and_then(|i| i.message.as_ref());
            let args = m.map_or("", |v| &v.tool_args);
            let parsed = serde_json::from_str::<serde_json::Value>(args).ok();
            if parsed
                .as_ref()
                .is_some_and(|j| j.get("command").is_some() || j.get("cmd").is_some())
            {
                commands += 1;
            }
            if [m, r]
                .into_iter()
                .flatten()
                .any(|q| q.added.is_some() || q.removed.is_some())
            {
                for key in ["path", "file", "file_path", "filePath", "filename"] {
                    if let Some(path) = parsed
                        .as_ref()
                        .and_then(|v| v.get(key))
                        .and_then(|v| v.as_str())
                    {
                        changes.insert(path.to_owned());
                        break;
                    }
                }
            }
            duration += r
                .and_then(|m| m.duration_ms)
                .or_else(|| m.and_then(|q| q.duration_ms))
                .unwrap_or(0);
        }
        let failed = t.steps.iter().filter(|s| s.failed).count();
        let header_at = t
            .steps
            .iter()
            .flat_map(|s| [s.call, s.result])
            .flatten()
            .chain(t.assistant.iter().copied())
            .min()
            .map(|i| i + base);
        let toc = SessionTurn {
            turn: num,
            question: user
                .map(|id| one_line(&self.items[id].text, 110))
                .unwrap_or_default()
                .into(),
            answer: reply
                .map(|id| one_line(&self.items[id].text, 110))
                .unwrap_or_default()
                .into(),
            time: user
                .map(|id| clock(&self.items[id].time))
                .unwrap_or_default()
                .into(),
            steps: if t.steps.is_empty() {
                "".into()
            } else {
                crate::tr!("{} 步", t.steps.len()).into()
            },
            failed: failed > 0,
        };
        if num > 0 {
            out.push(row(7, num, 0, ""));
        }
        if self.filter != 2 {
            for &n in &t.users {
                let id = base + n;
                let mut r = row(0, num, id, self.text(id));
                r.meta = clock(&self.items[id].time).into();
                r.more = !self.whole(id);
                if let Some(err) = self.full_errors.get(&id) {
                    r.failed = true;
                    r.extra = err.as_str().into();
                }
                out.push(r);
            }
        }
        let has_change = t.steps.iter().any(|s| {
            [s.call, s.result]
                .into_iter()
                .flatten()
                .filter_map(|n| self.items[base + n].message.as_ref())
                .any(|m| m.added.is_some() || m.removed.is_some())
        });
        if self.filter == 2 && !has_change {
            return (Vec::new(), toc, false);
        }
        if let Some(id) = header_at {
            let (model, effort) = assistant_metadata(
                t.assistant.iter().map(|n| {
                    let item = &self.items[base + n];
                    (
                        item.model.as_str(),
                        item.message.as_ref().map_or("", |m| m.effort.as_str()),
                    )
                }),
                t.steps
                    .iter()
                    .filter_map(|s| s.call)
                    .map(|n| self.items[base + n].model.as_str()),
            );
            let time = clock(&self.items[id].time);
            let mut h = row(1, num, id, "");
            h.meta = [time.as_str(), model, effort]
                .into_iter()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .collect::<Vec<_>>()
                .join(" · ")
                .into();
            out.push(h);
        }
        let matches_step = |s: &crate::session_detail::Step| {
            !self.find.is_empty()
                && [s.call, s.result].into_iter().flatten().any(|n| {
                    let item = &self.items[base + n];
                    self.text(base + n).to_lowercase().contains(&self.find)
                        || item.message.as_ref().is_some_and(|m| {
                            [&m.tool_name, &m.tool_args, &m.tool_summary]
                                .iter()
                                .any(|v| v.to_lowercase().contains(&self.find))
                        })
                })
        };
        let default = self.all || t.expanded_by_default();
        let expanded = self.filter == 2
            || self.process.get(&num).copied().unwrap_or(default)
            || t.steps.iter().any(matches_step);
        if self.filter != 1 && !t.steps.is_empty() {
            if t.show_summary() {
                let mut fields = vec![crate::tr!("执行过程"), crate::tr!("{} 步", t.steps.len())];
                if commands > 0 {
                    fields.push(crate::tr!("{} 个命令", commands));
                }
                if !changes.is_empty() {
                    fields.push(crate::tr!("改了 {} 个文件", changes.len()));
                }
                let mut sum = row(2, num, header_at.unwrap_or(0), fields.join(" · "));
                sum.expanded = expanded;
                sum.failed = failed > 0;
                if failed > 0 {
                    sum.meta = crate::tr!("{} 个失败", failed).into();
                }
                if duration > 0 {
                    sum.extra = crate::tr!("用时 {}", elapsed(duration)).into();
                }
                out.push(sum);
            }
            let transient = self.animating == Some(num);
            let remains = if transient {
                t.visible_steps(false)
            } else {
                Vec::new()
            };
            for s in t.visible_steps(expanded || transient) {
                let mark = out.len();
                let id = base + s.call.or(s.result).expect("步骤有调用或结果");
                let item = &self.items[id];
                let m = item.message.as_ref();
                let result = s.result.map(|n| base + n);
                let res = result.and_then(|n| self.items[n].message.as_ref());
                if self.filter == 2
                    && ![m, res]
                        .into_iter()
                        .flatten()
                        .any(|m| m.added.is_some() || m.removed.is_some())
                {
                    continue;
                }
                if item.kind == MessageKind::Thinking {
                    let mut r = row(
                        4,
                        num,
                        id,
                        if item.text.is_empty() {
                            crate::tr!("思考内容不可见")
                        } else {
                            one_line(&item.text, 90)
                        },
                    );
                    r.expanded =
                        self.details.get(&(id as i32)).copied().unwrap_or(false) || matches_step(s);
                    if r.expanded && !item.text.is_empty() {
                        out.push(r);
                        let mut body = row(8, num, id, self.text(id));
                        body.more = !self.whole(id);
                        if let Some(err) = self.full_errors.get(&id) {
                            body.failed = true;
                            body.extra = err.as_str().into();
                        }
                        out.push(body);
                    } else {
                        out.push(r);
                    }
                    if transient && !remains.iter().any(|other| std::ptr::eq(*other, s)) {
                        for r in &mut out[mark..] {
                            r.hidden_step = true;
                        }
                    }
                    continue;
                }
                let name = m
                    .map(|v| v.tool_name.as_str())
                    .filter(|v| !v.is_empty())
                    .or_else(|| res.map(|q| q.tool_name.as_str()).filter(|v| !v.is_empty()))
                    .map(str::to_owned)
                    .unwrap_or_else(|| crate::tr!("工具"));
                let args = m.map_or("", |v| v.tool_args.as_str());
                let mut r = row(3, num, id, format!("{name}({})", one_line(args, 96)));
                r.meta = m.map_or("", |v| v.tool_summary.as_str()).into();
                r.failed = s.failed;
                r.state = if s.result.is_none() {
                    if t.interrupted { 1 } else { 2 }
                } else {
                    0
                };
                r.expanded =
                    self.details.get(&(id as i32)).copied().unwrap_or(s.failed) || matches_step(s);
                let mut fields = Vec::new();
                if s.failed {
                    fields.push(crate::tr!("失败"));
                } else if r.state == 1 {
                    fields.push(crate::tr!("中断"));
                } else if r.state == 2 {
                    fields.push(crate::tr!("进行中"));
                }
                if let Some(n) = res.or(m).and_then(|v| v.exit_code).filter(|n| *n != 0) {
                    fields.push(format!("exit {n}"));
                }
                let added = res
                    .and_then(|q| q.added)
                    .or_else(|| m.and_then(|q| q.added));
                let removed = res
                    .and_then(|q| q.removed)
                    .or_else(|| m.and_then(|q| q.removed));
                if added.is_some() || removed.is_some() {
                    fields.push(format!("+{} −{}", added.unwrap_or(0), removed.unwrap_or(0)));
                }
                if let Some(ms) = res
                    .and_then(|q| q.duration_ms)
                    .or_else(|| m.and_then(|q| q.duration_ms))
                {
                    fields.push(elapsed(ms));
                }
                if let Some(n) = result {
                    let lines = self.items[n]
                        .message
                        .as_ref()
                        .map_or_else(|| self.text(n).lines().count(), |m| m.lines);
                    if lines > 0 {
                        fields.push(crate::tr!("{} 行", lines));
                    }
                }
                r.extra = fields.join(" · ").into();
                let open = r.expanded;
                out.push(r);
                if open {
                    if !args.is_empty() {
                        let mut ar = row(
                            8,
                            num,
                            id,
                            self.full.get(&id).map(String::as_str).unwrap_or(args),
                        );
                        ar.more = !self.whole(id);
                        if let Some(err) = self.full_errors.get(&id) {
                            ar.failed = true;
                            ar.extra = err.as_str().into();
                        }
                        out.push(ar);
                    }
                    if let Some(n) = result {
                        let value = self.text(n);
                        // 即时查找只检查已在内存中的内容；命中第 12（失败时第 6）行以外也必须可见。
                        let find_output =
                            !self.find.is_empty() && value.to_lowercase().contains(&self.find);
                        let limit = if self.full.contains_key(&n) || find_output {
                            usize::MAX
                        } else if s.failed {
                            6
                        } else {
                            12
                        };
                        let mut lines = value.lines();
                        let preview = lines.by_ref().take(limit).collect::<Vec<_>>().join("\n");
                        let mut o = row(8, num, n, preview);
                        o.more = lines.next().is_some() || !self.whole(n);
                        if let Some(err) = self.full_errors.get(&n) {
                            o.failed = true;
                            o.extra = err.as_str().into();
                        }
                        out.push(o);
                    }
                }
                if transient && !remains.iter().any(|other| std::ptr::eq(*other, s)) {
                    for r in &mut out[mark..] {
                        r.hidden_step = true;
                    }
                }
            }
            if !expanded && failed > 5 {
                let mut rest = row(12, num, 0, crate::tr!("还有 {} 个失败", failed - 5));
                rest.failed = true;
                out.push(rest);
            }
        }
        if self.filter != 2 {
            for &n in &t.assistant {
                let id = base + n;
                let start = out.len();
                markdown_rows(self.text(id), num, id, &mut out);
                if !self.whole(id)
                    && out.len() > start
                    && let Some(last) = out.last_mut()
                {
                    last.more = true;
                }
                if let Some(err) = self.full_errors.get(&id)
                    && out.len() > start
                    && let Some(last) = out.last_mut()
                {
                    last.failed = true;
                    last.extra = err.as_str().into();
                }
            }
            for &n in &t.events {
                let id = base + n;
                let text = self.text(id);
                let message = row(
                    6,
                    num,
                    id,
                    if text.starts_with('/') {
                        crate::tr!("—— 运行了 {} ——", text)
                    } else {
                        crate::tr!("—— {} ——", text)
                    },
                );
                // 清屏等事件可能出现在第一条用户输入之前，也可能在中断发生时插入两次回复之间。
                let at = out
                    .iter()
                    .position(|r| r.kind != 7 && (r.item as usize) > id)
                    .unwrap_or(out.len());
                out.insert(at, message);
            }
        }
        (out, toc, default)
    }
    fn set_hits(&self, win: &MainWindow) {
        win.global::<SessionData>().set_hits_label(
            if self.find.is_empty() {
                String::new()
            } else if self.matches.is_empty() {
                "0/0".to_owned()
            } else {
                format!("{}/{}", self.hit + 1, self.matches.len())
            }
            .into(),
        );
    }
    pub fn jump_hit(&self, win: &MainWindow) {
        self.set_hits(win);
        if let Some(&i) = self.matches.get(self.hit)
            && let Some(r) = self.rows.row_data(i)
        {
            Self::jump(win, i as i32, r.turn);
        }
    }
    pub fn jump(win: &MainWindow, row: i32, turn: i32) {
        let d = win.global::<SessionData>();
        d.set_current_turn(turn);
        d.set_jump_row(row);
        d.set_jump_seq(d.get_jump_seq().wrapping_add(1));
    }
}
fn elapsed(ms: i64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{}.{:01} s", ms / 1000, (ms % 1000) / 100)
    }
}
fn markdown_rows(text: &str, turn: i32, id: usize, out: &mut Vec<SessionRow>) {
    let mut paragraph = Vec::new();
    let mut lines = text.lines().peekable();
    let flush = |p: &mut Vec<&str>, o: &mut Vec<SessionRow>| {
        if !p.is_empty() {
            let text = p.join("\n");
            let mut r = row(5, turn, id, text.as_str());
            r.rich = rich(&text);
            o.push(r);
            p.clear();
        }
    };
    while let Some(line) = lines.next() {
        let s = line.trim_start();
        if s.is_empty() {
            flush(&mut paragraph, out);
            continue;
        }
        if s.starts_with("```") || s.starts_with("~~~") {
            flush(&mut paragraph, out);
            let delim = s.chars().next().unwrap();
            let n = s.chars().take_while(|&c| c == delim).count();
            let mut body = Vec::new();
            for l in lines.by_ref() {
                if l.trim().chars().count() >= n && l.trim().chars().all(|c| c == delim) {
                    break;
                }
                body.push(l);
            }
            let mut r = row(9, turn, id, body.join("\n"));
            r.meta = s[n..].trim().into();
            out.push(r);
            continue;
        }
        let h = s.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&h) && s[h..].starts_with(' ') {
            flush(&mut paragraph, out);
            let text = s[h..].trim();
            let mut r = row(10, turn, id, text);
            r.rich = rich(&format!("**{text}**"));
            out.push(r);
            continue;
        }
        if let Some(text) = s.strip_prefix('>') {
            flush(&mut paragraph, out);
            let mut r = row(11, turn, id, text.trim());
            r.rich = rich(text.trim());
            out.push(r);
            continue;
        }
        if s.contains('|')
            && lines.peek().is_some_and(|rule| {
                rule.contains('|')
                    && rule.contains('-')
                    && rule
                        .trim()
                        .chars()
                        .all(|c| c == '|' || c == ':' || c == '-' || c == ' ')
            })
        {
            flush(&mut paragraph, out);
            lines.next();
            let cellrow = |l: &str| {
                let cells: Vec<SharedString> = l
                    .trim()
                    .trim_matches('|')
                    .split('|')
                    .map(|v| v.trim().into())
                    .collect();
                let mut r = row(13, turn, id, l);
                r.cells = ModelRc::from(Rc::new(VecModel::from(cells)));
                r
            };
            out.push(cellrow(s));
            while lines.peek().is_some_and(|l| l.contains('|')) {
                out.push(cellrow(lines.next().unwrap()));
            }
            continue;
        }
        paragraph.push(line);
    }
    flush(&mut paragraph, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reply_keeps_selectable_blocks_table_cells_and_original_code() {
        let source = "# Check\n\n**bold** and `code` with [a link](https://example.com)\n\n- first\n- second\n\n> note\n\n| Key | Value |\n|:--|--:|\n| A | 12 |\n\n~~~rust\nlet n = 2;\n~~~";
        let mut rows = Vec::new();
        markdown_rows(source, 1, 7, &mut rows);
        assert_eq!(
            rows.iter().map(|r| r.kind).collect::<Vec<_>>(),
            [10, 5, 5, 11, 13, 13, 9]
        );
        assert_eq!(
            rows[4]
                .cells
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
            ["Key", "Value"]
        );
        assert_eq!(rows[6].text, "let n = 2;");
        assert_eq!(rows[6].meta, "rust");
        assert!(rows.iter().all(|r| r.item == 7 && r.turn == 1));
    }
    #[test]
    fn event_ordinals_and_real_turns_only_in_directory() {
        use MessageKind as K;
        let mut view = Projection {
            items: [
                (K::Event, "/clear"),
                (K::User, "Fictional question"),
                (K::Event, "before tool"),
                (K::ToolCall, ""),
                (K::ToolResult, "OK"),
                (K::Assistant, "first reply"),
                (K::Event, "between replies"),
                (K::Assistant, "last reply"),
                (K::Event, "after reply"),
            ]
            .map(|(k, s)| Item::fictional(k, s))
            .into(),
            ..Default::default()
        };
        view.project_rows(0);
        // 过滤头像/分隔线等装饰，其余条目保持原始来源顺序。
        let actual: Vec<_> = view
            .rows
            .iter()
            .filter(|r| matches!(r.kind, 0 | 3 | 5 | 6))
            .map(|r| (r.kind, r.item))
            .collect();
        assert_eq!(
            actual,
            [
                (6, 0),
                (0, 1),
                (6, 2),
                (3, 3),
                (5, 5),
                (6, 6),
                (5, 7),
                (6, 8)
            ]
        );
        assert_eq!(view.toc.row_count(), 1);
        assert_eq!(view.directory_slot(0), 0);
        view.items.truncate(1);
        view.project_rows(0);
        assert_eq!(view.rows.row_count(), 1);
        assert_eq!(view.rows.row_data(0).unwrap().kind, 6);
        assert_eq!(view.toc.row_count(), 0);
        assert_eq!(view.directory_slot(0), -1);
    }
    #[test]
    fn directory_and_conversation_filter_keep_turns_but_not_their_steps() {
        let mut view = Projection {
            items: [
                (MessageKind::User, "First question"),
                (MessageKind::ToolCall, ""),
                (MessageKind::ToolResult, "fictional output"),
                (MessageKind::Assistant, "A useful answer"),
            ]
            .map(|(k, s)| Item::fictional(k, s))
            .into(),
            ..Default::default()
        };
        let t = turns(&view.items);
        assert_eq!(t.len(), 1);
        let (all, entry, _) = view.render_turn(0, 0, &t[0]);
        assert!(all.iter().any(|r| r.kind == 3));
        assert_eq!(entry.question, "First question");
        assert_eq!(entry.answer, "A useful answer");
        view.filter = 1;
        let (dialogue, _, _) = view.render_turn(0, 0, &t[0]);
        assert_eq!(
            dialogue.iter().map(|r| r.kind).collect::<Vec<_>>(),
            [0, 1, 5]
        );
        view.filter = 2;
        assert!(view.render_turn(0, 0, &t[0]).0.is_empty());
        view.filter = 0;
        view.items[2].text = format!("{}fictional output", "benign\n".repeat(18));
        view.find = "fictional output".into();
        assert!(
            view.render_turn(0, 0, &t[0])
                .0
                .iter()
                .any(|r| r.kind == 8 && r.text.ends_with("fictional output"))
        );
    }
    #[test]
    fn turn_metadata_prefers_a_complete_pair_without_combining_assistant_calls() {
        assert_eq!(
            assistant_metadata(
                [("earlier", ""), ("", "low"), ("  actual  ", " high ")].into_iter(),
                ["tool-model"].into_iter(),
            ),
            ("actual", "high")
        );
        assert_eq!(
            assistant_metadata(
                [("earlier", ""), ("", "low")].into_iter(),
                ["tool-model"].into_iter(),
            ),
            ("earlier", "")
        );
        assert_eq!(
            assistant_metadata(
                [("  ", "low"), ("", "")].into_iter(),
                ["  ", "tool-model"].into_iter(),
            ),
            ("tool-model", "")
        );
        assert_eq!(
            assistant_metadata([("  ", "low")].into_iter(), std::iter::empty(),),
            ("", "low")
        );
    }

    #[test]
    fn summary_row_omits_zeroes_and_joins_fields() {
        let view = Projection {
            items: vec![
                Item::fictional(MessageKind::User, "q"),
                Item::fictional(MessageKind::ToolCall, ""),
                Item::fictional(MessageKind::ToolResult, "ok"),
                Item::fictional(MessageKind::ToolCall, ""),
                Item::fictional(MessageKind::ToolResult, "ok"),
            ],
            ..Default::default()
        };
        let t = turns(&view.items);
        let (rows, _, _) = view.render_turn(0, 0, &t[0]);
        let sum = rows.iter().find(|r| r.kind == 2).expect("有汇总行");
        assert_eq!(sum.text, "执行过程 · 2 步");
        assert_eq!(sum.meta, "");
        assert_eq!(sum.extra, "");
        assert!(!sum.failed);
    }
    #[test]
    fn full_error_renders_inline_without_clearing_body() {
        let mut view = Projection {
            items: vec![Item::fictional(MessageKind::User, "partial body")],
            ..Default::default()
        };
        view.full_errors.insert(0, "读取失败".into());
        let t = turns(&view.items);
        let (rows, _, _) = view.render_turn(0, 0, &t[0]);
        let u = rows.iter().find(|r| r.kind == 0).expect("用户行保留");
        assert_eq!(u.text, "partial body");
        assert!(u.failed);
        assert_eq!(u.extra, "读取失败");
    }
}
