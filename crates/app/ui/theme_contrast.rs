//! 设计变量校验：读取 theme.slint 的实际令牌值计算 WCAG 对比度并断言达标。
//!
//! 作为 `cargo test -p app` 的一个测试目标运行（声明见 crates/app/Cargo.toml 的 [[test]]）。
//! 校验项清单与预览 example 共用 crates/app/ui/contrast.rs，两处结果一致。
//!
//! 本文件不读写文件、不访问网络与数据库。

mod contrast;

use contrast::{ContrastReport, Rgb};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

slint::slint! {
    #[edition = "1.19"]

    import { Theme, ThemeMode } from "theme.slint";

    export { Theme, ThemeMode }

    // 承载全局变量的根组件：全局变量挂在根组件上，需要一个根才能取到。
    export component ThemeProbe inherits Window {
        width: 8px;
        height: 8px;
    }
}

// ---------------------------------------------------------------------------
// 离屏平台
// ---------------------------------------------------------------------------

thread_local! {
    static WINDOW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    static TIME_MS: Cell<u64> = const { Cell::new(1_000) };
}

/// 把离屏窗口交给 Slint，使组件可以在没有显示器的情况下创建。
struct ProbePlatform;

impl Platform for ProbePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(window())
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(TIME_MS.with(Cell::get))
    }
}

fn set_time_ms(ms: u64) {
    TIME_MS.with(|clock| clock.set(ms));
    slint::platform::update_timers_and_animations();
}

fn advance_ms(ms: u64) {
    let end = TIME_MS.with(Cell::get) + ms;
    while TIME_MS.with(Cell::get) < end {
        let next = (TIME_MS.with(Cell::get) + 8).min(end);
        set_time_ms(next);
    }
}

fn between(value: u8, a: u8, b: u8) -> bool {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    value > lo && value < hi
}

fn window() -> Rc<MinimalSoftwareWindow> {
    WINDOW.with(|w| w.clone())
}

/// 安装离屏渲染平台。一个进程只能安装一次，重复调用会被忽略。
fn install_platform() {
    let _ = slint::platform::set_platform(Box::new(ProbePlatform));
}

// ---------------------------------------------------------------------------
// 令牌读取
// ---------------------------------------------------------------------------

/// 令牌表：名称与颜色。
type Tokens = Vec<(&'static str, Rgb)>;

fn rgb(color: slint::Color) -> Rgb {
    [color.red(), color.green(), color.blue()]
}

/// 读取当前模式下的全部颜色令牌。
fn read_tokens(theme: &Theme) -> Tokens {
    vec![
        ("bg", rgb(theme.get_bg())),
        ("surface", rgb(theme.get_surface())),
        ("row_bg", rgb(theme.get_row_bg())),
        ("row_bg_sub", rgb(theme.get_row_bg_sub())),
        ("hairline", rgb(theme.get_hairline())),
        ("text", rgb(theme.get_text())),
        ("text_mid", rgb(theme.get_text_mid())),
        ("text_label", rgb(theme.get_text_label())),
        ("date_idle_text", rgb(theme.get_date_idle_text())),
        ("text_dim", rgb(theme.get_text_dim())),
        ("charge", rgb(theme.get_charge())),
        ("charge_hover", rgb(theme.get_charge_hover())),
        ("charge_border", rgb(theme.get_charge_border())),
        ("charge_ink", rgb(theme.get_charge_ink())),
        ("charge_off", rgb(theme.get_charge_off())),
        ("select_soft", rgb(theme.get_select_soft())),
        ("quota_track", rgb(theme.get_quota_track())),
        ("toggle_knob", rgb(theme.get_toggle_knob())),
        ("toggle_knob_border", rgb(theme.get_toggle_knob_border())),
        ("window_border", rgb(theme.get_window_border())),
        ("chart_bar", rgb(theme.get_chart_bar())),
        ("ahead", rgb(theme.get_ahead())),
        ("low", rgb(theme.get_low())),
        ("ok", rgb(theme.get_ok())),
        ("tier_mid", rgb(theme.get_tier_mid())),
        ("quota_ok", rgb(theme.get_quota_ok())),
        ("quota_ahead", rgb(theme.get_quota_ahead())),
        ("quota_low", rgb(theme.get_quota_low())),
        ("heat_1", rgb(theme.get_heat_1())),
        ("heat_2", rgb(theme.get_heat_2())),
        ("heat_3", rgb(theme.get_heat_3())),
        ("heat_4", rgb(theme.get_heat_4())),
        ("badge_new", rgb(theme.get_badge_new())),
        ("badge_new_text", rgb(theme.get_badge_new_text())),
        ("low_text", rgb(theme.get_low_text())),
        ("ok_text", rgb(theme.get_ok_text())),
        ("cat_1", rgb(theme.get_cat_1())),
        ("cat_2", rgb(theme.get_cat_2())),
        ("cat_3", rgb(theme.get_cat_3())),
        ("cat_4", rgb(theme.get_cat_4())),
        ("cat_5", rgb(theme.get_cat_5())),
        ("cat_6", rgb(theme.get_cat_6())),
        ("on_charge", rgb(theme.get_on_charge())),
        ("on_status", rgb(theme.get_on_status())),
        ("focus_ring", rgb(theme.get_focus_ring())),
        ("disabled_surface", rgb(theme.get_disabled_surface())),
        ("disabled_text", rgb(theme.get_disabled_text())),
        ("row_update", rgb(theme.get_row_update())),
        ("row_new", rgb(theme.get_row_new())),
        ("hover_fill", rgb(theme.get_hover_fill())),
        ("hover_surface", rgb(theme.get_hover_surface())),
        ("progress_track", rgb(theme.get_progress_track())),
        ("progress_fill_from", rgb(theme.get_progress_fill_from())),
        ("progress_fill_to", rgb(theme.get_progress_fill_to())),
        ("progress_glow", rgb(theme.get_progress_glow())),
        ("progress_text", rgb(theme.get_progress_text())),
    ]
}

fn token(tokens: &Tokens, name: &str) -> Rgb {
    tokens
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, color)| *color)
        .unwrap_or_else(|| panic!("缺少令牌 {name}"))
}

