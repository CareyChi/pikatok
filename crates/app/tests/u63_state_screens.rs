//! Windows 离屏全窗截图：共享真实组件，补充托盘、面板与定价的主题和缩放组合。
#![cfg(target_os = "windows")]

use app::{
    bridge::{
        main_window::ui::{PanelWindow, Theme, ThemeMode},
        panel_quota::{Tone, tray_art},
    },
    tray::{TrayIconArt, build_icon_rgba},
};
use slint::{
    ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel, SharedString, VecModel,
    platform::{
        Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::{fs, path::Path, rc::Rc};

mod menu_types {
    slint::slint! {
        #[edition = "1.19"]
        import { Theme, ThemeMode } from "../ui/theme.slint";
        import { TrayMenuWindow } from "../ui/tray_menu.slint";
        export { Theme, ThemeMode, TrayMenuWindow }
    }
}

struct RenderPlatform(Rc<MinimalSoftwareWindow>);
impl Platform for RenderPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

struct Screen {
    renderer: Rc<MinimalSoftwareWindow>,
    scale: f32,
    theme_name: &'static str,
}

impl Screen {
    fn setup(scale: f32, theme_name: &'static str) -> Self {
        let renderer = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        slint::platform::set_platform(Box::new(RenderPlatform(renderer.clone()))).unwrap();
        Self {
            renderer,
            scale,
            theme_name,
        }
    }

    fn size(&self, target: &slint::Window, width: f32, height: f32) -> PhysicalSize {
        target.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: self.scale,
        });
        let size = PhysicalSize::new(
            (width * self.scale).round() as u32,
            (height * self.scale).round() as u32,
        );
        self.renderer.set_size(size);
        size
    }

    fn capture(&self, out: &Path, name: &str, size: PhysicalSize) {
        let stride = size.width as usize;
        let mut buffer = vec![Rgb8Pixel::default(); stride * size.height as usize];
        for _ in 0..2 {
            slint::platform::update_timers_and_animations();
            self.renderer.request_redraw();
            self.renderer.draw_if_needed(|renderer| {
                renderer.render(&mut buffer, stride);
            });
        }
        let rgb = buffer.into_iter().flat_map(|p| [p.r, p.g, p.b]);
        self.write(out, name, size, rgb);
    }

    fn write(&self, out: &Path, name: &str, size: PhysicalSize, rgb: impl IntoIterator<Item = u8>) {
        let pct = (self.scale * 100.).round() as u32;
        let mut data = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        data.extend(rgb);
        fs::write(
            out.join(format!("state-{name}-{}-{pct}.ppm", self.theme_name)),
            data,
        )
        .unwrap();
    }
}

fn rows<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn tray_and_menu(out: &Path, scale: f32, name: &'static str, dark: bool) {
    let screen = Screen::setup(scale, name);
    let panel = PanelWindow::new().unwrap();
    let theme = panel.global::<Theme>();
    theme.set_mode(if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    });
    let bg = theme.get_bg();
    let bg = [bg.red(), bg.green(), bg.blue()];
    let size = (16. * scale).round() as u32;
    for (tag, art) in [
        ("app", TrayIconArt::App),
        ("normal", tray_art(&theme, Some((620_000, Tone::Charge)))),
        ("ahead", tray_art(&theme, Some((830_000, Tone::Ahead)))),
        ("low", tray_art(&theme, Some((80_000, Tone::Low)))),
        ("no-account", tray_art(&theme, None)),
    ] {
        let rgba = build_icon_rgba(art, size);
        let pixels = rgba.as_chunks::<4>().0.iter().flat_map(|p| {
            let a = u16::from(p[3]);
            std::array::from_fn::<_, 3, _>(|i| {
                ((u16::from(p[i]) * a + u16::from(bg[i]) * (255 - a) + 127) / 255) as u8
            })
        });
        screen.write(
            out,
            &format!("tray-{tag}"),
            PhysicalSize::new(size, size),
            pixels,
        );
    }
    let menu = menu_types::TrayMenuWindow::new().unwrap();
    let theme = menu.global::<menu_types::Theme>();
    theme.set_mode(if dark {
        menu_types::ThemeMode::Dark
    } else {
        menu_types::ThemeMode::Light
    });
    theme.set_reduce_motion(true);
    menu.show().unwrap();
    let size = screen.size(menu.window(), menu.get_menu_width(), menu.get_menu_height());
    screen.capture(out, "menu", size);
    menu.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(100., 20.),
    });
    screen.capture(out, "menu-hover", size);
}

