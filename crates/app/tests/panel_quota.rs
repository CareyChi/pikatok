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
            ("1小时", "0%", Tone::Low, "0:30 后"),
            ("5小时", "38%", Tone::Ahead, "2:14 后"),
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
fn manual_order_lists_auto_accounts_first_then_follows_sort() {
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
        ["自动账户", "靠前账户", "紧张账户"]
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
        tick: ratio,
        percent: format!("{}%", (ratio * 100.0).round() as u32).into(),
        reset: "1:00 后".into(),
        exhausted: false,
    };
    let group = QuotaGroup {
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
fn tick_center_matches_fill_right_edge_for_four_segment_bar() {
    let (panel, software) = offscreen_panel();
    panel.global::<Theme>().set_mode(ThemeMode::Light);
    let ok = panel.global::<Theme>().get_ok();
    let charge_off = panel.global::<Theme>().get_charge_off();
    let surface = panel.global::<Theme>().get_surface();
    let is_ok =
        |pixel: slint::Rgb8Pixel| (pixel.r, pixel.g, pixel.b) == (ok.red(), ok.green(), ok.blue());
    let is_filled = |pixel: slint::Rgb8Pixel| rgb_dist(pixel, ok) < rgb_dist(pixel, charge_off);

    // 高倍缩放下测量，消除 1px 刻度在半像素处取整带来的偏差。
    const SCALE: usize = 4;
    let width = 360 * SCALE;
    let height = 560 * SCALE;
    let bar_width = 116 * SCALE;
    let scale_f = SCALE as f32;

    // 用 100% 满条定位四段条的左端、底边与中线。
    set_single_window(&panel, 1.0);
    let full = render_panel_buffer_scaled(&software, SCALE);
    let (bar_mid_y, bar_left, _) = (0..height)
        .filter_map(|y| {
            let row = &full[y * width..(y + 1) * width];
            let first = row.iter().position(|&pixel| is_ok(pixel))?;
            let last = row.iter().rposition(|&pixel| is_ok(pixel))?;
            Some((y, first, last + 1 - first))
        })
        .max_by_key(|&(_, _, span)| span)
        .expect("未找到满格额度条");
    let bar_bottom = (bar_mid_y..height)
        .take_while(|&y| is_ok(full[y * width + bar_left + 10 * SCALE]))
        .last()
        .expect("未找到额度条底边")
        + 1;

    for (ratio, expected_edge) in [
        (0.00_f32, 0.00_f32),
        (0.25_f32, 26.75_f32),
        (0.50_f32, 56.50_f32),
        (0.56_f32, 65.92_f32),
        (0.75_f32, 86.25_f32),
        (1.00_f32, 116.00_f32),
    ] {
        set_single_window(&panel, ratio);
        let buffer = render_panel_buffer_scaled(&software, SCALE);

        let fill_right = if ratio == 0.0 {
            0.0_f32
        } else {
            let row = &buffer[bar_mid_y * width..(bar_mid_y + 1) * width];
            let right_x = row[bar_left..bar_left + bar_width]
                .iter()
                .rposition(|&pixel| is_filled(pixel))
                .expect("未找到填充右端");
            (right_x + 1) as f32 / scale_f
        };

        let x_start = bar_left.saturating_sub(6 * SCALE);
        let x_end = (bar_left + bar_width + 6 * SCALE).min(width);
        let y_start = bar_bottom + 2 * SCALE;
        let y_end = (bar_bottom + 8 * SCALE).min(height);
        let mut weighted_x = 0.0_f32;
        let mut weight_sum = 0.0_f32;
        for y in y_start..y_end {
            for x in x_start..x_end {
                let weight = rgb_dist(buffer[y * width + x], surface);
                if weight > 1.0 {
                    weighted_x += (x as f32 + 0.5) * weight;
                    weight_sum += weight;
                }
            }
        }
        assert!(weight_sum > 0.0, "ratio={ratio}: 未找到节奏刻度像素");
        let tick_center = (weighted_x / weight_sum - bar_left as f32) / scale_f;

        assert!(
            (tick_center - expected_edge).abs() <= 0.5,
            "ratio={ratio}: tick_center={tick_center:.2}, expected={expected_edge:.2}"
        );
        assert!(
            (tick_center - fill_right).abs() <= 0.5,
            "ratio={ratio}: tick_center={tick_center:.2}, fill_right={fill_right:.2}"
        );
    }
}
