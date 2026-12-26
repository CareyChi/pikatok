//! 定价页对齐、居中、分层与左栏行悬停离屏测试（ui.md §2.1–§2.3、§4.5；U141-A）。
//!
//! 在 1.0、1.25、1.5、2.0 四种缩放下验证：
//! 1. 信息卡同一行各值（含 ui 与 mono 混排）及第二行标签基线/纵向位置差 ≤ 1 逻辑 px；
//! 2. 价格表各列表头与数据行（多档位、有无排期、有无缓存价、窄窗口）对齐边差 ≤ 0.5 逻辑 px；
//! 3. 左栏相邻模型行悬停切换 20 ms 处均为中间值、指针在行内文字上保持悬停、选中底不受悬停影响；
//! 4. 浅色分层（工具行与表头 Theme.bg、内容面板 Theme.surface、Theme.bg 上非主按钮 Theme.surface）及深色外观不变。

mod font_support;

use std::{cell::Cell, collections::BTreeMap, rc::Rc, sync::Mutex, time::Duration};

use i_slint_core::{
    items::{ComplexText, ItemRc, SimpleText, TextHorizontalAlignment},
    window::WindowInner,
};
use slint::{
    ComponentHandle, LogicalPosition, Model, ModelRc, PhysicalSize, Rgb8Pixel, SharedPixelBuffer,
    VecModel,
    platform::{
        Platform, PlatformError, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

slint::slint! {
    #[edition = "1.19"]
    import {
        PricingData,
        PricingGroupCard,
        PricingLoadState,
        PricingModelDetail,
        PricingModelItem,
        PricingModelSource,
        PricingTierRow,
        PricingView,
    } from "../ui/views/pricing.slint";
    import { Theme, ThemeMode } from "../ui/theme.slint";
    import { NumMetricsProbe } from "../ui/widgets/num_text.slint";
    export {
        PricingData,
        PricingGroupCard,
        PricingLoadState,
        PricingModelDetail,
        PricingModelItem,
        PricingModelSource,
        PricingTierRow,
        Theme,
        ThemeMode,
    }

    export struct CalibrationCell {
        x_pos: length,
        y_pos: length,
        cell_width: length,
        cell_height: length,
        sample: string,
        before: string,
        header: bool,
        dim: bool,
        right_aligned: bool,
    }

    export component AlignmentProbe inherits Window {
        // 允许软件窗口真正重排：固定 width 会把 820px 用例变成裁切 1085px 的帧。
        preferred-width: 1085px;
        min-width: 0px;
        preferred-height: 732px;
        out property <length> rendered-width: i-pricing.width;
        in property <[CalibrationCell]> calibration_cells;
        in property <bool> calibration_before: false;
        background: Theme.bg;

        NumMetricsProbe { }
        i-pricing := PricingView { width: 100%; height: 100%; }

        // 独立绘制的同字体、字号、字重、字形、配色参照。不用生产 CenterText/NumText，
        // 不以任何实测数据墨迹反推参照位置；所有数据参照的水平框均来自同列表头。
        if root.calibration_cells.length > 0 : Rectangle {
            x: 0px;
            y: 0px;
            width: parent.width;
            height: parent.height;
            background: Theme.surface;
            for cal in root.calibration_cells : Rectangle {
                x: cal.x_pos;
                y: cal.y_pos;
                width: cal.cell_width;
                height: cal.cell_height;
                background: cal.header ? Theme.surface.mix(Theme.bg, Theme.shade) : Theme.surface;

                Text {
                    x: 0px;
                    y: 0px;
                    width: parent.width;
                    height: parent.height;
                    text: root.calibration_before ? cal.before : cal.sample;
                    color: cal.header || cal.dim ? Theme.text_dim : Theme.text;
                    font-family: cal.header ? Theme.font_ui : Theme.font_mono;
                    font-size: cal.header ? Theme.font_size_xs : Theme.font_size_sm;
                    font-weight: Theme.font_weight_regular;
                    horizontal-alignment: cal.right_aligned ? right : left;
                    vertical-alignment: center;
                    wrap: no-wrap;
                    overflow: elide;
                }
            }
        }
    }
}

const SCALES: &[f32] = &[1.0, 1.25, 1.5, 2.0];
const BASELINE_TOLERANCE: f32 = 1.0;
const MAX_ERR_LOGICAL: f32 = 0.5;
const INK_THRESHOLD: u8 = 90;
const BLANK: &str = " ";

static TEST_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static WINDOW: Rc<MinimalSoftwareWindow> =
        MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    static TIME_MS: Cell<u64> = const { Cell::new(100) };
}

struct TestPlatform;

impl Platform for TestPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(WINDOW.with(Rc::clone))
    }

    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(TIME_MS.with(Cell::get))
    }
}

struct ResetI18n;

impl Drop for ResetI18n {
    fn drop(&mut self) {
        app::i18n::apply(None);
    }
}

struct Frame {
    size: PhysicalSize,
    pixels: SharedPixelBuffer<Rgb8Pixel>,
}

impl Frame {
    fn at(&self, x: usize, y: usize) -> Rgb8Pixel {
        self.pixels.as_slice()[y * self.size.width as usize + x]
    }

    fn at_logical(&self, scale: f32, lx: f32, ly: f32) -> Rgb8Pixel {
        let x = ((lx * scale).round() as usize).min(self.size.width as usize - 1);
        let y = ((ly * scale).round() as usize).min(self.size.height as usize - 1);
        self.at(x, y)
    }
}