fn panels(out: &Path, scale: f32, name: &'static str, dark: bool) {
    use app::bridge::main_window::ui::{QuotaBlockTier, QuotaGroup, QuotaTone, QuotaWindowRow};
    let screen = Screen::setup(scale, name);
    let panel = PanelWindow::new().unwrap();
    let theme = panel.global::<Theme>();
    theme.set_mode(if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    });
    theme.set_reduce_motion(true);
    let account = |name: &str, badge: &str, tone: QuotaTone, error: &str| QuotaGroup {
        name: name.into(),
        badge: badge.into(),
        plan: "Pro".into(),
        error: error.into(),
        windows: rows(vec![QuotaWindowRow {
            label: "每周".into(),
            fills: rows(vec![1., 1., 0.16, 0.]),
            tier: QuotaBlockTier::Mid,
            tone,
            percent: "54%".into(),
            reset: "2 天后恢复".into(),
            ..Default::default()
        }]),
        ..Default::default()
    };
    let groups = || {
        vec![
            account("示例账户 A", "A", QuotaTone::Charge, ""),
            account("示例账户 B", "B", QuotaTone::Ahead, ""),
        ]
    };
    panel.show().unwrap();
    panel.set_panel_visible(true);
    panel.set_today_value("$12.34".into());
    panel.set_hourly_ratios(rows(
        (0..24).map(|i| ((i * 17) % 23) as f32 / 22.).collect(),
    ));
    panel.set_quota_ready(true);
    panel.set_quota_groups(rows(groups()));
    let shot = |tag| {
        slint::platform::update_timers_and_animations();
        screen.size(panel.window(), 360., panel.get_panel_height());
        let height = app::bridge::panel_quota::measure_panel(&panel);
        let size = screen.size(panel.window(), 360., height);
        screen.capture(out, tag, size);
    };
    shot("panel-multi");
    panel.set_today_value("¥88.80".into());
    shot("panel-cny");
    panel.set_quota_groups(rows(vec![account(
        "示例账户 C",
        "C",
        QuotaTone::Dim,
        "身份验证失败",
    )]));
    shot("panel-account-error");
    panel.set_quota_groups(rows(vec![]));
    shot("panel-no-account");
    panel.set_today_value("—".into());
    panel.set_hourly_ratios(rows(vec![]));
    shot("panel-no-data");
    panel.set_importing(true);
    panel.set_import_ratio(0.43);
    panel.set_imported_requests("1,280".into());
    shot("panel-importing");
}

