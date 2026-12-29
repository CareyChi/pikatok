//! 插件清单类型与解析。

mod eval;
pub use eval::{
    DeltaState, EvalError, FieldType, FileInfo, Position, Scope, Value, eval_condition, eval_expr,
    eval_field,
};
mod icon;
pub use icon::{IconError, PluginIconRgba, decode_icon};
mod registry;
pub use registry::{
    BuiltinPlugin, LoadedPlugin, PluginDigests, PluginLoadError, PluginSource, PluginStateRow,
    PluginStatus, RegistryError, RereadAction, compare_digests, enable_explicit_builtins,
    first_token_estimated, load_plugins,
};
mod roots;
pub use roots::{
    Environment, ResolvedRoot, RootError, RootResolution, UserRoot, expand_template,
    find_root_file, resolve_roots, safe_join,
};
mod validate;
pub use validate::{HostInfo, Rule as ValidationRule, Violation, validate};
mod transcript;
pub use transcript::{Journal, JournalList, MessageKind, Transcript};
mod schema;
pub use schema::manifest_schema_json;

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("清单解析失败：{0}")]
    Parse(#[from] toml::de::Error),
}

/// 从文本解析插件清单。
pub fn parse_manifest(text: &str) -> Result<Manifest, ManifestError> {
    Ok(toml::from_str(text)?)
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub plugin: PluginInfo,
    pub detect: Option<Detect>,
    #[serde(default)]
    pub root: Vec<Root>,
    #[serde(default)]
    pub input: Vec<Input>,
    #[serde(default)]
    pub credential: Vec<Credential>,
    #[serde(default)]
    pub user_env: Vec<UserEnvVar>,
    #[serde(default)]
    pub stream: Vec<Stream>,
    #[serde(default)]
    pub transcript: Vec<Transcript>,
    pub quota: Option<Quota>,
    pub pricing: Option<Pricing>,
    pub language: Option<Language>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::detect_schema)]