#[derive(Clone, Copy, Debug)]
struct InkBox {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

fn install_platform() {
    font_support::install();
    let _ = slint::platform::set_platform(Box::new(TestPlatform));
    TIME_MS.with(|t| t.set(100));
}

fn set_size(window: &slint::Window, scale: f32, width: u32, height: u32) {
    window.dispatch_event(WindowEvent::ScaleFactorChanged {
        scale_factor: scale,
    });
    WINDOW.with(|adapter| {
        adapter.set_size(PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        ));
    });
}

fn advance(ms: u64) {
    let end = TIME_MS.with(Cell::get) + ms;
    while TIME_MS.with(Cell::get) < end {
        let next = (TIME_MS.with(Cell::get) + 8).min(end);
        TIME_MS.with(|t| t.set(next));
        slint::platform::update_timers_and_animations();
    }
    slint::platform::update_timers_and_animations();
}

fn draw() -> Frame {
    slint::platform::update_timers_and_animations();
    let (size, pixels) = WINDOW.with(|adapter| {
        let size = adapter.size();
        let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
        adapter.request_redraw();
        adapter.draw_if_needed(|renderer| {
            renderer.render(pixels.make_mut_slice(), size.width as usize);
        });
        (size, pixels)
    });
    Frame { size, pixels }
}

fn move_to(probe: &AlignmentProbe, x: f32, y: f32) {
    probe.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
    slint::platform::update_timers_and_animations();
}

fn px_diff(a: Rgb8Pixel, b: Rgb8Pixel) -> u8 {
    a.r.abs_diff(b.r)
        .max(a.g.abs_diff(b.g))
        .max(a.b.abs_diff(b.b))
}

fn color_dist(a: Rgb8Pixel, b: Rgb8Pixel) -> u32 {
    u32::from(a.r.abs_diff(b.r)) + u32::from(a.g.abs_diff(b.g)) + u32::from(a.b.abs_diff(b.b))
}

fn rgb_of(c: slint::Color) -> Rgb8Pixel {
    Rgb8Pixel {
        r: c.red(),
        g: c.green(),
        b: c.blue(),
    }
}

