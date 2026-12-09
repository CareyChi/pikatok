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
        ("text_dim", rgb(theme.get_text_dim())),
        ("charge", rgb(theme.get_charge())),
        ("charge_ink", rgb(theme.get_charge_ink())),
        ("charge_off", rgb(theme.get_charge_off())),
        ("window_border", rgb(theme.get_window_border())),
        ("chart_bar", rgb(theme.get_chart_bar())),
        ("ahead", rgb(theme.get_ahead())),
        ("low", rgb(theme.get_low())),
        ("ok", rgb(theme.get_ok())),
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
        slint::Color::from_argb_u8(0xFF, 0xD9, 0xA9, 0x4A)
    );
    theme.set_mode(ThemeMode::Dark);
    assert_eq!(
        theme.get_window_border(),
        slint::Color::from_argb_u8(0xFF, 0x45, 0x42, 0x3C)
    );
    assert_eq!(
        theme.get_chart_bar(),
        slint::Color::from_argb_u8(0xFF, 0xC9, 0xA4, 0x5C)
    );
    // ui.md §2.2：标题栏名称字号
    assert_eq!(theme.get_font_size_title(), 17.0);
    // ui.md §4：主窗口默认与最小尺寸
    assert_eq!(theme.get_main_default_width(), 986.0);
    assert_eq!(theme.get_main_default_height(), 616.0);
    assert_eq!(theme.get_main_min_width(), 960.0);
    assert_eq!(theme.get_main_min_height(), 600.0);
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
