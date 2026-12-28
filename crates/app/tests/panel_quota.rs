//! 电量面板额度区与托盘提示（ui.md §3.1、§3.2、§3.3；dev-ui.md U10）。数据全部虚构。

mod common;

use std::{
    cell::Cell,
    collections::BTreeMap,
    fs,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use app::bridge::main_window::{
    overview_quota::QuotaTier,
    plugin_meta::PluginMeta,
    plugin_meta::PluginMetas,
    ui::{PanelWindow, QuotaBlockTier, QuotaGroup, QuotaTone, QuotaWindowRow, Theme, ThemeMode},
};
use app::bridge::panel_quota::{
    AccountData, Tone, load_accounts, quota_error_phrase, quota_groups, show_quota, tray_summary,
};
use app::settings::QuotaOrder;
use jiff::{SignedDuration, Timestamp, Zoned, civil::date, tz::TimeZone};
use model::{
    Account, Balance, Currency, Decimal, QuotaErrorKind, QuotaReport, QuotaWindow, Unit,
    WriteRequest,
};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PlatformError, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, ModelRc, VecModel};
use store::{QuotaSnapshot, QuotaState};

/// 2026-12-07 是星期一。
fn now() -> Zoned {
    date(2026, 12, 7)
        .at(12, 0, 0, 0)
        .to_zoned(TimeZone::UTC)
        .unwrap()
}

fn after(minutes: i64) -> Timestamp {
    now().timestamp() + SignedDuration::from_mins(minutes)
}

fn account(id: i64, label: &str) -> Account {
    Account {
        id,
        plugin_id: "synthetic-plugin".into(),
        auto: false,
        label: label.into(),
        inputs: BTreeMap::new(),
        secret_refs: BTreeMap::new(),
        refresh_secs: None,
        enabled: true,
        sort: 0,
    }
}

fn window(item: &str, used_ppm: u32, minutes: u32, resets_in: i64) -> QuotaSnapshot {
    QuotaSnapshot {
        group: None,
        item: item.into(),
        at: after(-10),
        label: Some(item.into()),
        used_ppm: Some(used_ppm),
        used: None,
        limit: None,
        unit: Unit::Percent,
        window_minutes: Some(minutes),
        resets_at: Some(after(resets_in)),
        amount: None,
        total: None,
    }
}

fn balance(item: &str, amount: &str, unit: Unit) -> QuotaSnapshot {
    QuotaSnapshot {
        group: None,
        item: item.into(),
        at: after(-10),
        label: None,
        used_ppm: None,
        used: None,
        limit: None,
        unit,
        window_minutes: None,
        resets_at: None,
        amount: Some(amount.parse::<Decimal>().unwrap()),
        total: None,
    }
}

fn data(id: i64, label: &str, snapshots: Vec<QuotaSnapshot>) -> AccountData {
    AccountData {
        group_declarations: Vec::new(),
        all_groups_hidden: false,
        account: account(id, label),
        meta: PluginMeta {
            name: "示例插件".into(),
            badge: "AA".into(),
        },
        state: Some(QuotaState {
            plan: None,
            fetched_at: Some(after(-5)),
            error_kind: None,
            error_message: None,
            error_at: None,
        }),
        snapshots,
        days_left: BTreeMap::new(),
    }
}

#[test]
fn grouped_windows_keep_their_rows_and_balance_stays_with_the_account() {
    let grouped = |group: &str, item: &str, used, minutes| {
        let mut w = window(item, used, minutes, 120);
        w.group = Some(group.into());
        w
    };
    let accounts = [data(
        1,
        "示例账户",
        vec![
            grouped("乙组", "长乙", 200_000, 10_080),
            grouped("甲组", "短甲", 100_000, 300),
            balance("points", "42", Unit::Credits),
            grouped("甲组", "长甲", 900_000, 10_080),
            grouped("乙组", "短乙", 300_000, 300),
        ],
    )];
    let rows = quota_groups(&accounts, &now(), QuotaOrder::Remaining);
    let names = |rows: &[app::bridge::panel_quota::GroupView]| {
        rows.iter().map(|row| row.name.clone()).collect::<Vec<_>>()
    };
    assert_eq!(names(&rows), ["示例账户", "乙组", "甲组"]);
    for (row, expected) in rows
        .iter()
        .skip(1)
        .zip([["短乙", "长乙"], ["短甲", "长甲"]])
    {
        let labels: Vec<_> = row.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, expected);
        assert!(row.balances.is_empty());
    }
    assert!(rows[0].windows.is_empty());
    assert_eq!(rows[0].balances.len(), 1);
    assert_eq!(rows[0].balances[0].amount, "42 积分");
    let manual = quota_groups(&accounts, &now(), QuotaOrder::Manual);
    assert_eq!(names(&manual), ["示例账户", "乙组", "甲组"]);
}