fn diff_box_in_range(
    a: &Frame,
    b: &Frame,
    scale: f32,
    (x_min_logical, y_min_logical): (f32, f32),
    (x_max_logical, y_max_logical): (f32, f32),
    threshold: u8,
) -> Option<InkBox> {
    assert_eq!(a.size, b.size, "两帧尺寸应相同");
    let w = a.size.width as usize;
    let h = a.size.height as usize;
    let x_lo = (x_min_logical * scale).floor().max(0.0) as usize;
    let y_lo = (y_min_logical * scale).floor().max(0.0) as usize;
    let x_hi = (x_max_logical * scale).ceil().min(w as f32) as usize;
    let y_hi = (y_max_logical * scale).ceil().min(h as f32) as usize;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0, 0);
    for y in y_lo..y_hi {
        for x in x_lo..x_hi {
            if px_diff(a.at(x, y), b.at(x, y)) >= threshold {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x <= max_x && min_y <= max_y).then_some(InkBox {
        x0: min_x,
        y0: min_y,
        x1: max_x,
        y1: max_y,
    })
}

fn apply_ascii_labels(overrides: &[(&str, &str)]) {
    let mut map = BTreeMap::from([
        ("服务商".to_owned(), "PROV".to_owned()),
        ("计档量口径".to_owned(), "BASIS".to_owned()),
        ("币种".to_owned(), "CURR".to_owned()),
        ("核对日期".to_owned(), "DATE".to_owned()),
        ("匹配规则".to_owned(), "RULE".to_owned()),
        ("来源".to_owned(), "SRC".to_owned()),
        ("档位".to_owned(), "TIER".to_owned()),
        ("高峰".to_owned(), "PEAK".to_owned()),
        ("空闲".to_owned(), "IDLE".to_owned()),
        ("计档量上限".to_owned(), "PMAX".to_owned()),
        ("输出上限".to_owned(), "OMAX".to_owned()),
        ("输入".to_owned(), "IN".to_owned()),
        ("输出".to_owned(), "OUT".to_owned()),
        ("缓存读".to_owned(), "CR".to_owned()),
        ("缓存写 5m".to_owned(), "C5".to_owned()),
        ("缓存写 1h".to_owned(), "C1".to_owned()),
        ("价格表".to_owned(), "LIST".to_owned()),
        ("未定价".to_owned(), "UNPRICED".to_owned()),
        ("新建".to_owned(), "New".to_owned()),
        ("编辑".to_owned(), "Edit".to_owned()),
        ("搜索模型".to_owned(), "Search".to_owned()),
        ("立即获取".to_owned(), "Fetch".to_owned()),
        ("展开日志".to_owned(), "Log".to_owned()),
    ]);
    for &(k, v) in overrides {
        map.insert(k.to_owned(), v.to_owned());
    }
    app::i18n::apply(Some(map));
}

fn base_detail() -> PricingModelDetail {
    PricingModelDetail {
        provenance: BLANK.into(),
        name: "Example Pro".into(),
        provider: BLANK.into(),
        source: PricingModelSource::Builtin,
        currency: BLANK.into(),
        basis_label: BLANK.into(),
        matches_text: BLANK.into(),
        source_url: BLANK.into(),
        checked: BLANK.into(),
        can_restore_builtin: false,
        can_delete_custom: false,
        groups: ModelRc::default(),
    }
}

fn make_tier(
    label: &str,
    high_tier: bool,
    cols: [&str; 7],
    has_off_peak: bool,
    off_peak: [&str; 5],
) -> PricingTierRow {
    PricingTierRow {
        tier_label: label.into(),
        high_tier,
        prompt_max: cols[0].into(),
        output_max: cols[1].into(),
        input_price: cols[2].into(),
        output_price: cols[3].into(),
        cache_read_price: cols[4].into(),
        cache_write_5m_price: cols[5].into(),
        cache_write_1h_price: cols[6].into(),
        has_off_peak,
        off_peak_prices: ModelRc::new(VecModel::from(
            off_peak
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        )),
    }
}

fn logical_diff(a: usize, b: usize, scale: f32) -> f32 {
    (a as f32 - b as f32).abs() / scale
}

#[derive(Clone, Copy)]
struct TextBox {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl TextBox {
    fn edge(self, direction: TextHorizontalAlignment) -> f32 {
        if direction == TextHorizontalAlignment::Left {
            self.x
        } else {
            self.x + self.w
        }
    }
}

/// 从实际绘制样本所在的文本项读取排版框。异字体、字号和字形的边缘留白不是列坐标。
fn column_box(
    probe: &AlignmentProbe,
    sample: &str,
    ink: InkBox,
    scale: f32,
    expected: TextHorizontalAlignment,
) -> TextBox {
    let cx = (ink.x0 + ink.x1 + 1) as f32 / (2.0 * scale);
    let cy = (ink.y0 + ink.y1 + 1) as f32 / (2.0 * scale);
    let root = ItemRc::new_root(WindowInner::from_pub(probe.window()).component());
    let mut pending = vec![root];
    while let Some(item) = pending.pop() {
        let mut child = item.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            pending.push(next);
        }
        let contents = if let Some(text) = item.downcast::<ComplexText>() {
            let text = text.as_pin_ref();
            Some((text.text(), text.horizontal_alignment()))
        } else {
            item.downcast::<SimpleText>().map(|text| {
                let text = text.as_pin_ref();
                (text.text(), text.horizontal_alignment())
            })
        };
        let Some((value, alignment)) = contents else {
            continue;
        };
        if value.as_str() != sample {
            continue;
        }
        let rect = item.geometry();
        let pos = item.map_to_window(rect.origin);
        if (pos.x..pos.x + rect.width()).contains(&cx)
            && (pos.y..pos.y + rect.height()).contains(&cy)
        {
            assert_eq!(alignment, expected, "{sample} 列文字对齐方向错误");
            return TextBox {
                x: pos.x,
                y: pos.y,
                w: rect.width(),
                h: rect.height(),
            };
        }
    }
    panic!("未找到包含 {sample} 墨迹中心 ({cx:.2}, {cy:.2}) 的文本项");
}

struct MeasuredCell {
    name: String,
    actual: InkBox,
    reference: CalibrationCell,
}

impl MeasuredCell {
    fn new(
        name: String,
        (common, row): (TextBox, TextBox),
        actual: InkBox,
        header: bool,
        dim: bool,
        before: &str,
        align: TextHorizontalAlignment,
    ) -> Self {
        Self {
            name,
            actual,
            reference: CalibrationCell {
                x_pos: common.x,
                y_pos: row.y,
                cell_width: common.w,
                cell_height: row.h,
                sample: if header { "HHH".into() } else { "888".into() },
                before: before.into(),
                header,
                dim,
                right_aligned: align == TextHorizontalAlignment::Right,
            },
        }
    }
}

/// 比较真实墨迹到独立参照的偏差。参照以表头真实排版框为共同列锚点，直接由
/// Text 渲染对应字体与字号；数据行仅复用自身 y/行高，不复用自身的 x、宽度或墨迹。
/// 因而既不会把字体侧承当成列错位，也不会漏过数据列实际画错 1px 的情况。
fn assert_calibrated_edges(
    probe: &AlignmentProbe,
    scale: f32,
    config: &str,
    cells: &[MeasuredCell],
) {
    probe.set_calibration_cells(ModelRc::new(VecModel::from(
        cells
            .iter()
            .map(|cell| cell.reference.clone())
            .collect::<Vec<_>>(),
    )));
    probe.set_calibration_before(true);
    let before = draw();
    probe.set_calibration_before(false);
    let after = draw();
    let mut header: Option<(usize, usize)> = None;
    let mut max_err = 0.0f32;
    for cell in cells {
        let cal = &cell.reference;
        let expected = diff_box_in_range(
            &after,
            &before,
            scale,
            (cal.x_pos, cal.y_pos),
            (cal.x_pos + cal.cell_width, cal.y_pos + cal.cell_height),
            INK_THRESHOLD,
        )
        .unwrap_or_else(|| {
            panic!(
                "{config} scale={scale} {} 同字形参照未检测到墨迹",
                cell.name
            )
        });
        let edge = |ink: InkBox| if cal.right_aligned { ink.x1 } else { ink.x0 };
        let actual_edge = edge(cell.actual);
        let reference_edge = edge(expected);
        let error = logical_diff(actual_edge, reference_edge, scale);
        max_err = max_err.max(error);
        assert!(
            error <= MAX_ERR_LOGICAL,
            "{config} scale={scale:.2} {} 实际墨迹边 {actual_edge} 与独立同字形参照 {reference_edge} 差 {error:.2}px",
            cell.name
        );
        if cal.header {
            header = Some((actual_edge, reference_edge));
        } else {
            let (header_actual, header_reference) = header.expect("数据行必须有共同表头锚点");
            let measured_delta = actual_edge as f32 - header_actual as f32;
            let calibrated_side_bearing_delta = reference_edge as f32 - header_reference as f32;
            let residual = (measured_delta - calibrated_side_bearing_delta).abs() / scale;
            max_err = max_err.max(residual);
            assert!(
                residual <= MAX_ERR_LOGICAL,
                "{config} scale={scale:.2} {} 扣除参照侧承后实际列边差 {residual:.2}px（实测差 {measured_delta:+.0}，独立参照差 {calibrated_side_bearing_delta:+.0} 物理px）",
                cell.name
            );
            if cell.name == "列0-档位1" {
                eprintln!(
                    "{config} scale={scale:.2} HHH/888 实际墨迹差={measured_delta:+.0} 物理px，独立参照差={calibrated_side_bearing_delta:+.0} 物理px，扣除后差={residual:.2} 逻辑px"
                );
            }
        }
    }
    eprintln!(
        "{config} scale={scale:.2} 共 {} 个独立绘制参照，最大实际边差 {max_err:.2} 逻辑px",
        cells.len()
    );
    probe.set_calibration_cells(ModelRc::default());
}

#[test]
fn meta_card_row_baseline_alignment() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    install_platform();

    let probe = AlignmentProbe::new().expect("创建 AlignmentProbe 失败");
    let theme = probe.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    let data = probe.global::<PricingData>();
    data.set_load_state(PricingLoadState::Ready);
    data.set_has_selected_model(true);
    data.set_detail(base_detail());
    probe.show().expect("显示窗口失败");

    for &scale in SCALES {
        apply_ascii_labels(&[]);
        set_size(probe.window(), scale, 1085, 732);
        data.set_detail(base_detail());
        let base = draw();

        // 第一行：provider(ui)、basis_label(ui)、currency(mono)、checked(mono) 基线一致
        type DetailCase = (&'static str, fn(&mut PricingModelDetail));
        let row1_cases: [DetailCase; 4] = [
            ("provider", |d| d.provider = "H".into()),
            ("basis_label", |d| d.basis_label = "H".into()),
            ("currency", |d| d.currency = "H".into()),
            ("checked", |d| d.checked = "H".into()),
        ];
        let mut row1_boxes = Vec::with_capacity(row1_cases.len());
        for (label, mutate) in row1_cases {
            let mut detail = base_detail();
            mutate(&mut detail);
            data.set_detail(detail);
            let frame = draw();
            let ink = diff_box_in_range(
                &frame,
                &base,
                scale,
                (260.0, 52.0),
                (1085.0, 260.0),
                INK_THRESHOLD,
            )
            .unwrap_or_else(|| panic!("信息卡第一行 {label} scale={scale} 未检测到墨迹"));
            row1_boxes.push((label, ink));
        }
        let ref_y1 = row1_boxes[0].1.y1;
        for (label, ink) in &row1_boxes {
            let err = logical_diff(ink.y1, ref_y1, scale);
            assert!(
                err <= BASELINE_TOLERANCE,
                "信息卡第一行 {label} scale={scale:.2} 基线差 {err:.2}px (y1={}, ref={ref_y1}) 超出 ±{BASELINE_TOLERANCE}px",
                ink.y1
            );
        }

        // 第二行：matches_text(mono) 与 source(ui) 基线一致
        let mut d_match = base_detail();
        d_match.matches_text = "H".into();
        data.set_detail(d_match);
        let match_box = diff_box_in_range(
            &draw(),
            &base,
            scale,
            (260.0, 52.0),
            (1085.0, 260.0),
            INK_THRESHOLD,
        )
        .unwrap_or_else(|| panic!("信息卡第二行 matches_text scale={scale} 未检测到墨迹"));

        let mut d_source = base_detail();
        d_source.source_url = "H".into();
        data.set_detail(d_source);
        let source_box = diff_box_in_range(
            &draw(),
            &base,
            scale,
            (260.0, 52.0),
            (1085.0, 260.0),
            INK_THRESHOLD,
        )
        .unwrap_or_else(|| panic!("信息卡第二行 source_url scale={scale} 未检测到墨迹"));

        let row2_err = logical_diff(match_box.y1, source_box.y1, scale);
        assert!(
            row2_err <= BASELINE_TOLERANCE,
            "信息卡第二行值 scale={scale:.2} 基线差 {row2_err:.2}px (matches={}, source={}) 超出 ±{BASELINE_TOLERANCE}px",
            match_box.y1,
            source_box.y1
        );

        // 第二行：长匹配规则截断但不挤压/重叠右侧来源，且基线仍一致
        let mut d_long = base_detail();
        d_long.matches_text =
            "H-QUERY-LONG-RULE-PATTERN-0123456789-ABCDEFGHIJKLMNOPQRSTUVWXYZ-0123456789".into();
        data.set_detail(d_long);
        let long_frame = draw();
        let long_box = diff_box_in_range(
            &long_frame,
            &base,
            scale,
            (260.0, 52.0),
            (1085.0, 260.0),
            INK_THRESHOLD,
        )
        .unwrap_or_else(|| panic!("信息卡长匹配规则 scale={scale} 未检测到墨迹"));
        // 整串的 Q 下伸越过基线；只在与短样本相同的 H 前缀上量基线。
        let head = diff_box_in_range(
            &long_frame,
            &base,
            scale,
            (260.0, 52.0),
            ((match_box.x1 as f32 + 0.5) / scale, 260.0),
            INK_THRESHOLD,
        )
        .expect("长匹配规则应显示开头的基线样本");
        let long_err = logical_diff(head.y1, source_box.y1, scale);
        eprintln!(
            "信息卡 scale={scale:.2}：长串整体底={}，前缀底={}，来源基线样本底={}，基线差={long_err:.2} 逻辑 px",
            long_box.y1, head.y1, source_box.y1
        );
        assert!(
            long_err <= BASELINE_TOLERANCE,
            "信息卡长匹配规则 scale={scale:.2} 基线差 {long_err:.2}px 超出 ±{BASELINE_TOLERANCE}px"
        );
        assert!(
            long_box.x1 < source_box.x0,
            "长匹配规则不应与来源重叠: long.x1={}, source.x0={}",
            long_box.x1,
            source_box.x0
        );

        // 第二行标签：“匹配规则”与“来源”纵向位置一致
        data.set_detail(base_detail());
        apply_ascii_labels(&[("匹配规则", BLANK), ("来源", BLANK)]);
        let lbl_base = draw();

        apply_ascii_labels(&[("匹配规则", "H"), ("来源", BLANK)]);
        let lbl_match = diff_box_in_range(
            &draw(),
            &lbl_base,
            scale,
            (260.0, 52.0),
            (1085.0, 260.0),
            INK_THRESHOLD,
        )
        .unwrap_or_else(|| panic!("信息卡“匹配规则”标签 scale={scale} 未检测到墨迹"));

        apply_ascii_labels(&[("匹配规则", BLANK), ("来源", "H")]);
        let lbl_source = diff_box_in_range(
            &draw(),
            &lbl_base,
            scale,
            (260.0, 52.0),
            (1085.0, 260.0),
            INK_THRESHOLD,
        )
        .unwrap_or_else(|| panic!("信息卡“来源”标签 scale={scale} 未检测到墨迹"));

        let lbl_top_err = logical_diff(lbl_match.y0, lbl_source.y0, scale);
        let lbl_bot_err = logical_diff(lbl_match.y1, lbl_source.y1, scale);
        assert!(
            lbl_top_err <= BASELINE_TOLERANCE && lbl_bot_err <= BASELINE_TOLERANCE,
            "信息卡第二行标签 scale={scale:.2} 纵向未对齐: top_err={lbl_top_err:.2}px, bot_err={lbl_bot_err:.2}px"
        );
    }
}

#[test]
fn price_table_column_alignment() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    install_platform();

    let probe = AlignmentProbe::new().expect("创建 AlignmentProbe 失败");
    let theme = probe.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    let data = probe.global::<PricingData>();
    data.set_load_state(PricingLoadState::Ready);
    data.set_has_selected_model(true);
    probe.show().expect("显示窗口失败");

    let header_keys = [
        "计档量上限",
        "输出上限",
        "输入",
        "输出",
        "缓存读",
        "缓存写 5m",
        "缓存写 1h",
    ];
    let configs: [(&str, u32, bool, bool); 4] = [
        ("无排期-有缓存", 1085, false, true),
        ("无排期-缺缓存", 1085, false, false),
        ("有排期-有缓存", 1085, true, true),
        ("窄窗-无排期-有缓存", 820, false, true),
    ];

    let set_group = |data: &PricingData<'_>,
                     has_sched: bool,
                     tier0_label: &str,
                     t0: [&str; 7],
                     t1: [&str; 7],
                     off: [&str; 5]| {
        let mut detail = base_detail();
        detail.groups = ModelRc::new(VecModel::from(vec![PricingGroupCard {
            from_date: "2026-12-01".into(),
            service_tier: "STD".into(),
            unit_label: "USD/1M".into(),
            schedule_summary: if has_sched { "PEAK" } else { "" }.into(),
            chart_has_data: false,
            tiers: ModelRc::new(VecModel::from(vec![
                make_tier(tier0_label, false, t0, has_sched, off),
                make_tier("T2", true, t1, false, [BLANK; 5]),
            ])),
            ..Default::default()
        }]));
        data.set_detail(detail);
    };

    for &scale in SCALES {
        for &(name, width, has_sched, has_cache) in &configs {
            let mut measured = Vec::new();
            set_size(probe.window(), scale, width, 732);

            let blank_overrides: Vec<(&str, &str)> = header_keys
                .iter()
                .map(|&k| (k, BLANK))
                .chain(std::iter::once(("档位", BLANK)))
                .collect();
            apply_ascii_labels(&blank_overrides);

            let bg_t0 = if has_cache {
                [BLANK; 7]
            } else {
                [BLANK, BLANK, BLANK, BLANK, "-", "-", "-"]
            };
            let bg_t1 = if has_cache {
                [BLANK; 7]
            } else {
                [BLANK, BLANK, BLANK, BLANK, "-", "-", "-"]
            };
            let bg_off = [BLANK; 5];
            set_group(&data, has_sched, BLANK, bg_t0, bg_t1, bg_off);
            let base = draw();
            assert!(
                (probe.get_rendered_width() - width as f32).abs() <= MAX_ERR_LOGICAL,
                "{name} scale={scale} 实际定价页宽 {}，期望 {width}",
                probe.get_rendered_width()
            );

            // 先按列、再按行绘制。两次差分的交集唯一确定单元格，不按预期位置裁切墨迹。
            // 数值列沿用 0..7 的下标，最后一列下标留给左侧“档位”。
            const TIER: usize = 7;
            let stride = base.size.width as usize;
            let mut columns = vec![None; base.pixels.as_slice().len()];
            let visit_ink = |visit: &mut dyn FnMut(usize, usize)| {
                let frame = draw();
                assert_eq!(frame.size, base.size, "两帧尺寸应相同");
                for y in (52.0 * scale).floor() as usize..base.size.height as usize {
                    for x in (260.0 * scale).floor() as usize..stride {
                        if px_diff(frame.at(x, y), base.at(x, y)) >= INK_THRESHOLD {
                            visit(x, y);
                        }
                    }
                }
            };
            for (col, &key) in header_keys.iter().chain(["档位"].iter()).enumerate() {
                let mut labels = blank_overrides.clone();
                labels.push((key, "HHH"));
                apply_ascii_labels(&labels);
                let mut t0 = bg_t0;
                let mut t1 = bg_t1;
                let mut off = bg_off;
                let tier = if col == TIER {
                    "888"
                } else {
                    t0[col] = "888";
                    t1[col] = "888";
                    if has_sched && col >= 2 {
                        off[col - 2] = "888";
                    }
                    BLANK
                };
                set_group(&data, has_sched, tier, t0, t1, off);
                visit_ink(&mut |x, y| {
                    assert!(
                        columns[y * stride + x].replace(col as u8).is_none(),
                        "{name} scale={scale} 列 {key} 在 ({x}, {y}) 与其他列墨迹重叠"
                    );
                });
            }

            let mut measure_row = |row: &str, sample: &str, cols: std::ops::Range<usize>| {
                let mut boxes: [Option<InkBox>; 8] = [None; 8];
                visit_ink(&mut |x, y| {
                    let col = columns[y * stride + x].take().unwrap_or_else(|| {
                        panic!("{name} scale={scale} {row} ({x}, {y}) 无对应列或与其他行重叠")
                    }) as usize;
                    assert!(cols.contains(&col), "{name} {row} 意外出现列 {col}");
                    let ink = boxes[col].get_or_insert(InkBox {
                        x0: x,
                        y0: y,
                        x1: x,
                        y1: y,
                    });
                    ink.x0 = ink.x0.min(x);
                    ink.y0 = ink.y0.min(y);
                    ink.x1 = ink.x1.max(x);
                    ink.y1 = ink.y1.max(y);
                });
                cols.map(|col| {
                    let ink = boxes[col].unwrap_or_else(|| {
                        panic!("{name} scale={scale} {row} 列 {col} 未检测到墨迹")
                    });
                    let align = if col == TIER {
                        TextHorizontalAlignment::Left
                    } else {
                        TextHorizontalAlignment::Right
                    };
                    (ink, column_box(&probe, sample, ink, scale, align))
                })
                .collect::<Vec<_>>()
            };

            let labels = blank_overrides
                .iter()
                .map(|&(key, _)| (key, "HHH"))
                .collect::<Vec<_>>();
            apply_ascii_labels(&labels);
            set_group(&data, has_sched, BLANK, bg_t0, bg_t1, bg_off);
            let headers = measure_row("表头", "HHH", 0..8);
            apply_ascii_labels(&blank_overrides);
            set_group(&data, has_sched, "888", ["888"; 7], bg_t1, bg_off);
            let first = measure_row("档位1", "888", 0..8);
            set_group(&data, has_sched, BLANK, bg_t0, ["888"; 7], bg_off);
            let second = measure_row("档位2", "888", 0..7);
            let idle = has_sched.then(|| {
                set_group(&data, has_sched, BLANK, bg_t0, bg_t1, ["888"; 5]);
                measure_row("空闲行", "888", 2..7)
            });
            assert!(
                columns.iter().all(Option::is_none),
                "{name} scale={scale} 有列墨迹未匹配到行"
            );

            // 列 0（“档位”，左对齐）：表头左缘与普通档位行左缘差 ≤ 0.5 逻辑 px
            let (h0, h0_box) = headers[TIER];
            let left = TextHorizontalAlignment::Left;
            measured.push(MeasuredCell::new(
                "档位-表头".into(),
                (h0_box, h0_box),
                h0,
                true,
                true,
                BLANK,
                left,
            ));
            let header_left = h0_box.edge(left);

            let (d0, d0_box) = first[TIER];
            measured.push(MeasuredCell::new(
                "档位-普通行".into(),
                (h0_box, d0_box),
                d0,
                false,
                true,
                BLANK,
                left,
            ));
            let data_left = d0_box.edge(left);
            let left_err = (header_left - data_left).abs();
            assert!(
                left_err <= MAX_ERR_LOGICAL,
                "{name} scale={scale:.2} 档位列左缘差 {left_err:.2}px (header={header_left}, data={data_left}) 超出 ±{MAX_ERR_LOGICAL}px"
            );

            // 7 个右对齐数值列：表头右缘与档位 1、档位 2 及空闲行右缘差 ≤ 0.5 逻辑 px
            for (col, &key) in header_keys.iter().enumerate() {
                let (h, h_box) = headers[col];
                let right = TextHorizontalAlignment::Right;
                measured.push(MeasuredCell::new(
                    format!("列{col}-表头"),
                    (h_box, h_box),
                    h,
                    true,
                    true,
                    BLANK,
                    right,
                ));
                let header_right = h_box.edge(right);

                let (d1, d1_box) = first[col];
                measured.push(MeasuredCell::new(
                    format!("列{col}-档位1"),
                    (h_box, d1_box),
                    d1,
                    false,
                    false,
                    bg_t0[col],
                    right,
                ));
                let tier1_right = d1_box.edge(right);
                let err1 = (header_right - tier1_right).abs();
                if col == 0 {
                    eprintln!(
                        "{name} scale={scale:.2}：首数值列墨迹右缘={}/{} 物理 px，排版右缘={header_right:.2}/{tier1_right:.2} 逻辑 px",
                        h.x1, d1.x1
                    );
                }
                assert!(
                    err1 <= MAX_ERR_LOGICAL,
                    "{name} scale={scale:.2} 列 {col}({key}) 档位1右缘差 {err1:.2}px (header={header_right}, data={tier1_right}) 超出 ±{MAX_ERR_LOGICAL}px"
                );

                let (d2, d2_box) = second[col];
                measured.push(MeasuredCell::new(
                    format!("列{col}-档位2"),
                    (h_box, d2_box),
                    d2,
                    false,
                    false,
                    bg_t1[col],
                    right,
                ));
                let tier2_right = d2_box.edge(right);
                let err2 = (header_right - tier2_right).abs();
                assert!(
                    err2 <= MAX_ERR_LOGICAL,
                    "{name} scale={scale:.2} 列 {col}({key}) 档位2右缘差 {err2:.2}px (header={header_right}, data={tier2_right}) 超出 ±{MAX_ERR_LOGICAL}px"
                );

                if let Some(idle) = &idle
                    && col >= 2
                {
                    let (doff, off_box) = idle[col - 2];
                    measured.push(MeasuredCell::new(
                        format!("列{col}-空闲行"),
                        (h_box, off_box),
                        doff,
                        false,
                        true,
                        bg_off[col - 2],
                        right,
                    ));
                    let off_right = off_box.edge(right);
                    let err_off = (header_right - off_right).abs();
                    assert!(
                        err_off <= MAX_ERR_LOGICAL,
                        "{name} scale={scale:.2} 列 {col}({key}) 空闲行右缘差 {err_off:.2}px (header={header_right}, data={off_right}) 超出 ±{MAX_ERR_LOGICAL}px"
                    );
                }
            }
            assert_calibrated_edges(&probe, scale, name, &measured);
        }
    }
}

