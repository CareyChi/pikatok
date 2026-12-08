//! 账本视图的纯格式化与计价算式构造（ui.md §4.3、§5；pricing.md §1、§5、§6）。
//!
//! 全部金额运算使用整数，不引入浮点误差；未计价记录不显示 0 金额。

use std::collections::{BTreeMap, HashMap};

use jiff::{Timestamp, tz::TimeZone};
use model::{Currency, Money, Priced, PricingStatus, ServiceTier, TokenCounts, UsageRecord};
use pricing::{Basis, PriceGroup, PriceMatcher, PriceModel, PriceTable};
use store::{CurrencyTotals, LedgerRow, UsageTotals};

use crate::bridge::main_window::{format_currency_totals, format_nano_money};

/// 没有“按配置倍率”金额时的占位（pricing.md §7：未知配置或未计价）。
const NO_MULTIPLIED_TEXT: &str = "—";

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
    pub basis_line: String,
    pub tier_line: String,
    pub lines: Vec<FormulaLineData>,
    pub total_text: String,
    pub source_text: String,
    pub unpriced_reason: String,
}

/// 计价状态固定短语（ui.md §5；pricing.md §6）。
pub fn pricing_status_phrase(status: PricingStatus) -> String {
    match status {
        PricingStatus::Priced => crate::tr!("已计价"),
        PricingStatus::UnpricedModel => crate::tr!("未定价"),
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

/// 格式化请求表的费用列。返回 `(显示文本, 是否未计价)`；未计价绝不显示 0。
pub fn format_row_cost(priced: &Priced) -> (String, bool) {
    match (priced.status, priced.cost) {
        (PricingStatus::Priced, Some(money)) => (
            format_nano_money(i128::from(money.nano), money.currency, false),
            false,
        ),
        (status, _) => (pricing_status_phrase(status), true),
    }
}

/// 格式化自报费用（6 位小数，与算式结果对齐比较）。
pub fn format_reported_cost(money: Money) -> String {
    format_nano_money_six(money.nano, money.currency)
}

/// 格式化按会话行的费用列。若全部请求未计价，返回状态短语且不显示 0。
pub fn format_session_cost(
    totals: &UsageTotals,
    unpriced_requests: u64,
    display_currency: Currency,
    usd_cny_nano: i128,
) -> (String, bool) {
    if totals.requests > 0 && unpriced_requests >= totals.requests {
        return (pricing_status_phrase(PricingStatus::UnpricedModel), true);
    }
    let cost_text = format_currency_totals(
        i128::from(totals.cost.usd_nano),
        i128::from(totals.cost.cny_nano),
        display_currency,
        usd_cny_nano,
    );
    if unpriced_requests > 0 {
        (
            crate::tr!("{} · {} 未计价", cost_text, unpriced_requests),
            false,
        )
    } else {
        (cost_text, false)
    }
}

/// 格式化请求的“按配置倍率”列，币种与格式同费用列。
pub fn format_row_multiplied(multiplied: Option<Money>) -> String {
    match multiplied {
        Some(money) => format_nano_money(i128::from(money.nano), money.currency, false),
        None => NO_MULTIPLIED_TEXT.to_owned(),
    }
}

/// 格式化按会话行的“按配置倍率”列：只合计有倍率金额的请求，一条都没有时显示占位。
pub fn format_session_multiplied(
    multiplied: CurrencyTotals,
    without_multiplier: u64,
    requests: u64,
    display_currency: Currency,
    usd_cny_nano: i128,
) -> String {
    if without_multiplier >= requests {
        return NO_MULTIPLIED_TEXT.to_owned();
    }
    format_currency_totals(
        i128::from(multiplied.usd_nano),
        i128::from(multiplied.cny_nano),
        display_currency,
        usd_cny_nano,
    )
}

/// 计算总 token 数（与范围尺一致，不重复计入 `reasoning`；`output` 已含推理 token，见 pricing.md §2）。
pub fn total_tokens_for_display(tokens: &TokenCounts) -> u64 {
    tokens
        .input
        .saturating_add(tokens.cache_read)
        .saturating_add(tokens.cache_write_5m)
        .saturating_add(tokens.cache_write_1h)
        .saturating_add(tokens.output)
}

/// 格式化时间：返回 `(表格短显示, 绝对时间)`。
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
        format!(
            "{:02}-{:02} {:02}:{:02}",
            zoned.month(),
            zoned.day(),
            zoned.hour(),
            zoned.minute()
        )
    } else {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            zoned.year(),
            zoned.month(),
            zoned.day(),
            zoned.hour(),
            zoned.minute()
        )
    };
    (short, absolute)
}