pub struct Detect {
    #[serde(default)]
    pub commands: Vec<String>,
    /// 程序文件或安装目录内的特征文件；目录自身不是安装依据。
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub windows_apps: Vec<String>,
    #[serde(default)]
    pub linux_desktop: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginInfo {
    pub api_version: i64,
    pub id: String,
    pub name: String,
    pub badge: Option<String>,
    /// PNG 文件的 base64，约束见 plugin-spec.md §3.1。
    pub icon: Option<String>,
    /// 单色图标按主题文字色显示；未声明时保留图标原色。
    #[serde(default)]
    pub icon_monochrome: bool,
    /// 首字时间是否由插件推算；仅用于展示，不逐条写入账本。
    #[serde(default)]
    pub first_token_estimated: bool,
    pub version: String,
    pub kind: PluginKind,
    pub homepage: Option<String>,
    pub min_app: Option<String>,
    /// 内嵌价格表 JSON 字符串；价格行 from 接受 YYYY-MM-DD（UTC 零点）或带偏移的 RFC 3339 时刻。
    pub prices_json: Option<String>,
    #[serde(default)]
    pub prices_priority: bool,
    pub notes: Option<String>,
    pub notice: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    #[serde(default)]
    pub model_map: Vec<pricing::ModelMap>,
    #[serde(default)]
    pub source: Vec<pricing::sources::SourceSpec>,
    #[serde(default)]
    pub schedule: Vec<pricing::PluginSchedule>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Agent,
    Service,
    Language,
}

/// 语言插件的 `[language]` 段，见 plugin-spec.md §13。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Language {
    /// BCP 47 语言标签。
    #[schemars(regex(pattern = r"^[a-z]{2,3}(-[A-Za-z0-9]{2,8})*$"))]
    pub code: String,
    /// 键为内置简体中文原文（含占位符），值为译文。
    pub messages: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Root {
    pub id: Option<String>,
    pub env: Option<String>,
    pub path: Option<String>,
    pub windows: Option<String>,
    pub macos: Option<String>,
    pub linux: Option<String>,
    pub json_file: Option<String>,
    pub toml_file: Option<String>,
    pub relative_to: Option<String>,
    pub pointer: Option<String>,
    pub file: Option<bool>,
    pub exclusive: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub id: String,
    pub label: String,
    #[serde(rename = "type")]
    pub r#type: InputType,
    pub required: Option<bool>,
    pub default: Option<InputDefault>,
    pub choices: Option<Vec<String>>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InputType {
    Text,
    Url,
    Secret,
    Number,
    Choice,
}
#[derive(Debug, Clone, JsonSchema)]
#[serde(untagged)]
pub enum InputDefault {
    String(String),
    Integer(i64),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Credential {
    pub id: String,
    pub from: Vec<CredentialSource>,
    pub format: CredentialFormat,
    pub fields: BTreeMap<String, String>,
    pub expires_at: Option<Expr>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CredentialSource {
    pub root_file: Option<String>,
    pub exclude_roots: Option<Vec<String>>,
    pub path: Option<String>,
    pub keychain_service: Option<String>,
    pub keychain_account: Option<String>,
    pub os: Option<OperatingSystem>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperatingSystem {
    Windows,
    Macos,
    Linux,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CredentialFormat {
    Json,
    Text,
}

/// `[[user_env]]`：用户级环境变量，只有内置插件可以声明，见 plugin-spec.md §3.5。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserEnvVar {
    #[schemars(regex(pattern = r"^[A-Z][A-Z0-9_]*$"))]
    pub name: String,
    #[schemars(length(min = 1))]
    pub value: String,
    #[schemars(length(min = 1))]
    pub clear_prompt: String,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Stream {
    pub id: String,
    pub kind: Option<StreamKind>,
    pub globs: Vec<String>,
    pub exclude: Option<Vec<String>>,
    pub roots: Option<Vec<String>>,
    pub format: StreamFormat,
    pub compression: Option<Compression>,
    #[serde(default, deserialize_with = "granularity::deserialize")]
    #[schemars(with = "Option<GranularitySchema>")]
    pub granularity: Option<model::Granularity>,
    pub records: Option<String>,
    pub document_context: Option<BTreeMap<String, Expr>>,
    pub query: Option<String>,
    pub cursor: Option<String>,
    pub json_columns: Option<Vec<String>>,
    pub rule: Vec<Rule>,
}
impl Manifest {
    /// 显式用于计时旁路的根不属于普通流的默认根集合。
    pub fn is_timing_root(&self, id: &str) -> bool {
        self.stream.iter().any(|s| {
            s.kind == Some(StreamKind::RequestTiming)
                && s.roots
                    .as_ref()
                    .is_some_and(|roots| roots.iter().any(|r| r == id))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StreamKind {
    RequestTiming,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StreamFormat {
    Jsonl,
    Json,
    Sqlite,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Compression {
    Zstd,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum GranularitySchema {
    Request,
    Aggregate,
}
mod granularity {
    use super::GranularitySchema;
    use serde::{Deserialize, Deserializer};
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<model::Granularity>, D::Error> {
        Ok(
            Option::<GranularitySchema>::deserialize(d)?.map(|v| match v {
                GranularitySchema::Request => model::Granularity::Request,
                GranularitySchema::Aggregate => model::Granularity::Aggregate,
            }),
        )
    }
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum DuplicatePolicySchema {
    Ignore,
    Replace,
    Max,
}
mod duplicate_policy {
    use super::DuplicatePolicySchema;
    use serde::{Deserialize, Deserializer};
    pub fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<model::DuplicatePolicy>, D::Error> {
        Ok(
            Option::<DuplicatePolicySchema>::deserialize(d)?.map(|v| match v {
                DuplicatePolicySchema::Ignore => model::DuplicatePolicy::Ignore,
                DuplicatePolicySchema::Replace => model::DuplicatePolicy::Replace,
                DuplicatePolicySchema::Max => model::DuplicatePolicy::Max,
            }),
        )
    }
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub when: Option<Vec<Condition>>,
    pub set: Option<BTreeMap<String, Expr>>,
    pub each: Option<Each>,
    pub emit: Option<Emit>,
    pub request_timing: Option<RequestTimingEmit>,
    pub session_info: Option<SessionInfoEmit>,
    pub quota: Option<Vec<Window>>,
    pub quota_time: Option<Expr>,
    #[serde(default, deserialize_with = "duplicate_policy::deserialize")]
    #[schemars(with = "Option<DuplicatePolicySchema>")]
    pub on_duplicate: Option<model::DuplicatePolicy>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Each {
    pub path: String,
    pub response: Option<String>,
    #[serde(rename = "where")]
    pub r#where: Option<Vec<Condition>>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RequestTimingEmit {
    #[schemars(length(min = 1))]
    pub dedup: Vec<Expr>,
    pub duration_ms: Expr,
    pub first_token_ms: Option<Expr>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionInfoEmit {
    pub session: Expr,
    pub title: Option<Expr>,
    pub prompt: Option<Expr>,
    pub parent: Option<Expr>,
    pub time: Option<Expr>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Emit {
    pub timestamp: Option<Expr>,
    pub model: Option<Expr>,
    pub effort: Option<Expr>,
    pub dedup: Option<Vec<Expr>>,
    pub input: Option<Expr>,
    pub output: Option<Expr>,
    pub cache_read: Option<Expr>,
    pub cache_write_5m: Option<Expr>,
    pub cache_write_1h: Option<Expr>,
    pub reasoning: Option<Expr>,
    pub session: Option<Expr>,
    /// 客户端记录的会话标题。
    pub session_title: Option<Expr>,
    pub cwd: Option<Expr>,
    pub provider: Option<Expr>,
    pub service_tier: Option<Expr>,
    pub subagent: Option<Expr>,
    pub duration_ms: Option<Expr>,
    pub first_token_ms: Option<Expr>,
    pub reported_cost: Option<Expr>,
    pub reported_currency: Option<Expr>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    pub path: Option<String>,
    pub ctx: Option<String>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub eq: Option<toml::Value>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub ne: Option<toml::Value>,
    #[serde(rename = "in")]
    #[schemars(with = "Option<Vec<serde_json::Value>>")]
    pub r#in: Option<Vec<toml::Value>>,
    pub exists: Option<bool>,
    pub matches: Option<String>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub gt: Option<toml::Value>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub ge: Option<toml::Value>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub lt: Option<toml::Value>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub le: Option<toml::Value>,
    pub any: Option<Vec<Self>>,
    pub not: Option<Box<Self>>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Expr {
    pub path: Option<String>,
    pub ctx: Option<String>,
    pub file: Option<FilePart>,
    pub response: Option<String>,
    pub item: Option<String>,
    pub key: Option<ExprKey>,
    pub input: Option<String>,
    #[serde(rename = "const")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub r#const: Option<toml::Value>,
    pub first: Option<Vec<Self>>,
    pub max: Option<Vec<Self>>,
    pub sum: Option<Vec<Self>>,
    pub sub: Option<Vec<Self>>,
    pub mul: Option<Vec<Self>>,
    pub div: Option<Vec<Self>>,
    pub elapsed: Option<Vec<Self>>,
    pub delta: Option<Box<Self>>,
    pub find: Option<Box<Self>>,
    #[serde(rename = "where")]
    pub r#where: Option<Vec<Condition>>,
    pub value: Option<String>,
    pub unless: Option<Unless>,
    pub map: Option<Box<Self>>,
    #[schemars(with = "Option<BTreeMap<String, serde_json::Value>>")]
    pub table: Option<BTreeMap<String, toml::Value>>,
    pub concat: Option<Vec<Self>>,
    pub regex: Option<Box<Self>>,
    pub pattern: Option<String>,
    pub group: Option<u64>,
    pub raw_hash: Option<bool>,
    #[schemars(with = "Option<serde_json::Value>")]
    pub default: Option<toml::Value>,
    pub time: Option<TimeFormat>,
    #[serde(rename = "as")]
    pub r#as: Option<Conversion>,
}
#[derive(Debug, Clone, JsonSchema)]
#[serde(untagged)]
pub enum ExprKey {
    Flag(bool),
    Expr(Box<Expr>),
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Unless {
    pub item: String,
    pub eq: i64,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FilePart {
    Path,
    Rel,
    Name,
    Stem,
    Parent,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TimeFormat {
    Rfc3339,
    UnixS,
    UnixMs,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Conversion {
    Int,
    Decimal,
    String,
    FractionPpm,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::quota_sources_schema)]
pub struct Quota {
    pub hosts: Vec<String>,
    pub account: AccountMode,
    pub refresh_secs: Option<u64>,
    #[serde(default)]
    pub request: Vec<QuotaRequest>,
    #[serde(default)]
    pub command: Vec<QuotaCommand>,
    #[serde(default)]
    pub group: Vec<QuotaGroup>,
    pub error: Option<Vec<QuotaError>>,
    pub report: QuotaMapping,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuotaGroup {
    pub name: String,
    pub order: i32,
    pub default_visible: Option<bool>,
    pub toggle_label: Option<String>,
    pub badge_plugin: Option<String>,
}
impl Quota {
    pub fn has_response(&self, id: &str) -> bool {
        self.request.iter().any(|r| r.id == id) || self.command.iter().any(|c| c.id == id)
    }
}

/// 由发布者在构建期审核的程序与精确参数；不从用户插件目录加载。
pub const SUPPORTED_QUOTA_COMMANDS: &[(&str, &[&str])] =
    include!(concat!(env!("OUT_DIR"), "/quota_commands.rs"));

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::quota_command_schema)]
pub struct QuotaCommand {
    pub id: String,
    pub program: String,
    pub args: Vec<String>,
}

impl QuotaCommand {
    /// 程序位置由宿主解析，清单只能使用已经批准的固定调用形态。
    pub fn is_supported(&self) -> bool {
        self.valid_program()
            && self.valid_args()
            && SUPPORTED_QUOTA_COMMANDS.iter().any(|(p, args)| {
                self.program == *p
                    && self
                        .args
                        .iter()
                        .map(String::as_str)
                        .eq(args.iter().copied())
            })
    }

    fn valid_program(&self) -> bool {
        let name = &self.program;
        !name.is_empty()
            && name.len() <= 128
            && name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
            && !name.ends_with('.')
    }

    fn valid_args(&self) -> bool {
        self.args
            .iter()
            .all(|a| !a.contains("{{") && !a.contains("}}") && !a.chars().any(char::is_control))
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AccountMode {
    Auto,
    Manual,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuotaRequest {
    pub id: String,
    pub method: HttpMethod,
    pub url: String,
    pub query: Option<BTreeMap<String, Template>>,
    pub headers: Option<BTreeMap<String, Template>>,
    #[schemars(with = "Option<BTreeMap<String, serde_json::Value>>")]
    pub body: Option<BTreeMap<String, toml::Value>>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub enum HttpMethod {
    GET,
    POST,
}
#[derive(Debug, Clone, JsonSchema)]
#[serde(untagged)]
pub enum Template {
    Plain(String),
    Conditional(ConditionalTemplate),
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConditionalTemplate {
    pub value: String,
    pub if_input: String,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuotaError {
    pub request: Option<String>,
    pub status: Option<Vec<u16>>,
    pub when: Option<Vec<Condition>>,
    #[serde(deserialize_with = "quota_error_kind::deserialize")]
    #[schemars(with = "QuotaErrorKindSchema")]
    pub kind: model::QuotaErrorKind,
    pub message: Option<Expr>,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum QuotaErrorKindSchema {
    CredentialMissing,
    CredentialExpired,
    CredentialRejected,
    RateLimited,
    HostNotAllowed,
    Network,
    HttpStatus,
    Rejected,
    BadInput,
    BadResponse,
    ProgramMissing,
    ProgramFailed,
}
mod quota_error_kind {
    use super::QuotaErrorKindSchema as K;
    use serde::{Deserialize, Deserializer};
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<model::QuotaErrorKind, D::Error> {
        Ok(match K::deserialize(d)? {
            K::CredentialMissing => model::QuotaErrorKind::CredentialMissing,
            K::CredentialExpired => model::QuotaErrorKind::CredentialExpired,
            K::CredentialRejected => model::QuotaErrorKind::CredentialRejected,
            K::RateLimited => model::QuotaErrorKind::RateLimited,
            K::HostNotAllowed => model::QuotaErrorKind::HostNotAllowed,
            K::Network => model::QuotaErrorKind::Network,
            K::HttpStatus => model::QuotaErrorKind::HttpStatus,
            K::Rejected => model::QuotaErrorKind::Rejected,
            K::BadInput => model::QuotaErrorKind::BadInput,
            K::BadResponse => model::QuotaErrorKind::BadResponse,
            K::ProgramMissing => model::QuotaErrorKind::ProgramMissing,
            K::ProgramFailed => model::QuotaErrorKind::ProgramFailed,
        })
    }
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuotaMapping {
    pub plan: Option<Expr>,
    pub window: Option<Vec<Window>>,
    pub balance: Option<Vec<Balance>>,
}
#[derive(Debug, Clone, JsonSchema)]
#[serde(untagged)]
pub enum StringExpr {
    Literal(String),
    Expr(Box<Expr>),
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub each: Option<Each>,
    pub optional: Option<bool>,
    pub id: StringExpr,
    pub label: Option<StringExpr>,
    pub group: Option<StringExpr>,
    pub used_percent: Option<Expr>,
    pub used: Option<Expr>,
    pub limit: Option<Expr>,
    pub unit: Option<StringExpr>,
    pub currency: Option<StringExpr>,
    pub window_minutes: Option<Expr>,
    pub resets_at: Option<Expr>,
}
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Balance {
    pub each: Option<Each>,
    pub optional: Option<bool>,
    pub id: StringExpr,
    pub label: Option<StringExpr>,
    pub amount: Expr,
    pub total: Option<Expr>,
    pub unit: Option<StringExpr>,
    pub currency: Option<StringExpr>,
}

impl<'de> Deserialize<'de> for ExprKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ExprKeyVisitor;
        impl<'de> serde::de::Visitor<'de> for ExprKeyVisitor {
            type Value = ExprKey;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("布尔值或值表达式")
            }
            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                Ok(ExprKey::Flag(value))
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                Expr::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|expr| ExprKey::Expr(Box::new(expr)))
            }
        }
        deserializer.deserialize_any(ExprKeyVisitor)
    }
}

impl<'de> Deserialize<'de> for StringExpr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StringExprVisitor;
        impl<'de> serde::de::Visitor<'de> for StringExprVisitor {
            type Value = StringExpr;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("字符串或值表达式")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StringExpr::Literal(value.to_owned()))
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                Expr::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(|expr| StringExpr::Expr(Box::new(expr)))
            }
        }
        deserializer.deserialize_any(StringExprVisitor)
    }
}

impl<'de> Deserialize<'de> for Template {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TemplateVisitor;
        impl<'de> serde::de::Visitor<'de> for TemplateVisitor {
            type Value = Template;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("模板字符串或条件模板")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(Template::Plain(value.to_owned()))
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> Result<Self::Value, M::Error> {
                ConditionalTemplate::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(Template::Conditional)
            }
        }
        deserializer.deserialize_any(TemplateVisitor)
    }
}

impl<'de> Deserialize<'de> for InputDefault {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct InputDefaultVisitor;
        impl<'de> serde::de::Visitor<'de> for InputDefaultVisitor {
            type Value = InputDefault;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("字符串或整数")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(InputDefault::String(value.to_owned()))
            }
            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(InputDefault::Integer(value))
            }
        }
        deserializer.deserialize_any(InputDefaultVisitor)
    }
}

pub use pricing::ModelMap;