#[test]
fn model_row_adjacent_hover_crossfade() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    install_platform();
    apply_ascii_labels(&[]);

    let probe = AlignmentProbe::new().expect("创建 AlignmentProbe 失败");
    let theme = probe.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(false);
    let data = probe.global::<PricingData>();
    data.set_load_state(PricingLoadState::Ready);
    let models = Rc::new(VecModel::from(vec![
        PricingModelItem {
            id: "m0".into(),
            name: "model-0".into(),
            provider: "example".into(),
            provenance: "official".into(),
            ..Default::default()
        },
        PricingModelItem {
            id: "m1".into(),
            name: "model-1".into(),
            provider: "example".into(),
            provenance: "official".into(),
            ..Default::default()
        },
        PricingModelItem {
            id: "m2".into(),
            name: "model-2".into(),
            provider: "example".into(),
            provenance: "official".into(),
            ..Default::default()
        },
    ]));
    data.set_models(ModelRc::from(models.clone()));
    probe.show().expect("显示窗口失败");

    let surface = rgb_of(theme.get_surface());
    let hover_surface = rgb_of(theme.get_hover_surface());
    let charge_off = rgb_of(theme.get_charge_off());

    let mut row_centers_1x = None;
    for &scale in SCALES {
        set_size(probe.window(), scale, 1085, 732);
        move_to(&probe, 600.0, 200.0);
        advance(400);

        // 动态定位第一行上沿（避开分组标题高度差异）
        let mut first_row_y = None;
        for y in (60..140).step_by(2) {
            move_to(&probe, 130.0, y as f32);
            advance(250);
            let frame = draw();
            if color_dist(frame.at_logical(scale, 245.0, y as f32), hover_surface) <= 6 {
                first_row_y = Some(y as f32);
                break;
            }
        }
        let first_y = first_row_y.unwrap_or_else(|| panic!("scale={scale} 未找到左栏第一行"));
        let row0_cy = first_y + 21.0;
        let row1_cy = row0_cy + 42.0;
        if (scale - 1.0).abs() < f32::EPSILON {
            row_centers_1x = Some((row0_cy, row1_cy));
        }

        // 悬停到第 0 行并稳定
        move_to(&probe, 130.0, row0_cy);
        advance(250);
        let settled0 = draw();
        assert!(
            color_dist(settled0.at_logical(scale, 245.0, row0_cy), hover_surface) <= 4,
            "scale={scale} 第 0 行应稳定在 hover_surface"
        );
        assert!(
            color_dist(settled0.at_logical(scale, 245.0, row1_cy), surface) <= 4,
            "scale={scale} 第 1 行应保持 surface"
        );

        // 移向相邻第 1 行，20 ms 处两行均应处于中间值（离开 200 ms、进入 40 ms）
        move_to(&probe, 130.0, row1_cy);
        advance(20);
        let mid = draw();
        let r0_mid = mid.at_logical(scale, 245.0, row0_cy);
        let r1_mid = mid.at_logical(scale, 245.0, row1_cy);
        assert!(
            color_dist(r0_mid, surface) >= 2 && color_dist(r0_mid, hover_surface) >= 2,
            "scale={scale:.2} 第 0 行 20 ms 应为中间值: {r0_mid:?} (surface={surface:?}, hover={hover_surface:?})"
        );
        assert!(
            color_dist(r1_mid, surface) >= 2 && color_dist(r1_mid, hover_surface) >= 2,
            "scale={scale:.2} 第 1 行 20 ms 应为中间值: {r1_mid:?} (surface={surface:?}, hover={hover_surface:?})"
        );

        // 中途反向回到第 0 行：立即绘制不应跳回端点，随后稳定在目标色
        move_to(&probe, 130.0, row0_cy);
        let resumed = draw();
        let r0_res = resumed.at_logical(scale, 245.0, row0_cy);
        let r1_res = resumed.at_logical(scale, 245.0, row1_cy);
        assert!(
            color_dist(r0_res, r0_mid) <= 4 && color_dist(r1_res, r1_mid) <= 4,
            "scale={scale:.2} 中途反向应从当前色接续: r0={r0_mid:?}->{r0_res:?}, r1={r1_mid:?}->{r1_res:?}"
        );
        advance(450);
        let back0 = draw();
        assert!(
            color_dist(back0.at_logical(scale, 245.0, row0_cy), hover_surface) <= 4
                && color_dist(back0.at_logical(scale, 245.0, row1_cy), surface) <= 4,
            "scale={scale:.2} 反向结束后应稳定到第 0 行悬停"
        );

        // 指针停在行内文字区域仍保持整行悬停
        move_to(&probe, 30.0, row0_cy);
        advance(200);
        let on_text = draw();
        assert!(
            color_dist(on_text.at_logical(scale, 245.0, row0_cy), hover_surface) <= 4,
            "scale={scale:.2} 指针在行内文字上应保持悬停"
        );
    }

    let (row0_cy, row1_cy) = row_centers_1x.expect("应已记录 1.0 缩放下的行中心");

    // 选中态底色不因悬停改变
    let mut item0 = models.row_data(0).unwrap();
    item0.selected = true;
    models.set_row_data(0, item0);
    theme.set_reduce_motion(true);
    set_size(probe.window(), 1.0, 1085, 732);
    move_to(&probe, 130.0, row0_cy);
    let sel_frame = draw();
    assert!(
        color_dist(sel_frame.at_logical(1.0, 245.0, row0_cy), charge_off) <= 4,
        "选中行悬停时底色应保持 charge_off"
    );

    // 减少动画时立即到位
    let mut item0 = models.row_data(0).unwrap();
    item0.selected = false;
    models.set_row_data(0, item0);
    move_to(&probe, 130.0, row1_cy);
    let instant = draw();
    assert!(
        color_dist(instant.at_logical(1.0, 245.0, row0_cy), surface) <= 4
            && color_dist(instant.at_logical(1.0, 245.0, row1_cy), hover_surface) <= 4,
        "减少动画时悬停应直接到位"
    );

    // 深色模式悬停使用 DarkTokens.hover_surface
    theme.set_mode(ThemeMode::Dark);
    let dark_hover = rgb_of(theme.get_hover_surface());
    move_to(&probe, 130.0, row1_cy);
    let dark_frame = draw();
    assert!(
        color_dist(dark_frame.at_logical(1.0, 245.0, row1_cy), dark_hover) <= 4,
        "深色模式悬停底色应为 hover_surface"
    );
}

