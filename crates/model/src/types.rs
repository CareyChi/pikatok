use crate::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenCounts {
    pub input: u64,
    pub cache_read: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub output: u64,
    pub reasoning: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Granularity {
    Request,
    Aggregate,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceTier {
    Standard,
    Priority,
    Flex,
    Batch,
    Fast,
}
/// 独立来源对同一请求的计时观测，不产生新的用量记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestTiming {
    pub plugin_id: String,
    pub dedup: [u8; 32],
    pub duration_ms: u64,
    pub first_token_ms: Option<u64>,
}

impl RequestTiming {
    pub fn is_valid(&self) -> bool {
        self.duration_ms > 0
            && i64::try_from(self.duration_ms).is_ok()
            && self.first_token_ms.is_none_or(|ms| ms <= self.duration_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    pub plugin_id: String,
    pub stream_id: String,
    pub dedup: [u8; 32],
    pub dedup_parts: Vec<serde_json::Value>,
    pub ts: jiff::Timestamp,
    pub model: String,
    /// 客户端声明的推理强度；未记录时为空，不影响用量和计价。
    pub effort: Option<String>,
    pub provider: Option<String>,
    pub service_tier: ServiceTier,
    pub session: Option<String>,
    /// 客户端记录的会话标题。
    pub session_title: Option<String>,
    pub cwd: Option<String>,
    pub subagent: bool,
    pub granularity: Granularity,
    pub tokens: TokenCounts,
    pub reported_cost: Option<Money>,
    /// 单次模型请求从发出到输出结束的毫秒数（含首字等待）；未提供时为空。
    pub duration_ms: Option<u64>,
    /// 从发出到首个输出的毫秒数；可为推算值，来源由插件清单标记而非逐条存储。
    pub first_token_ms: Option<u64>,
}
/// 与用量同批写入；提示词进入此结构前已截短，不携带对话原文。
#[derive(Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub plugin_id: String,
    pub session: String,
    pub title: Option<String>,
    pub prompt: Option<String>,
    pub parent: Option<String>,
    pub time: Option<jiff::Timestamp>,
}

impl std::fmt::Debug for SessionInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionInfo")
            .field("plugin_id", &self.plugin_id)
            .field("has_title", &self.title.is_some())
            .field("has_prompt", &self.prompt.is_some())
            .field("has_parent", &self.parent.is_some())
            .field("time", &self.time)
            .finish_non_exhaustive()
    }
}

const PROMPT_PREVIEW_LIMIT: usize = 60;

