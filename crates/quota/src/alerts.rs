use std::{collections::HashSet, fmt::Display};

use jiff::Timestamp;
use model::{Currency, Decimal, DecimalError, QuotaReport, Unit, WriteRequest};

/// 窗口提醒正文的原文：`{}` 依次为窗口名与已用百分比。
pub const WINDOW_ALERT: &str = "{} 已用 {}%";
/// 余额提醒正文的原文：`{}` 依次为币种与阈值。
pub const BALANCE_ALERT: &str = "{} 余额低于 {}";
/// 提醒文字的全部原文模板，供语言插件的词条覆盖比对（plugin-spec.md §13）。
pub const ALERT_TEMPLATES: &[&str] = &[WINDOW_ALERT, BALANCE_ALERT];

/// 按原文整串查找当前界面语言的词条并替换占位符（plugin-spec.md §13），由调用方提供。
pub type Translate<'a> = dyn Fn(&str, &[&dyn Display]) -> String + 'a;

/// 已发送提醒的查询键（账户由调用方限定）。
pub type AlertRecord = (String, String, i64);

#[derive(Debug, PartialEq, Eq)]
pub struct AlertNotification {
    pub title: String,
    pub body: String,
}

#[derive(Default)]
pub struct AlertDecision {
    pub notifications: Vec<AlertNotification>,
    pub set: Vec<WriteRequest>,
    pub clear: Vec<WriteRequest>,
}

/// 判定本次报告应发送的提醒与对应的写入请求。余额阈值使用设置中的原文。
#[allow(clippy::too_many_arguments)]
pub fn evaluate_alerts(
    account_id: i64,
    account_name: &str,
    report: &QuotaReport,
    window_thresholds: &[u64],
    balance_thresholds: &[(Currency, &str)],
    sent: &HashSet<AlertRecord>,
    now: Timestamp,
    translate: &Translate<'_>,
) -> Result<AlertDecision, DecimalError> {
    let mut decision = AlertDecision::default();
    let mut sent = sent.clone();
    let mut clear = |item: &String, threshold: &String, period| {
        decision.clear.push(WriteRequest::AlertClear {
            account_id,
            item: item.clone(),
            threshold: threshold.clone(),
            period,
        });
        false
    };
    let now_ms = now.as_millisecond();
    sent.retain(|(item, threshold, period)| {
        *period == 0 || *period > now_ms || clear(item, threshold, *period)
    });

    let mut evaluate = |key: AlertRecord, reached: bool| -> bool {
        let (item, threshold, period) = &key;
        if !reached {
            sent.retain(|(old_item, old_threshold, old_period)| {
                old_item != item
                    || old_threshold != threshold
                    || (*old_period != 0 && old_period == period)
                    || clear(old_item, old_threshold, *old_period)
            });
            false
        } else if !sent
            .iter()
            .any(|(old_item, old_threshold, _)| old_item == item && old_threshold == threshold)
        {
            decision.set.push(WriteRequest::AlertSet {
                account_id,
                item: item.clone(),
                threshold: threshold.clone(),
                period: *period,
            });
            sent.insert(key);
            true
        } else {
            false
        }
    };

    for window in &report.windows {
        let period = window.resets_at.map_or(0, |time| time.as_millisecond());
        let mut notify = false;
        for &threshold in window_thresholds {
            // 整数百分比换算成百万分比时无需舍入。
            let reached = u128::from(window.used_ppm) >= u128::from(threshold) * 10_000;
            notify |= evaluate((window.id.clone(), threshold.to_string(), period), reached);
        }
        if notify {
            // 窗口名是清单中的显示文字，同样按原文整串查找。
            let label = translate(window.label.as_deref().unwrap_or(&window.id), &[]);
            let label = match &window.group {
                Some(group) => format!("{group} · {label}"),
                None => label,
            };
            decision.notifications.push(AlertNotification {
                title: translate(account_name, &[]),
                body: translate(WINDOW_ALERT, &[&label, &(window.used_ppm / 10_000)]),
            });
        }
    }

    for &(currency, threshold) in balance_thresholds {
        let amount: Decimal = threshold.parse()?;
        let code = match currency {
            Currency::Usd => "USD",
            Currency::Cny => "CNY",
        };
        for balance in report
            .balances
            .iter()
            .filter(|b| b.unit == Unit::Money(currency))
        {
            if evaluate(
                (format!("balance:{}", balance.id), threshold.into(), 0),
                balance.amount <= amount,
            ) {
                decision.notifications.push(AlertNotification {
                    title: translate(account_name, &[]),
                    body: translate(BALANCE_ALERT, &[&code, &threshold]),
                });
            }
        }
    }
    Ok(decision)
}