/// 逐项校验并返回结果表。
fn reports(theme: &Theme) -> Vec<ContrastReport> {
    let tokens = read_tokens(theme);
    contrast::run(&contrast::cases(), |name| {
        tokens
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, color)| *color)
    })
    .expect("令牌齐备")
}

/// 建一个承载全局变量的组件。
fn probe() -> ThemeProbe {
    install_platform();
    ThemeProbe::new().expect("创建组件")
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[test]
fn 对比度_浅色令牌全部达标() {
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_mode(ThemeMode::Light);
    for report in reports(&theme) {
        assert!(
            report.passed,
            "{} 未通过：{:.2}:1 < {:.1}:1",
            report.label, report.ratio, report.minimum
        );
    }
}

#[test]
fn 对比度_深色令牌全部达标() {
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_mode(ThemeMode::Dark);
    for report in reports(&theme) {
        assert!(
            report.passed,
            "{} 未通过：{:.2}:1 < {:.1}:1",
            report.label, report.ratio, report.minimum
        );
    }
}

#[test]
fn 增强可读性_切换时逐处恢复色阶与字重() {
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_reduce_motion(true);
    for (mode, mid, dim, date) in [
        (
            ThemeMode::Light,
            [79, 75, 68],
            [107, 103, 95],
            [100, 97, 89],
        ),
        (
            ThemeMode::Dark,
            [191, 194, 200],
            [148, 152, 161],
            [157, 161, 170],
        ),
    ] {
        theme.set_mode(mode);
        theme.set_enhanced_readability(false);
        assert_eq!(rgb(theme.get_text_mid()), mid);
        assert_eq!(rgb(theme.get_text_dim()), dim);
        assert_eq!(rgb(theme.get_date_idle_text()), date);
        assert_eq!(rgb(theme.get_label_was_mid()), mid);
        assert_eq!(rgb(theme.get_text_was_mid()), mid);
        assert_eq!(rgb(theme.get_label_was_dim()), dim);
        assert_eq!(rgb(theme.get_mid_was_dim()), dim);
        assert_eq!(theme.get_quota_text_weight(), 500);
        theme.set_enhanced_readability(true);
        assert_eq!(theme.get_label_was_mid(), theme.get_text_label());
        assert_eq!(theme.get_label_was_dim(), theme.get_text_label());
        assert_eq!(theme.get_mid_was_dim(), theme.get_text_mid());
        assert_eq!(theme.get_text_was_mid(), theme.get_text());
        assert_eq!(theme.get_quota_text_weight(), 700);
        assert_eq!(rgb(theme.get_outline_mid()), mid);
        assert_eq!(rgb(theme.get_outline_dim()), dim);
        assert_eq!(rgb(theme.get_disabled_text()), dim);
        let levels = [
            theme.get_text(),
            theme.get_text_mid(),
            theme.get_text_label(),
            theme.get_text_dim(),
        ]
        .map(|color| contrast::relative_luminance(rgb(color)));
        assert!(levels.windows(2).all(|p| match mode {
            ThemeMode::Dark => p[0] > p[1],
            _ => p[0] < p[1],
        }));
    }
}

#[test]
fn 额度条四档_浅色对面板背景不低于三比一() {
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_mode(ThemeMode::Light);
    let tokens = read_tokens(&theme);
    for name in ["quota_ok", "tier_mid", "quota_ahead", "quota_low"] {
        let ratio = contrast::contrast_ratio(token(&tokens, name), token(&tokens, "surface"));
        assert!(
            ratio >= contrast::GRAPHIC_MINIMUM,
            "浅色 {name} / surface 只有 {ratio:.2}:1"
        );
    }
}

#[test]
fn 分类板_对背景不低于三比一() {
    let binding = probe();
    let theme = Theme::get(&binding);
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        theme.set_mode(mode);
        let tokens = read_tokens(&theme);
        for index in 1..=contrast::CATEGORY_COUNT {
            let name = format!("cat_{index}");
            for background in ["bg", "surface"] {
                let ratio =
                    contrast::contrast_ratio(token(&tokens, &name), token(&tokens, background));
                assert!(
                    ratio >= contrast::GRAPHIC_MINIMUM,
                    "{mode:?} {name} / {background} 只有 {ratio:.2}:1"
                );
            }
        }
    }
}

