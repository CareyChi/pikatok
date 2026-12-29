//! 账本视图的纯格式化、汇总合并排序与计价算式构造（ui.md §4.3、§5；pricing.md §1、§5、§6）。
//!
//! 全部金额运算使用整数，不引入浮点误差；未计价记录与全未计价分组绝不显示 0 金额。

use std::collections::{BTreeMap, HashMap};

use jiff::{Timestamp, tz::TimeZone};
use model::{Currency, Money, Priced, PricingStatus, ServiceTier, TokenCounts, UsageRecord};
use pricing::{Basis, PriceGroup, PriceMatcher, PriceModel, PriceTable};
use store::{
    CurrencyTotals, FirstTokenStats, LedgerRow, ModelEffort, ModelIdentity, UsageGroup,
    UsageGroupKey, UsageTotals,
};

use crate::{
    bridge::main_window::{converted_nano, format_currency_totals, format_single_money},
    rates::{ExchangeRates, format_rate_value},
    settings::Currency as SettingsCurrency,
};

/// 没有可计价金额或字段缺失时的占位（pricing.md §6、ui.md §4.3）。
pub const NO_COST_TEXT: &str = "—";

/// 速率单位（与数值分开传给界面，便于各自设置字号与颜色）。
pub const SPEED_UNIT: &str = "tok/s";

/// 格式化输出速率，返回 `(数值文本, 单位)`（ui.md §4.3、plugin-spec.md §5）。
///
/// 数值不小于 10 时四舍五入取整，小于 10 时保留一位小数（如 `9.95` 进位为 `10`）；
/// 缺少数据或为 0 时返回 `("—", "")`。
pub fn format_speed(output_tokens: u64, duration_ms: Option<u64>) -> (String, &'static str) {
    format_speed_value(model::tokens_per_second(output_tokens, duration_ms))
}

/// 按已算出的速率值格式化为 `(数值文本, 单位)`。
pub fn format_speed_value(rate: Option<f64>) -> (String, &'static str) {
    let Some(rate) = rate else {
        return (NO_COST_TEXT.to_owned(), "");
    };
    if rate >= 10.0 {
        return (format!("{:.0}", rate.round()), SPEED_UNIT);
    }
    // 防止 IEEE 754 中如 9.95 表示为 9.949999999999999 导致误舍入
    let tenths = ((rate * 10.0) + 0.5 + 1e-12).floor() as u64;
    if tenths >= 100 {
        return (format!("{}", tenths / 10), SPEED_UNIT);
    }
    (format!("{}.{}", tenths / 10, tenths % 10), SPEED_UNIT)
}

/// 格式化首字时间（ui.md §4.3）：不足 1 秒写 `850 ms`，否则写 `1.8 s`（一位小数）；缺失写 `—`。
pub fn format_first_token(sum_ms: u64, count: u64, estimated: bool) -> (String, &'static str) {
    if count == 0 {
        return (NO_COST_TEXT.to_owned(), "");
    }
    // 直接对原始总和取整一次，不先舍入平均毫秒再舍入十分位秒。
    let sum = u128::from(sum_ms);
    let n = u128::from(count);
    let ms = (sum + n / 2) / n;
    let (value, unit) = if ms < 1_000 {
        (ms.to_string(), "ms")
    } else {
        let tenths = (sum + 50 * n) / (100 * n);
        (format!("{}.{}", tenths / 10, tenths % 10), "s")
    };
    let value = if estimated {
        crate::tr!("约{}", value)
    } else {
        value
    };
    (value, unit)
}

pub fn first_token_parts(ms: Option<u64>, estimated: bool) -> (String, &'static str) {
    format_first_token(ms.unwrap_or_default(), u64::from(ms.is_some()), estimated)
}

pub fn format_first_token_ms(ms: Option<u64>, estimated: bool) -> String {
    let (value, unit) = first_token_parts(ms, estimated);
    if unit.is_empty() {
        value
    } else {
        format!("{value} {unit}")
    }
}

fn merge_first_token(total: &mut FirstTokenStats, part: &FirstTokenStats) {
    total.timed_first_token_ms = total
        .timed_first_token_ms
        .saturating_add(part.timed_first_token_ms);
    total.first_token_requests = total
        .first_token_requests
        .saturating_add(part.first_token_requests);
    total.plugin_ids.extend(part.plugin_ids.iter().cloned());
}

/// 强度表按来源身份建一次索引；渲染时只访问本展示组的各档。
pub type EffortIndex = BTreeMap<ModelIdentity, Vec<ModelEffort>>;

pub fn index_model_efforts(efforts: Vec<ModelEffort>) -> EffortIndex {
    let mut by_identity = EffortIndex::new();
    for effort in efforts {
        by_identity
            .entry(effort.identity.clone())
            .or_default()
            .push(effort);
    }
    by_identity
}

/// 汇总同一模型 id 下所有来源的思考等级，分别生成原提示与带首字平均值的提示。
///
/// 按 token 总量降序、最近使用时间降序、强度名称升序排列。
/// 没有记录时无提示；首字列关闭时保留原先的单档无提示、多档列 token 的行为。
pub fn summarize_model_efforts(
    models: &[ModelIdentity],
    efforts: &EffortIndex,
    estimated: impl Fn(&str) -> bool,
) -> (String, String, String) {
    let mut totals: HashMap<&str, (u64, Timestamp, FirstTokenStats)> = HashMap::new();
    for entry in models.iter().filter_map(|id| efforts.get(id)).flatten() {
        if entry.effort.is_empty() {
            continue;
        }
        let (tokens, last_ts, first) = totals
            .entry(entry.effort.as_str())
            .or_insert_with(|| (0, entry.last_ts, FirstTokenStats::default()));
        *tokens = tokens.saturating_add(entry.tokens);
        *last_ts = (*last_ts).max(entry.last_ts);
        merge_first_token(first, &entry.first_token);
    }
    let mut ranked: Vec<_> = totals.into_iter().collect();
    ranked.sort_by(|(a, (at, ats, _)), (b, (bt, bts, _))| {
        bt.cmp(at).then_with(|| bts.cmp(ats)).then_with(|| a.cmp(b))
    });
    let Some((primary, _)) = ranked.first() else {
        return (NO_COST_TEXT.to_owned(), String::new(), String::new());
    };
    let text = if ranked.len() == 1 {
        (*primary).to_owned()
    } else {
        format!("{primary} +{}", ranked.len() - 1)
    };
    let mut plain = Vec::new();
    let mut timed = Vec::new();
    for (effort, (tokens, _, first)) in &ranked {
        let label = format!("{effort} · {}", format_token_count(*tokens));
        let (value, unit) = format_first_token(
            first.timed_first_token_ms,
            first.first_token_requests,
            first.plugin_ids.iter().any(|id| estimated(id)),
        );
        let duration = if unit.is_empty() {
            value
        } else {
            format!("{value} {unit}")
        };
        timed.push(format!("{label} · {duration}"));
        if ranked.len() > 1 {
            plain.push(label);
        }
    }
    (text, plain.join("\n"), timed.join("\n"))
}

/// 账本支持的维度（ui.md §4.3：模型、项目、会话、请求）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerDimension {
    Model,
    Project,
    Session,
    /// 不分组：所选范围内每次请求一行。
    Request,
}

/// 所有账本位置复用；缺少会话标识的请求不采用上游单条消息的标题。
pub(super) fn session_name(id: Option<&str>, title: Option<&str>, child: bool) -> String {
    let Some(id) = id else {
        return crate::tr!("未知会话");
    };
    let name = title.unwrap_or(id);
    if child {
        format!("{name} · {}", crate::tr!("子代理"))
    } else {
        name.to_owned()
    }
}

/// 展开汇总行时对应的明细筛选目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupExpandTarget {
    /// 一个展示名称对应的全部插件、服务商和日志原名组合。
    Models(Vec<ModelIdentity>),
    /// `None` 表示未知项目（未关联工作目录）。
    Project(Option<i64>),
    /// `None` 表示无会话标识。
    Session(Option<String>, Option<String>),
}

/// 合并展示名称并排序后的汇总行数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedUsageGroup {
    pub estimated: bool,
    pub plugin_tokens: BTreeMap<String, u128>,
    pub key: String,
    pub display_name: String,
    pub target: GroupExpandTarget,
    pub totals: UsageTotals,
    pub unpriced_requests: u64,
    pub last_ts: Timestamp,
    pub timed_output: u64,
    pub timed_duration_ms: u64,
    pub first_token: FirstTokenStats,
}

/// 单行费用算式条目（对应 ui.md §4.3 算式区）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormulaLineData {
    pub label: String,
    pub tokens: String,
    pub unit_price: String,
    pub amount: String,
}

/// 详情抽屉的计价算式与未计价原因。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormulaDisplay {
    pub tier_line: String,
    pub lines: Vec<FormulaLineData>,
    pub total_text: String,
    pub unpriced_reason: String,
}