#[test]
fn windows_get_tone_tick_percent_and_reset_text() {
    let accounts = [data(
        1,
        "示例账户",
        vec![
            window("7d", 290_000, 10_080, 3 * 24 * 60),
            window("5h", 620_000, 300, 134),
            window("30d", 100_000, 43_200, 20 * 24 * 60),
            window("1h", 1_000_000, 60, 30),
        ],
    )];

    let group = quota_groups(&accounts, &now(), QuotaOrder::Remaining).remove(0);

    let rows: Vec<_> = group
        .windows
        .iter()
        .map(|row| {
            (
                row.label.as_str(),
                row.percent.as_str(),
                row.tone,
                row.reset.as_str(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("1小时", "0%", Tone::Low, "30min"),
            ("5小时", "38%", Tone::Ahead, "2h14min"),
            ("周", "71%", Tone::Charge, "周四"),
            ("30天", "90%", Tone::Charge, "12月27日"),
        ]
    );
    let fills = group.windows[1].fills();
    assert_eq!(fills.len(), 4);
    assert_eq!(fills[0], 1.0);
    assert!((fills[1] - 0.52).abs() < 1e-6, "{}", fills[1]);
    assert_eq!(&fills[2..], &[0.0; 2]);
    assert_eq!(group.windows[1].tier(), QuotaTier::Ahead);
    let tick = group.windows[1].tick.unwrap();
    assert!((tick - 134.0 / 300.0).abs() < 1e-4, "{tick}");
}

#[test]
fn tray_reset_rounds_up_before_choosing_duration_or_calendar() {
    for (millis, expected) in [
        (1, "1min"),
        (60_001, "2min"),
        (59 * 60_000 + 1, "1h"),
        (2 * 3_600_000, "2h"),
        (2 * 3_600_000 + 32 * 60_000, "2h32min"),
        (23 * 3_600_000 + 59 * 60_000, "23h59min"),
        (23 * 3_600_000 + 59 * 60_000 + 1, "周二"),
        (24 * 3_600_000, "周二"),
    ] {
        let mut row = window("5h", 500_000, 300, 0);
        row.resets_at = Some(now().timestamp() + SignedDuration::from_millis(millis));
        let groups = quota_groups(&[data(1, "示例", vec![row])], &now(), QuotaOrder::Remaining);
        assert_eq!(groups[0].windows[0].reset, expected, "{millis} ms");
    }

    let midnight = date(2026, 12, 7)
        .at(0, 0, 0, 0)
        .to_zoned(TimeZone::UTC)
        .unwrap();
    let mut row = window("5h", 500_000, 300, 0);
    row.resets_at = Some(midnight.timestamp() + SignedDuration::from_millis(86_399_999));
    let groups = quota_groups(
        &[data(1, "示例", vec![row])],
        &midnight,
        QuotaOrder::Remaining,
    );
    assert_eq!(groups[0].windows[0].reset, "24h");
}

#[test]
fn elapsed_window_is_stale_and_leaves_sorting_and_tray() {
    let accounts = [
        data(1, "过期账户", vec![window("5h", 990_000, 300, -60)]),
        data(2, "宽裕账户", vec![window("5h", 100_000, 300, 60)]),
        data(3, "紧张账户", vec![window("5h", 960_000, 300, 60)]),
        data(4, "无数据账户", Vec::new()),
    ];

    let groups = quota_groups(&accounts, &now(), QuotaOrder::Remaining);

    let names: Vec<_> = groups.iter().map(|group| group.name.as_str()).collect();
    assert_eq!(names, ["紧张账户", "宽裕账户", "过期账户", "无数据账户"]);
    let stale = &groups[2].windows[0];
    assert_eq!(
        (stale.tone, stale.tick, stale.reset.as_str()),
        (Tone::Stale, None, "")
    );
    let tray = tray_summary(&groups, "$12.48");
    assert_eq!(tray.level, Some((40_000, Tone::Low)));
    assert_eq!(
        tray.tooltip,
        "紧张账户 5小时 4% · 宽裕账户 5小时 90% · 今日 $12.48"
    );
}

#[test]
fn remaining_order_uses_tightest_visible_group_but_keeps_account_rows_adjacent() {
    let grouped = |group: &str, item: &str, used| {
        let mut snapshot = window(item, used, 300, 120);
        snapshot.group = Some(group.into());
        snapshot
    };
    let mut mixed = data(
        1,
        "混合账户",
        vec![
            grouped("标准", "standard", 70_000),
            grouped("扩展", "secondary", 900_000),
        ],
    );
    mixed.group_declarations = vec![
        plugin::QuotaGroup {
            name: "标准".into(),
            order: 0,
            default_visible: None,
            toggle_label: None,
            badge_plugin: None,
        },
        plugin::QuotaGroup {
            name: "扩展".into(),
            order: 1,
            default_visible: Some(false),
            toggle_label: Some("显示扩展".into()),
            badge_plugin: Some("example-agent".into()),
        },
    ];
    let normal = data(2, "中等账户", vec![window("general", 500_000, 300, 120)]);
    let rows = quota_groups(&[mixed, normal], &now(), QuotaOrder::Remaining);
    assert_eq!(
        rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
        ["标准", "扩展", "中等账户"]
    );
    assert_eq!(rows[1].badge_plugin, "example-agent");
}

#[test]
fn manual_order_interleaves_auto_and_manual_accounts_by_saved_sort() {
    let mut accounts = [
        data(1, "紧张账户", vec![window("5h", 960_000, 300, 60)]),
        data(2, "靠前账户", vec![window("5h", 100_000, 300, 60)]),
        data(3, "自动账户", Vec::new()),
    ];
    accounts[0].account.sort = 2;
    accounts[1].account.sort = 1;
    accounts[2].account.auto = true;
    accounts[2].account.sort = 9;
    let names = |order| {
        let groups = quota_groups(&accounts, &now(), order);
        groups
            .into_iter()
            .map(|group| group.name)
            .collect::<Vec<_>>()
    };

    assert_eq!(
        names(QuotaOrder::Manual),
        ["靠前账户", "紧张账户", "自动账户"]
    );
    assert_eq!(
        names(QuotaOrder::Remaining),
        ["紧张账户", "靠前账户", "自动账户"]
    );
}

#[test]
fn tray_without_window_data_has_no_level() {
    assert_eq!(tray_summary(&[], "").tooltip, "pikatok");
    let accounts = [data(
        1,
        "余额账户",
        vec![balance("balance:main", "5", Unit::Credits)],
    )];
    let tray = tray_summary(
        &quota_groups(&accounts, &now(), QuotaOrder::Remaining),
        "$0.00",
    );
    assert_eq!((tray.level, tray.tooltip.as_str()), (None, "今日 $0.00"));
}

#[test]
fn tray_tooltip_fits_the_system_limit_with_long_names() {
    let long = "名称很长的示例团队共享账户".repeat(8);
    let accounts = [
        data(1, &long, vec![window(&long, 500_000, 300, 60)]),
        data(2, &long, vec![window(&long, 600_000, 300, 60)]),
    ];

    let tray = tray_summary(
        &quota_groups(&accounts, &now(), QuotaOrder::Remaining),
        "¥123456.78≈",
    );

    let units = tray.tooltip.encode_utf16().count();
    assert!(units <= 127, "{units}: {}", tray.tooltip);
}

#[test]
fn only_names_generated_from_the_duration_are_rewritten() {
    let accounts = [data(
        1,
        "示例账户",
        vec![
            window("90m", 0, 90, 60),
            window("2d", 0, 2_880, 60),
            window("Sonnet", 0, 10_080, 60),
        ],
    )];

    let group = quota_groups(&accounts, &now(), QuotaOrder::Remaining).remove(0);

    let labels: Vec<_> = group.windows.iter().map(|row| row.label.as_str()).collect();
    assert_eq!(labels, ["90m", "2天", "Sonnet"]);
}

#[test]
fn failed_account_keeps_values_and_shows_a_fixed_phrase() {
    let mut accounts = [data(1, "示例账户", vec![window("5h", 100_000, 300, 60)])];
    let state = accounts[0].state.as_mut().unwrap();
    state.error_kind = Some(QuotaErrorKind::CredentialExpired);
    accounts[0].account.inputs =
        BTreeMap::from([("url".into(), "HTTP://relay.example.com".into())]);

    let group = quota_groups(&accounts, &now(), QuotaOrder::Remaining).remove(0);

    assert_eq!(group.error, "凭据已过期");
    assert!(group.unencrypted);
    assert_eq!(group.windows.len(), 1);
    assert_eq!(
        quota_error_phrase(QuotaErrorKind::CredentialMissing),
        "凭据缺失"
    );
}

#[test]
fn balances_keep_their_own_currency_and_unit() {
    let mut accounts = [data(
        1,
        "余额账户",
        vec![
            balance("balance:a", "86.2", Unit::Money(Currency::Cny)),
            balance("balance:b", "12.345", Unit::Money(Currency::Usd)),
            balance("balance:c", "1234567.5", Unit::Credits),
        ],
    )];
    accounts[0].days_left = BTreeMap::from([("balance:a".into(), 11)]);

    let group = quota_groups(&accounts, &now(), QuotaOrder::Remaining).remove(0);

    let rows: Vec<_> = group
        .balances
        .iter()
        .map(|row| (row.amount.as_str(), row.estimate.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("¥86.20", "按 7 日均约 11 天"),
            ("$12.35", ""),
            ("1,234,567.5 积分", ""),
        ]
    );
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("pikatok-u10-quota-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn loads_enabled_accounts_with_state_and_balance_estimate() {
    common::init_resources();
    let dir = TempDir::new();
    let db = dir.0.join("pikatok.db");
    let writer = store::spawn_writer(
        store::open(&db).unwrap(),
        pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        TimeZone::UTC,
    )
    .unwrap();
    let mut disabled = account(0, "停用账户");
    disabled.enabled = false;
    let report = |amount: &str, at: Timestamp| WriteRequest::QuotaResult {
        account_id: 1,
        result: Ok(QuotaReport {
            plan: Some("Pro".into()),
            windows: vec![QuotaWindow {
                group: None,
                id: "5h".into(),
                label: Some("5h".into()),
                used_ppm: 250_000,
                used: None,
                limit: None,
                unit: Unit::Percent,
                window_minutes: Some(300),
                resets_at: Some(after(60)),
            }],
            balances: vec![Balance {
                id: "main".into(),
                label: None,
                amount: amount.parse().unwrap(),
                total: None,
                unit: Unit::Money(Currency::Cny),
            }],
            fetched_at: at,
        }),
    };
    for request in [
        WriteRequest::AccountSave(account(0, "启用账户")),
        WriteRequest::AccountSave(disabled),
        report("100", after(-3 * 24 * 60)),
        report("86", after(-24 * 60)),
    ] {
        writer.sender.send(request).unwrap();
    }
    writer.join().unwrap();

    let accounts = load_accounts(&db, &PluginMetas::default(), now().timestamp()).unwrap();

    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].meta.name, "synthetic-plugin");
    let group = quota_groups(&accounts, &now(), QuotaOrder::Remaining).remove(0);
    assert_eq!(group.plan, "Pro");
    assert_eq!(group.windows[0].percent, "75%");
    assert_eq!(group.balances[0].amount, "¥86.00");
    assert_eq!(group.balances[0].estimate, "按 7 日均约 43 天");
}

struct Offscreen(Rc<MinimalSoftwareWindow>);

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

/// 离屏平台按线程设置，不创建系统窗口。
fn offscreen_panel() -> (PanelWindow, Rc<MinimalSoftwareWindow>) {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();
    let panel = PanelWindow::new().unwrap();
    panel.set_tab_focus_enabled(true);
    panel.set_today_value("$12.48".into());
    panel.set_hourly_ratios(ModelRc::new(VecModel::from(vec![0.5_f32; 24])));
    panel.show().unwrap();
    window.dispatch_event(WindowEvent::WindowActiveChanged(true));
    (panel, window)
}

fn press(window: &MinimalSoftwareWindow, key: impl Into<slint::SharedString>) {
    let text = key.into();
    window.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    window.dispatch_event(WindowEvent::KeyReleased { text });
}

#[test]
fn add_account_is_offered_only_once_the_account_list_is_known_to_be_empty() {
    let (panel, window) = offscreen_panel();
    let added = Rc::new(Cell::new(0));
    let count = Rc::clone(&added);
    panel.on_add_account_requested(move || count.set(count.get() + 1));
    let without = panel.get_panel_height();

    show_quota(&panel, true, false, Some(&[]));
    assert!(panel.get_panel_height() > without);
    press(&window, Key::Tab);
    press(&window, Key::Return);

    assert_eq!(added.get(), 1);
}

#[test]
fn many_accounts_stop_growing_the_panel_at_its_maximum_height() {
    let (panel, window) = offscreen_panel();
    let notified = Rc::new(Cell::new(0));
    let count = Rc::clone(&notified);
    panel.on_height_changed(move || count.set(count.get() + 1));
    window.set_size(slint::PhysicalSize::new(360, 560));
    let accounts: Vec<_> = (1..=12)
        .map(|id| {
            data(
                id,
                "示例账户",
                vec![window_row("5h", 300), window_row("7d", 10_080)],
            )
        })
        .collect();

    show_quota(
        &panel,
        true,
        false,
        Some(&quota_groups(&accounts, &now(), QuotaOrder::Remaining)),
    );

    // 账户行在渲染时实例化，之后高度更新并经事件循环通知宿主。
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        let mut buffer = vec![slint::Rgb8Pixel::default(); 360 * 560];
        renderer.render(&mut buffer, 360);
    });
    slint::platform::update_timers_and_animations();

    assert_eq!(panel.get_panel_height(), 560.0);
    assert!(notified.get() > 0);
}

