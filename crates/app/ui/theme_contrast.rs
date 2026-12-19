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
use std::rc::Rc;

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
}

/// 把离屏窗口交给 Slint，使组件可以在没有显示器的情况下创建。
struct ProbePlatform;

impl Platform for ProbePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(window())
    }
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
        ("hairline", rgb(theme.get_hairline())),
        ("text", rgb(theme.get_text())),
        ("text_mid", rgb(theme.get_text_mid())),
        ("text_dim", rgb(theme.get_text_dim())),
        ("charge", rgb(theme.get_charge())),
        ("charge_ink", rgb(theme.get_charge_ink())),
        ("charge_off", rgb(theme.get_charge_off())),
        ("window_border", rgb(theme.get_window_border())),
        ("chart_bar", rgb(theme.get_chart_bar())),
        ("ahead", rgb(theme.get_ahead())),
        ("low", rgb(theme.get_low())),
        ("ok", rgb(theme.get_ok())),
        ("tier_mid", rgb(theme.get_tier_mid())),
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
    // ui.md §2.1：窗口边框与柱状图柱色
    theme.set_mode(ThemeMode::Light);
    assert_eq!(
        theme.get_window_border(),
        slint::Color::from_argb_u8(0xFF, 0xD3, 0xCE, 0xC3)
    );
    assert_eq!(
        theme.get_chart_bar(),
        slint::Color::from_argb_u8(0xFF, 0xE8, 0xB8, 0x4A)
    );
    theme.set_mode(ThemeMode::Dark);
    assert_eq!(
        theme.get_window_border(),
        slint::Color::from_argb_u8(0xFF, 0x40, 0x43, 0x4A)
    );
    assert_eq!(
        theme.get_chart_bar(),
        slint::Color::from_argb_u8(0xFF, 0xD3, 0xB0, 0x4E)
    );
    // ui.md §2.1：深色主题的中性冷灰
    assert_eq!(
        theme.get_bg(),
        slint::Color::from_argb_u8(0xFF, 0x13, 0x14, 0x16)
    );
    assert_eq!(
        theme.get_surface(),
        slint::Color::from_argb_u8(0xFF, 0x1B, 0x1C, 0x1F)
    );
    assert_eq!(
        theme.get_hairline(),
        slint::Color::from_argb_u8(0xFF, 0x2C, 0x2E, 0x33)
    );
    assert_eq!(
        theme.get_text(),
        slint::Color::from_argb_u8(0xFF, 0xED, 0xEE, 0xF0)
    );
    assert_eq!(
        theme.get_text_mid(),
        slint::Color::from_argb_u8(0xFF, 0xBF, 0xC2, 0xC8)
    );
    assert_eq!(
        theme.get_text_dim(),
        slint::Color::from_argb_u8(0xFF, 0x94, 0x98, 0xA1)
    );
    assert_eq!(
        theme.get_charge_off(),
        slint::Color::from_argb_u8(0xFF, 0x2A, 0x2C, 0x31)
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
    assert_eq!(theme.get_client_bar_height(), 64.0);
    // ui.md §4.1：主窗口标题栏与时间范围行高；
    // 窗口默认与最小尺寸由 Rust 侧的 DEFAULT_WINDOW_* 常量给出，theme.slint 不再保留窗口尺寸令牌
    assert_eq!(theme.get_titlebar_height(), 40.0);
    assert_eq!(theme.get_range_row_height(), 36.0);
}

#[test]
fn 主题令牌_新增颜色与设计文档一致() {
    let binding = probe();
    let theme = Theme::get(&binding);
    // ui.md §2.1：浅色列
    theme.set_mode(ThemeMode::Light);
    assert_eq!(
        theme.get_text_mid(),
        slint::Color::from_argb_u8(0xFF, 0x4F, 0x4B, 0x44)
    );
    assert_eq!(
        theme.get_tier_mid(),
        slint::Color::from_argb_u8(0xFF, 0x8D, 0xB4, 0x3B)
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
        slint::Color::from_argb_u8(0xFF, 0xA8, 0xCC, 0x5A)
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
fn 阴影令牌_默认为零() {
    let binding = probe();
    let theme = Theme::get(&binding);
    // ui.md §1.2 不用卡片阴影，默认零偏移、零模糊
    assert_eq!(theme.get_shadow_offset_x(), 0.0);
    assert_eq!(theme.get_shadow_offset_y(), 0.0);
    assert_eq!(theme.get_shadow_blur(), 0.0);
    assert_eq!(theme.get_shadow_spread(), 0.0);
    assert_eq!(
        theme.get_shadow_color(),
        slint::Color::from_argb_u8(0, 0, 0, 0)
    );
}