/// 计价状态固定短语（ui.md §5；pricing.md §6）。
pub fn pricing_status_phrase(status: PricingStatus) -> String {
    match status {
        PricingStatus::Priced => crate::tr!("已计价"),
        PricingStatus::UnpricedModel => crate::tr!("未定价"),
        PricingStatus::NoEffectivePrice => crate::tr!("早于价格生效日期"),
        PricingStatus::UnpricedVariant => crate::tr!("无该层级价格"),
        PricingStatus::UnpricedComponent => crate::tr!("缺字段单价"),
        PricingStatus::TierUnmatched => crate::tr!("无匹配档位"),
        PricingStatus::TierUnknown => crate::tr!("汇总无法定档"),
    }
}

/// 服务层级中文/标准展示标签。
pub fn service_tier_label(tier: ServiceTier) -> String {
    match tier {
        ServiceTier::Standard => crate::tr!("standard（标准）"),
        ServiceTier::Priority => crate::tr!("priority（优先）"),
        ServiceTier::Flex => crate::tr!("flex（弹性）"),
        ServiceTier::Batch => crate::tr!("batch（批处理）"),
        ServiceTier::Fast => crate::tr!("fast（快速）"),
    }
}

/// 千分位整数格式化（ui.md §5：表格用千分位完整数字）。
pub fn format_u64_commas(value: u64) -> String {
    let raw = value.to_string();
    let bytes = raw.as_bytes();
    let len = bytes.len();
    if len <= 3 {
        return raw;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// token 数量显示（ui.md §4.3、§5）：不小于 10,000 时用 `K`、`M`、`B`，最多两位小数，
/// 末尾的 0 省略；小于 10,000 时显示带千分位的完整数字。
pub fn format_token_count(value: u64) -> String {
    const THOUSAND: u128 = 1_000;
    const MILLION: u128 = 1_000_000;
    const BILLION: u128 = 1_000_000_000;

    let value = u128::from(value);
    if value < 10_000 {
        return format_u64_commas(value as u64);
    }

    // 单位按数量级取，数值为百分之一；全部用整数运算
    let (unit, divisor) = if value < MILLION {
        ("K", THOUSAND)
    } else if value < BILLION {
        ("M", MILLION)
    } else {
        ("B", BILLION)
    };
    let hundredths = (value * 100 + divisor / 2) / divisor;
    // 四舍五入后满 1000 时进位到下一级单位（999,999 → 1M）
    let (unit, hundredths) = if hundredths >= 100_000 && unit != "B" {
        let (next_unit, next_divisor) = if unit == "K" {
            ("M", MILLION)
        } else {
            ("B", BILLION)
        };
        (next_unit, (value * 100 + next_divisor / 2) / next_divisor)
    } else {
        (unit, hundredths)
    };

    let whole = hundredths / 100;
    let frac = hundredths % 100;
    // 小数部分末尾的 0 省略
    let frac_text = if frac == 0 {
        String::new()
    } else if frac % 10 == 0 {
        format!(".{}", frac / 10)
    } else {
        format!(".{frac:02}")
    };
    format!("{whole}{frac_text}{unit}")
}

/// 币种符号。
pub const fn currency_symbol(currency: Currency) -> &'static str {
    match currency {
        Currency::Usd => "$",
        Currency::Cny => "¥",
    }
}

/// 按 ui.md §5 算式规则格式化纳元金额：显示 6 位小数，纯整数四舍五入。
pub fn format_nano_money_six(nano: i64, currency: Currency) -> String {
    let symbol = currency_symbol(currency);
    let sign = if nano < 0 { "-" } else { "" };
    let abs = i128::from(nano).unsigned_abs();
    // 1 纳元 = 10^-9 元，6 位小数即微元（10^-6 元），按 1000 纳元四舍五入
    let micros = (abs + 500) / 1_000;
    let whole = micros / 1_000_000;
    let frac = micros % 1_000_000;
    format!("{sign}{symbol}{whole}.{frac:06}")
}

/// 按 ui.md §5 算式规则格式化展示币种的纳元金额：显示 6 位小数，纯整数四舍五入。
pub fn format_nano_money_six_display(nano: i128, currency: SettingsCurrency) -> String {
    let symbol = currency.symbol();
    let sign = if nano < 0 { "-" } else { "" };
    let abs = nano.unsigned_abs();
    // 1 纳元 = 10^-9 元，6 位小数即微元（10^-6 元），按 1000 纳元四舍五入
    let micros = (abs + 500) / 1_000;
    let whole = micros / 1_000_000;
    let frac = micros % 1_000_000;
    format!("{sign}{symbol}{whole}.{frac:06}")
}

/// 格式化单价（微元/百万 token）为 `$6.00/M`、`¥0.60/M` 等，至少保留 2 位小数。
pub fn format_unit_price_per_m(micro: i64, currency: Currency) -> String {
    let symbol = currency_symbol(currency);
    let sign = if micro < 0 { "-" } else { "" };
    let abs = i128::from(micro).unsigned_abs();
    let whole = abs / 1_000_000;
    let frac = abs % 1_000_000;
    let frac_full = format!("{frac:06}");
    let trimmed = frac_full.trim_end_matches('0');
    let frac_display = if trimmed.len() < 2 {
        &frac_full[..2]
    } else {
        trimmed
    };
    format!("{sign}{symbol}{whole}.{frac_display}/M")
}

/// 格式化明细行的实际消耗列。返回 `(显示文本, 是否未计价)`；未计价绝不显示 0。
pub fn format_row_cost(
    priced: &Priced,
    display_currency: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> (String, bool) {
    match (priced.status, priced.cost) {
        (PricingStatus::Priced, Some(money)) => (
            format_single_money(
                i128::from(money.nano),
                SettingsCurrency::from_model(money.currency),
                display_currency,
                rates,
            ),
            false,
        ),
        (status, _) => (pricing_status_phrase(status), true),
    }
}

/// 格式化自报费用（6 位小数，与算式结果对齐比较）。
pub fn format_reported_cost(money: Money) -> String {
    format_nano_money_six(money.nano, money.currency)
}

/// 格式化汇总行的实际消耗列：全未计价或无请求时返回 `—`，不显示 0（ui.md §4.3、pricing.md §6）。
pub fn format_group_cost(
    totals: &UsageTotals,
    unpriced_requests: u64,
    display_currency: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> String {
    if totals.requests == 0 || unpriced_requests >= totals.requests {
        return NO_COST_TEXT.to_owned();
    }
    format_currency_totals(
        i128::from(totals.cost.usd_nano),
        i128::from(totals.cost.cny_nano),
        display_currency,
        rates,
    )
}

/// 格式化汇总与明细表及详情抽屉的日期：一律 `MM-DD HH:mm`（ui.md §4.3）。
pub fn format_date(ts: Timestamp, tz: &TimeZone) -> String {
    let zoned = ts.to_zoned(tz.clone());
    format!(
        "{:02}-{:02} {:02}:{:02}",
        zoned.month(),
        zoned.day(),
        zoned.hour(),
        zoned.minute()
    )
}

/// 汇总与明细表之外的时间显示（插件设置的最近读取时间）：返回 `(短显示, 绝对时间)`。
/// 24 小时内用相对时间，超过 24 小时用日期时间（ui.md §5）。
pub fn format_timestamp(ts: Timestamp, now: Timestamp, tz: &TimeZone) -> (String, String) {
    let zoned = ts.to_zoned(tz.clone());
    let absolute = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        zoned.year(),
        zoned.month(),
        zoned.day(),
        zoned.hour(),
        zoned.minute(),
        zoned.second()
    );
    let diff_secs = now.as_second() - ts.as_second();
    if (0..86_400).contains(&diff_secs) {
        let short = if diff_secs < 60 {
            crate::tr!("刚刚")
        } else if diff_secs < 3_600 {
            crate::tr!("{} 分钟前", diff_secs / 60)
        } else {
            crate::tr!("{} 小时前", diff_secs / 3_600)
        };
        return (short, absolute);
    }
    let now_year = now.to_zoned(tz.clone()).year();
    let short = if zoned.year() == now_year {
        format_date(ts, tz)
    } else {
        format!("{:04}-{}", zoned.year(), format_date(ts, tz))
    };
    (short, absolute)
}

pub fn estimated_request(row: &LedgerRow, matcher: &PriceMatcher) -> bool {
    row.priced.status == PricingStatus::Priced
        && row.priced.cost.is_some()
        && matcher
            .resolve(&row.plugin_id, &row.model, row.ts)
            .is_some_and(|hit| {
                hit.is_estimated()
                    && row.priced.price_model.as_deref() == Some(hit.model.id.as_str())
            })
}

pub fn price_model_text(row: &LedgerRow, matcher: &PriceMatcher) -> String {
    match row.priced.price_model.as_deref() {
        Some(id) if estimated_request(row, matcher) => format!("{id} · {}", crate::tr!("估算")),
        Some(id) if id != row.model => id.to_owned(),
        _ => String::new(),
    }
}

pub fn marked_cost(cost: String, estimated: bool) -> String {
    if estimated {
        format!("≈{cost}")
    } else {
        cost
    }
}

pub trait GroupPricing {
    fn matcher_for(&self, id: &ModelIdentity) -> &PriceMatcher;
}

impl GroupPricing for PriceMatcher {
    fn matcher_for(&self, _: &ModelIdentity) -> &PriceMatcher {
        self
    }
}

/// 按维度把库内汇总分组转换为展示行并按实际消耗降序排列（ui.md §4.3、pricing.md §8.2）。
///
/// - 模型维度：按忽略大小写的日志 id 合并，保留全部原始身份供下钻。
/// - 项目维度：按路径最后一级显示，同名附上级目录；无项目归为“未知项目”。
/// - 会话维度：优先显示最新的非空标题，否则显示会话标识；无标识归为“未知会话”。
pub fn merge_and_sort_groups(
    dimension: LedgerDimension,
    groups: Vec<UsageGroup>,
    prices: &impl GroupPricing,
    display_currency: SettingsCurrency,
    rates: Option<ExchangeRates>,
) -> Vec<MergedUsageGroup> {
    let mut merged: Vec<MergedUsageGroup> = match dimension {
        LedgerDimension::Model => {
            let mut by_name: BTreeMap<String, MergedUsageGroup> = BTreeMap::new();
            let mut counts = BTreeMap::<String, u64>::new();
            for group in groups {
                let UsageGroupKey::Model(raw_model) = group.key else {
                    continue;
                };
                let display_name = raw_model.model.to_lowercase();
                *counts.entry(raw_model.model.clone()).or_default() += group.totals.requests;
                let estimated = group.unpriced_requests < group.totals.requests
                    && prices
                        .matcher_for(&raw_model)
                        .resolve(&raw_model.plugin_id, &raw_model.model, group.last_ts)
                        .is_some_and(|hit| hit.is_estimated());
                if let Some(existing) = by_name.get_mut(&display_name) {
                    existing.estimated |= estimated;
                    accumulate_totals(&mut existing.totals, &group.totals);
                    merge_first_token(&mut existing.first_token, &group.first_token);
                    for (plugin, tokens) in group.plugin_tokens {
                        *existing.plugin_tokens.entry(plugin).or_default() += tokens;
                    }
                    existing.unpriced_requests = existing
                        .unpriced_requests
                        .saturating_add(group.unpriced_requests);
                    existing.timed_output =
                        existing.timed_output.saturating_add(group.timed_output);
                    existing.timed_duration_ms = existing
                        .timed_duration_ms
                        .saturating_add(group.timed_duration_ms);
                    if group.last_ts > existing.last_ts {
                        existing.last_ts = group.last_ts;
                    }
                    if let GroupExpandTarget::Models(models) = &mut existing.target {
                        models.push(raw_model);
                    }
                } else {
                    let key = format!("m:{display_name}");
                    by_name.insert(
                        display_name.clone(),
                        MergedUsageGroup {
                            estimated,
                            plugin_tokens: group.plugin_tokens,
                            key,
                            display_name,
                            target: GroupExpandTarget::Models(vec![raw_model]),
                            totals: group.totals,
                            unpriced_requests: group.unpriced_requests,
                            last_ts: group.last_ts,
                            timed_output: group.timed_output,
                            timed_duration_ms: group.timed_duration_ms,
                            first_token: group.first_token,
                        },
                    );
                }
            }
            for group in by_name.values_mut() {
                if let GroupExpandTarget::Models(ids) = &group.target {
                    group.display_name = ids
                        .iter()
                        .map(|id| &id.model)
                        .min_by_key(|id| (std::cmp::Reverse(counts[*id]), *id))
                        .expect("模型组包含原始身份")
                        .clone();
                }
            }
            by_name.into_values().collect()
        }
        LedgerDimension::Project => {
            let project_paths: Vec<&str> = groups
                .iter()
                .filter_map(|group| match &group.key {
                    UsageGroupKey::Project { path, .. } => path.as_deref(),
                    _ => None,
                })
                .collect();
            let short_names = build_project_display_names(project_paths);
            groups
                .into_iter()
                .filter_map(|group| {
                    let UsageGroupKey::Project { id, path } = group.key else {
                        return None;
                    };
                    let (key, display_name) = match (id, path.as_deref()) {
                        (None, _) => ("proj:none".to_owned(), crate::tr!("未知项目")),
                        (Some(proj_id), Some(p)) => (
                            format!("proj:{proj_id}"),
                            short_names
                                .get(p)
                                .cloned()
                                .unwrap_or_else(|| project_leaf_name(p)),
                        ),
                        (Some(proj_id), None) => {
                            (format!("proj:{proj_id}"), crate::tr!("项目 #{}", proj_id))
                        }
                    };
                    Some(MergedUsageGroup {
                        estimated: false,
                        plugin_tokens: BTreeMap::new(),
                        key,
                        display_name,
                        target: GroupExpandTarget::Project(id),
                        totals: group.totals,
                        unpriced_requests: group.unpriced_requests,
                        last_ts: group.last_ts,
                        timed_output: group.timed_output,
                        timed_duration_ms: group.timed_duration_ms,
                        first_token: group.first_token,
                    })
                })
                .collect()
        }
        LedgerDimension::Session => {
            let mut by_session: BTreeMap<_, (MergedUsageGroup, Option<Timestamp>)> =
                BTreeMap::new();
            for group in groups {
                let UsageGroupKey::Session(session) = group.key else {
                    continue;
                };
                let title = group.session_title.filter(|title| !title.is_empty());
                let identity = (group.session_plugin.clone(), session.clone());
                if let Some((existing, title_ts)) = by_session.get_mut(&identity) {
                    if session.is_some()
                        && let Some(title) = title
                        && title_ts.is_none_or(|ts| group.last_ts > ts)
                    {
                        existing.display_name =
                            session_name(session.as_deref(), Some(&title), group.session_is_child);
                        *title_ts = Some(group.last_ts);
                    }
                    accumulate_totals(&mut existing.totals, &group.totals);
                    merge_first_token(&mut existing.first_token, &group.first_token);
                    existing.unpriced_requests = existing
                        .unpriced_requests
                        .saturating_add(group.unpriced_requests);
                    existing.timed_output =
                        existing.timed_output.saturating_add(group.timed_output);
                    existing.timed_duration_ms = existing
                        .timed_duration_ms
                        .saturating_add(group.timed_duration_ms);
                    existing.last_ts = existing.last_ts.max(group.last_ts);
                    continue;
                }
                let title_ts = title.as_ref().map(|_| group.last_ts);
                let (key, display_name) = match &session {
                    Some(id) => (
                        match &group.session_plugin {
                            Some(p) => format!("session:{}:{p}:{id}", p.len()),
                            None => format!("session:some:{id}"),
                        },
                        session_name(Some(id), title.as_deref(), group.session_is_child),
                    ),
                    None => ("session:none".to_owned(), session_name(None, None, false)),
                };
                by_session.insert(
                    identity,
                    (
                        MergedUsageGroup {
                            estimated: false,
                            plugin_tokens: BTreeMap::new(),
                            key,
                            display_name,
                            target: GroupExpandTarget::Session(group.session_plugin, session),
                            totals: group.totals,
                            unpriced_requests: group.unpriced_requests,
                            last_ts: group.last_ts,
                            timed_output: group.timed_output,
                            timed_duration_ms: group.timed_duration_ms,
                            first_token: group.first_token,
                        },
                        title_ts,
                    ),
                );
            }
            by_session.into_values().map(|(group, _)| group).collect()
        }
        // “请求”维度不分组（ui.md §4.3），没有汇总行可合并
        LedgerDimension::Request => Vec::new(),
    };

    sort_merged_groups(dimension, &mut merged, display_currency, rates);
    merged
}

/// 按实际消耗从高到低排序；全未计价组排在已计价组之后，同金额按最近时间降序、名称升序。
///
/// 比较键口径（ui.md §4.3「按实际消耗从高到低」）：
///
/// - 能折算为展示币种：取折算后的展示币种纳元金额；
/// - 不能折算（从未取得汇率，且该分组存在与展示币种不同的非零金额）：取该分组各币种
///   原值（纳元）中的最大值，绝不折成 0——折成 0 会让这些分组的键相同，汇总行退化为
///   按时间与名称排序；
/// - 全未计价或没有请求的分组没有比较键，排在已计价分组之后。
pub fn sort_merged_groups(
    dimension: LedgerDimension,
    groups: &mut [MergedUsageGroup],
    display_currency: SettingsCurrency,
    rates: Option<ExchangeRates>,
) {
    if dimension == LedgerDimension::Session {
        groups.sort_by(|a, b| b.last_ts.cmp(&a.last_ts).then_with(|| a.key.cmp(&b.key)));
        return;
    }
    let sort_cost = |group: &MergedUsageGroup| -> Option<i128> {
        if group.totals.requests == 0 || group.unpriced_requests >= group.totals.requests {
            return None;
        }
        match converted_nano(group.totals.cost, display_currency, rates) {
            Some(converted) => Some(converted),
            None => Some(
                i128::from(group.totals.cost.usd_nano).max(i128::from(group.totals.cost.cny_nano)),
            ),
        }
    };

    groups.sort_by(|left, right| {
        sort_cost(right)
            .cmp(&sort_cost(left))
            .then_with(|| right.last_ts.cmp(&left.last_ts))
            .then_with(|| left.display_name.cmp(&right.display_name))
            .then_with(|| left.key.cmp(&right.key))
    });
}

fn accumulate_totals(target: &mut UsageTotals, other: &UsageTotals) {
    target.requests = target.requests.saturating_add(other.requests);
    target.tokens.input = target.tokens.input.saturating_add(other.tokens.input);
    target.tokens.cache_read = target
        .tokens
        .cache_read
        .saturating_add(other.tokens.cache_read);
    target.tokens.cache_write_5m = target
        .tokens
        .cache_write_5m
        .saturating_add(other.tokens.cache_write_5m);
    target.tokens.cache_write_1h = target
        .tokens
        .cache_write_1h
        .saturating_add(other.tokens.cache_write_1h);
    target.tokens.output = target.tokens.output.saturating_add(other.tokens.output);
    target.tokens.reasoning = target
        .tokens
        .reasoning
        .saturating_add(other.tokens.reasoning);
    target.cost = CurrencyTotals {
        usd_nano: target.cost.usd_nano.saturating_add(other.cost.usd_nano),
        cny_nano: target.cost.cny_nano.saturating_add(other.cost.cny_nano),
    };
}

/// 按 data-model.md §2 构造项目短名映射：默认取路径最后一级，同名时附上级目录区分。
pub fn build_project_display_names<'a>(
    paths: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, String> {
    let mut unique: Vec<&str> = paths.into_iter().collect();
    unique.sort_unstable();
    unique.dedup();

    let mut leaf_counts: HashMap<String, usize> = HashMap::new();
    for &path in &unique {
        let leaf = path_leaf(path);
        *leaf_counts.entry(leaf.to_owned()).or_insert(0) += 1;
    }

    let mut result = BTreeMap::new();
    for path in unique {
        let leaf = path_leaf(path);
        let display = if leaf_counts.get(leaf).copied().unwrap_or(0) > 1 {
            path_parent_and_leaf(path)
        } else {
            leaf.to_owned()
        };
        result.insert(path.to_owned(), display);
    }
    result
}

/// 单个项目路径的简短显示名（当不在映射表中时的回退）。
pub fn project_leaf_name(path: &str) -> String {
    path_leaf(path).to_owned()
}

fn path_segments(path: &str) -> Vec<&str> {
    path.split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn path_leaf(path: &str) -> &str {
    path_segments(path).last().copied().unwrap_or(path)
}

fn path_parent_and_leaf(path: &str) -> String {
    let segments = path_segments(path);
    match segments.as_slice() {
        [.., parent, leaf] => format!("{parent}/{leaf}"),
        [only] => (*only).to_owned(),
        [] => path.to_owned(),
    }
}

/// 按插件 id 的 FNV-1a 摘要固定分配分类板索引 `0..6`（ui.md §2.4）。
pub fn plugin_color_index(plugin_id: &str) -> i32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in plugin_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    (hash % 6) as i32
}

/// 格式化档位徽标文字：第 1 档（`tier == 0`）留空，第 2 档起显示如 `T2 >200K`。
pub fn format_tier_badge(row: &LedgerRow, table: Option<&PriceTable>) -> String {
    let Some(tier_idx) = row.priced.tier else {
        return String::new();
    };
    if tier_idx == 0 {
        return String::new();
    }
    let tier_num = usize::from(tier_idx) + 1;
    let threshold = table
        .and_then(|t| find_price_group_for_row(row, t))
        .and_then(|(_, group)| tier_threshold_suffix(group, usize::from(tier_idx)));
    match threshold {
        Some(suffix) => format!("T{tier_num} {suffix}"),
        None => format!("T{tier_num}"),
    }
}

/// 格式化详情抽屉基本信息中的“档位”行（ui.md §4.3）。
pub fn format_detail_tier(row: &LedgerRow) -> String {
    match row.priced.tier {
        None => NO_COST_TEXT.to_owned(),
        Some(0) => crate::tr!("第 1 档"),
        Some(idx) => crate::tr!("第 {} 档", usize::from(idx) + 1),
    }
}

fn tier_threshold_suffix(group: &PriceGroup, tier_idx: usize) -> Option<String> {
    let prev = group.tiers.get(tier_idx.checked_sub(1)?)?;
    let curr = group.tiers.get(tier_idx)?;
    if prev.prompt_max != curr.prompt_max {
        if let Some(limit) = prev.prompt_max {
            return Some(format!(">{}", format_threshold_short(limit)));
        }
    } else if let Some(out_limit) = prev.output_max {
        return Some(format!(">{}", format_threshold_short(out_limit)));
    }
    None
}

fn format_threshold_short(limit: u64) -> String {
    if limit >= 1_000_000 && limit.is_multiple_of(1_000_000) {
        format!("{}M", limit / 1_000_000)
    } else if limit >= 1_000 && limit.is_multiple_of(1_000) {
        format!("{}K", limit / 1_000)
    } else {
        format_u64_commas(limit)
    }
}

fn find_price_group_for_row<'a>(
    row: &LedgerRow,
    table: &'a PriceTable,
) -> Option<(&'a PriceModel, &'a PriceGroup)> {
    let model_id = row.priced.price_model.as_deref()?;
    let model = table.models.iter().find(|m| m.id == model_id)?;
    let from = row.priced.price_from?;
    let group = model
        .groups
        .iter()
        .find(|g| g.from == from && g.service_tier == row.service_tier)?;
    Some((model, group))
}

pub(super) fn ledger_row_to_usage_record(row: &LedgerRow) -> UsageRecord {
    UsageRecord {
        plugin_id: row.plugin_id.clone(),
        stream_id: row.stream_id.clone(),
        dedup: [0; 32],
        dedup_parts: Vec::new(),
        ts: row.ts,
        model: row.model.clone(),
        provider: row.provider.clone(),
        service_tier: row.service_tier,
        session: row.session.clone(),
        session_title: None,
        effort: None,
        cwd: row.project_path.clone(),
        subagent: row.subagent,
        granularity: row.granularity,
        tokens: row.tokens.clone(),
        reported_cost: row.reported_cost,
        duration_ms: row.duration_ms,
        first_token_ms: row.first_token_ms,
    }
}

fn field_display_label(field: &str) -> String {
    match field {
        "input" => crate::tr!("新增输入"),
        "cache_read" => crate::tr!("缓存输入"),
        "cache_write_5m" => crate::tr!("写入缓存 5m"),
        "cache_write_1h" => crate::tr!("写入缓存 1h"),
        "output" => crate::tr!("输出"),
        _ => crate::tr!("其他"),
    }
}

/// 使用该插件与当前设置实际采用的计价策略构造明细。
pub fn build_formula_with_policy(
    row: &LedgerRow,
    table: &PriceTable,
    matcher: &PriceMatcher,
    policy: &pricing::PricingPolicy,
) -> FormulaDisplay {
    let record = ledger_row_to_usage_record(row);
    let explanation = pricing::explain_with_policy(&record, matcher, policy);

    let matched_model = row
        .priced
        .price_model
        .as_deref()
        .and_then(|id| table.models.iter().find(|m| m.id == id))
        .or_else(|| {
            matcher
                .find(row.provider.as_deref(), &row.model)
                .map(|(m, _)| m)
        });

    let matched_group = find_price_group_for_row(row, table)
        .map(|(_, g)| g)
        .or_else(|| {
            matched_model.and_then(|model| {
                let at = row.ts;
                model
                    .groups
                    .iter()
                    .filter(|g| g.service_tier == row.service_tier && g.from.timestamp() <= at)
                    .max_by_key(|g| g.from)
            })
        });

    if row.priced.status != PricingStatus::Priced {
        let name = matched_model.map_or(row.model.as_str(), |model| model.name.as_str());
        let earliest = matched_model.and_then(|m| m.groups.iter().map(|g| g.from).min());
        let unpriced_reason =
            build_unpriced_reason(row, name, earliest, explanation.tier_rule.as_deref());
        return FormulaDisplay {
            tier_line: String::new(),
            lines: Vec::new(),
            total_text: String::new(),
            unpriced_reason,
        };
    }

    let total_text = row
        .priced
        .cost
        .map(|money| format_nano_money_six(money.nano, money.currency))
        .unwrap_or_default();

    // 旧账可能保留已撤销报价的快照，或刚换价、该组尚未重算。
    // 单价与时段没有随行存储，不能用当前表的分项解释不同的历史金额。
    if explanation.priced != row.priced {
        return FormulaDisplay {
            tier_line: row
                .priced
                .tier
                .map(|i| crate::tr!("第 {} 档", usize::from(i) + 1))
                .unwrap_or_default(),
            total_text,
            ..Default::default()
        };
    }
    let currency = row
        .priced
        .cost
        .map(|m| m.currency)
        .or_else(|| matched_model.map(|m| m.currency))
        .unwrap_or(Currency::Usd);

    let mut tier_line = match (row.priced.tier, matched_model, matched_group) {
        (Some(tier_idx), Some(model), Some(group)) => {
            format_tier_decision_line(usize::from(tier_idx), model.basis, group, &row.tokens)
        }
        (Some(tier_idx), _, _) => crate::tr!("第 {} 档", usize::from(tier_idx) + 1),
        _ => String::new(),
    };

    let period = match explanation.period {
        Some("peak") => Some(crate::tr!("高峰")),
        Some("off_peak") => Some(crate::tr!("空闲")),
        _ => None,
    };
    if let Some(period) = period {
        if !tier_line.is_empty() {
            tier_line.push_str(" · ");
        }
        tier_line.push_str(&period);
    }
    let lines = explanation
        .lines
        .iter()
        .filter(|line| line.tokens > 0)
        .map(|line| FormulaLineData {
            label: field_display_label(line.field),
            tokens: format_u64_commas(line.tokens),
            unit_price: line
                .unit_price_micro
                .map(|price| format_unit_price_per_m(price, currency))
                .unwrap_or_else(|| NO_COST_TEXT.to_owned()),
            amount: line
                .amount_nano
                .map(|nano| format_nano_money_six(nano, currency))
                .unwrap_or_else(|| NO_COST_TEXT.to_owned()),
        })
        .collect();

    FormulaDisplay {
        tier_line,
        lines,
        total_text,
        unpriced_reason: String::new(),
    }
}

/// 详情抽屉「合计」下一行的折合信息（ui.md §4.3）：折合展示币种的金额与所用汇率。
///
/// - 价格表币种与展示币种相同，或从未取得汇率：返回空串，该行不出现，
///   也不显示任何折合金额（没有汇率时绝不伪造金额）。
/// - 所用汇率按 rates 的美元基准报价写出（`1 USD = 6.67 CNY`）：价格表币种为美元时
///   取展示币种的报价，否则取价格表币种的报价。
pub fn build_converted_line(
    priced: &Priced,
    display_currency: SettingsCurrency,
    rates: Option<ExchangeRates>,
    tz: &TimeZone,
) -> String {
    let Some(money) = priced.cost else {
        return String::new();
    };
    let price_currency = SettingsCurrency::from_model(money.currency);
    if price_currency == display_currency {
        return String::new();
    }
    let Some(rates) = rates else {
        return String::new();
    };

    let converted = rates.convert_nano(i128::from(money.nano), price_currency, display_currency);
    let (quote_currency, quote_rate) = if price_currency == SettingsCurrency::Usd {
        (display_currency, rates.per_usd(display_currency))
    } else {
        (price_currency, rates.per_usd(price_currency))
    };
    let rate_text = crate::tr!(
        "1 USD = {} {} · 更新于 {}",
        format_rate_value(quote_rate),
        quote_currency.code(),
        format_date(rates.fetched_at(), tz)
    );
    format!(
        "{} {} · {rate_text}",
        crate::tr!("折算金额"),
        format_nano_money_six_display(converted, display_currency)
    )
}

fn format_tier_decision_line(
    tier_idx: usize,
    basis: Basis,
    group: &PriceGroup,
    tokens: &TokenCounts,
) -> String {
    let basis_val = match basis {
        Basis::InputOnly => tokens.input,
        Basis::PromptTotal => tokens
            .input
            .saturating_add(tokens.cache_read)
            .saturating_add(tokens.cache_write_5m)
            .saturating_add(tokens.cache_write_1h),
    };
    let tier_num = tier_idx + 1;
    let Some(curr) = group.tiers.get(tier_idx) else {
        return crate::tr!("第 {} 档", tier_num);
    };
    if tier_idx == 0 {
        if let Some(p_max) = curr.prompt_max {
            if let Some(o_max) = curr.output_max {
                return crate::tr!(
                    "{} ≤ {}，输出 {} ≤ {} → 第 1 档",
                    format_u64_commas(basis_val),
                    format_u64_commas(p_max),
                    format_u64_commas(tokens.output),
                    format_u64_commas(o_max)
                );
            }
            return crate::tr!(
                "{} ≤ {} → 第 1 档",
                format_u64_commas(basis_val),
                format_u64_commas(p_max)
            );
        }
        return crate::tr!("第 1 档");
    }
    if let Some(prev) = group.tiers.get(tier_idx - 1) {
        if prev.prompt_max != curr.prompt_max {
            if let Some(prev_max) = prev.prompt_max {
                return crate::tr!(
                    "{} > {} → 整单按第 {} 档计价",
                    format_u64_commas(basis_val),
                    format_u64_commas(prev_max),
                    tier_num
                );
            }
        } else if let Some(prev_out) = prev.output_max {
            return crate::tr!(
                "输出 {} > {} → 整单按第 {} 档计价",
                format_u64_commas(tokens.output),
                format_u64_commas(prev_out),
                tier_num
            );
        }
    }
    crate::tr!("第 {} 档", tier_num)
}

/// `name` 是命中价格条目的展示名称。
fn build_unpriced_reason(
    row: &LedgerRow,
    name: &str,
    earliest: Option<model::PriceFrom>,
    explain_rule: Option<&str>,
) -> String {
    match row.priced.status {
        PricingStatus::UnpricedModel => crate::tr!("价格表中未找到模型「{}」", row.model),
        PricingStatus::NoEffectivePrice => earliest.map_or_else(
            || crate::tr!("早于价格生效日期"),
            |from| {
                crate::tr!(
                    "模型「{}」的最早价格生效日期为 {}",
                    name,
                    from.display_in(&TimeZone::system())
                )
            },
        ),
        PricingStatus::UnpricedVariant => crate::tr!(
            "模型「{}」在当前生效期缺少 {} 层级价格",
            name,
            row.service_tier.as_str()
        ),
        PricingStatus::UnpricedComponent => explain_rule
            .map(str::to_owned)
            .unwrap_or_else(|| crate::tr!("所落档位缺少非零 token 字段的单价")),
        PricingStatus::TierUnmatched => crate::tr!("请求长度超出已定义档位上限"),
        PricingStatus::TierUnknown => crate::tr!("多档位模型的汇总粒度记录无法定档"),
        PricingStatus::Priced => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jiff::civil::date;
    use model::Granularity;

    use super::*;

    fn identity(raw: &str) -> ModelIdentity {
        ModelIdentity {
            plugin_id: "fixture".into(),
            provider: None,
            model: raw.into(),
        }
    }

    fn summarize_model_efforts(ids: &[ModelIdentity], rows: &[ModelEffort]) -> (String, String) {
        let (text, tip, _) =
            super::summarize_model_efforts(ids, &index_model_efforts(rows.to_vec()), |_| false);
        (text, tip)
    }

    fn zero_tokens() -> TokenCounts {
        TokenCounts {
            input: 0,
            cache_read: 0,
            cache_write_5m: 0,
            cache_write_1h: 0,
            output: 0,
            reasoning: 0,
        }
    }

    fn sample_table() -> PriceTable {
        pricing::parse_price_table(
            r#"{"models": [{
  "id": "example-sonnet",
  "name": "Example Sonnet",
  "match": ["example-sonnet", "example-sonnet-2025*"],
  "provider": "example",
  "currency": "USD",
  "basis": "prompt_total",
  "source_url": "https://example.com/pricing",
  "checked": "2026-12-07",
  "prices": [
    {"from": "2025-09-29", "service_tier": "standard", "prompt_max": 200000,
     "input": "3.00", "output": "15.00", "cache_read": "0.30", "cache_write_5m": "3.75"},
    {"from": "2025-09-29", "service_tier": "standard",
     "input": "6.00", "output": "22.50", "cache_read": "0.60", "cache_write_5m": "7.50"}
  ]
}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn date_format_is_always_month_day_hour_minute() {
        let tz = TimeZone::UTC;
        let ts: Timestamp = "2026-12-03T13:48:59Z".parse().unwrap();
        assert_eq!(format_date(ts, &tz), "12-03 13:48");

        let early: Timestamp = "2025-01-05T04:07:00Z".parse().unwrap();
        assert_eq!(format_date(early, &tz), "01-05 04:07");
    }

    #[test]
    fn commas_and_money_formatting_stay_integer_exact() {
        assert_eq!(format_u64_commas(0), "0");
        assert_eq!(format_u64_commas(999), "999");
        assert_eq!(format_u64_commas(1_200), "1,200");
        assert_eq!(format_u64_commas(238_412), "238,412");
        assert_eq!(format_u64_commas(12_345_678_901), "12,345,678,901");

        assert_eq!(format_nano_money_six(7_200_000, Currency::Usd), "$0.007200");
        assert_eq!(
            format_nano_money_six(244_290_000, Currency::Usd),
            "$0.244290"
        );
        assert_eq!(
            format_nano_money_six(12_345_678_500, Currency::Cny),
            "¥12.345679"
        );

        assert_eq!(format_unit_price_per_m(6_000_000, Currency::Usd), "$6.00/M");
        assert_eq!(format_unit_price_per_m(600_000, Currency::Usd), "$0.60/M");
        assert_eq!(format_unit_price_per_m(7_500_000, Currency::Usd), "$7.50/M");
        assert_eq!(
            format_unit_price_per_m(22_500_000, Currency::Usd),
            "$22.50/M"
        );
        assert_eq!(format_unit_price_per_m(125_000, Currency::Cny), "¥0.125/M");
    }

    #[test]
    fn token_counts_use_k_m_b_above_ten_thousand() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(9_999), "9,999");
        assert_eq!(format_token_count(10_000), "10K");
        assert_eq!(format_token_count(12_345), "12.35K");
        assert_eq!(format_token_count(100_500), "100.5K");
        assert_eq!(format_token_count(999_999), "1M");
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(12_588_223), "12.59M");
        assert_eq!(format_token_count(999_950_000), "999.95M");
        assert_eq!(format_token_count(1_000_000_000), "1B");
        assert_eq!(format_token_count(1_500_000_000), "1.5B");
    }

    #[test]
    fn unpriced_row_never_formats_as_zero() {
        for status in [
            PricingStatus::UnpricedModel,
            PricingStatus::UnpricedVariant,
            PricingStatus::UnpricedComponent,
            PricingStatus::TierUnmatched,
            PricingStatus::TierUnknown,
            PricingStatus::NoEffectivePrice,
        ] {
            let priced = Priced {
                status,
                price_model: None,
                price_from: None,
                tier: None,
                cost: None,
            };
            let (text, is_unpriced) = format_row_cost(&priced, SettingsCurrency::Usd, None);
            assert!(is_unpriced);
            assert!(!text.contains('0'));
            assert!(!text.is_empty());
        }
    }

    fn rates_cny_7() -> Option<ExchangeRates> {
        Some(
            ExchangeRates::from_usd_rates(
                Timestamp::from_millisecond(1_765_326_600_000).unwrap(),
                &[
                    (SettingsCurrency::Cny, 7_000_000_000),
                    (SettingsCurrency::Eur, 950_000_000),
                    (SettingsCurrency::Jpy, 150_000_000_000),
                    (SettingsCurrency::Gbp, 780_000_000),
                    (SettingsCurrency::Hkd, 7_800_000_000),
                    (SettingsCurrency::Twd, 32_000_000_000),
                    (SettingsCurrency::Krw, 1_400_000_000_000),
                    (SettingsCurrency::Sgd, 1_340_000_000),
                ],
            )
            .unwrap(),
        )
    }

    #[test]
    fn group_cost_displays_dash_when_all_unpriced_and_uses_integer_conversion() {
        let rates = rates_cny_7();
        let all_unpriced = UsageTotals {
            requests: 3,
            tokens: zero_tokens(),
            cost: CurrencyTotals::default(),
        };
        assert_eq!(
            format_group_cost(&all_unpriced, 3, SettingsCurrency::Usd, rates),
            "—"
        );

        // 零成本但已计价的组显示 $0.00，与全未计价区分
        let zero_priced = UsageTotals {
            requests: 2,
            tokens: zero_tokens(),
            cost: CurrencyTotals::default(),
        };
        assert_eq!(
            format_group_cost(&zero_priced, 1, SettingsCurrency::Usd, rates),
            "$0.00"
        );

        // 多币种纯整数换算：1 USD + 7 CNY @ 7.00 = $2.00
        let mixed = UsageTotals {
            requests: 2,
            tokens: zero_tokens(),
            cost: CurrencyTotals {
                usd_nano: 1_000_000_000,
                cny_nano: 7_000_000_000,
            },
        };
        assert_eq!(
            format_group_cost(&mixed, 0, SettingsCurrency::Usd, rates),
            "$2.00"
        );
        assert_eq!(
            format_group_cost(&mixed, 0, SettingsCurrency::Cny, rates),
            "¥14.00"
        );
    }

    #[test]
    fn model_groups_merge_by_case_insensitive_id_and_sort_by_cost_desc() {
        let table = sample_table();
        let matcher = PriceMatcher::new(Arc::new(table));
        let ts1: Timestamp = "2026-12-07T10:00:00Z".parse().unwrap();
        let ts2: Timestamp = "2026-12-07T12:00:00Z".parse().unwrap();
        let ts3: Timestamp = "2026-12-07T13:00:00Z".parse().unwrap();

        let groups = vec![
            // 同一 id 的两种大小写：合计 $1.50 + ¥7.00 = $2.50（按汇率 7.0）
            UsageGroup {
                plugin_tokens: BTreeMap::new(),
                key: UsageGroupKey::Model(identity("example-sonnet")),
                session_plugin: None,
                session_is_child: false,
                session_title: None,
                totals: UsageTotals {
                    requests: 2,
                    tokens: TokenCounts {
                        input: 1_000,
                        cache_read: 200,
                        cache_write_5m: 50,
                        cache_write_1h: 10,
                        output: 300,
                        reasoning: 0,
                    },
                    cost: CurrencyTotals {
                        usd_nano: 1_500_000_000,
                        cny_nano: 0,
                    },
                },
                unpriced_requests: 0,
                last_ts: ts1,
                timed_output: 0,
                timed_duration_ms: 0,
                first_token: FirstTokenStats::default(),
            },
            UsageGroup {
                plugin_tokens: BTreeMap::new(),
                key: UsageGroupKey::Model(identity("EXAMPLE-SONNET")),
                session_plugin: None,
                session_is_child: false,
                session_title: None,
                totals: UsageTotals {
                    requests: 1,
                    tokens: TokenCounts {
                        input: 500,
                        cache_read: 100,
                        cache_write_5m: 0,
                        cache_write_1h: 20,
                        output: 150,
                        reasoning: 0,
                    },
                    cost: CurrencyTotals {
                        usd_nano: 0,
                        cny_nano: 7_000_000_000,
                    },
                },
                unpriced_requests: 0,
                last_ts: ts2,
                timed_output: 0,
                timed_duration_ms: 0,
                first_token: FirstTokenStats::default(),
            },
            // 较高消耗的独立模型：$3.00
            UsageGroup {
                plugin_tokens: BTreeMap::new(),
                key: UsageGroupKey::Model(identity("example-opus")),
                session_plugin: None,
                session_is_child: false,
                session_title: None,
                totals: UsageTotals {
                    requests: 1,
                    tokens: zero_tokens(),
                    cost: CurrencyTotals {
                        usd_nano: 3_000_000_000,
                        cny_nano: 0,
                    },
                },
                unpriced_requests: 0,
                last_ts: ts1,
                timed_output: 0,
                timed_duration_ms: 0,
                first_token: FirstTokenStats::default(),
            },
            // 全未计价模型：排在最后，即便时间最新
            UsageGroup {
                plugin_tokens: BTreeMap::new(),
                key: UsageGroupKey::Model(identity("example-unpriced")),
                session_plugin: None,
                session_is_child: false,
                session_title: None,
                totals: UsageTotals {
                    requests: 4,
                    tokens: zero_tokens(),
                    cost: CurrencyTotals::default(),
                },
                unpriced_requests: 4,
                last_ts: ts3,
                timed_output: 0,
                timed_duration_ms: 0,
                first_token: FirstTokenStats::default(),
            },
        ];

        let merged = merge_and_sort_groups(
            LedgerDimension::Model,
            groups,
            &matcher,
            SettingsCurrency::Usd,
            rates_cny_7(),
        );

        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].display_name, "example-opus");
        assert_eq!(merged[1].display_name, "example-sonnet");
        assert_eq!(merged[2].display_name, "example-unpriced");

        // 验证合并后的计数、时间与原名列表
        let sonnet = &merged[1];
        assert_eq!(sonnet.totals.requests, 3);
        assert_eq!(sonnet.totals.tokens.input, 1_500);
        assert_eq!(sonnet.totals.tokens.cache_read, 300);
        assert_eq!(sonnet.totals.tokens.cache_write_5m, 50);
        assert_eq!(sonnet.totals.tokens.cache_write_1h, 30);
        assert_eq!(sonnet.totals.tokens.output, 450);
        assert_eq!(sonnet.totals.cost.usd_nano, 1_500_000_000);
        assert_eq!(sonnet.totals.cost.cny_nano, 7_000_000_000);
        assert_eq!(sonnet.last_ts, ts2);
        assert_eq!(
            sonnet.target,
            GroupExpandTarget::Models(
                vec![identity("example-sonnet"), identity("EXAMPLE-SONNET"),]
            )
        );

        // 全未计价组实际消耗显示 —
        assert_eq!(
            format_group_cost(
                &merged[2].totals,
                merged[2].unpriced_requests,
                SettingsCurrency::Usd,
                rates_cny_7(),
            ),
            "—"
        );
    }

    fn session_group(session: Option<&str>, title: Option<&str>, ts: &str) -> UsageGroup {
        UsageGroup {
            plugin_tokens: BTreeMap::new(),
            key: UsageGroupKey::Session(session.map(str::to_owned)),
            session_plugin: None,
            session_is_child: false,
            session_title: title.map(str::to_owned),
            totals: UsageTotals {
                requests: 1,
                tokens: zero_tokens(),
                cost: CurrencyTotals {
                    usd_nano: 1,
                    cny_nano: 0,
                },
            },
            unpriced_requests: 0,
            last_ts: ts.parse().unwrap(),
            timed_output: 0,
            timed_duration_ms: 0,
            first_token: FirstTokenStats::default(),
        }
    }

    #[test]
    fn session_groups_show_titles_and_preserve_identifiers() {
        let matcher = PriceMatcher::new(Arc::new(sample_table()));
        let merged = merge_and_sort_groups(
            LedgerDimension::Session,
            vec![
                session_group(
                    Some("session-example-1"),
                    Some("标题"),
                    "2026-12-07T12:00:00Z",
                ),
                session_group(Some("none"), None, "2026-12-07T12:00:00Z"),
                session_group(None, Some("忽略"), "2026-12-07T12:00:00Z"),
            ],
            &matcher,
            SettingsCurrency::Usd,
            None,
        );
        let titled = merged
            .iter()
            .find(|group| group.key == "session:some:session-example-1")
            .unwrap();
        assert_eq!(titled.display_name, "标题");
        assert_eq!(
            titled.target,
            GroupExpandTarget::Session(None, Some("session-example-1".into()))
        );
        let untitled = merged
            .iter()
            .find(|group| group.key == "session:some:none")
            .unwrap();
        assert_eq!(untitled.display_name, "none");
        assert_eq!(
            untitled.target,
            GroupExpandTarget::Session(None, Some("none".into()))
        );
        let unknown = merged
            .iter()
            .find(|group| group.key == "session:none")
            .unwrap();
        assert_eq!(unknown.display_name, crate::tr!("未知会话"));
        assert_eq!(unknown.target, GroupExpandTarget::Session(None, None));
    }

    #[test]
    fn session_order_uses_latest_request_including_unknown_not_cost() {
        let mut older = session_group(Some("old"), None, "2026-12-07T10:00:00Z");
        older.totals.cost.usd_nano = 100_000_000;
        let groups = merge_and_sort_groups(
            LedgerDimension::Session,
            vec![
                older,
                session_group(None, None, "2026-12-07T11:00:00Z"),
                session_group(Some("newest"), None, "2026-12-07T12:00:00Z"),
            ],
            &PriceMatcher::new(Arc::new(sample_table())),
            SettingsCurrency::Usd,
            None,
        );
        assert_eq!(
            groups.iter().map(|g| g.key.as_str()).collect::<Vec<_>>(),
            ["session:some:newest", "session:none", "session:some:old"]
        );
    }

    #[test]
    fn session_groups_merge_using_latest_nonempty_title() {
        let matcher = PriceMatcher::new(Arc::new(sample_table()));
        let merged = merge_and_sort_groups(
            LedgerDimension::Session,
            vec![
                session_group(Some("one"), None, "2026-12-07T13:00:00Z"),
                session_group(Some("one"), Some("标题"), "2026-12-07T10:00:00Z"),
                session_group(Some("two"), Some("较新标题"), "2026-12-07T12:00:00Z"),
                session_group(Some("two"), Some("较旧标题"), "2026-12-07T10:00:00Z"),
                session_group(Some("two"), Some(""), "2026-12-07T14:00:00Z"),
                session_group(Some("two"), Some("最新标题"), "2026-12-07T13:00:00Z"),
            ],
            &matcher,
            SettingsCurrency::Usd,
            None,
        );
        assert_eq!(merged.len(), 2);
        let one = merged
            .iter()
            .find(|group| group.key == "session:some:one")
            .unwrap();
        assert_eq!(one.display_name, "标题");
        assert_eq!(one.totals.requests, 2);
        assert_eq!(one.last_ts, "2026-12-07T13:00:00Z".parse().unwrap());
        let two = merged
            .iter()
            .find(|group| group.key == "session:some:two")
            .unwrap();
        assert_eq!(two.display_name, "最新标题");
        assert_eq!(two.totals.requests, 4);
        assert_eq!(
            two.target,
            GroupExpandTarget::Session(None, Some("two".into()))
        );
    }

    #[test]
    fn group_merge_and_sort_compare_costs_as_integers() {
        // 2^53 与 2^53+1 纳元在双精度浮点下相等
        const LARGE: i64 = 1 << 53;
        let group = |model: &str, usd_nano: i64, last_ts: &str| UsageGroup {
            plugin_tokens: BTreeMap::new(),
            key: UsageGroupKey::Model(identity(model)),
            session_plugin: None,
            session_is_child: false,
            session_title: None,
            totals: UsageTotals {
                requests: 1,
                tokens: zero_tokens(),
                cost: CurrencyTotals {
                    usd_nano,
                    cny_nano: 0,
                },
            },
            unpriced_requests: 0,
            last_ts: last_ts.parse().unwrap(),
            timed_output: 0,
            timed_duration_ms: 0,
            first_token: FirstTokenStats::default(),
        };
        let matcher = PriceMatcher::new(Arc::new(sample_table()));

        let merged = merge_and_sort_groups(
            LedgerDimension::Model,
            vec![
                group("example-newer", LARGE, "2026-12-07T12:00:00Z"),
                group("example-sonnet", LARGE, "2026-12-07T10:00:00Z"),
                group("EXAMPLE-SONNET", 1, "2026-12-07T10:00:00Z"),
            ],
            &matcher,
            SettingsCurrency::Usd,
            rates_cny_7(),
        );

        assert_eq!(merged[0].display_name, "EXAMPLE-SONNET");
        assert_eq!(merged[0].totals.cost.usd_nano, LARGE + 1);
        assert_eq!(merged[1].display_name, "example-newer");

        let rows = vec![group("family-4.1-mini", 1, "2026-12-07T10:00:00Z")];
        let merge = |matcher: &PriceMatcher| {
            merge_and_sort_groups(
                LedgerDimension::Model,
                rows.clone(),
                matcher,
                SettingsCurrency::Usd,
                None,
            )
        };
        assert!(merge(&variant_prices("alias-4-mini"))[0].estimated);
        assert!(!merge(&variant_prices("family-4.1-mini"))[0].estimated);
    }

    #[test]
    fn summary_rows_sort_by_original_amount_when_no_rate_is_known() {
        // 展示币种 CNY、从未取得汇率：USD 分组不能折算，比较键取各币种原值的最大值
        let group = |key: &str, usd_nano: i64, cny_nano: i64, last_ts: &str| MergedUsageGroup {
            estimated: false,
            plugin_tokens: BTreeMap::new(),
            key: key.to_owned(),
            display_name: key.to_owned(),
            target: GroupExpandTarget::Models(vec![identity(key)]),
            totals: UsageTotals {
                requests: 1,
                tokens: zero_tokens(),
                cost: CurrencyTotals { usd_nano, cny_nano },
            },
            unpriced_requests: 0,
            last_ts: last_ts.parse().unwrap(),
            timed_output: 0,
            timed_duration_ms: 0,
            first_token: FirstTokenStats::default(),
        };
        let mut groups = vec![
            // $1.00：不能折算，键为 1.00 美元原值
            group("usd-small", 1_000_000_000, 0, "2026-12-07T12:00:00Z"),
            // $3.00：键为 3.00 美元原值，排在最前
            group("usd-large", 3_000_000_000, 0, "2026-12-07T10:00:00Z"),
            // $1.00 + ¥5.00：键为两种原值的最大值 5.00
            group(
                "mixed",
                1_000_000_000,
                5_000_000_000,
                "2026-12-07T11:00:00Z",
            ),
        ];

        sort_merged_groups(
            LedgerDimension::Model,
            &mut groups,
            SettingsCurrency::Cny,
            None,
        );

        assert_eq!(groups[0].key, "mixed");
        assert_eq!(groups[1].key, "usd-large");
        assert_eq!(groups[2].key, "usd-small");
    }

    #[test]
    fn summary_rows_sort_by_converted_amount_when_rate_is_known() {
        let group = |key: &str, usd_nano: i64, cny_nano: i64| MergedUsageGroup {
            estimated: false,
            plugin_tokens: BTreeMap::new(),
            key: key.to_owned(),
            display_name: key.to_owned(),
            target: GroupExpandTarget::Models(vec![identity(key)]),
            totals: UsageTotals {
                requests: 1,
                tokens: zero_tokens(),
                cost: CurrencyTotals { usd_nano, cny_nano },
            },
            unpriced_requests: 0,
            last_ts: "2026-12-07T12:00:00Z".parse().unwrap(),
            timed_output: 0,
            timed_duration_ms: 0,
            first_token: FirstTokenStats::default(),
        };
        let mut groups = vec![
            // $2.00：折算为展示币种 USD 后仍是 $2.00
            group("usd-two", 2_000_000_000, 0),
            // $1.00 + ¥10.00：按汇率 7.00 折算为 $2.43，排在 $2.00 之前
            group("mixed", 1_000_000_000, 10_000_000_000),
        ];

        sort_merged_groups(
            LedgerDimension::Model,
            &mut groups,
            SettingsCurrency::Usd,
            rates_cny_7(),
        );

        assert_eq!(groups[0].key, "mixed");
        assert_eq!(groups[1].key, "usd-two");
    }

    #[test]
    fn converted_line_appears_only_with_other_currency_and_known_rate() {
        let tz = TimeZone::UTC;
        let priced = Priced {
            status: PricingStatus::Priced,
            price_model: Some("example-sonnet".into()),
            price_from: Some(date(2025, 9, 29).try_into().unwrap()),
            tier: Some(1),
            cost: Some(Money {
                nano: 244_290_000,
                currency: Currency::Usd,
            }),
        };

        // 展示币种与价格表币种相同：不出现折合行
        assert_eq!(
            build_converted_line(&priced, SettingsCurrency::Usd, rates_cny_7(), &tz),
            ""
        );
        // 没有汇率：不显示伪造金额
        assert_eq!(
            build_converted_line(&priced, SettingsCurrency::Cny, None, &tz),
            ""
        );
        // 有汇率且币种不同：折合金额与所用汇率
        assert_eq!(
            build_converted_line(&priced, SettingsCurrency::Cny, rates_cny_7(), &tz),
            "折算金额 ¥1.710030 · 1 USD = 7.00 CNY · 更新于 12-10 00:30"
        );
        // 未计价没有金额：不出现折合行
        let unpriced = Priced {
            status: PricingStatus::UnpricedModel,
            price_model: None,
            price_from: None,
            tier: None,
            cost: None,
        };
        assert_eq!(
            build_converted_line(&unpriced, SettingsCurrency::Cny, rates_cny_7(), &tz),
            ""
        );
    }

    #[test]
    fn duplicate_project_leaf_names_include_parent() {
        let names = build_project_display_names([
            "D:\\work\\alpha\\app",
            "D:\\work\\beta\\app",
            "D:\\work\\gamma\\unique-proj",
        ]);
        assert_eq!(names.get("D:\\work\\alpha\\app").unwrap(), "alpha/app");
        assert_eq!(names.get("D:\\work\\beta\\app").unwrap(), "beta/app");
        assert_eq!(
            names.get("D:\\work\\gamma\\unique-proj").unwrap(),
            "unique-proj"
        );
    }

    fn variant_prices(alias: &str) -> PriceMatcher {
        let json = serde_json::json!({"models":[{
            "id":"family-4-mini","name":"Family","provider":"fictional","match":[alias],
            "basis":"input_only","currency":"USD","source_url":"https://example.com/prices",
            "checked":"2026-01-01","prices":[{"from":"2025-01-01","input":"1","output":"2"}]
        }]});
        PriceMatcher::new(Arc::new(
            pricing::parse_price_table(&json.to_string()).unwrap(),
        ))
    }

    fn priced_example() -> LedgerRow {
        LedgerRow {
            id: 1,
            plugin_id: "example-cli".into(),
            stream_id: "main".into(),
            ts: "2026-12-07T12:00:00Z".parse().unwrap(),
            model: "example-sonnet".into(),
            effort: None,
            provider: Some("example".into()),
            service_tier: ServiceTier::Standard,
            session: Some("sess-1".into()),
            session_title: None,
            session_is_child: false,
            project_id: Some(1),
            project_path: Some("/work/demo".into()),
            subagent: false,
            granularity: Granularity::Request,
            tokens: TokenCounts {
                input: 1_200,
                cache_read: 230_000,
                cache_write_5m: 7_212,
                cache_write_1h: 0,
                output: 2_000,
                reasoning: 0,
            },
            reported_cost: Some(Money {
                nano: 240_000_000,
                currency: Currency::Usd,
            }),
            priced: Priced {
                status: PricingStatus::Priced,
                price_model: Some("example-sonnet".into()),
                price_from: Some(date(2025, 9, 29).try_into().unwrap()),
                tier: Some(1),
                cost: Some(Money {
                    nano: 244_290_000,
                    currency: Currency::Usd,
                }),
            },
            duration_ms: None,
            first_token_ms: None,
        }
    }

    #[test]
    fn estimate_tracks_current_match_and_stored_price() {
        let mut row = priced_example();
        let matcher = PriceMatcher::new(Arc::new(sample_table()));
        assert_eq!(price_model_text(&row, &matcher), "");
        assert_eq!(
            marked_cost("$1".into(), estimated_request(&row, &matcher)),
            "$1"
        );
        row.model = "example-sonnet-20250929".into();
        assert_eq!(price_model_text(&row, &matcher), "example-sonnet");

        let approximate = variant_prices("alias-4-mini");
        row.model = "family-4.1-mini".into();
        assert_eq!(price_model_text(&row, &approximate), "example-sonnet");
        assert!(!estimated_request(&row, &approximate));
        row.priced.price_model = Some("family-4-mini".into());
        assert_eq!(price_model_text(&row, &approximate), "family-4-mini · 估算");
        assert_eq!(
            marked_cost("$1".into(), estimated_request(&row, &approximate)),
            "≈$1"
        );
        let exact = variant_prices(&row.model);
        assert_eq!(price_model_text(&row, &exact), "family-4-mini");
        assert!(!estimated_request(&row, &exact));
        row.priced.status = PricingStatus::UnpricedComponent;
        row.priced.cost = None;
        assert!(!estimated_request(&row, &approximate));
    }

    #[test]
    fn formula_matches_pricing_example() {
        let table = sample_table();
        let matcher = PriceMatcher::new(Arc::new(table.clone()));
        let row = priced_example();
        let formula =
            build_formula_with_policy(&row, &table, &matcher, &pricing::PricingPolicy::default());
        assert_eq!(formula.tier_line, "238,412 > 200,000 → 整单按第 2 档计价");
        assert_eq!(formula.lines.len(), 4);
        assert_eq!(formula.total_text, "$0.244290");
        assert_eq!(format_detail_tier(&row), "第 2 档");
    }

    #[test]
    fn summarize_model_efforts_merges_ranks_and_breaks_ties() {
        let ts = |s: &str| s.parse::<Timestamp>().unwrap();
        let entry = |model: &str, effort: &str, tokens: u64, t: &str| ModelEffort {
            identity: identity(model),
            effort: effort.into(),
            tokens,
            last_ts: ts(t),
            first_token: FirstTokenStats::default(),
        };
        let models = vec![identity("m-a"), identity("m-b")];

        assert_eq!(
            summarize_model_efforts(&models, &[]),
            ("—".into(), "".into())
        );

        let single = [entry("m-a", "high", 1200, "2026-12-07T10:00:00Z")];
        assert_eq!(
            summarize_model_efforts(&models, &single),
            ("high".into(), "".into())
        );

        let merged = [
            entry("m-a", "medium", 4000, "2026-12-07T10:00:00Z"),
            entry("m-b", "high", 3000, "2026-12-07T11:00:00Z"),
            entry("m-a", "high", 2000, "2026-12-07T09:00:00Z"),
            entry("m-b", "low", 1000, "2026-12-07T08:00:00Z"),
            entry("other", "xhigh", 99999, "2026-12-07T12:00:00Z"),
        ];
        assert_eq!(
            summarize_model_efforts(&models, &merged),
            (
                "high +2".into(),
                "high · 5,000\nmedium · 4,000\nlow · 1,000".into()
            )
        );

        let mut timed = merged.clone();
        timed[1].first_token = FirstTokenStats {
            timed_first_token_ms: 200,
            first_token_requests: 1,
            plugin_ids: ["estimated".into()].into(),
        };
        timed[2].first_token = FirstTokenStats {
            timed_first_token_ms: 100,
            first_token_requests: 2,
            plugin_ids: ["direct".into()].into(),
        };
        let (_, _, tips) =
            super::summarize_model_efforts(&models, &index_model_efforts(timed.to_vec()), |id| {
                id == "estimated"
            });
        assert_eq!(
            tips,
            "high · 5,000 · 约100 ms\nmedium · 4,000 · —\nlow · 1,000 · —"
        );

        // 同量取最近使用，再同时间按名称升序
        let tie_ts = [
            entry("m-a", "alpha", 500, "2026-12-07T10:00:00Z"),
            entry("m-a", "beta", 500, "2026-12-07T11:00:00Z"),
        ];
        assert_eq!(
            summarize_model_efforts(&models, &tie_ts),
            ("beta +1".into(), "beta · 500\nalpha · 500".into())
        );

        let tie_name = [
            entry("m-a", "medium", 500, "2026-12-07T10:00:00Z"),
            entry("m-a", "high", 500, "2026-12-07T10:00:00Z"),
        ];
        assert_eq!(
            summarize_model_efforts(&models, &tie_name),
            ("high +1".into(), "high · 500\nmedium · 500".into())
        );
    }

    #[test]
    fn speed_format_boundaries_and_missing_values() {
        assert_eq!(format_speed_value(None), ("—".to_owned(), ""));
        assert_eq!(format_speed_value(Some(9.94)), ("9.9".to_owned(), "tok/s"));
        assert_eq!(format_speed_value(Some(9.95)), ("10".to_owned(), "tok/s"));
        assert_eq!(format_speed_value(Some(10.0)), ("10".to_owned(), "tok/s"));
        assert_eq!(format_speed_value(Some(10.4)), ("10".to_owned(), "tok/s"));
        assert_eq!(format_speed_value(Some(10.5)), ("11".to_owned(), "tok/s"));
        assert_eq!(format_speed_value(Some(152.3)), ("152".to_owned(), "tok/s"));
        assert_eq!(format_speed(0, Some(1_000)), ("—".to_owned(), ""));
        assert_eq!(format_speed(100, None), ("—".to_owned(), ""));
        assert_eq!(format_speed(100, Some(0)), ("—".to_owned(), ""));
        assert_eq!(format_speed(995, Some(100_000)), ("10".to_owned(), "tok/s"));
        assert_eq!(format_speed(304, Some(2_000)), ("152".to_owned(), "tok/s"));
    }

    #[test]
    fn first_token_format_handles_ms_seconds_and_missing() {
        assert_eq!(format_first_token_ms(None, true), "—");
        assert_eq!(format_first_token_ms(Some(0), true), "约0 ms");
        assert_eq!(format_first_token(2099, 2, false), ("1.0".into(), "s"));
        assert_eq!(format_first_token_ms(None, false), "—");
        assert_eq!(format_first_token_ms(Some(0), false), "0 ms");
        assert_eq!(format_first_token_ms(Some(850), false), "850 ms");
        assert_eq!(format_first_token_ms(Some(999), false), "999 ms");
        assert_eq!(format_first_token_ms(Some(1_000), false), "1.0 s");
        assert_eq!(format_first_token_ms(Some(1_800), false), "1.8 s");
        assert_eq!(format_first_token_ms(Some(1_850), false), "1.9 s");
    }
}