/// 冷启动时首个可见帧与后续帧必须使用相同的已排版高度。
#[test]
fn first_tray_hover_anchors_using_the_laid_out_panel_height() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Offscreen(window.clone()))).unwrap();
    let panel = PanelWindow::new().unwrap();
    panel.set_tab_focus_enabled(true);
    window.set_size(slint::PhysicalSize::new(360, 560));
    let accounts: Vec<_> = (1..=8)
        .map(|id| {
            data(
                id,
                "示例账户",
                vec![window_row("5h", 300), window_row("7d", 10_080)],
            )
        })
        .collect();
    show_quota(
        &panel,
        true,
        false,
        Some(&quota_groups(&accounts, &now(), QuotaOrder::Remaining)),
    );

    let before_show = app::bridge::panel_quota::measure_panel(&panel);
    panel.show().unwrap();
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        let mut buffer = vec![slint::Rgb8Pixel::default(); 360 * 560];
        renderer.render(&mut buffer, 360);
    });
    let after_draw = panel.get_panel_height();
    let work_bottom = 1000.0;
    let top = work_bottom - 8.0 - before_show;
    assert_eq!(
        top + after_draw,
        work_bottom - 8.0,
        "首次定位高 {before_show}，首帧绘制高 {after_draw}"
    );
}

