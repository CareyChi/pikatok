//! 基础组件预览与设计变量校验。
//!
//! 用法：
//!   cargo run -p app --example ui_preview
//!
//! 产出：
//!   1. 全部基础组件的浅色 / 深色、100% / 150% 缩放画面，PNG 写入系统临时目录（不入库）；
//!   2. WCAG 对比度校验（正文、次要文字、强调文字、状态文字、分类板）；
//!   3. 数字等宽验证（系统界面字体与等宽字体的数字步进宽度）。
//!
//! 画面内容全部为虚构数据，不含任何真实数据与说明性文字。

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType, TargetPixel,
};
use slint::platform::{Platform, PlatformError, WindowAdapter};
use slint::{Color, ComponentHandle, LogicalSize};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::rc::Rc;

// 对比度的计算与校验项清单与测试目标共用，避免两处结果不一致。
#[path = "../ui/contrast.rs"]
mod contrast;

// ---------------------------------------------------------------------------
// 预览画面
// ---------------------------------------------------------------------------

slint::slint! {
    #[edition = "1.19"]

    import { Theme, ThemeMode } from "../ui/theme.slint";
    import { Button } from "../ui/widgets/button.slint";
    import { Toggle } from "../ui/widgets/toggle.slint";
    import { TextField } from "../ui/widgets/text_field.slint";
    import { Select } from "../ui/widgets/select.slint";
    import { Tag, TagTone } from "../ui/widgets/tag.slint";
    import { Badge, BadgeTone } from "../ui/widgets/badge.slint";
    import { ProgressBar } from "../ui/widgets/progress_bar.slint";
    import { Card } from "../ui/widgets/card.slint";
    import { BatteryCell, BatteryCells } from "../ui/widgets/battery_cell.slint";
    import { Readout, ReadoutSize } from "../ui/widgets/readout.slint";
    import { LetterMark } from "../ui/widgets/letter_mark.slint";
    import { BarChart } from "../ui/widgets/bar_chart.slint";
    import { StepChart } from "../ui/widgets/step_chart.slint";
    import { LineChart } from "../ui/widgets/line_chart.slint";

    export { Theme, ThemeMode }

    export component PreviewGallery inherits Window {
        width: 960px;
        height: 1480px;
        background: Theme.bg;

        // 数字等宽验证用的探测区：探测量下两个相同数字的步进宽度
        in property <bool> probe-mode: false;
        // 输入框文字垂直位置验证用的探测区
        in property <bool> probe-field-mode: false;
        in property <string> probe-family: "";
        in property <string> probe-digit: "0";

        // 图表数据由 Rust 侧计算后传入（dev-ui.md §1.2）
        in property <[float]> hour-values: [];
        in property <[float]> cell-fills: [];
        in property <[float]> threshold-x: [];
        in property <string> line-path: "";
        in property <string> marker-path: "";
        in property <string> step-path: "";

        if root.probe-mode : Rectangle {
            x: 0;
            y: 0;
            width: 240px;
            height: 120px;
            background: Theme.surface;
            Text {
                x: 20px;
                y: 20px;
                text: root.probe-digit + root.probe-digit;
                color: Theme.text;
                font-size: 40px;
                font-family: root.probe-family;
                wrap: no-wrap;
            }
        }

        // 输入框文字垂直位置验证：上为占位文字，下为已填写的同字形文字，
        // 两者的墨迹行应当落在同一垂直位置。
        if root.probe-field-mode : Rectangle {
            x: 0;
            y: 0;
            width: 240px;
            height: 120px;
            background: Theme.surface;
            TextField { x: 0px; y: 0px; width: 200px; placeholder: "MM"; }
            TextField { x: 0px; y: 40px; width: 200px; text: "MM"; }
        }

        if !root.probe-mode && !root.probe-field-mode : VerticalLayout {
            padding-left: Theme.space_16;
            padding-right: Theme.space_16;
            padding-top: Theme.space_16;
            padding-bottom: Theme.space_16;
            spacing: Theme.space_12;

            HorizontalLayout {
                spacing: Theme.space_8;
                Text {
                    text: @tr("基础组件");
                    color: Theme.text;
                    font-size: Theme.font_size_xl;
                    font-family: Theme.font_ui;
                }
                Text {
                    text: @tr("浅色 / 深色");
                    color: Theme.text_dim;
                    font-size: Theme.font_size_sm;
                    font-family: Theme.font_ui;
                }
            }

            // 按钮
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("按钮"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_8;
                    Button { text: @tr("默认"); }
                    Button { text: @tr("悬停"); preview-hover: true; }
                    Button { text: @tr("按下"); preview-pressed: true; }
                    Button { text: @tr("禁用"); enabled: false; }
                    Button { text: @tr("聚焦"); preview-focus: true; }
                    Button { text: @tr("主要"); primary: true; }
                    Button { text: @tr("主要悬停"); primary: true; preview-hover: true; }
                    Button { text: @tr("危险"); danger: true; }
                }
                HorizontalLayout {
                    spacing: Theme.space_8;
                    Button { text: @tr("长文本按钮"); }
                    Button { text: @tr("主要长文本按钮"); primary: true; }
                }
            }

            // 开关
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("开关"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    spacing: Theme.space_8;
                    Toggle { }
                    Toggle { checked: true; }
                    Toggle { preview-hover: true; }
                    Toggle { preview-pressed: true; }
                    Toggle { preview-focus: true; }
                    Toggle { checked: true; preview-focus: true; }
                    Toggle { enabled: false; }
                    Toggle { checked: true; enabled: false; }
                }
            }

            // 输入框
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("输入框"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_8;
                    TextField { max-width: 200px; placeholder: @tr("占位文字"); }
                    TextField { max-width: 200px; text: @tr("已填写"); }
                    TextField { max-width: 200px; text: @tr("长文本输入内容"); }
                }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_8;
                    TextField { max-width: 200px; placeholder: @tr("占位文字"); preview-hover: true; }
                    TextField { max-width: 200px; text: @tr("聚焦"); preview-focus: true; }
                    TextField { max-width: 200px; text: @tr("禁用"); enabled: false; }
                }
            }

            // 下拉
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("下拉"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_8;
                    Select {
                        min-width: 200px;
                        max-width: 200px;
                        text: @tr("已选择");
                        options: [@tr("选项一"), @tr("选项二"), @tr("选项三")];
                        selected-index: 1;
                    }
                    Select {
                        min-width: 200px;
                        max-width: 200px;
                        text: @tr("展开");
                        options: [@tr("选项一"), @tr("选项二"), @tr("选项三")];
                        open: true;
                    }
                    Select {
                        min-width: 200px;
                        max-width: 200px;
                        text: @tr("禁用");
                        options: [@tr("选项一"), @tr("选项二")];
                        enabled: false;
                    }
                }
            }

            // 标签与徽标
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("标签"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_8;
                    Tag { text: @tr("中性"); }
                    Tag { text: @tr("强调"); tone: TagTone.charge; }
                    Tag { text: @tr("错误"); tone: TagTone.low; }
                    Tag { text: @tr("正常"); tone: TagTone.ok; }
                    Tag { text: @tr("档位 T2 >200K"); tone: TagTone.charge; outline: true; }
                    Tag { text: @tr("长标签文字"); }
                }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_8;
                    Badge { text: "12"; }
                    Badge { text: "12"; tone: BadgeTone.charge; }
                    Badge { text: "12"; tone: BadgeTone.low; }
                    Badge { text: "12"; tone: BadgeTone.ok; }
                    Badge { text: "12"; enabled: false; }
                }
            }

            // 进度条
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("进度条"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                VerticalLayout {
                    spacing: Theme.space_8;
                    ProgressBar { value: 0; }
                    ProgressBar { value: 0.38; }
                    ProgressBar { value: 1; }
                    ProgressBar { indeterminate: true; }
                    ProgressBar { value: 0.6; enabled: false; }
                }
            }

            // 卡片
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("卡片"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_8;
                    Card { min-width: 280px; max-width: 280px; title: @tr("卡片标题"); }
                    Card { min-width: 280px; max-width: 280px; title: @tr("月度等价费用汇总与用量趋势概览面板"); }
                    Card { min-width: 280px; max-width: 280px; title: @tr("禁用卡片"); enabled: false; }
                }
            }

            // 电量格
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("电量格"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                VerticalLayout {
                    spacing: Theme.space_8;
                    HorizontalLayout {
                        alignment: start;
                        spacing: Theme.space_16;
                        Text { text: @tr("剩余"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                        BatteryCells { fills: root.cell-fills; color: Theme.charge; }
                    }
                    HorizontalLayout {
                        alignment: start;
                        spacing: Theme.space_16;
                        Text { text: @tr("超前"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                        BatteryCells { fills: root.cell-fills; color: Theme.ahead; }
                    }
                    HorizontalLayout {
                        alignment: start;
                        spacing: Theme.space_16;
                        Text { text: @tr("耗尽"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                        BatteryCells { fills: [0,0,0,0,0,0,0,0,0,0]; color: Theme.low; }
                    }
                    HorizontalLayout {
                        alignment: start;
                        spacing: Theme.space_16;
                        Text { text: @tr("部分"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                        BatteryCell { fill: 0.4; color: Theme.charge; }
                    }
                }
            }

            // 读数
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("读数"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    alignment: start;
                    spacing: Theme.space_24;
                    Readout { value: "12.48"; unit: "$"; size: ReadoutSize.hero; }
                    Readout { value: "1.2M"; unit: @tr("token"); size: ReadoutSize.large; }
                    Readout { value: "38"; unit: "%"; caption: @tr("次要说明"); }
                    Readout { value: "—"; muted: true; }
                }
            }

            // 字母标
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("字母标"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                HorizontalLayout {
                    spacing: Theme.space_8;
                    LetterMark { text: "CX"; color: Theme.cat_1; }
                    LetterMark { text: "DS"; color: Theme.cat_2; }
                    LetterMark { text: "CC"; color: Theme.cat_3; }
                    LetterMark { text: "OA"; color: Theme.cat_4; }
                    LetterMark { text: "GB"; color: Theme.cat_5; }
                    LetterMark { text: "OT"; color: Theme.cat_6; }
                }
            }

            // 细柱图
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("细柱图"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                BarChart { values: root.hour-values; highlight-index: 12; }
            }

            // 折线
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("折线"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                LineChart {
                    path: root.line-path;
                    marker-path: root.marker-path;
                    marker-x: 0.72;
                    marker-label: @tr("回满");
                }
            }

            // 台阶图
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("台阶图"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                StepChart { path: root.step-path; threshold-x: root.threshold-x; }
            }

            // 状态
            VerticalLayout {
                spacing: Theme.space_8;
                Text { text: @tr("状态"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                VerticalLayout {
                    spacing: Theme.space_8;
                    HorizontalLayout {
                        spacing: Theme.space_8;
                        Text { text: @tr("加载中"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                        ProgressBar { indeterminate: true; }
                    }
                    HorizontalLayout {
                        spacing: Theme.space_8;
                        Text { text: @tr("空"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                        Readout { value: "—"; muted: true; }
                    }
                    HorizontalLayout {
                        spacing: Theme.space_8;
                        Text { text: @tr("错误"); color: Theme.text_dim; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                        Text { text: @tr("凭据已过期"); color: Theme.low_text; font-size: Theme.font_size_sm; font-family: Theme.font_ui; }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 离屏渲染
// ---------------------------------------------------------------------------

thread_local! {
    static WINDOW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
}

/// 把离屏窗口交给 Slint，使组件可以在没有显示器的情况下渲染。
struct PreviewPlatform;

impl Platform for PreviewPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(window())
    }
}

fn window() -> Rc<MinimalSoftwareWindow> {
    WINDOW.with(|w| w.clone())
}

/// 安装离屏渲染平台。一个进程只能安装一次，重复调用会被忽略。
fn install_platform() {
    let _ = slint::platform::set_platform(Box::new(PreviewPlatform));
}

/// 渲染目标像素：只记录 RGB。
#[derive(Clone, Copy, Default)]
struct RgbPixel {
    r: u8,
    g: u8,
    b: u8,
}

impl TargetPixel for RgbPixel {
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let inv_alpha = 255u32 - color.alpha as u32;
        self.r = (color.red as u32 + self.r as u32 * inv_alpha / 255).min(255) as u8;
        self.g = (color.green as u32 + self.g as u32 * inv_alpha / 255).min(255) as u8;
        self.b = (color.blue as u32 + self.b as u32 * inv_alpha / 255).min(255) as u8;
    }

    fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

/// 渲染当前画面，返回 RGB 字节（每像素 3 字节）。
fn render(window: &Rc<MinimalSoftwareWindow>) -> Vec<u8> {
    let size = window.size();
    let (w, h) = (size.width as usize, size.height as usize);
    let mut buffer = vec![RgbPixel::default(); w * h];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(buffer.as_mut_slice(), w);
    });
    let mut out = Vec::with_capacity(buffer.len() * 3);
    for pixel in buffer {
        out.push(pixel.r);
        out.push(pixel.g);
        out.push(pixel.b);
    }
    out
}

// ---------------------------------------------------------------------------
// PNG 输出（不引入外部依赖，手写最小 PNG 编码器）
// ---------------------------------------------------------------------------

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

/// 把 RGB 像素编码成 PNG（8 位真彩色，不压缩块 deflate）。
fn encode_png(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, String> {
    let expected = width as usize * height as usize * 3;
    if rgb.len() != expected {
        return Err(format!(
            "像素字节数不符：期望 {expected}，实际 {}",
            rgb.len()
        ));
    }
    // 每行前置一个滤波类型字节（0 = None）
    let mut raw = Vec::with_capacity((width as usize * 3 + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let start = y * width as usize * 3;
        raw.extend_from_slice(&rgb[start..start + width as usize * 3]);
    }

    // zlib 流：0x78 0x01 + stored deflate 块 + adler32
    let mut zlib = vec![0x78u8, 0x01];
    let mut offset = 0usize;
    loop {
        let len = (raw.len() - offset).min(65535);
        let last = offset + len == raw.len();
        zlib.push(if last { 1 } else { 0 });
        zlib.extend_from_slice(&(len as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(len as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
        if last {
            break;
        }
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = vec![0x89u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // 位深
    ihdr.push(2); // 颜色类型：真彩色 RGB
    ihdr.push(0); // 压缩方法
    ihdr.push(0); // 滤波方法
    ihdr.push(0); // 非隔行
    png_chunk(&mut png, b"IHDR", &ihdr);
    png_chunk(&mut png, b"IDAT", &zlib);
    png_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn write_png(path: &Path, width: u32, height: u32, rgb: &[u8]) -> Result<(), Box<dyn Error>> {
    let png = encode_png(width, height, rgb)?;
    std::fs::write(path, png)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 对比度校验
// ---------------------------------------------------------------------------

/// 令牌表：名称与颜色。
type Tokens = Vec<(&'static str, contrast::Rgb)>;

/// Slint 颜色转 RGB 分量。
fn rgb(color: Color) -> contrast::Rgb {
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
        ("ahead", rgb(theme.get_ahead())),
        ("low", rgb(theme.get_low())),
        ("ok", rgb(theme.get_ok())),
        ("low_text", rgb(theme.get_low_text())),
        ("ok_text", rgb(theme.get_ok_text())),
        ("row_update", rgb(theme.get_row_update())),
        ("chart_bar", rgb(theme.get_chart_bar())),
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

/// 按 ui.md §2.1 的下限校验对比度：正文 4.5:1，大号读数与图形 3:1。
fn contrast_reports(tokens: &Tokens) -> Vec<contrast::ContrastReport> {
    contrast::run(&contrast::cases(), |name| {
        tokens
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, color)| *color)
    })
    .expect("令牌齐备")
}

// ---------------------------------------------------------------------------
// 数字等宽验证
// ---------------------------------------------------------------------------

/// 从像素里找出两组墨迹列，返回两组起始列之差，即同字形的步进宽度。
fn digit_advance(pixels: &[u8], width: usize, height: usize) -> Option<f32> {
    const PROBE_W: usize = 240;
    const PROBE_H: usize = 120;
    if width < PROBE_W || height < PROBE_H {
        return None;
    }
    let mut columns = vec![false; PROBE_W];
    for y in 0..PROBE_H {
        for (x, column) in columns.iter_mut().enumerate() {
            let index = (y * width + x) * 3;
            let luminance = 0.2126 * pixels[index] as f32
                + 0.7152 * pixels[index + 1] as f32
                + 0.0722 * pixels[index + 2] as f32;
            if luminance < 128.0 {
                *column = true;
            }
        }
    }
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start: Option<usize> = None;
    for (x, ink) in columns.iter().enumerate() {
        if *ink {
            if start.is_none() {
                start = Some(x);
            }
        } else if let Some(begin) = start.take() {
            groups.push((begin, x - 1));
        }
    }
    if let Some(begin) = start {
        groups.push((begin, PROBE_W - 1));
    }
    if groups.len() != 2 {
        return None;
    }
    Some((groups[1].0 - groups[0].0) as f32)
}

/// 每个数字的步进宽度。
type DigitAdvances = Vec<(char, f32)>;

/// 测量一组数字的步进宽度，返回（最大差值，各数字步进宽度）。
fn measure_digits(
    gallery: &PreviewGallery,
    family: &str,
) -> Result<(f32, DigitAdvances), Box<dyn Error>> {
    gallery.set_probe_mode(true);
    gallery.set_probe_family(family.into());
    let mut advances: DigitAdvances = Vec::new();
    for digit in ['0', '1', '2', '3', '4', '5', '6', '7', '8', '9'] {
        gallery.set_probe_digit(digit.to_string().into());
        let pixels = render(&window());
        let size = window().size();
        let advance = digit_advance(&pixels, size.width as usize, size.height as usize)
            .ok_or_else(|| format!("无法测量数字 {digit} 的步进宽度"))?;
        advances.push((digit, advance));
    }
    gallery.set_probe_mode(false);
    let minimum = advances
        .iter()
        .map(|(_, a)| *a)
        .fold(f32::INFINITY, f32::min);
    let maximum = advances
        .iter()
        .map(|(_, a)| *a)
        .fold(f32::NEG_INFINITY, f32::max);
    Ok((maximum - minimum, advances))
}

// ---------------------------------------------------------------------------
// 预览数据（虚构）
// ---------------------------------------------------------------------------

fn hour_values() -> Vec<f32> {
    // 虚构的 24 小时分布
    let pattern = [
        0.12, 0.08, 0.05, 0.04, 0.06, 0.10, 0.22, 0.35, 0.48, 0.55, 0.52, 0.61, 0.58, 0.66, 0.72,
        0.70, 0.63, 0.57, 0.49, 0.41, 0.33, 0.26, 0.20, 0.15,
    ];
    pattern.to_vec()
}

/// 把剩余比例拆成每格的点亮比例，边界格按比例部分点亮。
fn cell_fills(ratio: f32, count: usize) -> Vec<f32> {
    (0..count)
        .map(|index| {
            let start = index as f32 / count as f32;
            let end = (index + 1) as f32 / count as f32;
            ((ratio - start).clamp(0.0, end - start)) / (end - start)
        })
        .collect()
}

fn usage_line_path(width: f32, height: f32) -> String {
    let values = [
        0.0f32, 0.06, 0.15, 0.22, 0.34, 0.41, 0.55, 0.62, 0.71, 0.78, 0.86, 0.93, 1.0,
    ];
    let mut path = String::new();
    for (index, value) in values.iter().enumerate() {
        let x = index as f32 / (values.len() - 1) as f32 * width;
        let y = height - value * height;
        if index == 0 {
            path.push_str(&format!("M {x:.2} {y:.2}"));
        } else {
            path.push_str(&format!(" L {x:.2} {y:.2}"));
        }
    }
    path
}

fn marker_path(width: f32, height: f32, x_ratio: f32) -> String {
    let x = x_ratio * width;
    format!("M {x:.2} 0 L {x:.2} {height:.2}")
}

fn step_path(width: f32, height: f32, steps: &[(f32, f32)]) -> String {
    // steps: (x 比例, y 比例)，y 比例 0 为底、1 为顶
    let mut path = format!("M 0 {:.2}", height - steps[0].1 * height);
    for pair in steps.windows(2) {
        let x = pair[1].0 * width;
        let y_prev = height - pair[0].1 * height;
        let y_next = height - pair[1].1 * height;
        path.push_str(&format!(" L {x:.2} {y_prev:.2} L {x:.2} {y_next:.2}"));
    }
    let last = steps[steps.len() - 1].1;
    path.push_str(&format!(" L {width:.2} {:.2}", height - last * height));
    path
}

// ---------------------------------------------------------------------------
// 主流程
// ---------------------------------------------------------------------------

const GALLERY_WIDTH: f32 = 960.0;
const GALLERY_HEIGHT: f32 = 1480.0;

/// 平台字体：界面字体与等宽字体。可用环境变量 PIKATOK_FONT_UI / PIKATOK_FONT_MONO 覆盖。
fn platform_font_family(mono: bool) -> String {
    let key = if mono {
        "PIKATOK_FONT_MONO"
    } else {
        "PIKATOK_FONT_UI"
    };
    match std::env::var(key) {
        Ok(value) if !value.is_empty() => return value,
        _ => {}
    }
    if cfg!(target_os = "windows") {
        if mono {
            "Consolas".to_string()
        } else {
            "Segoe UI Variable".to_string()
        }
    } else if cfg!(target_os = "macos") {
        if mono {
            "Menlo".to_string()
        } else {
            String::new()
        }
    } else if mono {
        "DejaVu Sans Mono".to_string()
    } else {
        String::new()
    }
}

fn output_dir() -> PathBuf {
    std::env::var_os("PIKATOK_PREVIEW_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("pikatok-ui-preview"))
}

fn main() -> Result<(), Box<dyn Error>> {
    let out_dir = output_dir();
    std::fs::create_dir_all(&out_dir)?;

    install_platform();

    let gallery = PreviewGallery::new()?;
    gallery.show()?;
    window().set_size(LogicalSize::new(GALLERY_WIDTH, GALLERY_HEIGHT));

    // 虚构的图表数据（几何在 Rust 侧计算）
    gallery.set_hour_values(slint::ModelRc::from(hour_values().as_slice()));
    gallery.set_cell_fills(slint::ModelRc::from(cell_fills(0.38, 10).as_slice()));
    gallery.set_line_path(usage_line_path(240.0, 80.0).into());
    gallery.set_marker_path(marker_path(240.0, 80.0, 0.72).into());
    gallery.set_step_path(step_path(320.0, 120.0, &[(0.0, 0.85), (0.35, 0.55), (0.7, 0.3)]).into());
    gallery.set_threshold_x(slint::ModelRc::from([0.35f32, 0.7].as_slice()));

    let theme = Theme::get(&gallery);

    // —— 对比度校验 ——
    let mut failures = 0usize;
    for (name, mode) in [("浅色", ThemeMode::Light), ("深色", ThemeMode::Dark)] {
        theme.set_mode(mode);
        let tokens = read_tokens(&theme);
        println!("== {name} ==");
        for check in contrast_reports(&tokens) {
            let status = if check.passed { "通过" } else { "不通过" };
            println!(
                "  {}：{:.2}:1（下限 {:.1}:1）{}",
                check.label, check.ratio, check.minimum, status
            );
            if !check.passed {
                failures += 1;
            }
        }
    }
    theme.set_mode(ThemeMode::Light);

    // —— 数字等宽验证 ——
    let ui_family = platform_font_family(false);
    let mono_family = platform_font_family(true);
    theme.set_font_ui(ui_family.clone().into());
    theme.set_font_mono(mono_family.clone().into());
    let (ui_spread, ui_advances) = measure_digits(&gallery, &ui_family)?;
    let (mono_spread, mono_advances) = measure_digits(&gallery, &mono_family)?;
    println!("== 数字等宽 ==");
    println!("  系统界面字体：{ui_advances:?}，步进差值 {ui_spread:.2} px");
    println!("  等宽字体：{mono_advances:?}，步进差值 {mono_spread:.2} px");
    println!(
        "  结论：{}",
        if ui_spread > 0.5 {
            "系统界面字体数字不等宽，读数与表格数字列改用等宽字体"
        } else {
            "系统界面字体数字等宽"
        }
    );

    // —— 渲染两套主题、三种缩放 ——
    let mut written = Vec::new();
    for (name, mode, scale) in [
        ("light-100", ThemeMode::Light, 1.0f32),
        ("dark-100", ThemeMode::Dark, 1.0f32),
        ("light-150", ThemeMode::Light, 1.5f32),
        ("dark-150", ThemeMode::Dark, 1.5f32),
        ("light-175", ThemeMode::Light, 1.75f32),
        ("dark-175", ThemeMode::Dark, 1.75f32),
    ] {
        gallery
            .window()
            .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        window().set_size(LogicalSize::new(GALLERY_WIDTH, GALLERY_HEIGHT));
        theme.set_mode(mode);
        let pixels = render(&window());
        let size = window().size();
        let path = out_dir.join(format!("ui-preview-{name}.png"));
        write_png(&path, size.width, size.height, &pixels)?;
        println!(
            "  已输出 {}（{}×{} 物理像素，{}% 缩放）",
            path.display(),
            size.width,
            size.height,
            (scale * 100.0) as u32
        );
        written.push(path);
    }

    if failures > 0 {
        return Err(format!("对比度校验未通过：{failures} 项").into());
    }
    println!(
        "共输出 {} 个预览文件到 {}",
        written.len(),
        out_dir.display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试需要离屏渲染平台：先安装再建组件。
    fn gallery() -> PreviewGallery {
        install_platform();
        PreviewGallery::new().expect("创建预览组件")
    }

    /// 找出区域内有墨迹（文字覆盖过半）的首末行。
    ///
    /// 阈值取区域内最亮（底色）与最暗（文字满覆盖处）亮度的中点。固定亮度阈值会把文字颜色
    /// 的深浅算进位置：占位文字用 text-dim、填写文字用 text，两者抗锯齿边缘行的深浅不同，
    /// 首行会差出一行。
    fn ink_rows(
        pixels: &[u8],
        width: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
    ) -> Option<(usize, usize)> {
        let luminance = |x: usize, y: usize| {
            let index = (y * width + x) * 3;
            0.2126 * pixels[index] as f32
                + 0.7152 * pixels[index + 1] as f32
                + 0.0722 * pixels[index + 2] as f32
        };
        let mut brightest = f32::NEG_INFINITY;
        let mut darkest = f32::INFINITY;
        for y in y0..y1 {
            for x in x0..x1 {
                let value = luminance(x, y);
                brightest = brightest.max(value);
                darkest = darkest.min(value);
            }
        }
        let threshold = (brightest + darkest) / 2.0;

        let mut first = None;
        let mut last = None;
        for y in y0..y1 {
            let mut has_ink = false;
            for x in x0..x1 {
                if luminance(x, y) < threshold {
                    has_ink = true;
                    break;
                }
            }
            if has_ink {
                first.get_or_insert(y);
                last = Some(y);
            }
        }
        Some((first?, last?))
    }

    /// 校验项用到的令牌名都要能在令牌表里找到，否则预览会因“令牌齐备”失败。
    #[test]
    fn 对比度_校验项所需的令牌名齐备() {
        install_platform();
        let gallery = gallery();
        let theme = Theme::get(&gallery);
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            theme.set_mode(mode);
            let tokens = read_tokens(&theme);
            for case in contrast::cases() {
                for name in [case.foreground.as_str(), case.background.as_str()] {
                    assert!(
                        tokens.iter().any(|(key, _)| *key == name),
                        "{mode:?} 缺少令牌 {name}"
                    );
                }
            }
        }
    }

    #[test]
    fn 输入框_填写文字与占位文字垂直位置一致() {
        install_platform();
        let gallery = gallery();
        gallery.set_probe_field_mode(true);
        gallery.show().expect("显示预览");
        window().set_size(LogicalSize::new(GALLERY_WIDTH, GALLERY_HEIGHT));
        let pixels = render(&window());
        let size = window().size();
        let width = size.width as usize;

        // 探针画面：上框为占位文字，下框为已填写文字，两者字形相同
        const FIELD_TOP: usize = 0;
        const FIELD_HEIGHT: usize = 28;
        const SECOND_TOP: usize = 40;

        let placeholder = ink_rows(&pixels, width, 0, 200, FIELD_TOP, FIELD_TOP + FIELD_HEIGHT)
            .expect("占位文字应有墨迹");
        let filled = ink_rows(
            &pixels,
            width,
            0,
            200,
            SECOND_TOP,
            SECOND_TOP + FIELD_HEIGHT,
        )
        .expect("填写文字应有墨迹");

        // 两个框的顶边相距 SECOND_TOP，墨迹行的相对位置应当一致
        let placeholder_offset = placeholder.0 as i64 - FIELD_TOP as i64;
        let filled_offset = filled.0 as i64 - SECOND_TOP as i64;
        assert_eq!(
            placeholder_offset, filled_offset,
            "占位文字首行 {placeholder_offset} 与填写文字首行 {filled_offset} 不一致"
        );
        let placeholder_bottom = placeholder.1 as i64 - FIELD_TOP as i64;
        let filled_bottom = filled.1 as i64 - SECOND_TOP as i64;
        assert_eq!(
            placeholder_bottom, filled_bottom,
            "占位文字末行 {placeholder_bottom} 与填写文字末行 {filled_bottom} 不一致"
        );
    }

    #[test]
    fn png_编码_包含标准块结构() {
        let png = encode_png(2, 2, &[255; 12]).expect("编码");
        assert_eq!(
            &png[0..8],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        );
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(&png[16..20], &2u32.to_be_bytes());
        assert_eq!(&png[20..24], &2u32.to_be_bytes());
        assert_eq!(png[24], 8); // 位深
        assert_eq!(png[25], 2); // 真彩色
        assert!(png.windows(4).any(|w| w == b"IEND"));
    }

    #[test]
    fn png_编码_像素长度不符时报错() {
        let error = encode_png(2, 2, &[0; 11]).expect_err("应当报错");
        assert!(error.contains("像素字节数不符"), "实际 {error}");
    }

    #[test]
    fn png_写入_目录不存在时报错() {
        let path = std::env::temp_dir()
            .join("pikatok-ui-preview-不存在的目录")
            .join("out.png");
        let error = write_png(&path, 1, 1, &[0; 3]).expect_err("应当报错");
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn crc32_与已知值一致() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn adler32_与已知值一致() {
        assert_eq!(adler32(b"123456789"), 0x091E_01DE);
    }

    #[test]
    fn 数字步进_从像素中量出两个同字形的距离() {
        // 构造两个 8 像素宽的墨迹块，间隔 3 像素，步进宽度 11 像素
        let width = 240usize;
        let height = 120usize;
        let mut pixels = vec![255u8; width * height * 3];
        for y in 0..height {
            for x in [10..17, 21..28] {
                for column in x {
                    let index = (y * width + column) * 3;
                    pixels[index] = 0;
                    pixels[index + 1] = 0;
                    pixels[index + 2] = 0;
                }
            }
        }
        let advance = digit_advance(&pixels, width, height).expect("应当量出步进宽度");
        assert_eq!(advance, 11.0);
    }

    #[test]
    fn 数字步进_墨迹不是两组时返回空() {
        let width = 240usize;
        let height = 120usize;
        let pixels = vec![255u8; width * height * 3];
        assert!(digit_advance(&pixels, width, height).is_none());
    }

    #[test]
    fn 电量格_边界格按比例部分点亮() {
        let fills = cell_fills(0.38, 10);
        assert_eq!(fills.len(), 10);
        assert_eq!(fills[0], 1.0);
        assert_eq!(fills[1], 1.0);
        assert_eq!(fills[2], 1.0);
        assert!((fills[3] - 0.8).abs() < 1e-6, "实际 {}", fills[3]);
        assert_eq!(fills[4], 0.0);
        assert_eq!(fills[9], 0.0);
    }

    #[test]
    fn 电量格_比例为零时全部熄灭() {
        let fills = cell_fills(0.0, 10);
        assert!(fills.iter().all(|fill| *fill == 0.0));
    }

    #[test]
    fn 电量格_比例为一时全部点亮() {
        let fills = cell_fills(1.0, 10);
        assert!(fills.iter().all(|fill| (*fill - 1.0).abs() < 1e-6));
    }

    #[test]
    fn 台阶图路径_包含水平段与竖直段() {
        let path = step_path(320.0, 120.0, &[(0.0, 0.85), (0.35, 0.55), (0.7, 0.3)]);
        assert!(path.starts_with("M 0 "), "实际 {path}");
        assert!(path.contains("L 112.00"), "实际 {path}");
        assert!(path.contains("L 320.00"), "实际 {path}");
    }

    #[test]
    fn 折线路径_覆盖整个画布() {
        let path = usage_line_path(240.0, 80.0);
        assert!(path.starts_with("M 0.00 80.00"), "实际 {path}");
        assert!(path.ends_with("240.00 0.00"), "实际 {path}");
    }
}