#[test]
fn 进度条文字_对更新卡片背景不低于四点五比一() {
    let binding = probe();
    let theme = Theme::get(&binding);
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        theme.set_mode(mode);
        let tokens = read_tokens(&theme);
        // update_card.slint：卡片根背景为 Theme.surface，进度条下一行的下载量文字用 progress_text
        let ratio =
            contrast::contrast_ratio(token(&tokens, "progress_text"), token(&tokens, "surface"));
        assert!(
            ratio >= contrast::TEXT_MINIMUM,
            "{mode:?} progress_text / surface 只有 {ratio:.2}:1"
        );
    }
}

#[test]
fn 主题模式_浅色与深色给出不同令牌() {
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_mode(ThemeMode::Light);
    let light = read_tokens(&theme);
    theme.set_mode(ThemeMode::Dark);
    let dark = read_tokens(&theme);
    assert_ne!(light, dark, "浅色与深色的令牌应不同");
}

#[test]
fn 主题模式_跟随系统读取宿主写入的系统主题() {
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_mode(ThemeMode::Auto);
    theme.set_system_dark(false);
    assert!(!theme.get_dark());
    theme.set_system_dark(true);
    assert!(theme.get_dark());
    // 显式选择优先于系统设置
    theme.set_mode(ThemeMode::Light);
    assert!(!theme.get_dark());
    theme.set_mode(ThemeMode::Dark);
    assert!(theme.get_dark());
}

#[test]
fn 结构令牌_圆角与间隙取设计值() {
    let binding = probe();
    let theme = Theme::get(&binding);
    // 电量格的小圆角
    assert_eq!(theme.get_radius_small(), 1.0);
    // 开关滑块圆角
    assert_eq!(theme.get_radius_toggle(), 7.0);
    // 细柱图柱间隙
    assert_eq!(theme.get_bar_gap(), 1.0);
    // 电量格间隙复用 4px 间距
    assert_eq!(theme.get_space_4(), 4.0);
}