fn window_row(item: &str, minutes: u32) -> QuotaSnapshot {
    window(item, 500_000, minutes, 60)
}

/// 离屏渲染整个面板，统计恰好为 `tier_mid` 色的像素数。
fn tier_mid_pixels(panel: &PanelWindow, window: &MinimalSoftwareWindow) -> usize {
    let color = panel.global::<Theme>().get_tier_mid();
    window.set_size(slint::PhysicalSize::new(360, 560));
    window.request_redraw();
    let mut buffer = vec![slint::Rgb8Pixel::default(); 360 * 560];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, 360);
    });
    buffer
        .iter()
        .filter(|pixel| (pixel.r, pixel.g, pixel.b) == (color.red(), color.green(), color.blue()))
        .count()
}

#[test]
fn failed_and_expired_windows_keep_values_but_are_drawn_grey_in_both_themes() {
    let (panel, software) = offscreen_panel();
    let account = |failed: bool, resets_in: i64| {
        let mut item = data(1, "示例账户", vec![window("5h", 380_000, 300, resets_in)]);
        if failed {
            let state = item.state.as_mut().unwrap();
            state.error_kind = Some(QuotaErrorKind::Network);
            state.error_message = Some("timeout".into());
            state.error_at = Some(after(-1));
        }
        [item]
    };
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        panel.global::<Theme>().set_mode(mode);

        // 没有账户组时的同色像素是面板其他元素的基线，从各组计数中扣除。
        show_quota(&panel, false, false, Some(&[]));
        let baseline = tier_mid_pixels(&panel, &software);
        show_quota(
            &panel,
            true,
            false,
            Some(&quota_groups(
                &account(false, 134),
                &now(),
                QuotaOrder::Remaining,
            )),
        );
        let healthy = tier_mid_pixels(&panel, &software);
        show_quota(
            &panel,
            true,
            false,
            Some(&quota_groups(
                &account(true, 134),
                &now(),
                QuotaOrder::Remaining,
            )),
        );
        let failed = tier_mid_pixels(&panel, &software);
        show_quota(
            &panel,
            true,
            false,
            Some(&quota_groups(
                &account(false, -60),
                &now(),
                QuotaOrder::Remaining,
            )),
        );
        let expired = tier_mid_pixels(&panel, &software);

        assert!(healthy > baseline, "{mode:?}: {healthy} <= {baseline}");
        assert_eq!(
            failed, baseline,
            "{mode:?}: failed group still draws tier_mid bar"
        );
        assert_eq!(
            expired, baseline,
            "{mode:?}: expired window still draws tier_mid bar"
        );
    }
}