/// 格式化会话时长。
pub fn format_duration(started_at: Timestamp, ended_at: Timestamp) -> String {
    let secs = (ended_at.as_second() - started_at.as_second()).max(0);
    if secs < 60 {
        return crate::tr!("<1 分钟");
    }
    let mins = secs / 60;
    if mins < 60 {
        return crate::tr!("{} 分钟", mins);
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    if rem_mins == 0 {
        crate::tr!("{} 小时", hours)
    } else {
        crate::tr!("{} 小时 {} 分", hours, rem_mins)
    }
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

/// 格式化档位徽标文字：第 1 档（`tier == 0`）留空，第 2 档起显示如 `T2 >200K`（ui.md §4.3）。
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

fn ledger_row_to_usage_record(row: &LedgerRow) -> UsageRecord {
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
        cwd: row.project_path.clone(),
        subagent: row.subagent,
        granularity: row.granularity,
        tokens: row.tokens.clone(),
        reported_cost: row.reported_cost,
    }
}

fn format_source_url(url: &str) -> &str {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .unwrap_or(url)
}

fn field_display_label(field: &str) -> String {
    match field {
        "input" => crate::tr!("输入"),
        "cache_read" => crate::tr!("缓存读"),
        "cache_write_5m" => crate::tr!("缓存写 5m"),
        "cache_write_1h" => crate::tr!("缓存写 1h"),
        "output" => crate::tr!("输出"),
        _ => crate::tr!("其他"),
    }
}

/// 构造详情抽屉的费用算式或未计价说明（ui.md §4.3）。
pub fn build_formula(
    row: &LedgerRow,
    table: &PriceTable,
    matcher: &PriceMatcher,
) -> FormulaDisplay {
    let record = ledger_row_to_usage_record(row);
    let explanation = pricing::explain(&record, matcher);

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
                let date = row.ts.to_zoned(TimeZone::UTC).date();
                model
                    .groups
                    .iter()
                    .filter(|g| g.service_tier == row.service_tier && g.from <= date)
                    .max_by_key(|g| g.from)
            })
        });

    if row.priced.status != PricingStatus::Priced {
        let name = matched_model.map_or(row.model.as_str(), |model| model.name.as_str());
        let unpriced_reason = build_unpriced_reason(row, name, explanation.tier_rule.as_deref());
        let source_text = matched_model
            .map(|m| {
                crate::tr!(
                    "价格来源 {} · 核对于 {}",
                    format_source_url(&m.source_url),
                    m.checked
                )
            })
            .unwrap_or_default();
        return FormulaDisplay {
            basis_line: String::new(),
            tier_line: String::new(),
            lines: Vec::new(),
            total_text: String::new(),
            source_text,
            unpriced_reason,
        };
    }

    let currency = row
        .priced
        .cost
        .map(|m| m.currency)
        .or_else(|| matched_model.map(|m| m.currency))
        .unwrap_or(Currency::Usd);

    let basis_line = match matched_model {
        Some(model) => format_basis_line(model.basis, &row.tokens),
        None => String::new(),
    };

    let tier_line = match (row.priced.tier, matched_model, matched_group) {
        (Some(tier_idx), Some(model), Some(group)) => {
            format_tier_decision_line(usize::from(tier_idx), model.basis, group, &row.tokens)
        }
        (Some(tier_idx), _, _) => crate::tr!("第 {} 档", usize::from(tier_idx) + 1),
        _ => String::new(),
    };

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
                .unwrap_or_else(|| "—".to_owned()),
            amount: line
                .amount_nano
                .map(|nano| format_nano_money_six(nano, currency))
                .unwrap_or_else(|| "—".to_owned()),
        })
        .collect();

    let total_text = row
        .priced
        .cost
        .map(|money| format_nano_money_six(money.nano, money.currency))
        .unwrap_or_default();

    let source_text = matched_model
        .map(|m| {
            crate::tr!(
                "价格来源 {} · 核对于 {}",
                format_source_url(&m.source_url),
                m.checked
            )
        })
        .unwrap_or_default();

    FormulaDisplay {
        basis_line,
        tier_line,
        lines,
        total_text,
        source_text,
        unpriced_reason: String::new(),
    }
}