/// 折叠空白，超出短名上限才在末尾添加省略号。
pub fn prompt_preview(raw: &str) -> Option<String> {
    let mut chars = raw
        .split_whitespace()
        .enumerate()
        .flat_map(|(i, word)| (i != 0).then_some(' ').into_iter().chain(word.chars()));
    let mut preview: String = chars.by_ref().take(PROMPT_PREVIEW_LIMIT).collect();
    if preview.is_empty() {
        return None;
    }
    if chars.next().is_some() {
        preview.push('…');
    }
    Some(preview)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicatePolicy {
    Ignore,
    Replace,
    Max,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PricingStatus {
    Priced = 0,
    UnpricedModel = 1,
    UnpricedVariant = 2,
    UnpricedComponent = 3,
    TierUnmatched = 4,
    TierUnknown = 5,
    NoEffectivePrice = 6,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Currency {
    Usd,
    Cny,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Money {
    pub nano: i64,
    pub currency: Currency,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Priced {
    pub status: PricingStatus,
    pub price_model: Option<String>,
    pub price_from: Option<crate::PriceFrom>,
    pub tier: Option<u8>,
    pub cost: Option<Money>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explanation {
    pub priced: Priced,
    /// Effective time-of-use band; None for flat pricing or disabled schedules.
    pub period: Option<&'static str>,
    pub basis_tokens: Option<u64>,
    pub tier_rule: Option<String>,
    pub lines: Vec<ExplainLine>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExplainLine {
    pub field: &'static str,
    pub tokens: u64,
    pub unit_price_micro: Option<i64>,
    pub amount_nano: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileState {
    pub plugin_id: String,
    pub stream_id: String,
    pub path: PathBuf,
    pub file_key: String,
    pub size: u64,
    pub mtime: jiff::Timestamp,
    pub offset: u64,
    pub cursor: Option<serde_json::Value>,
    pub context: serde_json::Map<String, serde_json::Value>,
    pub bad_records: u64,
    pub last_error: Option<String>,
    pub inapplicable: bool,
    pub read_at: jiff::Timestamp,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unit {
    Percent,
    Tokens,
    Requests,
    Credits,
    Money(Currency),
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaWindow {
    /// 可选的展示分组。未分组的旧报告不增加字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub id: String,
    pub label: Option<String>,
    pub used_ppm: u32,
    pub used: Option<Decimal>,
    pub limit: Option<Decimal>,
    pub unit: Unit,
    pub window_minutes: Option<u32>,
    pub resets_at: Option<jiff::Timestamp>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Balance {
    pub id: String,
    pub label: Option<String>,
    pub amount: Decimal,
    pub total: Option<Decimal>,
    pub unit: Unit,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaReport {
    pub plan: Option<String>,
    pub windows: Vec<QuotaWindow>,
    pub balances: Vec<Balance>,
    pub fetched_at: jiff::Timestamp,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaErrorKind {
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: i64,
    pub plugin_id: String,
    pub auto: bool,
    pub label: String,
    pub inputs: BTreeMap<String, String>,
    pub secret_refs: BTreeMap<String, String>,
    pub refresh_secs: Option<u32>,
    pub enabled: bool,
    pub sort: i32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraRoot {
    pub id: Option<String>,
    pub path: PathBuf,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPatch {
    pub enabled: Option<bool>,
    pub approved_digest: Option<Option<String>>,
    /// 批准时的访问声明 JSON，与 `approved_digest` 一起写。
    pub approved_access: Option<Option<String>>,
    pub extra_roots: Option<Vec<ExtraRoot>>,
    pub usage_digest: Option<Option<String>>,
    pub dedup_digest: Option<Option<String>>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub id: i64,
    pub target: String,
    pub name: String,
    pub base_url: Option<String>,
    pub secret_ref: Option<String>,
    pub models: serde_json::Value,
    pub extra: serde_json::Value,
    pub multiplier_ppm: u32,
    pub sort: i32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchLogEntry {
    pub target: String,
    pub profile_id: Option<i64>,
    pub ts: jiff::Timestamp,
    pub hash_before: String,
    pub hash_after: String,
    /// 本次切换写入的键路径，下次切换据此删除。
    pub written_keys: Vec<String>,
}
pub type Pricer = Arc<dyn Fn(&UsageRecord) -> Priced + Send + Sync>;

/// 一组待重算的原始日志身份；不同插件即使使用相同服务商和模型也独立。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RepriceGroup {
    pub plugin_id: String,
    pub provider: Option<String>,
    pub model: String,
}

/// 跨批重算的目标计价指纹与尚待处理的原始组合。
pub struct RepricePlan {
    pub target: String,
    pub pending: Vec<RepriceGroup>,
}

pub enum WriteRequest {
    /// 完整读取一个计时来源后原子替换其快照，不触碰原用量来源。
    RequestTiming {
        timings: Vec<RequestTiming>,
        file: FileState,
    },
    Usage {
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        file: FileState,
    },
    /// 首次导入中按稳定来源顺序裁决跨文件重复记录。
    UsageRanked {
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        file: FileState,
    },
    /// 同一文件的会话元数据、用量及增量偏移必须一起提交。
    UsageWithSessionInfo {
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        file: FileState,
        session_info: Vec<SessionInfo>,
        ranked: bool,
    },
    /// 仅处理旧短名的候选；绝不随此请求写入普通用量、去重、游标或定价。
    BackfillPrompts {
        file_id: i64,
        file_key: String,
        plugin_id: String,
        prompts: std::collections::HashMap<String, String>,
    },
    /// 当前来源的短名回填失败；只记录失败文件版本。
    BackfillPromptFailed {
        file_id: i64,
        file_key: String,
        plugin_id: String,
        size: u64,
        mtime: String,
    },
    ResetFile {
        plugin_id: String,
        stream_id: String,
        path: PathBuf,
    },
    /// 前序导入事务已全部提交后的确认，不改变数据、不发刷新信号。
    ImportFence(std::sync::mpsc::Sender<()>),
    RebuildRollup,
    DropIndexes,
    EnsureIndexes,
    PluginRegistered {
        id: String,
        installed: Option<bool>,
    },
    /// 已核实本次运行中的新用量活动，仅启用自动管理且停用的内置插件。
    PluginUsageDiscovered {
        id: String,
    },
    PluginState {
        id: String,
        patch: PluginPatch,
    },
    SetPricer(Pricer),
    /// 开始允许改写历史的同步；同步期间的普通用量写入也记录当前目标。
    SetSyncPricer {
        pricer: Pricer,
        target: String,
    },
    /// 未开始任何重算批次，关闭本轮普通写入的临时记录。
    FinishIdlePricingSync(std::sync::mpsc::Sender<()>),
    Reprice {
        groups: Vec<(Option<String>, String)>,
        digests: Option<BTreeMap<String, String>>,
    },
    RepriceScoped {
        plan: Option<RepricePlan>,
        groups: Vec<RepriceGroup>,
        /// 仅纠正早于首次生效时刻的旧未计价状态，不重算已有金额。
        legacy_before: Vec<(RepriceGroup, crate::PriceFrom)>,
        digests: Option<BTreeMap<String, String>>,
    },
    Purge {
        before: jiff::civil::Date,
    },
    PassiveQuota {
        plugin_id: String,
        reports: Vec<(Vec<QuotaWindow>, jiff::Timestamp)>,
    },
    QuotaResult {
        account_id: i64,
        result: Result<QuotaReport, (QuotaErrorKind, String)>,
    },
    /// 主动查询落库后才评估提醒；返回实际接受的观察项，而非迟到的原始报告。
    QuotaResultForAlert {
        account_id: i64,
        report: QuotaReport,
        committed: std::sync::mpsc::Sender<Option<QuotaReport>>,
    },
    AccountSave(Account),
    AccountReorder {
        order: Vec<i64>,
    },
    QuotaGroupVisibility {
        account_id: i64,
        group_name: String,
        visible: bool,
    },
    AccountDelete {
        id: i64,
    },
    AlertSet {
        account_id: i64,
        item: String,
        threshold: String,
        period: i64,
    },
    AlertClear {
        account_id: i64,
        item: String,
        threshold: String,
        period: i64,
    },
    PruneSnapshots {
        before: jiff::Timestamp,
    },
    ProfileSave(Profile),
    ProfileDelete {
        id: i64,
    },
    SwitchLog(SwitchLogEntry),
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    #[error("无效的服务层级 {value:?}，期望 standard、priority、flex、batch 或 fast")]
    InvalidServiceTier { value: String },
    #[error("无效的计价状态 {value}，期望 0..=5")]
    InvalidPricingStatus { value: i64 },
    #[error("无效的计档依据 {value:?}，期望 input_only 或 prompt_total")]
    InvalidBasis { value: String },
    #[error("数值溢出")]
    Overflow,
    #[error("币种不一致")]
    CurrencyMismatch,
}

impl ServiceTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Priority => "priority",
            Self::Flex => "flex",
            Self::Batch => "batch",
            Self::Fast => "fast",
        }
    }
}
impl std::str::FromStr for ServiceTier {
    type Err = ModelError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "standard" => Ok(Self::Standard),
            "priority" => Ok(Self::Priority),
            "flex" => Ok(Self::Flex),
            "batch" => Ok(Self::Batch),
            "fast" => Ok(Self::Fast),
            _ => Err(ModelError::InvalidServiceTier { value: s.into() }),
        }
    }
}
impl From<PricingStatus> for i64 {
    fn from(value: PricingStatus) -> Self {
        value as Self
    }
}
impl TryFrom<i64> for PricingStatus {
    type Error = ModelError;
    fn try_from(value: i64) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Priced),
            1 => Ok(Self::UnpricedModel),
            2 => Ok(Self::UnpricedVariant),
            3 => Ok(Self::UnpricedComponent),
            4 => Ok(Self::TierUnmatched),
            5 => Ok(Self::TierUnknown),
            6 => Ok(Self::NoEffectivePrice),
            _ => Err(ModelError::InvalidPricingStatus { value }),
        }
    }
}
impl UsageRecord {
    pub fn tier_basis(&self, basis: &str) -> Result<u64, ModelError> {
        match basis {
            "input_only" => Ok(self.tokens.input),
            "prompt_total" => self
                .tokens
                .input
                .checked_add(self.tokens.cache_read)
                .and_then(|n| n.checked_add(self.tokens.cache_write_5m))
                .and_then(|n| n.checked_add(self.tokens.cache_write_1h))
                .ok_or(ModelError::Overflow),
            _ => Err(ModelError::InvalidBasis {
                value: basis.into(),
            }),
        }
    }
}

/// 计算输出速率（tokens/s），单条请求与分组平均共用。
/// `output_tokens` 为输出 token 总数（已含思考 token），`duration_ms` 为耗时毫秒总数。
/// 输出为 0、耗时缺失或为 0 时返回 `None`。
pub fn tokens_per_second(output_tokens: u64, duration_ms: Option<u64>) -> Option<f64> {
    let duration_ms = duration_ms.filter(|&ms| ms > 0)?;
    if output_tokens == 0 {
        return None;
    }
    Some(output_tokens as f64 * 1000.0 / duration_ms as f64)
}
impl Money {
    pub fn checked_add(self, rhs: Self) -> Result<Self, ModelError> {
        if self.currency != rhs.currency {
            return Err(ModelError::CurrencyMismatch);
        }
        Ok(Self {
            nano: self
                .nano
                .checked_add(rhs.nano)
                .ok_or(ModelError::Overflow)?,
            currency: self.currency,
        })
    }
    pub fn checked_sub(self, rhs: Self) -> Result<Self, ModelError> {
        if self.currency != rhs.currency {
            return Err(ModelError::CurrencyMismatch);
        }
        Ok(Self {
            nano: self
                .nano
                .checked_sub(rhs.nano)
                .ok_or(ModelError::Overflow)?,
            currency: self.currency,
        })
    }
}