fn render_panel_buffer_scaled(
    window: &MinimalSoftwareWindow,
    scale: usize,
) -> Vec<slint::Rgb8Pixel> {
    let width = 360 * scale;
    let height = 560 * scale;
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale as f32,
    });
    window.set_size(slint::PhysicalSize::new(width as u32, height as u32));
    window.request_redraw();
    let mut buffer = vec![slint::Rgb8Pixel::default(); width * height];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, width);
    });
    buffer
}

fn set_single_window(panel: &PanelWindow, ratio: f32) {
    let fills: Vec<f32> = (0..4)
        .map(|index| (ratio * 4.0 - index as f32).clamp(0.0, 1.0))
        .collect();
    let row = QuotaWindowRow {
        label: "5小时".into(),
        fills: ModelRc::new(VecModel::from(fills)),
        tier: QuotaBlockTier::Ok,
        tone: QuotaTone::Charge,
        percent: format!("{}%", (ratio * 100.0).round() as u32).into(),
        reset: "23h59min".into(),
        exhausted: false,
    };
    let group = QuotaGroup {
        badge_plugin: "".into(),
        badge: "AA".into(),
        plugin_id: "synthetic-plugin".into(),
        color_index: 0,
        name: "示例账户".into(),
        plan: String::new().into(),
        unencrypted: false,
        error: String::new().into(),
        empty: false,
        inline_balance: false,
        windows: ModelRc::new(VecModel::from(vec![row])),
        balances: ModelRc::default(),
    };
    panel.set_quota_ready(true);
    panel.set_quota_error(String::new().into());
    panel.set_quota_groups(ModelRc::new(VecModel::from(vec![group])));
}