fn pricing_and_updates(out: &Path, scale: f32, name: &'static str, dark: bool) {
    use app::bridge::main_window::ui::{
        MainView, MainWindow, PricingData, PricingEditGroup, PricingEditTier, PricingGroupCard,
        PricingLoadState, PricingModelDetail, PricingModelItem, PricingTierRow,
        PricingUnpricedItem, Theme, ThemeMode,
    };
    let screen = Screen::setup(scale, name);
    let window = MainWindow::new().unwrap();
    let theme = window.global::<Theme>();
    theme.set_mode(if dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    });
    theme.set_reduce_motion(true);
    window.show().unwrap();
    let shot = |tag: &str| screen.capture(out, tag, screen.size(window.window(), 1080., 720.));
    let d = window.global::<PricingData>();
    let text = |s: &str| SharedString::from(s);
    window.set_active_view(MainView::Pricing);
    d.set_load_state(PricingLoadState::Ready);
    d.set_models(rows(vec![PricingModelItem {
        id: text("example-pro"),
        name: text("Example Pro"),
        provider: text("Example"),
        selected: true,
        ..Default::default()
    }]));
    d.set_unpriced_count_text(text("1"));
    d.set_unpriced_models(rows(vec![PricingUnpricedItem {
        model: text("example-preview"),
        requests_text: text("24"),
        selected: false,
    }]));
    d.set_has_selected_model(true);
    let tiers = [
        ("≤ 128K", "$1.50", "$8.00", "$0.15", "$1.88", "—"),
        ("≤ 256K", "$3.00", "$12.00", "—", "—", "—"),
    ];
    d.set_detail(PricingModelDetail {
        provenance: text("官方"),
        name: text("Example Pro"),
        provider: text("Example"),
        currency: text("USD"),
        matches_text: text("example-pro"),
        basis_label: text("输入总量"),
        source_url: text("https://example.com/pricing"),
        checked: text("2026-12-19"),
        groups: rows(vec![PricingGroupCard {
            from_date: text("2026-12-01"),
            service_tier: text("标准"),
            unit_label: text("每百万 token"),
            chart_has_data: true,
            chart_path: text("M 0 80 L 100 80 L 100 32 L 250 32"),
            chart_y_max: text("$3.00"),
            chart_y_min: text("$0.00"),
            chart_thresholds: rows(vec![0.4]),
            tiers: rows(
                tiers
                    .iter()
                    .enumerate()
                    .map(
                        |(i, (limit, input, output, cache_read, cache_w5m, cache_w1h))| {
                            PricingTierRow {
                                tier_label: format!("T{}", i + 1).into(),
                                high_tier: i > 0,
                                prompt_max: text(limit),
                                input_price: text(input),
                                output_price: text(output),
                                cache_read_price: text(cache_read),
                                cache_write_5m_price: text(cache_w5m),
                                cache_write_1h_price: text(cache_w1h),
                                ..Default::default()
                            }
                        },
                    )
                    .collect(),
            ),
            ..Default::default()
        }]),
        ..Default::default()
    });
    shot("pricing-tiers");
    d.set_has_selected_model(false);
    d.set_has_selected_unpriced(true);
    d.set_selected_unpriced_model(text("example-preview"));
    d.set_selected_unpriced_requests(text("24"));
    shot("pricing-unpriced");
    d.set_editing(true);
    d.set_edit_id(text("example-pro"));
    d.set_edit_provider(text("Example"));
    d.set_edit_matches(text("example-pro"));
    d.set_edit_groups(rows(vec![PricingEditGroup {
        from_date: text("2026-12-01"),
        service_tier_text: text("标准"),
        tiers: rows(vec![PricingEditTier {
            prompt_max: text("128000"),
            input_price: text("1.50"),
            output_price: text("8.00"),
            ..Default::default()
        }]),
        ..Default::default()
    }]));
    shot("pricing-edit");
    d.set_editing(false);
    window.set_active_view(MainView::Overview);
    settings(&window, &shot);
    window.set_update_current_version(text("0.1.1"));
    window.set_update_new_version(text("0.2.0"));
    shot("update-version");
    window.set_update_has_new_version(true);
    shot("update-new");
    window.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(540., 22.),
    });
    shot("update-hover");
    window.window().dispatch_event(WindowEvent::PointerExited);
    window.set_update_card_mode(true);
    window.set_update_card_visible(true);
    window.set_update_content_fading(true);
    window.set_update_in_progress(true);
    window.set_update_progress(0.52);
    window.set_update_bytes_text(text("5.20 MB / 10.00 MB"));
    window.set_update_stage(1);
    shot("update-download");
    window.set_update_stage(2);
    shot("update-install");
}