#[test]
fn 主题令牌_与设计文档一致() {
    let binding = probe();
    let theme = Theme::get(&binding);
    // ui.md §2.1：浅色列
    theme.set_mode(ThemeMode::Light);
    assert_eq!(
        theme.get_window_border(),
        slint::Color::from_argb_u8(0xFF, 0xD3, 0xCE, 0xC3)
    );
    assert_eq!(
        theme.get_chart_bar(),
        slint::Color::from_argb_u8(0xFF, 0xEF, 0xC1, 0x54)
    );
    assert_eq!(
        theme.get_row_bg(),
        slint::Color::from_argb_u8(0xFF, 0xFF, 0xFF, 0xFF)
    );
    assert_eq!(
        theme.get_row_bg_sub(),
        slint::Color::from_argb_u8(0xFF, 0xF9, 0xF8, 0xF6)
    );
    assert_eq!(
        theme.get_row_update(),
        slint::Color::from_argb_u8(0xFF, 0xFF, 0xFA, 0xEE)
    );
    assert_eq!(
        theme.get_hover_fill(),
        slint::Color::from_argb_u8(0xFF, 0xF1, 0xEE, 0xE8)
    );
    assert_eq!(
        theme.get_hover_surface(),
        slint::Color::from_argb_u8(0xFF, 0xF4, 0xF2, 0xEC)
    );
    assert_eq!(
        theme.get_charge_hover(),
        slint::Color::from_argb_u8(0xFF, 0xFF, 0xD6, 0x50)
    );
    assert_eq!(
        theme.get_charge_border(),
        slint::Color::from_argb_u8(0xFF, 0xE5, 0xB3, 0x1A)
    );
    assert_eq!(
        theme.get_select_soft(),
        slint::Color::from_argb_u8(0xFF, 0xFF, 0xF5, 0xD6)
    );
    assert_eq!(
        theme.get_quota_track(),
        slint::Color::from_argb_u8(0xFF, 0xE3, 0xDE, 0xD3)
    );
    assert_eq!(
        theme.get_toggle_knob(),
        slint::Color::from_argb_u8(0xFF, 0xFF, 0xFF, 0xFF)
    );
    assert_eq!(
        theme.get_toggle_knob_border(),
        slint::Color::from_argb_u8(0xFF, 0xB8, 0xB1, 0xA3)
    );
    assert_eq!(
        theme.get_ok(),
        slint::Color::from_argb_u8(0xFF, 0x18, 0xA3, 0x5F)
    );
    assert_eq!(
        theme.get_tier_mid(),
        slint::Color::from_argb_u8(0xFF, 0x7F, 0xA0, 0x39)
    );
    assert_eq!(
        theme.get_ahead(),
        slint::Color::from_argb_u8(0xFF, 0xDF, 0x76, 0x0A)
    );
    assert_eq!(
        theme.get_low(),
        slint::Color::from_argb_u8(0xFF, 0xD9, 0x3A, 0x3A)
    );
    assert_eq!(
        theme.get_quota_ok(),
        slint::Color::from_argb_u8(0xFF, 0x3B, 0xA7, 0x74)
    );
    assert_eq!(
        theme.get_quota_ahead(),
        slint::Color::from_argb_u8(0xFF, 0xEA, 0x73, 0x2E)
    );
    assert_eq!(
        theme.get_quota_low(),
        slint::Color::from_argb_u8(0xFF, 0xEE, 0x5A, 0x5A)
    );
    // ui.md §2.1：深色列
    theme.set_mode(ThemeMode::Dark);
    assert_eq!(
        theme.get_window_border(),
        slint::Color::from_argb_u8(0xFF, 0x45, 0x42, 0x3D)
    );
    assert_eq!(
        theme.get_chart_bar(),
        slint::Color::from_argb_u8(0xFF, 0xE6, 0xC1, 0x58)
    );
    assert_eq!(
        theme.get_bg(),
        slint::Color::from_argb_u8(0xFF, 0x14, 0x14, 0x16)
    );
    assert_eq!(
        theme.get_surface(),
        slint::Color::from_argb_u8(0xFF, 0x1D, 0x1D, 0x1F)
    );
    assert_eq!(
        theme.get_row_bg(),
        slint::Color::from_argb_u8(0xFF, 0x14, 0x14, 0x16)
    );
    assert_eq!(
        theme.get_row_bg_sub(),
        slint::Color::from_argb_u8(0xFF, 0x1D, 0x1D, 0x1F)
    );
    assert_eq!(
        theme.get_row_update(),
        slint::Color::from_argb_u8(0xFF, 0x1D, 0x1C, 0x1C)
    );
    assert_eq!(
        theme.get_hover_fill(),
        slint::Color::from_argb_u8(0xFF, 0x21, 0x22, 0x25)
    );
    assert_eq!(
        theme.get_hover_surface(),
        slint::Color::from_argb_u8(0xFF, 0x27, 0x28, 0x29)
    );
    assert_eq!(
        theme.get_hairline(),
        slint::Color::from_argb_u8(0xFF, 0x30, 0x2E, 0x2B)
    );
    assert_eq!(
        theme.get_text(),
        slint::Color::from_argb_u8(0xFF, 0xED, 0xEE, 0xF0)
    );
    assert_eq!(
        theme.get_text_mid(),
        slint::Color::from_argb_u8(0xFF, 0xE4, 0xE6, 0xEA)
    );
    assert_eq!(
        theme.get_text_label(),
        slint::Color::from_argb_u8(0xFF, 0xD8, 0xDA, 0xDF)
    );
    assert_eq!(
        theme.get_text_dim(),
        slint::Color::from_argb_u8(0xFF, 0xC6, 0xC9, 0xCF)
    );
    assert_eq!(
        theme.get_outline_dim(),
        slint::Color::from_argb_u8(0xFF, 0x94, 0x98, 0xA1)
    );
    assert_eq!(
        theme.get_outline_mid(),
        slint::Color::from_argb_u8(0xFF, 0xBF, 0xC2, 0xC8)
    );
    assert_eq!(theme.get_date_idle_text(), theme.get_text_mid());
    assert_eq!(theme.get_disabled_text(), theme.get_outline_dim());
    assert_eq!(
        theme.get_charge_off(),
        slint::Color::from_argb_u8(0xFF, 0x2B, 0x2C, 0x2F)
    );
    assert_eq!(
        theme.get_select_soft(),
        slint::Color::from_argb_u8(0xFF, 0x2B, 0x2C, 0x2F)
    );
    assert_eq!(
        theme.get_quota_track(),
        slint::Color::from_argb_u8(0xFF, 0x2B, 0x2C, 0x2F)
    );
    assert_eq!(
        theme.get_toggle_knob(),
        slint::Color::from_argb_u8(0xFF, 0x14, 0x14, 0x16)
    );
    assert_eq!(
        theme.get_toggle_knob_border(),
        slint::Color::from_argb_u8(0x00, 0x00, 0x00, 0x00)
    );
    assert_eq!(
        theme.get_ok(),
        slint::Color::from_argb_u8(0xFF, 0x45, 0xB9, 0x82)
    );
    assert_eq!(
        theme.get_tier_mid(),
        slint::Color::from_argb_u8(0xFF, 0x9C, 0xC7, 0x42)
    );
    assert_eq!(theme.get_quota_ok(), theme.get_ok());
    assert_eq!(theme.get_quota_ahead(), theme.get_ahead());
    assert_eq!(theme.get_quota_low(), theme.get_low());
    assert_eq!(
        theme.get_ahead(),
        slint::Color::from_argb_u8(0xFF, 0xF0, 0x94, 0x33)
    );
    assert_eq!(
        theme.get_low(),
        slint::Color::from_argb_u8(0xFF, 0xEE, 0x57, 0x57)
    );
    assert_eq!(
        theme.get_charge_hover(),
        slint::Color::from_argb_u8(0xFF, 0xFF, 0xDE, 0x6E)
    );
    assert_eq!(
        theme.get_charge_border(),
        slint::Color::from_argb_u8(0xFF, 0xFF, 0xE3, 0x8C)
    );
    assert_eq!(
        theme.get_cat_6(),
        slint::Color::from_argb_u8(0xFF, 0x9E, 0xA2, 0xA8)
    );
    // ui.md §2.2：字号
    assert_eq!(theme.get_font_size_xs(), 12.0);
    assert_eq!(theme.get_font_size_sm(), 13.0);
    assert_eq!(theme.get_font_size_md(), 14.0);
    assert_eq!(theme.get_font_size_lg(), 16.0);
    assert_eq!(theme.get_font_size_title(), 18.0);
    assert_eq!(theme.get_font_size_xl(), 21.0);
    assert_eq!(theme.get_font_size_hero(), 30.0);
    // ui.md §2.2：字重
    assert_eq!(theme.get_font_weight_regular(), 500);
    assert_eq!(theme.get_font_weight_strong(), 700);
    // ui.md §2.2：间距与行高
    assert_eq!(theme.get_space_20(), 20.0);
    assert_eq!(theme.get_row_height_table(), 34.0);
    assert_eq!(theme.get_row_height_list(), 42.0);
    assert_eq!(theme.get_client_bar_height(), 72.0);
    // ui.md §4.1：主窗口标题栏与时间范围行高；
    // 窗口默认与最小尺寸由 Rust 侧的 DEFAULT_WINDOW_* 常量给出，theme.slint 不再保留窗口尺寸令牌
    assert_eq!(theme.get_titlebar_height(), 40.0);
    assert_eq!(theme.get_range_row_height(), 42.0);
    assert_eq!(theme.get_table_pad_right(), 36.0);
    // ui.md §2.3：动效时长
    theme.set_reduce_motion(false);
    assert_eq!(theme.get_motion_chart_swap(), 360);
    assert_eq!(theme.get_motion_row_hover_in(), 40);
    assert_eq!(theme.get_motion_hover_in(), 40);
    assert_eq!(theme.get_motion_hover_out(), 200);
    assert_eq!(theme.get_motion_row_hover_out(), 200);
    assert_eq!(theme.get_hold_row_update(), 50);
    // ui.md §2.3：拖拽放大倍率（不随减少动画变化）
    assert!((theme.get_drag_scale() - 1.14).abs() < 0.0001);
    assert_eq!(theme.get_motion_popup(), 160);
    assert_eq!(theme.get_popup_leave(), 80);
    assert_eq!(theme.get_motion_date_popup(), 220);
    assert_eq!(theme.get_motion_scroll(), 120);
    assert_eq!(theme.get_motion_back_top_collapse(), 160);
    assert_eq!(theme.get_motion_drawer(), 240);
    assert_eq!(theme.get_motion_theme(), 240);
    theme.set_reduce_motion(true);
    assert_eq!(theme.get_motion_chart_swap(), 0);
    assert_eq!(theme.get_motion_row_hover_in(), 0);
    assert_eq!(theme.get_motion_hover_out(), 0);
    assert_eq!(theme.get_motion_row_hover_out(), 0);
    assert_eq!(theme.get_motion_popup(), 0);
    assert_eq!(theme.get_popup_leave(), 80);
    assert_eq!(theme.get_motion_date_popup(), 0);
    assert_eq!(theme.get_motion_scroll(), 0);
    assert_eq!(theme.get_motion_back_top_collapse(), 0);
    assert_eq!(theme.get_motion_drawer(), 0);
    assert_eq!(theme.get_motion_theme(), 0);
}

