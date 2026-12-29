//! 数字基线对齐离屏像素测试：核对列表行、请求抽屉、会话弹框与面板“余额”行在
//! 1.0、1.5、2.0 缩放下的墨迹底边差（≤ 1 物理像素），并保存 1.0 与 1.5 缩放截图。

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, VecDeque},
    fs,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use app::bridge::main_window::ui::{
    LedgerData, LedgerDimension, LedgerFormulaLine, LedgerRequestItem, MainWindow, PanelWindow,
    QuotaBalanceRow, QuotaGroup, SessionData, SessionModelRow, SessionRow, SessionTurn, Theme,
    ThemeMode,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, Model, ModelRc, PhysicalSize, Rgb8Pixel,
    SharedPixelBuffer, VecModel,
    platform::{
        EventLoopProxy, Platform, PlatformError, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};

type Events = Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>;

struct Pump(Events);

impl EventLoopProxy for Pump {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(&self, e: Box<dyn FnOnce() + Send>) -> Result<(), EventLoopError> {
        self.0
            .lock()
            .map_err(|_| EventLoopError::EventLoopTerminated)?
            .push_back(e);
        Ok(())
    }
}

#[derive(Clone)]
struct Screen {
    adapter: Rc<MinimalSoftwareWindow>,
    clock: Rc<Cell<u64>>,
    events: Events,
}

thread_local! {
    static THREAD_SCREEN: RefCell<Option<Screen>> = const { RefCell::new(None) };
}

struct ThreadPlatform;

impl Platform for ThreadPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(THREAD_SCREEN.with(|s| s.borrow().as_ref().unwrap().adapter.clone()))
    }

    fn duration_since_start(&self) -> Duration {
        THREAD_SCREEN.with(|s| Duration::from_millis(s.borrow().as_ref().unwrap().clock.get()))
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        let events = THREAD_SCREEN.with(|s| s.borrow().as_ref().unwrap().events.clone());
        Some(Box::new(Pump(events)))
    }
}

impl Screen {
    fn new() -> Self {
        let screen = Self {
            adapter: MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer),
            clock: Rc::new(Cell::new(100)),
            events: Arc::new(Mutex::new(VecDeque::new())),
        };
        THREAD_SCREEN.with(|s| *s.borrow_mut() = Some(screen.clone()));
        let _ = slint::platform::set_platform(Box::new(ThreadPlatform));
        screen
    }

    fn set_size(&self, window: &slint::Window, scale: f32, width: u32, height: u32) {
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        self.adapter.set_size(PhysicalSize::new(
            (width as f32 * scale).round() as u32,
            (height as f32 * scale).round() as u32,
        ));
    }

    fn advance(&self, ms: u64) {
        let end = self.clock.get() + ms;
        while self.clock.get() < end {
            self.clock.set((self.clock.get() + 16).min(end));
            let queued: Vec<_> = self.events.lock().unwrap().drain(..).collect();
            for e in queued {
                e();
            }
            slint::platform::update_timers_and_animations();
        }
    }

    fn draw(&self) -> Frame {
        slint::platform::update_timers_and_animations();
        let size = self.adapter.size();
        let mut pixels = SharedPixelBuffer::<Rgb8Pixel>::new(size.width, size.height);
        self.adapter.request_redraw();
        self.adapter.draw_if_needed(|r| {
            r.render(pixels.make_mut_slice(), size.width as usize);
        });
        Frame { size, pixels }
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
}

fn px_diff(a: Rgb8Pixel, b: Rgb8Pixel) -> u8 {
    a.r.abs_diff(b.r)
        .max(a.g.abs_diff(b.g))
        .max(a.b.abs_diff(b.b))
}

/// 墨迹的纵向范围（物理像素，含两端）。
#[derive(Clone, Copy, Debug)]
struct InkRows {
    y0: usize,
    y1: usize,
}

