use std::{collections::HashSet, fmt::Display};

use jiff::Timestamp;
use model::{Balance, Currency, QuotaReport, QuotaWindow, Unit, WriteRequest};
use quota::{AlertDecision, AlertNotification, AlertRecord, evaluate_alerts};

/// 内置中文的词条查找：没有词条，按出现顺序把 `{}` 换成参数。
fn builtin(source: &str, args: &[&dyn Display]) -> String {
    let mut out = String::new();
    let mut rest = source;
    let mut args = args.iter();
    while let Some(open) = rest.find("{}") {
        out.push_str(&rest[..open]);
        if let Some(arg) = args.next() {
            out.push_str(&arg.to_string());
        }
        rest = &rest[open + 2..];
    }
    out.push_str(rest);
    out
}

fn ts(ms: i64) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap()
}

fn report(used_ppm: u32, reset_ms: Option<i64>, balance: &str) -> QuotaReport {
    QuotaReport {
        plan: None,
        windows: vec![QuotaWindow {
            group: None,
            id: "weekly".into(),
            label: None,
            used_ppm,
            used: None,
            limit: None,
            unit: Unit::Percent,
            window_minutes: None,
            resets_at: reset_ms.map(ts),
        }],
        balances: vec![Balance {
            id: "credits".into(),
            label: None,
            amount: balance.parse().unwrap(),
            total: None,
            unit: Unit::Money(Currency::Usd),
        }],
        fetched_at: Timestamp::UNIX_EPOCH,
    }
}

fn apply(sent: &mut HashSet<AlertRecord>, decision: &AlertDecision) {
    for request in &decision.clear {
        let WriteRequest::AlertClear {
            account_id: 42,
            item,
            threshold,
            period,
        } = request
        else {
            panic!("预期为账户 42 的提醒删除请求");
        };
        assert!(sent.remove(&(item.clone(), threshold.clone(), *period)));
    }
    for request in &decision.set {
        let WriteRequest::AlertSet {
            account_id: 42,
            item,
            threshold,
            period,
        } = request
        else {
            panic!("预期为账户 42 的提醒写入请求");
        };
        assert!(sent.insert((item.clone(), threshold.clone(), *period)));
    }
}

#[test]
fn grouped_windows_notify_with_distinct_names_and_rearm_independently() {
    let mut report = report(800_000, None, "10");
    report.windows[0].id = "north-week".into();
    report.windows[0].group = Some("北组".into());
    report.windows[0].label = Some("每周".into());
    let mut south = report.windows[0].clone();
    south.id = "south-week".into();
    south.group = Some("南组".into());
    report.windows.push(south);

    let evaluate = |report: &QuotaReport, sent: &HashSet<AlertRecord>| {
        evaluate_alerts(42, "示例账户", report, &[80], &[], sent, ts(10), &builtin).unwrap()
    };
    let mut sent = HashSet::new();
    let first = evaluate(&report, &sent);
    assert_eq!(
        first
            .notifications
            .iter()
            .map(|n| n.body.as_str())
            .collect::<Vec<_>>(),
        ["北组 · 每周 已用 80%", "南组 · 每周 已用 80%"]
    );
    apply(&mut sent, &first);
    assert_eq!(
        sent,
        HashSet::from([
            ("north-week".into(), "80".into(), 0),
            ("south-week".into(), "80".into(), 0),
        ])
    );
    report.windows[0].used_ppm = 790_000;
    let drop = evaluate(&report, &sent);
    assert!(drop.notifications.is_empty());
    apply(&mut sent, &drop);
    assert_eq!(sent, HashSet::from([("south-week".into(), "80".into(), 0)]));
    report.windows[0].used_ppm = 800_000;
    let again = evaluate(&report, &sent);
    assert_eq!(again.notifications.len(), 1);
    assert_eq!(again.notifications[0].body, "北组 · 每周 已用 80%");
}