#[test]
fn 主题令牌_新增颜色与设计文档一致() {
    let binding = probe();
    let theme = Theme::get(&binding);
    // ui.md §2.1：浅色列
    theme.set_mode(ThemeMode::Light);
    assert_eq!(
        theme.get_text_mid(),
        slint::Color::from_argb_u8(0xFF, 0x2B, 0x29, 0x25)
    );
    assert_eq!(
        theme.get_text_label(),
        slint::Color::from_argb_u8(0xFF, 0x38, 0x35, 0x2F)
    );
    assert_eq!(
        theme.get_text_dim(),
        slint::Color::from_argb_u8(0xFF, 0x46, 0x42, 0x3C)
    );
    assert_eq!(
        theme.get_outline_dim(),
        slint::Color::from_argb_u8(0xFF, 0x6B, 0x67, 0x5F)
    );
    assert_eq!(
        theme.get_outline_mid(),
        slint::Color::from_argb_u8(0xFF, 0x4F, 0x4B, 0x44)
    );
    assert_eq!(theme.get_date_idle_text(), theme.get_text_mid());
    assert_eq!(theme.get_disabled_text(), theme.get_outline_dim());
    assert_eq!(
        theme.get_tier_mid(),
        slint::Color::from_argb_u8(0xFF, 0x7F, 0xA0, 0x39)
    );
    assert_eq!(
        theme.get_heat_1(),
        slint::Color::from_argb_u8(0xFF, 0xCD, 0xE7, 0xD6)
    );
    assert_eq!(
        theme.get_heat_2(),
        slint::Color::from_argb_u8(0xFF, 0x93, 0xCF, 0xAA)
    );
    assert_eq!(
        theme.get_heat_3(),
        slint::Color::from_argb_u8(0xFF, 0x58, 0xB0, 0x81)
    );
    assert_eq!(
        theme.get_heat_4(),
        slint::Color::from_argb_u8(0xFF, 0x2E, 0x8B, 0x5B)
    );
    // ui.md §2.1：深色列
    theme.set_mode(ThemeMode::Dark);
    assert_eq!(
        theme.get_tier_mid(),
        slint::Color::from_argb_u8(0xFF, 0x9C, 0xC7, 0x42)
    );
    assert_eq!(
        theme.get_heat_1(),
        slint::Color::from_argb_u8(0xFF, 0x23, 0x40, 0x2F)
    );
    assert_eq!(
        theme.get_heat_2(),
        slint::Color::from_argb_u8(0xFF, 0x2F, 0x6B, 0x4A)
    );
    assert_eq!(
        theme.get_heat_3(),
        slint::Color::from_argb_u8(0xFF, 0x43, 0xA0, 0x6F)
    );
    assert_eq!(
        theme.get_heat_4(),
        slint::Color::from_argb_u8(0xFF, 0x66, 0xC8, 0x92)
    );
    // “New”标签底色两种主题相同，标签内文字为白色
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        theme.set_mode(mode);
        assert_eq!(
            theme.get_badge_new(),
            slint::Color::from_argb_u8(0xFF, 0xCA, 0x26, 0x3D)
        );
        assert_eq!(
            theme.get_badge_new_text(),
            slint::Color::from_argb_u8(0xFF, 0xFF, 0xFF, 0xFF)
        );
    }
}