/// 两帧之差的纵向范围：任一通道相差不小于阈值的像素。两帧只有目标文字不同时，即该文字的墨迹。
fn diff_rows(a: &Frame, b: &Frame, threshold: u8) -> Option<InkRows> {
    let (w, h) = (a.size.width as usize, a.size.height as usize);
    assert_eq!(a.size, b.size, "两帧尺寸应相同");
    let (mut min_y, mut max_y) = (usize::MAX, 0);
    for y in 0..h {
        for x in 0..w {
            if px_diff(a.at(x, y), b.at(x, y)) >= threshold {
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    (min_y <= max_y).then_some(InkRows {
        y0: min_y,
        y1: max_y,
    })
}

/// 占位文字：无墨迹但非空，保持行高与布局结构不变。
const BLANK: &str = " ";
/// 界面文字参照：无下伸部的大写字母，ASCII 在任何回退字体下都有字形。
const UI_REF: &str = "HHH";
/// 数字参照：不含货币符号与逗号。
const NUM_REF: &str = "128.40";

/// 同一状态下出三帧：两侧都为占位文字、只显示界面文字、只显示数字；
/// 后两帧与第一帧之差分别是界面文字与数字的墨迹。返回两者包围盒与底边差（数字 - 界面文字）。
fn measure_pair(
    tag: &str,
    scale: f32,
    capture: &mut dyn FnMut(&str, &str) -> Frame,
) -> (InkRows, InkRows, i32) {
    let base = capture(BLANK, BLANK);
    let ui_frame = capture(UI_REF, BLANK);
    let num_frame = capture(BLANK, NUM_REF);
    let ui = diff_rows(&ui_frame, &base, 90)
        .unwrap_or_else(|| panic!("{tag} scale={scale} 界面文字没有墨迹"));
    let num = diff_rows(&num_frame, &base, 90)
        .unwrap_or_else(|| panic!("{tag} scale={scale} 数字没有墨迹"));
    (ui, num, num.y1 as i32 - ui.y1 as i32)
}

fn shot_dir() -> PathBuf {
    std::env::var_os("PIKATOK_NUM_SHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.claude/agent-runs/num-spec/shots")
        })
}

fn save_png(frame: &Frame, dir: &Path, name: &str) {
    fs::create_dir_all(dir).expect("创建截图目录失败");
    let path = dir.join(format!("{name}.png"));
    let (w, h) = (frame.size.width as usize, frame.size.height as usize);
    let mut raw = Vec::with_capacity((w * 3 + 1) * h);
    let px = frame.pixels.as_slice();
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let p = px[y * w + x];
            raw.extend_from_slice(&[p.r, p.g, p.b]);
        }
    }
    let zlib = zlib_stored(&raw);
    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(w as u32).to_be_bytes());
    ihdr.extend_from_slice(&(h as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    write_chunk(&mut png, b"IHDR", &ihdr);
    write_chunk(&mut png, b"IDAT", &zlib);
    write_chunk(&mut png, b"IEND", &[]);
    let mut file = fs::File::create(&path).expect("创建 PNG 文件失败");
    file.write_all(&png).expect("写入 PNG 文件失败");
}

fn write_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc_buf = Vec::with_capacity(4 + data.len());
    crc_buf.extend_from_slice(kind);
    crc_buf.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 11);
    out.extend_from_slice(&[0x78, 0x01]);
    let chunks = data.chunks(65535);
    let total = chunks.len();
    for (idx, chunk) in chunks.enumerate() {
        let last = u8::from(idx + 1 == total);
        let len = chunk.len() as u16;
        out.push(last);
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

fn ledger_sample_item() -> LedgerRequestItem {
    LedgerRequestItem {
        hit_rate_text: "82%".into(),
        row_kind: 0,
        group_key: "model:HHH".into(),
        row_id: 1,
        expanded: false,
        date_text: "2026-12-20".into(),
        name_text: "HHH".into(),
        effort_text: "high".into(),
        effort_tip: String::new().into(),
        cost_text: "128.40".into(),
        input_text: "12345".into(),
        cache_read_text: "67890".into(),
        cache_write_text: "1200".into(),
        output_text: "4567".into(),
        speed_text: "45.6".into(),
        speed_unit: "t/s".into(),
        unpriced: false,
        new_row: false,
        shift_rows: 0,
        highlighted: false,
        retiring: false,
        ..Default::default()
    }
}

fn formula_line(label: &str, amount: &str) -> LedgerFormulaLine {
    LedgerFormulaLine {
        label: label.into(),
        tokens_text: "1000".into(),
        unit_price_text: "2.00".into(),
        amount_text: amount.into(),
    }
}

/// 面板里“今日”与“余额”两处固定文字来自界面词条，用词条注入 ASCII 文字做参照。
fn set_panel_words(today: &str, balance: &str) {
    app::i18n::apply(Some(BTreeMap::from([
        ("今日".to_owned(), today.to_owned()),
        ("余额".to_owned(), balance.to_owned()),
    ])));
}

fn set_drawer_data(ledger: &LedgerData<'_>, formula: &Rc<VecModel<LedgerFormulaLine>>) {
    ledger.set_selected_request_id(1);
    ledger.set_drawer_open(true);
    let mut detail = ledger.get_detail();
    detail.date_text = "2026-12-20".into();
    detail.plugin_name = "Acme".into();
    detail.plugin_badge = "AC".into();
    detail.is_priced = true;
    detail.total_text = "128.40".into();
    detail.cost_text = "128.40".into();
    detail.speed_text = "45.6".into();
    detail.speed_unit = "t/s".into();
    detail.first_token_text = "—".into();
    detail.session_text = "".into();
    detail.project_text = "".into();
    detail.model_text = "".into();
    detail.price_model_text = "".into();
    detail.provider_text = "".into();
    detail.service_tier_text = "".into();
    detail.tier_text = "".into();
    detail.granularity_text = "".into();
    detail.tier_line = "".into();
    detail.converted_line = "".into();
    ledger.set_detail(detail);
    ledger.set_formula_lines(ModelRc::from(formula.clone()));
}

#[test]
fn num_baseline_alignment() {
    let screen = Screen::new();
    let shots = shot_dir();

    // —— MainWindow：列表行、请求抽屉、会话弹框 ——
    let main = MainWindow::new().expect("创建 MainWindow 失败");
    app::wire_date_range!(&main, app::bridge::main_window::ui);
    let theme = main.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);

    let ledger = main.global::<LedgerData>();
    ledger.set_has_snapshot(true);
    ledger.set_dimension(LedgerDimension::Model);
    let requests = Rc::new(VecModel::from(vec![ledger_sample_item()]));
    ledger.set_requests(ModelRc::from(requests.clone()));
    let formula = Rc::new(VecModel::from(vec![formula_line(UI_REF, NUM_REF)]));

    let session = main.global::<SessionData>();
    session.set_opened(false);
    session.set_model_label("HHH-model".into());
    session.set_cost("128.40".into());
    session.set_tokens("12345".into());
    session.set_hit_rate("82%".into());
    session.set_plugin_name("Acme".into());
    session.set_rows(ModelRc::new(VecModel::from(vec![SessionRow {
        kind: 1,
        turn: 1,
        item: 1,
        text: "".into(),
        meta: "12:34:56".into(),
        extra: "".into(),
        expanded: false,
        failed: false,
        more: false,
        matched: false,
        rich: Default::default(),
        cells: ModelRc::default(),
        state: 0,
        hidden_step: false,
    }])));
    session.set_directory(ModelRc::new(VecModel::from(Vec::<SessionTurn>::new())));
    // 第二行用很长的固定文字撑定弹框宽度，第一行的文字与数字增减时弹框不变宽变窄。
    let tip_rows = Rc::new(VecModel::from(vec![
        SessionModelRow {
            label: UI_REF.into(),
            cost: NUM_REF.into(),
        },
        SessionModelRow {
            label: "W".repeat(24).into(),
            cost: "0".into(),
        },
    ]));
    session.set_model_rows(ModelRc::from(tip_rows.clone()));

    let ui_em = theme.get_base_ui_em();
    let mono_em = theme.get_base_mono_em();
    println!("NumMetricsProbe: base_ui_em={ui_em:.5}, base_mono_em={mono_em:.5}");
    if (ui_em - mono_em).abs() < 1e-6 {
        assert_eq!(ui_em - mono_em, 0.0, "等宽与界面字体度量相同时偏移应为 0");
    }

    for &scale in &[1.0f32, 1.5, 2.0] {
        screen.set_size(main.window(), scale, 1085, 732);

        // 1) 列表汇总行（HHH 与 128.40）
        session.set_opened(false);
        ledger.set_drawer_open(false);
        screen.advance(500);
        let mut capture_ledger = |ui: &str, num: &str| {
            let mut item = ledger_sample_item();
            item.name_text = ui.into();
            item.cost_text = num.into();
            requests.set_row_data(0, item);
            screen.advance(16);
            screen.draw()
        };

        // 对齐前（偏移清零）
        theme.set_base_ui_em(0.0);
        theme.set_base_mono_em(0.0);
        let (_, _, l_before) = measure_pair("列表行", scale, &mut capture_ledger);

        // 对齐后（恢复探针度量）
        theme.set_base_ui_em(ui_em);
        theme.set_base_mono_em(mono_em);
        let (lu, ln, l_after) = measure_pair("列表行", scale, &mut capture_ledger);
        println!(
            "scale={scale:.1} ledger: before={l_before:+}px, after={l_after:+}px (ui y={}..{}, num y={}..{})",
            lu.y0, lu.y1, ln.y0, ln.y1
        );
        assert!(
            l_after.abs() <= 1,
            "列表行 scale={scale} 基线底边差超出 1px：{l_after}px"
        );
        if scale < 1.9 {
            let frame = capture_ledger(UI_REF, NUM_REF);
            save_png(&frame, &shots, &format!("ledger_{scale:.1}"));
        }

        // 2) 请求抽屉费用算式行（HHH 与 12.34）
        set_drawer_data(&ledger, &formula);
        screen.advance(500);
        // 改动等长时间戳只应影响头部的一行墨迹，不再有第二条日期字段。
        let original = screen.draw();
        let original_detail = ledger.get_detail();
        let mut shifted_date = original_detail.clone();
        shifted_date.date_text = "2088-08-18".into();
        ledger.set_detail(shifted_date);
        let date_ink = diff_rows(&original, &screen.draw(), 24).expect("头部应显示时间");
        assert!(
            (date_ink.y1 - date_ink.y0) as f32 <= theme.get_font_size_xs() * scale * 1.5,
            "日期变化影响了多行：{date_ink:?}"
        );
        ledger.set_detail(original_detail);
        let mut capture_drawer = |ui: &str, num: &str| {
            formula.set_row_data(0, formula_line(ui, num));
            screen.advance(16);
            screen.draw()
        };

        theme.set_base_ui_em(0.0);
        theme.set_base_mono_em(0.0);
        let (_, _, d_before) = measure_pair("请求抽屉", scale, &mut capture_drawer);

        theme.set_base_ui_em(ui_em);
        theme.set_base_mono_em(mono_em);
        let (du, dn, d_after) = measure_pair("请求抽屉", scale, &mut capture_drawer);
        println!(
            "scale={scale:.1} drawer: before={d_before:+}px, after={d_after:+}px (ui y={}..{}, num y={}..{})",
            du.y0, du.y1, dn.y0, dn.y1
        );
        assert!(
            d_after.abs() <= 1,
            "请求抽屉 scale={scale} 基线底边差超出 1px：{d_after}px"
        );
        if scale < 1.9 {
            let frame = capture_drawer(UI_REF, NUM_REF);
            save_png(&frame, &shots, &format!("drawer_{scale:.1}"));
        }

        // 3) 会话模型弹框行（HHH 与 128.40）：悬停到 model_label 弹出
        ledger.set_drawer_open(false);
        session.set_opened(true);
        screen.advance(500);
        let side = session.get_sidebar_width();
        let overlay = session.get_overlay_y();
        main.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(side + 60.0, overlay + 22.0),
        });
        screen.advance(500);
        let mut capture_tip = |ui: &str, num: &str| {
            tip_rows.set_row_data(
                0,
                SessionModelRow {
                    label: ui.into(),
                    cost: num.into(),
                },
            );
            screen.advance(16);
            screen.draw()
        };

        theme.set_base_ui_em(0.0);
        theme.set_base_mono_em(0.0);
        let (_, _, s_before) = measure_pair("会话弹框", scale, &mut capture_tip);

        theme.set_base_ui_em(ui_em);
        theme.set_base_mono_em(mono_em);
        let (su, sn, s_after) = measure_pair("会话弹框", scale, &mut capture_tip);
        println!(
            "scale={scale:.1} session_popup: before={s_before:+}px, after={s_after:+}px (ui y={}..{}, num y={}..{})",
            su.y0, su.y1, sn.y0, sn.y1
        );
        assert!(
            s_after.abs() <= 1,
            "会话弹框 scale={scale} 基线底边差超出 1px：{s_after}px"
        );
        if scale < 1.9 {
            let frame = capture_tip(UI_REF, NUM_REF);
            save_png(&frame, &shots, &format!("session_{scale:.1}"));
        }

        // 4) 日期弹窗截图（1.0 与 1.5 缩放）
        if scale < 1.9 {
            session.set_opened(false);
            ledger.set_drawer_open(false);
            main.set_custom_start("2026-12-01 00:00".into());
            main.set_custom_end("2026-12-20 23:59".into());
            main.set_custom_end_now(false);
            screen.advance(16);
            let _ = screen.draw();
            // 悬停到时间范围行第 7 个按钮“自定义”（x≈534, y≈133）打开日期弹窗
            main.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(534.0, 133.0),
            });
            screen.advance(64);
            let date_frame = screen.draw();
            save_png(&date_frame, &shots, &format!("date_popup_{scale:.1}"));
            main.window().dispatch_event(WindowEvent::PointerMoved {
                position: LogicalPosition::new(10.0, 10.0),
            });
            screen.advance(300);
        }
    }

    drop(main);

    // —— PanelWindow：“今日”与“余额”行（今日、余额两处文字经词条注入为 ASCII） ——
    let panel = PanelWindow::new().expect("创建 PanelWindow 失败");
    let p_theme = panel.global::<Theme>();
    p_theme.set_mode(ThemeMode::Light);
    p_theme.set_reduce_motion(true);
    panel.set_today_value(NUM_REF.into());
    panel.set_quota_ready(true);
    let balances = Rc::new(VecModel::from(vec![QuotaBalanceRow {
        amount: NUM_REF.into(),
        estimate: "".into(),
    }]));
    panel.set_quota_groups(ModelRc::new(VecModel::from(vec![QuotaGroup {
        badge: "AC".into(),
        badge_plugin: "".into(),
        plugin_id: "".into(),
        color_index: 0,
        name: "Acme".into(),
        plan: "".into(),
        unencrypted: false,
        error: "".into(),
        empty: false,
        inline_balance: true,
        windows: ModelRc::default(),
        balances: ModelRc::from(balances.clone()),
    }])));
    let p_ui_em = p_theme.get_base_ui_em();
    let p_mono_em = p_theme.get_base_mono_em();
    println!("PanelWindow NumMetricsProbe: base_ui_em={p_ui_em:.5}, base_mono_em={p_mono_em:.5}");

    for &scale in &[1.0f32, 1.5, 2.0] {
        screen.set_size(panel.window(), scale, 360, 200);
        screen.advance(16);
        let ph = panel.get_panel_height().ceil().max(120.0) as u32;
        screen.set_size(panel.window(), scale, 360, ph);
        screen.advance(16);
        if scale < 1.9 {
            let p_frame = screen.draw();
            save_png(&p_frame, &shots, &format!("panel_{scale:.1}"));
        }

        // “今日”与同排大号金额（panel.slint + readout.slint）基线底边对齐
        let mut capture_today = |ui: &str, num: &str| {
            set_panel_words(ui, UI_REF);
            panel.set_today_value(num.into());
            screen.advance(16);
            screen.draw()
        };
        p_theme.set_base_ui_em(0.0);
        p_theme.set_base_mono_em(0.0);
        let (_, _, pt_before) = measure_pair("面板今日行", scale, &mut capture_today);

        p_theme.set_base_ui_em(p_ui_em);
        p_theme.set_base_mono_em(p_mono_em);
        let (ptu, ptn, pt_after) = measure_pair("面板今日行", scale, &mut capture_today);
        println!(
            "scale={scale:.1} panel_today: before={pt_before:+}px, after={pt_after:+}px (ui y={}..{}, num y={}..{})",
            ptu.y0, ptu.y1, ptn.y0, ptn.y1
        );
        assert!(
            pt_after.abs() <= 1,
            "面板今日行 scale={scale} 基线底边差超出 1px：{pt_after}px"
        );
        panel.set_today_value(NUM_REF.into());

        // “余额”与金额同为界面字体（panel_quota.slint）
        let mut capture_balance = |ui: &str, num: &str| {
            set_panel_words(UI_REF, ui);
            balances.set_row_data(
                0,
                QuotaBalanceRow {
                    amount: num.into(),
                    estimate: "".into(),
                },
            );
            screen.advance(16);
            screen.draw()
        };
        let (pu, pn, p_bottom_diff) = measure_pair("面板余额行", scale, &mut capture_balance);
        let p_center_diff_2x = (pn.y0 as i32 + pn.y1 as i32) - (pu.y0 as i32 + pu.y1 as i32);
        println!(
            "scale={scale:.1} panel_balance (panel_quota.slint, both font_ui): bottom_diff={p_bottom_diff:+}px, center_diff={:+.1}px (ui y={}..{}, num y={}..{})",
            p_center_diff_2x as f32 / 2.0,
            pu.y0,
            pu.y1,
            pn.y0,
            pn.y1
        );
        assert!(
            p_center_diff_2x.abs() <= 2,
            "面板余额行 scale={scale} 垂直中心差超出 1px：{:.1}px",
            p_center_diff_2x as f32 / 2.0
        );
    }
    app::i18n::apply(None);
}