fn rgb_dist(pixel: slint::Rgb8Pixel, color: slint::Color) -> f32 {
    let dr = pixel.r as f32 - color.red() as f32;
    let dg = pixel.g as f32 - color.green() as f32;
    let db = pixel.b as f32 - color.blue() as f32;
    (dr * dr + dg * dg + db * db).sqrt()
}

#[test]
fn quota_bar_has_no_tick_graphic_below_it() {
    let (panel, software) = offscreen_panel();
    panel.global::<Theme>().set_mode(ThemeMode::Light);
    let ok = panel.global::<Theme>().get_quota_ok();
    let surface = panel.global::<Theme>().get_surface();
    let is_ok =
        |pixel: slint::Rgb8Pixel| (pixel.r, pixel.g, pixel.b) == (ok.red(), ok.green(), ok.blue());

    const SCALE: usize = 4;
    let width = 360 * SCALE;
    let height = 560 * SCALE;
    let bar_width = 116 * SCALE;

    // 用 100% 满条定位四段条的左端与底边。
    set_single_window(&panel, 1.0);
    let full = render_panel_buffer_scaled(&software, SCALE);
    let (bar_mid_y, bar_left, rendered_width) = (0..height)
        .filter_map(|y| {
            let row = &full[y * width..(y + 1) * width];
            let first = row.iter().position(|&pixel| is_ok(pixel))?;
            let last = row.iter().rposition(|&pixel| is_ok(pixel))?;
            Some((y, first, last + 1 - first))
        })
        .max_by_key(|&(_, _, span)| span)
        .expect("未找到满格额度条");
    // 左侧 16px 外距、28px 行缩进、54px 周期列和 8px 列间距。
    assert!(bar_left.abs_diff(106 * SCALE) <= 1, "bar left={bar_left}");
    assert!(
        rendered_width.abs_diff(bar_width) <= 2,
        "bar width={rendered_width}"
    );
    let bar_bottom = (bar_mid_y..height)
        .take_while(|&y| is_ok(full[y * width + bar_left + 10 * SCALE]))
        .last()
        .expect("未找到额度条底边")
        + 1;

    for ratio in [0.00_f32, 0.25_f32, 0.50_f32, 0.56_f32, 0.75_f32, 1.00_f32] {
        set_single_window(&panel, ratio);
        let buffer = render_panel_buffer_scaled(&software, SCALE);

        if ratio == 0.0 {
            // 100% 的右两位必须保留同列右对齐的 0% 字形，左边还须有两位数；
            // 若空间不足省略末尾，右两位的像素便不会相等。
            let x0 = bar_left + bar_width + 8 * SCALE;
            let x1 = width - (16 + 72 + 8) * SCALE;
            let ys = bar_mid_y - 8 * SCALE..bar_mid_y + 8 * SCALE;
            let suffix = (x0..x1)
                .find(|&x| {
                    ys.clone()
                        .any(|y| rgb_dist(buffer[y * width + x], surface) > 16.0)
                })
                .expect("百分比列应显示 0%");
            // Linux 字体右对齐后字形可能横向相差 1 个设备像素，故对 full 取偏移 -1、0、1。
            let counts = [-1_isize, 0, 1].map(|dx| {
                let mut common = 0;
                let mut total = 0;
                for y in ys.clone() {
                    for x in suffix..x1 {
                        let i = y * width + x;
                        let j = y * width + x.wrapping_add_signed(dx);
                        let in_short = rgb_dist(buffer[i], surface) > 16.0;
                        let in_full = rgb_dist(full[j], surface) > 16.0;
                        common += usize::from(in_short && in_full);
                        total += usize::from(in_short || in_full);
                    }
                }
                (dx, common, total)
            });
            assert!(
                counts
                    .iter()
                    .any(|&(_, common, total)| common * 10 >= total * 9),
                "100% 不应截断 0% 后缀，(偏移, common, total) 依次为 {counts:?}"
            );
            let prefix = (x0..suffix)
                .find(|&x| {
                    ys.clone()
                        .any(|y| rgb_dist(full[y * width + x], surface) > 16.0)
                })
                .expect("100% 应在 0% 之前显示前两位");
            assert!(suffix - prefix > 10 * SCALE, "百分比列未留下两位数的宽度");
        }

        let x_start = bar_left.saturating_sub(6 * SCALE);
        let x_end = (bar_left + bar_width + 6 * SCALE).min(width);
        let y_start = bar_bottom + 2 * SCALE;
        let y_end = (bar_bottom + 8 * SCALE).min(height);
        let non_surface = (y_start..y_end)
            .flat_map(|y| (x_start..x_end).map(move |x| (x, y)))
            .any(|(x, y)| rgb_dist(buffer[y * width + x], surface) > 1.0);
        assert!(!non_surface, "ratio={ratio}: 额度条下方不应绘制刻度图形");
    }
}