#[test]
fn 透明色令牌_完全透明() {
    let binding = probe();
    let theme = Theme::get(&binding);
    assert_eq!(
        theme.get_transparent_color(),
        slint::Color::from_argb_u8(0, 0, 0, 0)
    );
}

#[test]
fn 悬停底色_亮度差小于选中底色() {
    let binding = probe();
    let theme = Theme::get(&binding);
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        theme.set_mode(mode);
        let tokens = read_tokens(&theme);
        let lum = |name: &str| contrast::relative_luminance(token(&tokens, name));
        let charge_off = lum("charge_off");

        let bg = lum("bg");
        let hover_fill_diff = (lum("hover_fill") - bg).abs();
        let charge_off_bg_diff = (charge_off - bg).abs();
        assert!(
            hover_fill_diff < charge_off_bg_diff,
            "{mode:?} hover_fill 对 bg 亮度差 {hover_fill_diff:.4} 应小于 charge_off 对 bg {charge_off_bg_diff:.4}"
        );

        let surface = lum("surface");
        let hover_surface_diff = (lum("hover_surface") - surface).abs();
        let charge_off_surface_diff = (charge_off - surface).abs();
        assert!(
            hover_surface_diff < charge_off_surface_diff,
            "{mode:?} hover_surface 对 surface 亮度差 {hover_surface_diff:.4} 应小于 charge_off 对 surface {charge_off_surface_diff:.4}"
        );
    }
}