#[test]
fn reset_time_drift_does_not_duplicate_notifications() {
    let mut report = report(800_000, Some(100_000), "10");
    report.windows[0].label = Some("5h".into());
    let mut sent = HashSet::new();

    let first = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(50_000),
        &builtin,
    )
    .unwrap();
    assert_eq!(
        first.notifications,
        vec![AlertNotification {
            title: "示例账户".into(),
            body: "5h 已用 80%".into(),
        }]
    );
    apply(&mut sent, &first);
    assert_eq!(
        sent,
        HashSet::from([("weekly".into(), "80".into(), 100_000)])
    );

    for drifted in [103_000, 97_000] {
        report.windows[0].resets_at = Some(ts(drifted));
        let repeat = evaluate_alerts(
            42,
            "示例账户",
            &report,
            &[80],
            &[],
            &sent,
            ts(60_000),
            &builtin,
        )
        .unwrap();
        assert!(repeat.notifications.is_empty());
        assert!(repeat.set.is_empty());
        assert!(repeat.clear.is_empty());
    }
}

#[test]
fn expired_record_clears_and_notifies_again() {
    let mut report = report(850_000, Some(100_000), "10");
    let mut sent = HashSet::new();

    let first = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(50_000),
        &builtin,
    )
    .unwrap();
    assert_eq!(
        first.notifications,
        vec![AlertNotification {
            title: "示例账户".into(),
            body: "weekly 已用 85%".into(),
        }]
    );
    apply(&mut sent, &first);

    report.windows[0].resets_at = Some(ts(200_000));
    let expired = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(100_000),
        &builtin,
    )
    .unwrap();
    assert_eq!(expired.clear.len(), 1);
    assert_eq!(expired.notifications.len(), 1);
    apply(&mut sent, &expired);
    assert_eq!(
        sent,
        HashSet::from([("weekly".into(), "80".into(), 200_000)])
    );

    report.windows[0].used_ppm = 100_000;
    let recovered = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(200_000),
        &builtin,
    )
    .unwrap();
    assert!(recovered.notifications.is_empty());
    assert!(recovered.set.is_empty());
    assert_eq!(recovered.clear.len(), 1);
    apply(&mut sent, &recovered);
    assert!(sent.is_empty());
}

#[test]
fn early_window_reset_rearms_after_drop_with_new_reset_time() {
    let mut report = report(800_000, Some(100_000), "10");
    let mut sent = HashSet::new();

    let first = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(50_000),
        &builtin,
    )
    .unwrap();
    assert_eq!(first.notifications.len(), 1);
    apply(&mut sent, &first);

    // 同周期内回落但 resets_at 未变，不清除记录。
    report.windows[0].used_ppm = 799_999;
    let same_period_drop = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(60_000),
        &builtin,
    )
    .unwrap();
    assert!(same_period_drop.clear.is_empty());
    assert!(same_period_drop.notifications.is_empty());

    // 提前重置：用量回落且 resets_at 变化，清除旧记录。
    report.windows[0].resets_at = Some(ts(180_000));
    let early_reset = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(70_000),
        &builtin,
    )
    .unwrap();
    assert!(early_reset.notifications.is_empty());
    assert_eq!(early_reset.clear.len(), 1);
    apply(&mut sent, &early_reset);
    assert!(sent.is_empty());

    // 新周期再次达到阈值时重新通知。
    report.windows[0].used_ppm = 800_000;
    let next = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80],
        &[],
        &sent,
        ts(80_000),
        &builtin,
    )
    .unwrap();
    assert_eq!(next.notifications.len(), 1);
    apply(&mut sent, &next);
    assert_eq!(
        sent,
        HashSet::from([("weekly".into(), "80".into(), 180_000)])
    );
}