fn settings(window: &app::bridge::main_window::ui::MainWindow, shot: &impl Fn(&str)) {
    use app::bridge::main_window::ui::{
        DeveloperData, PluginAccess, PluginConsent, PluginErrorRow, PluginGroup, PluginHostRow,
        PluginOrigin, PluginPathKind, PluginPathRow, PluginRootRow, PluginRow, PluginsData,
        StartupData, StorageData,
    };
    let p = window.global::<PluginsData>();
    let item = |name: &str, id: &str, group: PluginGroup| PluginRow {
        name: name.into(),
        id: id.into(),
        badge: "EX".into(),
        group,
        group_head: true,
        origin: PluginOrigin::User,
        usage: true,
        version: "0.1.0".into(),
        ..Default::default()
    };
    p.set_rows(rows(vec![
        item("Example Log", "example-log", PluginGroup::Found),
        item("Example Invalid", "example-invalid", PluginGroup::Failed),
    ]));
    p.set_expanded_id("example-log".into());
    p.set_roots(rows(vec![PluginRootRow {
        root_id: "logs".into(),
        path: r"C:\Users\example\logs".into(),
        ..Default::default()
    }]));
    window.global::<StartupData>().set_ready(true);
    window
        .global::<StorageData>()
        .set_data_dir(r"C:\Users\example\AppData\Roaming\pikatok".into());
    window.global::<DeveloperData>().set_unlocked(true);
    window.set_settings_open(true);
    shot("settings-plugins-expanded");
    p.set_expanded_id("example-invalid".into());
    p.set_errors(rows(vec![PluginErrorRow {
        line: 12,
        reason: "无效字段".into(),
    }]));
    shot("settings-plugins-error");
    let click = |row| {
        let position = LogicalPosition::new(60., 102. + row as f32 * 32.);
        let button = PointerEventButton::Left;
        window
            .window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        window
            .window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        window.window().dispatch_event(WindowEvent::PointerExited);
    };
    for (row, section) in [
        "plugins",
        "accounts",
        "alerts",
        "refresh",
        "profiles",
        "currency",
        "appearance",
        "startup",
        "data",
        "about",
        "developer",
    ]
    .into_iter()
    .enumerate()
    {
        click(row);
        shot(&format!("settings-{section}"));
    }
    for (name, added) in [("consent-first", false), ("consent-changed", true)] {
        p.set_consent(PluginConsent {
            id: "example-log".into(),
            name: "Example Log".into(),
            version: "0.1.0".into(),
            source_dir: r"C:\Users\example\plugins\example-log".into(),
            access: PluginAccess {
                paths: rows(vec![PluginPathRow {
                    kind: PluginPathKind::Detection,
                    value: r"C:\Example\example.exe".into(),
                    added: false,
                }]),
                hosts: rows(vec![PluginHostRow {
                    value: "https://usage.example.com".into(),
                    added,
                }]),
                ..Default::default()
            },
        });
        p.set_consent_open(true);
        shot(name);
        p.set_consent_open(false);
    }
    window.set_settings_open(false);
}

#[test]
fn full_window_state_evidence() {
    let Some(dir) = std::env::var_os("PIKATOK_U63_STATE_SHOTS")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("PIKATOK_SCREENSHOT_DIR")
                .map(|path| std::path::PathBuf::from(path).join("u63_state_screens"))
        })
    else {
        return;
    };
    fs::create_dir_all(&dir).unwrap();
    type Fixture = fn(&Path, f32, &'static str, bool);
    for (dark, name) in [(false, "light"), (true, "dark")] {
        for scale in [1., 1.5, 1.75] {
            for fixture in [tray_and_menu as Fixture, panels, pricing_and_updates] {
                let dir = dir.clone();
                std::thread::spawn(move || fixture(&dir, scale, name, dark))
                    .join()
                    .unwrap();
            }
        }
    }
}