#[test]
fn 主题渐变_未启用时切换立即到位() {
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_mode(ThemeMode::Light);
    assert_eq!(theme.get_shade(), 0.0);
    assert_eq!(
        theme.get_bg(),
        slint::Color::from_argb_u8(0xFF, 0xF9, 0xF8, 0xF6)
    );
    theme.set_mode(ThemeMode::Dark);
    assert_eq!(theme.get_shade(), 1.0);
    assert_eq!(
        theme.get_bg(),
        slint::Color::from_argb_u8(0xFF, 0x14, 0x14, 0x16)
    );
    theme.set_mode(ThemeMode::Light);
    assert_eq!(theme.get_shade(), 0.0);
    assert_eq!(
        theme.get_bg(),
        slint::Color::from_argb_u8(0xFF, 0xF9, 0xF8, 0xF6)
    );
}

#[test]
fn 主题渐变_启用后中途过渡并精确到位() {
    set_time_ms(1_000);
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_reduce_motion(false);
    theme.set_mode(ThemeMode::Dark);
    let dark_bg = theme.get_bg();
    let dark_surface = theme.get_surface();
    let dark_row_new = theme.get_row_new();
    let dark_charge = theme.get_charge();
    let dark_outline_dim = theme.get_outline_dim();
    let dark_ahead = theme.get_ahead();
    let dark_low = theme.get_low();

    theme.set_mode(ThemeMode::Light);
    let light_bg = theme.get_bg();
    let light_row_new = theme.get_row_new();
    let light_charge = theme.get_charge();

    theme.invoke_enable_theme_motion();
    assert_eq!(theme.get_shade(), 0.0);
    set_time_ms(1_000);

    theme.set_mode(ThemeMode::Dark);
    // 切换首帧不闪到目标色，但托盘图标用的 final_* 直接取目标主题色。
    assert_eq!(theme.get_shade(), 0.0);
    assert_eq!(theme.get_bg(), light_bg);
    assert_eq!(theme.get_final_text_dim(), dark_outline_dim);
    assert_eq!(theme.get_final_charge(), dark_charge);
    assert_eq!(theme.get_final_ahead(), dark_ahead);
    assert_eq!(theme.get_final_low(), dark_low);

    slint::platform::update_timers_and_animations();
    assert_eq!(theme.get_shade(), 0.0);

    advance_ms(120);
    let shade = theme.get_shade();
    assert!((shade - 0.875).abs() < 0.001, "实际 shade={shade}");
    let mid_bg = theme.get_bg();
    assert!(between(mid_bg.red(), light_bg.red(), dark_bg.red()));
    assert!(between(mid_bg.green(), light_bg.green(), dark_bg.green()));
    assert!(between(mid_bg.blue(), light_bg.blue(), dark_bg.blue()));
    let mid_row_new = theme.get_row_new();
    assert!(between(
        mid_row_new.alpha(),
        light_row_new.alpha(),
        dark_row_new.alpha()
    ));
    assert!(between(
        mid_row_new.red(),
        light_row_new.red(),
        dark_row_new.red()
    ));
    assert!(between(
        mid_row_new.green(),
        light_row_new.green(),
        dark_row_new.green()
    ));
    assert!(between(
        mid_row_new.blue(),
        light_row_new.blue(),
        dark_row_new.blue()
    ));
    let mid_charge = theme.get_charge();
    assert!(between(
        mid_charge.blue(),
        light_charge.blue(),
        dark_charge.blue()
    ));

    advance_ms(120);
    assert_eq!(theme.get_shade(), 1.0);
    assert_eq!(theme.get_bg(), dark_bg);
    assert_eq!(theme.get_surface(), dark_surface);
    assert_eq!(theme.get_row_new(), dark_row_new);
    assert_eq!(theme.get_charge(), dark_charge);
}

