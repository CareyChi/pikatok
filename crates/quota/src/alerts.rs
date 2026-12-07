use std::collections::HashSet;

use jiff::Timestamp;
use model::{Currency, Decimal, DecimalError, QuotaReport, Unit, WriteRequest};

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
pub fn evaluate_alerts(
    account_id: i64,
    account_name: &str,
    report: &QuotaReport,
    window_thresholds: &[u64],
    balance_thresholds: &[(Currency, &str)],
    sent: &HashSet<AlertRecord>,
    now: Timestamp,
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

    let mut evaluate = |key: AlertRecord, reached: bool, body| {
        let (item, threshold, period) = &key;
        if !reached {
            sent.retain(|(old_item, old_threshold, old_period)| {
                old_item != item
                    || old_threshold != threshold
                    || (*old_period != 0 && old_period == period)
                    || clear(old_item, old_threshold, *old_period)
            });
        } else if !sent
            .iter()
            .any(|(old_item, old_threshold, _)| old_item == item && old_threshold == threshold)
        {
            decision.notifications.push(AlertNotification {
                title: account_name.into(),
                body,
            });
            decision.set.push(WriteRequest::AlertSet {
                account_id,
                item: item.clone(),
                threshold: threshold.clone(),
                period: *period,
            });
            sent.insert(key);
        }
    };

    for window in &report.windows {
        let period = window.resets_at.map_or(0, |time| time.as_millisecond());
        let label = window.label.as_deref().unwrap_or(&window.id);
        for &threshold in window_thresholds {
            // 整数百分比换算成百万分比时无需舍入。
            let reached = u128::from(window.used_ppm) >= u128::from(threshold) * 10_000;
            evaluate(
                (window.id.clone(), threshold.to_string(), period),
                reached,
                format!("{label} 已用 {}%", window.used_ppm / 10_000),
            );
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
            evaluate(
                (format!("balance:{}", balance.id), threshold.into(), 0),
                balance.amount <= amount,
                format!("{code} 余额低于 {threshold}"),
            );
        }
    }
    Ok(decision)
}
