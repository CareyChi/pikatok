//! 会话详情的只读、按需投影。字段使用与用量流相同的表达式。
use crate::{Condition, Each, Expr};
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    User,
    Assistant,
    Thinking,
    ToolCall,
    ToolResult,
    Event,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Transcript {
    /// 有版本化消息和撤回的明文 JSONL；按偏移保存补丁索引而非完整正文。
    pub journal: Option<Journal>,
    pub stream: String,
    pub kind: MessageKind,
    pub when: Option<Vec<Condition>>,
    pub each: Option<Each>,
    /// 仅用于 SQLite；同一流使用同一条带 :session 参数的只读查询。
    pub query: Option<String>,
    pub json_columns: Option<Vec<String>>,
    /// 索引与消息分离时使用，只允许“子目录/文件 glob”，同一流共用。
    pub siblings: Option<String>,
    /// 可选记录级隔离键；存在且非空时必须是当前会话。
    pub session: Option<Expr>,
    pub text: Option<Expr>,
    pub tool_id: Option<Expr>,
    pub tool_name: Option<Expr>,
    pub tool_args: Option<Expr>,
    pub tool_summary: Option<Expr>,
    pub failed: Option<Expr>,
    pub exit_code: Option<Expr>,
    pub duration_ms: Option<Expr>,
    pub added: Option<Expr>,
    pub removed: Option<Expr>,
    pub time: Option<Expr>,
    pub model: Option<Expr>,
    pub effort: Option<Expr>,
    pub injected: Option<Expr>,
    pub turn: Option<Expr>,
}
impl Transcript {
    pub(crate) fn fields(&self) -> [(&'static str, &Option<Expr>); 16] {
        [
            ("session", &self.session),
            ("text", &self.text),
            ("tool_id", &self.tool_id),
            ("tool_name", &self.tool_name),
            ("tool_args", &self.tool_args),
            ("tool_summary", &self.tool_summary),
            ("failed", &self.failed),
            ("exit_code", &self.exit_code),
            ("duration_ms", &self.duration_ms),
            ("added", &self.added),
            ("removed", &self.removed),
            ("time", &self.time),
            ("model", &self.model),
            ("effort", &self.effort),
            ("injected", &self.injected),
            ("turn", &self.turn),
        ]
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub key: String,
    pub patch: String,
    pub rewind: String,
    pub updates: String,
    pub remove: String,
    pub order: Option<String>,
    pub snapshot: Option<String>,
    pub records: Option<String>,
    pub fields: Vec<String>,
    #[serde(default)]
    pub lists: Vec<JournalList>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct JournalList {
    pub field: String,
    pub key: String,
    pub fields: Vec<String>,
}