/// 在离屏缓冲中找到给定矩形区域内首行文字带里“余额”标签与金额的纵向中心，断言两者对齐。
fn assert_balance_row_aligned(
    buffer: &[slint::Rgb8Pixel],
    width: usize,
    height: usize,
    scale: usize,
    surface: slint::Color,
    hairline: slint::Color,
    case: &str,
) {
    let is_ink = |pixel: slint::Rgb8Pixel| rgb_dist(pixel, surface) > 16.0;
    let is_hairline = |pixel: slint::Rgb8Pixel| {
        (pixel.r, pixel.g, pixel.b) == (hairline.red(), hairline.green(), hairline.blue())
    };
    // 定位读数区与额度区之间的整行 hairline 分隔线。
    let divider_y = (0..height)
        .find(|&y| {
            let row = &buffer[y * width..(y + 1) * width];
            (10 * scale..width - 10 * scale).all(|x| is_hairline(row[x]))
        })
        .unwrap_or_else(|| panic!("{case}: 未找到额度区分隔线"));

    let x_start = width / 2;
    let x_end = width - 4 * scale;
    let y_start = divider_y + 2 * scale;
    let y_end = height.saturating_sub(4 * scale);

    // 找到额度区右半侧第一段非背景像素所在的水平行带（即第一条 BalanceText）。
    let row_has_ink = |y: usize| (x_start..x_end).any(|x| is_ink(buffer[y * width + x]));
    let band_top = (y_start..y_end)
        .find(|&y| row_has_ink(y))
        .unwrap_or_else(|| panic!("{case}: 未找到余额行文字"));
    let band_bottom = (band_top..y_end)
        .take_while(|&y| row_has_ink(y))
        .last()
        .unwrap()
        + 1;

    // 按水平空白间距最大的缝隙将“余额”标签与金额拆开。
    let ink_cols: Vec<usize> = (x_start..x_end)
        .filter(|&x| (band_top..band_bottom).any(|y| is_ink(buffer[y * width + x])))
        .collect();
    let (_, split_idx) = ink_cols
        .windows(2)
        .enumerate()
        .map(|(idx, pair)| (pair[1] - pair[0], idx))
        .max_by_key(|&(gap, _)| gap)
        .unwrap_or_else(|| panic!("{case}: 未能区分余额标签与金额"));
    let label_x_end = ink_cols[split_idx] + 1;
    let amount_x_start = ink_cols[split_idx + 1];

    let vertical_center = |xs: std::ops::Range<usize>| {
        let mut top = usize::MAX;
        let mut bottom = 0;
        for y in band_top..band_bottom {
            if xs.clone().any(|x| is_ink(buffer[y * width + x])) {
                top = top.min(y);
                bottom = bottom.max(y);
            }
        }
        assert!(top <= bottom, "{case}: 文字区域为空");
        (top + bottom) as f32 / 2.0
    };

    let label_center = vertical_center(x_start..label_x_end);
    let amount_center = vertical_center(amount_x_start..x_end);
    let diff = (label_center - amount_center).abs();
    assert!(
        diff <= scale as f32,
        "{case}: 余额标签中心 y={label_center} 与金额中心 y={amount_center} 相差 {diff}px（允许 <= {scale}px）"
    );
}