#[test]
fn 主题渐变_中途折返不跳变() {
    set_time_ms(2_000);
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_reduce_motion(false);
    theme.set_mode(ThemeMode::Light);
    let light_bg = theme.get_bg();
    theme.invoke_enable_theme_motion();
    set_time_ms(2_000);

    theme.set_mode(ThemeMode::Dark);
    slint::platform::update_timers_and_animations();
    advance_ms(64);
    let mid_shade = theme.get_shade();
    let mid_bg = theme.get_bg();
    assert!(mid_shade > 0.0 && mid_shade < 1.0);

    // 中途折返回浅色，折返瞬间不跳变。
    theme.set_mode(ThemeMode::Light);
    assert_eq!(theme.get_shade(), mid_shade);
    assert_eq!(theme.get_bg(), mid_bg);
    slint::platform::update_timers_and_animations();
    assert!((theme.get_shade() - mid_shade).abs() < 0.0001);
    assert_eq!(theme.get_bg(), mid_bg);

    advance_ms(64);
    let back_shade = theme.get_shade();
    assert!(back_shade > 0.0 && back_shade < mid_shade);

    advance_ms(176);
    assert_eq!(theme.get_shade(), 0.0);
    assert_eq!(theme.get_bg(), light_bg);
}

#[test]
fn 主题渐变_减少动画时立即到位() {
    set_time_ms(3_000);
    let binding = probe();
    let theme = Theme::get(&binding);
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    theme.invoke_enable_theme_motion();
    theme.set_mode(ThemeMode::Dark);
    slint::platform::update_timers_and_animations();
    assert_eq!(theme.get_shade(), 1.0);
    assert_eq!(
        theme.get_bg(),
        slint::Color::from_argb_u8(0xFF, 0x14, 0x14, 0x16)
    );
}