#[test]
fn untimed_window_and_balance_rearm_after_recovery() {
    let mut report = report(950_000, None, "5");
    let thresholds = [(Currency::Usd, "5.00")];
    let mut sent = HashSet::new();

    let first = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[95],
        &thresholds,
        &sent,
        ts(10),
        &builtin,
    )
    .unwrap();
    assert_eq!(
        first.notifications,
        vec![
            AlertNotification {
                title: "示例账户".into(),
                body: "weekly 已用 95%".into(),
            },
            AlertNotification {
                title: "示例账户".into(),
                body: "USD 余额低于 5.00".into(),
            },
        ]
    );
    apply(&mut sent, &first);
    assert_eq!(
        sent,
        HashSet::from([
            ("weekly".into(), "95".into(), 0),
            ("balance:credits".into(), "5.00".into(), 0),
        ])
    );

    let repeat = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[95],
        &thresholds,
        &sent,
        ts(20),
        &builtin,
    )
    .unwrap();
    assert!(repeat.notifications.is_empty());
    assert!(repeat.clear.is_empty());

    report.windows[0].used_ppm = 949_999;
    report.balances[0].amount = "5.000000001".parse().unwrap();
    let recovered = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[95],
        &thresholds,
        &sent,
        ts(30),
        &builtin,
    )
    .unwrap();
    assert!(recovered.notifications.is_empty());
    assert_eq!(recovered.clear.len(), 2);
    apply(&mut sent, &recovered);
    assert!(sent.is_empty());

    report.windows[0].used_ppm = 950_000;
    report.balances[0].amount = "4.999999999".parse().unwrap();
    let again = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[95],
        &thresholds,
        &sent,
        ts(40),
        &builtin,
    )
    .unwrap();
    assert_eq!(again.notifications.len(), 2);
}

#[test]
fn multiple_thresholds_notify_once_each_and_ignore_other_currencies() {
    let report = report(960_000, None, "4");
    let mut sent = HashSet::new();
    let result = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80, 95, 95, u64::MAX],
        &[
            (Currency::Usd, "5"),
            (Currency::Usd, "5"),
            (Currency::Cny, "10"),
        ],
        &sent,
        ts(10),
        &builtin,
    )
    .unwrap();
    assert_eq!(result.notifications.len(), 2);
    apply(&mut sent, &result);
    assert_eq!(
        sent,
        HashSet::from([
            ("weekly".into(), "80".into(), 0),
            ("weekly".into(), "95".into(), 0),
            ("balance:credits".into(), "5".into(), 0),
        ])
    );
}

#[test]
fn crossing_multiple_window_thresholds_notifies_once_and_records_all() {
    let mut report = report(960_000, None, "10");
    let mut sent = HashSet::new();

    // 首次评估已用 96%，同时越过 80 与 95：只发一条通知，两个阈值都写入记录。
    let first = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80, 95],
        &[],
        &sent,
        ts(10),
        &builtin,
    )
    .unwrap();
    assert_eq!(
        first.notifications,
        vec![AlertNotification {
            title: "示例账户".into(),
            body: "weekly 已用 96%".into(),
        }]
    );
    assert_eq!(first.set.len(), 2);
    apply(&mut sent, &first);
    assert_eq!(
        sent,
        HashSet::from([
            ("weekly".into(), "80".into(), 0),
            ("weekly".into(), "95".into(), 0),
        ])
    );

    // 回落到 85%（低于 95、高于 80）：95 清除重新生效，80 保留。
    report.windows[0].used_ppm = 850_000;
    let dropped = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80, 95],
        &[],
        &sent,
        ts(20),
        &builtin,
    )
    .unwrap();
    assert!(dropped.notifications.is_empty());
    assert!(dropped.set.is_empty());
    assert_eq!(dropped.clear.len(), 1);
    apply(&mut sent, &dropped);
    assert_eq!(sent, HashSet::from([("weekly".into(), "80".into(), 0)]));

    // 再升到 96%：只对重新生效的 95 通知并记录，仍只发一条。
    report.windows[0].used_ppm = 960_000;
    let again = evaluate_alerts(
        42,
        "示例账户",
        &report,
        &[80, 95],
        &[],
        &sent,
        ts(30),
        &builtin,
    )
    .unwrap();
    assert_eq!(
        again.notifications,
        vec![AlertNotification {
            title: "示例账户".into(),
            body: "weekly 已用 96%".into(),
        }]
    );
    assert_eq!(again.set.len(), 1);
    apply(&mut sent, &again);
    assert_eq!(
        sent,
        HashSet::from([
            ("weekly".into(), "80".into(), 0),
            ("weekly".into(), "95".into(), 0),
        ])
    );
}

#[test]
fn invalid_balance_threshold_returns_a_decimal_error() {
    let report = report(950_000, None, "4");
    assert!(matches!(
        evaluate_alerts(
            42,
            "示例账户",
            &report,
            &[80],
            &[(Currency::Usd, "abc")],
            &HashSet::new(),
            ts(10),
            &builtin,
        ),
        Err(model::DecimalError::Invalid { .. })
    ));
}