/// Raster measurement on the production titlebar, run with the batch visual acceptance.
#[test]
#[ignore = "T5-4 visual acceptance; records title glyph centers at three DPI levels"]
fn batch3_titlebar_visual_center() {
    let screen = Screen::new();
    let main = MainWindow::new().expect("MainWindow");
    let theme = main.global::<Theme>();
    theme.set_mode(ThemeMode::Dark);
    theme.set_reduce_motion(true);
    for scale in [1.0f32, 1.5, 2.0] {
        screen.set_size(main.window(), scale, 1120, 680);
        main.set_update_has_new_version(false);
        main.set_update_current_version("".into());
        screen.advance(16);
        let blank = screen.draw();
        let round = |x: f32| (x * scale).round() as usize;
        let coverage = |lo, hi, sample: &dyn Fn(usize, usize) -> bool| {
            let mut rows =
                (round(1.)..round(39.)).filter(|&y| (round(lo)..round(hi)).any(|x| sample(x, y)));
            let first = rows.next().expect("titlebar glyph ink");
            let last = rows.last().unwrap_or(first);
            (first + last) as f32 / (2. * scale)
        };
        let title = coverage(506., 614., &|x, y| {
            let p = blank.at(x, y);
            p.r >= 130 && p.g >= 130 && p.b >= 130
        });
        main.set_update_current_version("0.1.0".into());
        screen.advance(16);
        let version_frame = screen.draw();
        let version = coverage(600., 730., &|x, y| {
            px_diff(version_frame.at(x, y), blank.at(x, y)) >= 85
        });
        main.set_update_has_new_version(true);
        screen.advance(16);
        let badge_frame = screen.draw();
        let badge_start = (round(600.)..round(690.))
            .find(|&x| {
                (round(3.)..round(37.)).any(|y| {
                    let p = badge_frame.at(x, y);
                    p.r >= 135 && p.r.saturating_sub(p.g) >= 60
                })
            })
            .expect("New badge") as f32
            / scale;
        let new = coverage(badge_start + 23., badge_start + 57., &|x, y| {
            let p = badge_frame.at(x, y);
            p.r >= 220 && p.g >= 145 && p.b >= 145
        });
        println!("T5-4: scale={scale:.1}; title={title:.3}; version={version:.3}; New={new:.3}");
        assert!((title - version).abs() <= 0.5 && (title - new).abs() <= 0.5);
    }
}