fn format_basis_line(basis: Basis, tokens: &TokenCounts) -> String {
    match basis {
        Basis::InputOnly => crate::tr!(
            "计档量 {} = 输入 {}",
            format_u64_commas(tokens.input),
            format_u64_commas(tokens.input)
        ),
        Basis::PromptTotal => {
            let cache_write = tokens.cache_write_5m.saturating_add(tokens.cache_write_1h);
            let total = tokens
                .input
                .saturating_add(tokens.cache_read)
                .saturating_add(cache_write);
            let mut parts = Vec::new();
            if tokens.input > 0 {
                parts.push(crate::tr!("输入 {}", format_u64_commas(tokens.input)));
            }
            if tokens.cache_read > 0 {
                parts.push(crate::tr!(
                    "缓存读 {}",
                    format_u64_commas(tokens.cache_read)
                ));
            }
            if cache_write > 0 {
                parts.push(crate::tr!("缓存写 {}", format_u64_commas(cache_write)));
            }
            if parts.is_empty() {
                crate::tr!("计档量 {}", format_u64_commas(total))
            } else {
                crate::tr!(
                    "计档量 {} = {}",
                    format_u64_commas(total),
                    parts.join(" + ")
                )
            }
        }
    }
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
                    "{} > {} → 第 {} 档",
                    format_u64_commas(basis_val),
                    format_u64_commas(prev_max),
                    tier_num
                );
            }
        } else if let Some(prev_out) = prev.output_max {
            return crate::tr!(
                "输出 {} > {} → 第 {} 档",
                format_u64_commas(tokens.output),
                format_u64_commas(prev_out),
                tier_num
            );
        }
    }
    crate::tr!("第 {} 档", tier_num)
}

/// `name` 是命中价格条目的展示名称。
fn build_unpriced_reason(row: &LedgerRow, name: &str, explain_rule: Option<&str>) -> String {
    match row.priced.status {
        PricingStatus::UnpricedModel => crate::tr!("价格表中未找到模型「{}」", row.model),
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
    use jiff::civil::date;
    use model::Granularity;

    use super::*;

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
    fn unpriced_row_never_formats_as_zero() {
        for status in [
            PricingStatus::UnpricedModel,
            PricingStatus::UnpricedVariant,
            PricingStatus::UnpricedComponent,
            PricingStatus::TierUnmatched,
            PricingStatus::TierUnknown,
        ] {
            let priced = Priced {
                status,
                price_model: None,
                price_from: None,
                tier: None,
                cost: None,
            };
            let (text, is_unpriced) = format_row_cost(&priced);
            assert!(is_unpriced);
            assert!(!text.contains('0'));
            assert!(!text.is_empty());
        }
    }

    #[test]
    fn session_multiplied_distinguishes_missing_from_zero() {
        let zero = CurrencyTotals::default();
        let rate = 7_000_000_000;
        assert_eq!(
            format_session_multiplied(zero, 3, 3, Currency::Usd, rate),
            "—"
        );
        // 倍率为 0 的请求有金额，显示 0 而不是占位
        assert_eq!(
            format_session_multiplied(zero, 2, 3, Currency::Usd, rate),
            "$0.00"
        );
        let mixed = CurrencyTotals {
            usd_nano: 1_000_000_000,
            cny_nano: 7_000_000_000,
        };
        assert_eq!(
            format_session_multiplied(mixed, 0, 2, Currency::Usd, rate),
            "$2.00≈"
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

    #[test]
    fn formula_matches_pricing_example() {
        let table = pricing::parse_price_table(
            r#"{"models": [{
  "id": "example-sonnet",
  "name": "Example Sonnet",
  "match": ["example-sonnet"],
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
        .unwrap();
        let matcher = PriceMatcher::new(std::sync::Arc::new(table.clone()));
        let row = LedgerRow {
            id: 1,
            plugin_id: "example-cli".into(),
            stream_id: "main".into(),
            ts: "2026-12-07T12:00:00Z".parse().unwrap(),
            model: "example-sonnet".into(),
            provider: Some("example".into()),
            service_tier: ServiceTier::Standard,
            session: Some("sess-1".into()),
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
                price_from: Some(date(2025, 9, 29)),
                tier: Some(1),
                cost: Some(Money {
                    nano: 244_290_000,
                    currency: Currency::Usd,
                }),
            },
        };

        assert_eq!(format_tier_badge(&row, Some(&table)), "T2 >200K");

        let formula = build_formula(&row, &table, &matcher);
        assert_eq!(
            formula.basis_line,
            "计档量 238,412 = 输入 1,200 + 缓存读 230,000 + 缓存写 7,212"
        );
        assert_eq!(formula.tier_line, "238,412 > 200,000 → 第 2 档");
        assert_eq!(formula.lines.len(), 4);
        assert_eq!(formula.lines[0].amount, "$0.007200");
        assert_eq!(formula.lines[1].amount, "$0.138000");
        assert_eq!(formula.lines[2].amount, "$0.054090");
        assert_eq!(formula.lines[3].amount, "$0.045000");
        assert_eq!(formula.total_text, "$0.244290");
        assert_eq!(
            formula.source_text,
            "价格来源 example.com/pricing · 核对于 2026-12-07"
        );
    }
}
