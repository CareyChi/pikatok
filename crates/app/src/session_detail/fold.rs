//! 以用户输入和明确轮次分组；工具标识缺省时只在当前轮内按先后配对。
use super::Item;
use plugin::MessageKind as K;
use std::collections::{HashMap, VecDeque};
#[derive(Clone, Debug, Default)]
pub struct Step {
    pub call: Option<usize>,
    pub result: Option<usize>,
    pub failed: bool,
    pub pending: bool,
}
#[derive(Clone, Debug, Default)]
pub struct Turn {
    pub user: Option<usize>,
    pub users: Vec<usize>,
    pub assistant: Vec<usize>,
    pub steps: Vec<Step>,
    pub events: Vec<usize>,
    pub interrupted: bool,
}
impl Turn {
    pub fn expanded_by_default(&self) -> bool {
        self.interrupted
            || self.assistant.is_empty()
            || self
                .steps
                .iter()
                .flat_map(|s| [s.call, s.result])
                .flatten()
                .max()
                > self.assistant.last().copied()
    }
    pub fn show_summary(&self) -> bool {
        self.steps.len() > 1 || self.steps.first().is_some_and(|s| s.failed || s.pending)
    }
    pub fn visible_steps(&self, expanded: bool) -> Vec<&Step> {
        if expanded || !self.show_summary() {
            self.steps.iter().collect()
        } else {
            self.steps.iter().filter(|s| s.failed).take(5).collect()
        }
    }
}
pub fn turns(items: &[Item]) -> Vec<Turn> {
    let mut out: Vec<Turn> = Vec::new();
    let mut turn_id = String::new();
    let mut named: HashMap<&str, VecDeque<usize>> = HashMap::new();
    let mut fifo = VecDeque::new();
    for (i, item) in items.iter().enumerate() {
        let m = item.message.as_ref();
        if m.is_some_and(|m| m.injected) {
            continue;
        }
        let id = m.map_or("", |m| &m.turn);
        if out.is_empty()
            || (!id.is_empty() && !turn_id.is_empty() && turn_id != id)
            || (item.kind == K::User
                && out.last().is_some_and(|t| {
                    t.user.is_some() || !t.steps.is_empty() || !t.assistant.is_empty()
                })
                && (id.is_empty() || id != turn_id))
            || (item.kind == K::Assistant
                && item.message.is_none()
                && out.last().is_some_and(|t| {
                    t.user.is_none() && t.steps.is_empty() && !t.assistant.is_empty()
                }))
        {
            out.push(Turn::default());
            turn_id.clear();
            named.clear();
            fifo.clear();
        }
        if !id.is_empty() {
            turn_id.clear();
            turn_id.push_str(id);
        }
        let t = out.last_mut().expect("首条可见记录已创建轮次");
        let tool_id = m.map_or("", |m| &m.tool_id);
        match item.kind {
            K::User => {
                t.user.get_or_insert(i);
                t.users.push(i);
            }
            K::Assistant => t.assistant.push(i),
            K::Event => {
                t.events.push(i);
                let s = item.text.to_lowercase();
                t.interrupted |= ["interrupt", "abort", "cancel", "中断", "取消"]
                    .iter()
                    .any(|p| s.contains(p));
            }
            K::ToolCall | K::Thinking => {
                let next = t.steps.len();
                t.steps.push(Step {
                    call: Some(i),
                    result: None,
                    failed: m.is_some_and(|m| m.failed),
                    pending: item.kind == K::ToolCall,
                });
                if item.kind == K::ToolCall {
                    if tool_id.is_empty() {
                        fifo.push_back(next);
                    } else {
                        named.entry(tool_id).or_default().push_back(next);
                    }
                }
            }
            K::ToolResult => {
                let idx = if tool_id.is_empty() {
                    fifo.pop_front()
                } else {
                    named.get_mut(tool_id).and_then(|q| q.pop_front())
                };
                let failed = m.is_some_and(|m| m.failed);
                if let Some(n) = idx {
                    t.steps[n].result = Some(i);
                    t.steps[n].pending = false;
                    t.steps[n].failed |= failed;
                } else {
                    t.steps.push(Step {
                        call: None,
                        result: Some(i),
                        failed,
                        pending: false,
                    });
                }
            }
        }
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_id_pairs_in_order_and_does_not_cross_user_turn() {
        let items = [
            (K::User, "Q"),
            (K::ToolCall, "A"),
            (K::ToolCall, "B"),
            (K::ToolResult, "1"),
            (K::ToolResult, "2"),
            (K::Assistant, "final"),
            (K::User, "Q2"),
            (K::Event, "turn_aborted"),
        ]
        .map(|(k, s)| Item::fictional(k, s));
        let t = turns(&items);
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].steps[0].result, Some(3));
        assert_eq!(t[0].steps[1].result, Some(4));
        assert!(!t[0].expanded_by_default());
        assert!(t[1].expanded_by_default());
        assert!(t[0].visible_steps(false).is_empty());
    }
    #[test]
    fn one_unfinished_call_keeps_summary_even_without_a_failure() {
        let input = [
            Item::fictional(K::User, "input"),
            Item::fictional(K::ToolCall, "call"),
            Item::fictional(K::Event, "turn_aborted"),
        ];
        let t = turns(&input);
        assert!(t[0].show_summary());
        assert!(t[0].expanded_by_default());
        let input = [
            Item::fictional(K::User, "input"),
            Item::fictional(K::ToolCall, "call"),
            Item::fictional(K::ToolResult, "ok"),
        ];
        assert!(!turns(&input)[0].show_summary());
    }
    #[test]
    fn collapsed_includes_up_to_five_failures() {
        let mut turn = Turn::default();
        turn.steps.push(Step::default());
        assert!(!turn.show_summary());
        assert_eq!(turn.visible_steps(false).len(), 1);
        turn.steps.extend((0..8).map(|_| Step {
            failed: true,
            ..Default::default()
        }));
        assert_eq!(turn.visible_steps(false).len(), 5);
        assert_eq!(turn.visible_steps(true).len(), 9);
    }
}
