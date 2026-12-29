//! WCAG 对比度计算：设计变量校验的共用部分。
//!
//! 预览 example（`crates/app/examples/ui_preview.rs`）与 `cargo test` 的对比度校验
//! 共用这里的计算与校验项清单，保证预览打印的结果表与测试断言依据同一套数据。
//!
//! 本文件只做纯计算，不读写文件、不访问网络与数据库。

/// RGB 三通道。
pub type Rgb = [u8; 3];

/// 对比度校验项：用途、前景令牌、背景令牌、对比度下限。
#[derive(Clone, Debug)]
pub struct ContrastCase {
    pub label: String,
    pub foreground: String,
    pub background: String,
    pub minimum: f32,
}

/// 一条校验结果。
#[derive(Clone, Debug)]
pub struct ContrastReport {
    /// 结果表里的一行标题，形如“正文（text / bg）”。
    pub label: String,
    /// 实测对比度。
    pub ratio: f32,
    /// 要求的下限。
    pub minimum: f32,
    /// 是否达标。
    pub passed: bool,
}

/// 正文类文字的对比度下限（ui.md §2.1）。
pub const TEXT_MINIMUM: f32 = 4.5;

/// 大号读数与图形元素的对比度下限（ui.md §2.1）。
pub const GRAPHIC_MINIMUM: f32 = 3.0;

/// 分类板颜色数量（ui.md §2.1：cat-1…cat-6，第 6 色为“其他”）。
pub const CATEGORY_COUNT: usize = 6;

/// 全部校验项。
///
/// 文字类按 4.5:1 校验；分类板按图形元素 3:1 校验（ui.md §2.1）。
pub fn cases() -> Vec<ContrastCase> {
    let mut cases = vec![
        ContrastCase {
            label: "正文".to_string(),
            foreground: "text".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "正文".to_string(),
            foreground: "text".to_string(),
            background: "surface".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "中间层文字".to_string(),
            foreground: "text_mid".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "中间层文字".to_string(),
            foreground: "text_mid".to_string(),
            background: "surface".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "标签文字".to_string(),
            foreground: "text_label".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "标签文字".to_string(),
            foreground: "text_label".to_string(),
            background: "surface".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "次要文字".to_string(),
            foreground: "text_dim".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "次要文字".to_string(),
            foreground: "text_dim".to_string(),
            background: "surface".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "未选中日期".to_string(),
            foreground: "date_idle_text".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "强调文字".to_string(),
            foreground: "charge_ink".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "强调文字".to_string(),
            foreground: "charge_ink".to_string(),
            background: "surface".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "错误文字".to_string(),
            foreground: "low_text".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "错误文字".to_string(),
            foreground: "low_text".to_string(),
            background: "surface".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "正常文字".to_string(),
            foreground: "ok_text".to_string(),
            background: "bg".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "正常文字".to_string(),
            foreground: "ok_text".to_string(),
            background: "surface".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "强调底文字".to_string(),
            foreground: "on_charge".to_string(),
            background: "charge".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "状态底文字".to_string(),
            foreground: "on_status".to_string(),
            background: "low_text".to_string(),
            minimum: TEXT_MINIMUM,
        },
        ContrastCase {
            label: "状态底文字".to_string(),
            foreground: "on_status".to_string(),
            background: "ok_text".to_string(),
            minimum: TEXT_MINIMUM,
        },
    ];
    // 组件实际使用的组合
    cases.push(ContrastCase {
        label: "中性标签".to_string(),
        foreground: "text".to_string(),
        background: "hairline".to_string(),
        minimum: TEXT_MINIMUM,
    });
    cases.push(ContrastCase {
        label: "禁用文字".to_string(),
        foreground: "disabled_text".to_string(),
        background: "disabled_surface".to_string(),
        minimum: TEXT_MINIMUM,
    });
    cases.push(ContrastCase {
        label: "熄灭格上的文字".to_string(),
        foreground: "text_dim".to_string(),
        background: "charge_off".to_string(),
        minimum: TEXT_MINIMUM,
    });
    for foreground in ["text", "text_mid", "text_label", "text_dim"] {
        cases.push(ContrastCase {
            label: "更新行".into(),
            foreground: foreground.into(),
            background: "row_update".into(),
            minimum: TEXT_MINIMUM,
        });
    }
    for index in 1..=CATEGORY_COUNT {
        let name = format!("cat_{index}");
        for background in ["bg", "surface"] {
            cases.push(ContrastCase {
                label: "分类板".to_string(),
                foreground: name.clone(),
                background: background.to_string(),
                minimum: GRAPHIC_MINIMUM,
            });
        }
        // 字母标：文字压在分类板色上
        cases.push(ContrastCase {
            label: "字母标".to_string(),
            foreground: "on_status".to_string(),
            background: name.clone(),
            minimum: TEXT_MINIMUM,
        });
    }
    cases
}