#[test]
fn balance_label_and_amount_are_vertically_aligned() {
    let (panel, software) = offscreen_panel();
    panel.global::<Theme>().set_mode(ThemeMode::Light);
    let surface = panel.global::<Theme>().get_surface();
    let hairline = panel.global::<Theme>().get_hairline();

    const SCALE: usize = 2;
    let width = 360 * SCALE;
    let height = 560 * SCALE;

    // 1. 账户名同一行显示余额（inline_balance = true）
    let inline_accounts = [data(
        1,
        "A",
        vec![balance("balance:main", "86.20", Unit::Money(Currency::Cny))],
    )];
    let inline_groups = quota_groups(&inline_accounts, &now(), QuotaOrder::Remaining);
    assert!(inline_groups[0].windows.is_empty() && inline_groups[0].balances.len() == 1);
    show_quota(&panel, true, false, Some(&inline_groups));
    let buffer = render_panel_buffer_scaled(&software, SCALE);
    assert_balance_row_aligned(
        &buffer,
        width,
        height,
        SCALE,
        surface,
        hairline,
        "inline_balance",
    );

    // 2. 独立余额行（inline_balance = false）
    let row_accounts = [data(
        2,
        "A",
        vec![
            balance("balance:a", "86.20", Unit::Money(Currency::Cny)),
            balance("balance:b", "12.35", Unit::Money(Currency::Usd)),
        ],
    )];
    let row_groups = quota_groups(&row_accounts, &now(), QuotaOrder::Remaining);
    assert!(row_groups[0].windows.is_empty() && row_groups[0].balances.len() == 2);
    show_quota(&panel, true, false, Some(&row_groups));
    let buffer = render_panel_buffer_scaled(&software, SCALE);
    assert_balance_row_aligned(
        &buffer,
        width,
        height,
        SCALE,
        surface,
        hairline,
        "balance_row",
    );
}