#[test]
fn light_layering_and_dark_unchanged() {
    let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let _i18n = ResetI18n;
    install_platform();
    apply_ascii_labels(&[("缓存写 1h", BLANK)]);

    let probe = AlignmentProbe::new().expect("创建 AlignmentProbe 失败");
    let theme = probe.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);
    let data = probe.global::<PricingData>();
    data.set_load_state(PricingLoadState::Ready);
    data.set_has_selected_model(true);
    let mut detail = base_detail();
    detail.groups = ModelRc::new(VecModel::from(vec![PricingGroupCard {
        from_date: "2026-12-01".into(),
        service_tier: "STD".into(),
        unit_label: "USD/1M".into(),
        chart_has_data: false,
        tiers: ModelRc::new(VecModel::from(vec![make_tier(
            "T1",
            false,
            ["128K", "-", "1.50", "8.00", "-", "-", BLANK],
            false,
            [BLANK; 5],
        )])),
        ..Default::default()
    }]));
    data.set_detail(detail);
    probe.show().expect("显示窗口失败");
    set_size(probe.window(), 1.0, 1085, 732);

    let light_bg = rgb_of(theme.get_bg());
    let light_surface = rgb_of(theme.get_surface());
    let light_hairline = rgb_of(theme.get_hairline());
    let light = draw();

    // 工具行与内容面板分层
    assert!(
        color_dist(light.at_logical(1.0, 252.0, 26.0), light_bg) <= 2,
        "浅色左栏搜索工具行应为 Theme.bg"
    );
    assert!(
        color_dist(light.at_logical(1.0, 245.0, 200.0), light_surface) <= 2,
        "浅色左栏模型列表面板应为 Theme.surface"
    );
    assert!(
        color_dist(light.at_logical(1.0, 600.0, 26.0), light_bg) <= 2,
        "浅色右栏详情工具行应为 Theme.bg"
    );
    assert!(
        color_dist(light.at_logical(1.0, 600.0, 500.0), light_bg) <= 2,
        "浅色右栏底色应为 Theme.bg"
    );
    assert!(
        color_dist(light.at_logical(1.0, 1048.0, 100.0), light_surface) <= 2,
        "浅色信息卡内容面板应为 Theme.surface"
    );
    // Theme.bg 工具行上的非主按钮（新建）以 Theme.surface 为底
    assert!(
        color_dist(light.at_logical(1.0, 242.0, 16.0), light_surface) <= 2,
        "浅色 Theme.bg 上的“新建”按钮底色应为 Theme.surface"
    );

    // 价格表表头：在卡片右边框（x=1068 为 hairline）内侧（x=1048）定位表头 Theme.bg 色带
    let header_y = (200..650usize)
        .find(|&y| {
            (0..20).all(|dy| {
                color_dist(light.at(1068, y + dy), light_hairline) <= 2
                    && color_dist(light.at(1048, y + dy), light_bg) <= 2
            })
        })
        .expect("浅色价格表表头应为 Theme.bg")
        + 10;

    // 深色模式：工具行与表头保持 Theme.surface，右栏底保持 Theme.bg
    theme.set_mode(ThemeMode::Dark);
    let dark_bg = rgb_of(theme.get_bg());
    let dark_surface = rgb_of(theme.get_surface());
    let dark = draw();

    assert!(
        color_dist(dark.at_logical(1.0, 252.0, 26.0), dark_surface) <= 2,
        "深色左栏搜索工具行应保持 Theme.surface"
    );
    assert!(
        color_dist(dark.at_logical(1.0, 600.0, 26.0), dark_surface) <= 2,
        "深色右栏详情工具行应保持 Theme.surface"
    );
    assert!(
        color_dist(dark.at(1048, header_y), dark_surface) <= 2,
        "深色价格表表头应保持 Theme.surface"
    );
    assert!(
        color_dist(dark.at_logical(1.0, 600.0, 500.0), dark_bg) <= 2,
        "深色右栏底色应保持 Theme.bg"
    );
}