/// sRGB 通道值转线性值。
pub fn srgb_to_linear(value: f32) -> f32 {
    if value <= 0.03928 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// WCAG 相对亮度。
pub fn relative_luminance(color: Rgb) -> f32 {
    0.2126 * srgb_to_linear(color[0] as f32 / 255.0)
        + 0.7152 * srgb_to_linear(color[1] as f32 / 255.0)
        + 0.0722 * srgb_to_linear(color[2] as f32 / 255.0)
}

/// WCAG 对比度。
pub fn contrast_ratio(a: Rgb, b: Rgb) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// 按校验项计算结果。令牌缺失时返回错误。
pub fn run<F>(cases: &[ContrastCase], resolve: F) -> Result<Vec<ContrastReport>, String>
where
    F: Fn(&str) -> Option<Rgb>,
{
    let mut reports = Vec::with_capacity(cases.len());
    for case in cases {
        let foreground =
            resolve(&case.foreground).ok_or_else(|| format!("缺少令牌 {}", case.foreground))?;
        let background =
            resolve(&case.background).ok_or_else(|| format!("缺少令牌 {}", case.background))?;
        let ratio = contrast_ratio(foreground, background);
        reports.push(ContrastReport {
            label: format!(
                "{}（{} / {}）",
                case.label, case.foreground, case.background
            ),
            ratio,
            minimum: case.minimum,
            passed: ratio >= case.minimum,
        });
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 十六进制颜色（`#RRGGBB`）转 RGB。
    fn hex_to_rgb(hex: &str) -> Option<Rgb> {
        let text = hex.trim().trim_start_matches('#');
        if text.len() != 6 {
            return None;
        }
        let value = u32::from_str_radix(text, 16).ok()?;
        Some([
            ((value >> 16) & 0xFF) as u8,
            ((value >> 8) & 0xFF) as u8,
            (value & 0xFF) as u8,
        ])
    }

    #[test]
    fn 对比度_黑白为二十比一() {
        let ratio = contrast_ratio([0, 0, 0], [255, 255, 255]);
        assert!((ratio - 21.0).abs() < 0.01, "实际 {ratio}");
    }

    #[test]
    fn 对比度_相同颜色为一() {
        let ratio = contrast_ratio([0x3C, 0x77, 0xB3], [0x3C, 0x77, 0xB3]);
        assert!((ratio - 1.0).abs() < 0.001, "实际 {ratio}");
    }

    #[test]
    fn 对比度_中灰约等于四点五() {
        let ratio = contrast_ratio([0x76, 0x76, 0x76], [0xFF, 0xFF, 0xFF]);
        assert!((ratio - 4.54).abs() < 0.05, "实际 {ratio}");
    }

    #[test]
    fn 对比度_交换顺序结果一致() {
        let a = [0x6B, 0x67, 0x5F];
        let b = [0xF7, 0xF6, 0xF3];
        assert!((contrast_ratio(a, b) - contrast_ratio(b, a)).abs() < f32::EPSILON);
    }

    #[test]
    fn 十六进制_解析与拒绝非法值() {
        assert_eq!(hex_to_rgb("#F7F6F3"), Some([0xF7, 0xF6, 0xF3]));
        assert_eq!(hex_to_rgb("F7F6F3"), Some([0xF7, 0xF6, 0xF3]));
        assert_eq!(hex_to_rgb("#FFF"), None);
        assert_eq!(hex_to_rgb("#GGGGGG"), None);
    }

    #[test]
    fn 校验项_覆盖文字与分类板() {
        let cases = cases();
        assert!(cases.iter().any(|case| case.foreground == "text"));
        assert_eq!(
            cases.iter().filter(|case| case.label == "分类板").count(),
            CATEGORY_COUNT * 2
        );
    }

    #[test]
    fn 校验结果_令牌缺失时报错() {
        let error = run(&cases(), |_| None).expect_err("应当报错");
        assert!(error.contains("缺少令牌"), "实际 {error}");
    }
}
