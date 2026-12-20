//! 数字基线对齐离屏像素测试：核对列表行、请求抽屉、会话弹框与面板“余额”行在
//! 1.0、1.5、2.0 缩放下的墨迹底边差（≤ 1 物理像素），并保存 1.0 与 1.5 缩放截图。

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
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
    ComponentHandle, EventLoopError, LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel,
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

#[derive(Clone, Copy, Debug)]
struct BoxPx {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

/// 在给定物理像素矩形内按与背景色的最大通道差寻找墨迹包围盒。
fn ink_bbox(frame: &Frame, bg: Rgb8Pixel, region: BoxPx, threshold: u8) -> Option<BoxPx> {
    let w = frame.size.width as usize;
    let h = frame.size.height as usize;
    let x1 = region.x1.min(w.saturating_sub(1));
    let y1 = region.y1.min(h.saturating_sub(1));
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0, 0);
    for y in region.y0..=y1 {
        for x in region.x0..=x1 {
            if px_diff(frame.at(x, y), bg) >= threshold {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    (min_x <= max_x && min_y <= max_y).then_some(BoxPx {
        x0: min_x,
        y0: min_y,
        x1: max_x,
        y1: max_y,
    })
}

/// 在矩形内按纵向空白切分文本行带，返回每一行的 (y0, y1)。
fn row_bands(
    frame: &Frame,
    bg: Rgb8Pixel,
    region: BoxPx,
    threshold: u8,
    min_gap: usize,
    min_pixels: usize,
) -> Vec<(usize, usize)> {
    let w = frame.size.width as usize;
    let h = frame.size.height as usize;
    let x1 = region.x1.min(w.saturating_sub(1));
    let y1 = region.y1.min(h.saturating_sub(1));
    let mut bands: Vec<(usize, usize)> = Vec::new();
    let mut cur: Option<(usize, usize)> = None;
    let mut gap = 0usize;
    for y in region.y0..=y1 {
        let count = (region.x0..=x1)
            .filter(|&x| px_diff(frame.at(x, y), bg) >= threshold)
            .count();
        if count >= min_pixels {
            match cur {
                Some((_, ref mut end)) => *end = y,
                None => cur = Some((y, y)),
            }
            gap = 0;
        } else if let Some(b) = cur {
            gap += 1;
            if gap > min_gap {
                bands.push(b);
                cur = None;
                gap = 0;
            }
        }
    }
    if let Some(b) = cur {
        bands.push(b);
    }
    bands
}

/// 在单行带内按横向空白切分墨迹簇（用于分离左侧界面文字与右侧等宽数字）。
fn col_clusters(
    frame: &Frame,
    bg: Rgb8Pixel,
    region: BoxPx,
    threshold: u8,
    min_gap: usize,
) -> Vec<BoxPx> {
    let w = frame.size.width as usize;
    let h = frame.size.height as usize;
    let x1 = region.x1.min(w.saturating_sub(1));
    let y1 = region.y1.min(h.saturating_sub(1));
    let mut out = Vec::new();
    let mut cur: Option<(usize, usize)> = None;
    let mut gap = 0usize;
    for x in region.x0..=x1 {
        let has_ink = (region.y0..=y1).any(|y| px_diff(frame.at(x, y), bg) >= threshold);
        if has_ink {
            match cur {
                Some((_, ref mut end)) => *end = x,
                None => cur = Some((x, x)),
            }
            gap = 0;
        } else if let Some((cx0, cx1)) = cur {
            gap += 1;
            if gap > min_gap {
                if let Some(bb) = ink_bbox(
                    frame,
                    bg,
                    BoxPx {
                        x0: cx0,
                        y0: region.y0,
                        x1: cx1,
                        y1,
                    },
                    threshold,
                ) {
                    out.push(bb);
                }
                cur = None;
                gap = 0;
            }
        }
    }
    if let Some((cx0, cx1)) = cur
        && let Some(bb) = ink_bbox(
            frame,
            bg,
            BoxPx {
                x0: cx0,
                y0: region.y0,
                x1: cx1,
                y1,
            },
            threshold,
        )
    {
        out.push(bb);
    }
    out
}

fn shot_dir() -> PathBuf {
    std::env::var_os("PIKATOK_NUM_SHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(r"D:\Project\General\pikatok\.claude\agent-runs\num-spec\shots")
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
    }
}

fn set_drawer_data(ledger: &LedgerData<'_>) {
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
    ledger.set_formula_lines(ModelRc::new(VecModel::from(vec![LedgerFormulaLine {
        label: "HHH".into(),
        tokens_text: "1000".into(),
        unit_price_text: "2.00".into(),
        amount_text: "12.34".into(),
    }])));
}

fn row_pair_diff(
    frame: &Frame,
    bg: Rgb8Pixel,
    region: BoxPx,
    scale: f32,
    tag: &str,
) -> (BoxPx, BoxPx, i32) {
    let thresh = 90;
    let gap = (scale * 12.0).round().max(8.0) as usize;
    let clusters = col_clusters(frame, bg, region, thresh, gap);
    assert!(
        clusters.len() >= 2,
        "{tag} 在 scale={scale} 未找到左右文字簇：{clusters:?}"
    );
    let ui = clusters[0];
    let num = clusters[clusters.len() - 1];
    let diff = num.y1 as i32 - ui.y1 as i32;
    (ui, num, diff)
}

#[test]
fn num_baseline_alignment() {
    let screen = Screen::new();
    let shots = shot_dir();
    let white = Rgb8Pixel {
        r: 255,
        g: 255,
        b: 255,
    };

    // —— MainWindow：列表行、请求抽屉、会话弹框 ——
    let main = MainWindow::new().expect("创建 MainWindow 失败");
    app::wire_date_range!(&main, app::bridge::main_window::ui);
    let theme = main.global::<Theme>();
    theme.set_mode(ThemeMode::Light);
    theme.set_reduce_motion(true);

    let ledger = main.global::<LedgerData>();
    ledger.set_has_snapshot(true);
    ledger.set_dimension(LedgerDimension::Model);
    ledger.set_requests(ModelRc::new(VecModel::from(vec![ledger_sample_item()])));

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
    session.set_model_rows(ModelRc::new(VecModel::from(vec![SessionModelRow {
        label: "Horizon-H1".into(),
        cost: "128.40".into(),
    }])));

    let ui_em = theme.get_base_ui_em();
    let mono_em = theme.get_base_mono_em();
    println!("NumMetricsProbe: base_ui_em={ui_em:.5}, base_mono_em={mono_em:.5}");
    if (ui_em - mono_em).abs() < 1e-6 {
        assert_eq!(ui_em - mono_em, 0.0, "等宽与界面字体度量相同时偏移应为 0");
    }

    for &scale in &[1.0f32, 1.5, 2.0] {
        screen.set_size(main.window(), scale, 1085, 732);
        let s = |v: f32| (v * scale).round() as usize;

        // 1) 列表汇总行（HHH 与 128.40）
        session.set_opened(false);
        ledger.set_drawer_open(false);
        screen.advance(16);

        let measure_ledger = |f: &Frame| {
            // 扫描表格区域：左侧“HHH”在 110..260，右侧“128.40”在 410..560（避开“思考等级”列 high 的 g 下伸部）
            let region = BoxPx {
                x0: s(20.0),
                y0: s(375.0),
                x1: s(1060.0),
                y1: s(480.0),
            };
            let bands = row_bands(f, white, region, 90, s(4.0).max(3), s(4.0).max(3));
            let gap = s(8.0).max(6);
            let mut found = None;
            for (y0, y1) in bands {
                let left = col_clusters(
                    f,
                    white,
                    BoxPx {
                        x0: s(110.0),
                        y0,
                        x1: s(260.0),
                        y1,
                    },
                    90,
                    gap,
                );
                let right = col_clusters(
                    f,
                    white,
                    BoxPx {
                        x0: s(410.0),
                        y0,
                        x1: s(560.0),
                        y1,
                    },
                    90,
                    gap,
                );
                if let (Some(u), Some(n)) = (left.first(), right.last()) {
                    found = Some((*u, *n, n.y1 as i32 - u.y1 as i32));
                }
            }
            found.unwrap_or_else(|| panic!("scale={scale} 未在列表汇总行找到 HHH 与 128.40"))
        };

        // 对齐前（偏移清零）
        theme.set_base_ui_em(0.0);
        theme.set_base_mono_em(0.0);
        let ledger_before = screen.draw();
        let (_, _, l_before) = measure_ledger(&ledger_before);

        // 对齐后（恢复探针度量）
        theme.set_base_ui_em(ui_em);
        theme.set_base_mono_em(mono_em);
        let ledger_after = screen.draw();
        let (lu, ln, l_after) = measure_ledger(&ledger_after);
        println!(
            "scale={scale:.1} ledger: before={l_before:+}px, after={l_after:+}px (ui y={}..{}, num y={}..{})",
            lu.y0, lu.y1, ln.y0, ln.y1
        );
        assert!(
            l_after.abs() <= 1,
            "列表行 scale={scale} 基线底边差超出 1px：{l_after}px"
        );
        if scale < 1.9 {
            save_png(&ledger_after, &shots, &format!("ledger_{scale:.1}"));
        }

        // 2) 请求抽屉费用算式行（HHH 与 12.34）
        set_drawer_data(&ledger);
        screen.advance(16);
        let find_drawer_formula = |f: &Frame| {
            // 抽屉在右侧 1/3（x ≈ 725..1085）
            let region = BoxPx {
                x0: s(735.0),
                y0: s(200.0),
                x1: s(1075.0),
                y1: s(680.0),
            };
            let bands = row_bands(f, white, region, 90, s(4.0).max(3), s(4.0).max(3));
            let gap = s(8.0).max(6);
            // 费用算式行位于倒数第二个非空行（最后一行是“合计 128.40”）
            let candidates: Vec<_> = bands
                .into_iter()
                .filter_map(|(y0, y1)| {
                    let clusters = col_clusters(
                        f,
                        white,
                        BoxPx {
                            x0: region.x0,
                            y0,
                            x1: region.x1,
                            y1,
                        },
                        90,
                        gap,
                    );
                    if clusters.len() >= 2 {
                        Some((y0, y1, clusters))
                    } else {
                        None
                    }
                })
                .collect();
            assert!(
                candidates.len() >= 2,
                "抽屉 scale={scale} 未找到费用算式行与合计行：{candidates:?}"
            );
            let (y0, y1, _) = &candidates[candidates.len() - 2];
            row_pair_diff(
                f,
                white,
                BoxPx {
                    x0: region.x0,
                    y0: *y0,
                    x1: region.x1,
                    y1: *y1,
                },
                scale,
                "drawer_formula",
            )
        };

        theme.set_base_ui_em(0.0);
        theme.set_base_mono_em(0.0);
        let drawer_before = screen.draw();
        let (_, _, d_before) = find_drawer_formula(&drawer_before);

        theme.set_base_ui_em(ui_em);
        theme.set_base_mono_em(mono_em);
        let drawer_after = screen.draw();
        let (du, dn, d_after) = find_drawer_formula(&drawer_after);
        println!(
            "scale={scale:.1} drawer: before={d_before:+}px, after={d_after:+}px (ui y={}..{}, num y={}..{})",
            du.y0, du.y1, dn.y0, dn.y1
        );
        assert!(
            d_after.abs() <= 1,
            "请求抽屉 scale={scale} 基线底边差超出 1px：{d_after}px"
        );
        if scale < 1.9 {
            save_png(&drawer_after, &shots, &format!("drawer_{scale:.1}"));
        }

        // 3) 会话模型弹框行（Horizon-H1 与 128.40）
        ledger.set_drawer_open(false);
        session.set_opened(true);
        screen.advance(16);
        let _ = screen.draw();
        // 移到空白处获取无弹框底图
        let side = session.get_sidebar_width();
        let overlay = session.get_overlay_y();
        main.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(side + 10.0, overlay + 300.0),
        });
        screen.advance(16);
        let sess_base = screen.draw();

        // 悬停到 model_label
        main.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(side + 60.0, overlay + 22.0),
        });
        screen.advance(16);

        let find_tip = |f: &Frame| {
            let x0 = s(side + 20.0);
            let y0 = s(overlay + 38.0);
            let x1 = f.size.width as usize - 1;
            let y1 = s(overlay + 140.0).min(f.size.height as usize - 1);
            let (mut min_x, mut min_y, mut max_x, mut max_y) = (usize::MAX, usize::MAX, 0, 0);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    if px_diff(f.at(x, y), sess_base.at(x, y)) > 20 {
                        min_x = min_x.min(x);
                        min_y = min_y.min(y);
                        max_x = max_x.max(x);
                        max_y = max_y.max(y);
                    }
                }
            }
            assert!(
                min_x <= max_x && min_y <= max_y,
                "会话弹框 scale={scale} 未检测到弹出"
            );
            let pad = s(6.0).max(5);
            let inner = BoxPx {
                x0: min_x + pad,
                y0: min_y + pad,
                x1: max_x.saturating_sub(pad),
                y1: max_y.saturating_sub(pad),
            };
            let bands = row_bands(f, white, inner, 90, s(3.0).max(2), s(3.0).max(2));
            let row_region = if let Some(&(by0, by1)) = bands.first() {
                BoxPx {
                    x0: inner.x0,
                    y0: by0,
                    x1: inner.x1,
                    y1: by1,
                }
            } else {
                inner
            };
            let gap = s(8.0).max(6);
            let clusters = col_clusters(f, white, row_region, 90, gap);
            assert!(
                clusters.len() >= 2,
                "session_popup scale={scale} tip=({min_x}..{max_x},{min_y}..{max_y}) inner={inner:?} 未找到左右文字簇：{clusters:?}"
            );
            let ui = clusters[0];
            let num = clusters[clusters.len() - 1];
            (ui, num, num.y1 as i32 - ui.y1 as i32)
        };

        theme.set_base_ui_em(0.0);
        theme.set_base_mono_em(0.0);
        let sess_before = screen.draw();
        let (_, _, s_before) = find_tip(&sess_before);

        theme.set_base_ui_em(ui_em);
        theme.set_base_mono_em(mono_em);
        let sess_after = screen.draw();
        if scale < 1.9 {
            save_png(&sess_after, &shots, &format!("session_{scale:.1}"));
        }
        let (su, sn, s_after) = find_tip(&sess_after);
        println!(
            "scale={scale:.1} session_popup: before={s_before:+}px, after={s_after:+}px (ui y={}..{}, num y={}..{})",
            su.y0, su.y1, sn.y0, sn.y1
        );
        assert!(
            s_after.abs() <= 1,
            "会话弹框 scale={scale} 基线底边差超出 1px：{s_after}px"
        );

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

    // —— PanelWindow：“余额”行（来自 panel_quota.slint，两者同为界面字体） ——
    let panel = PanelWindow::new().expect("创建 PanelWindow 失败");
    let p_theme = panel.global::<Theme>();
    p_theme.set_mode(ThemeMode::Light);
    p_theme.set_reduce_motion(true);
    panel.set_today_value("128.40".into());
    panel.set_quota_ready(true);
    panel.set_quota_groups(ModelRc::new(VecModel::from(vec![QuotaGroup {
        badge: "AC".into(),
        plugin_id: "".into(),
        color_index: 0,
        name: "Acme".into(),
        plan: "".into(),
        unencrypted: false,
        error: "".into(),
        empty: false,
        inline_balance: true,
        windows: ModelRc::default(),
        balances: ModelRc::new(VecModel::from(vec![QuotaBalanceRow {
            amount: "128.40".into(),
            estimate: "".into(),
        }])),
    }])));
    let p_ui_em = p_theme.get_base_ui_em();
    let p_mono_em = p_theme.get_base_mono_em();
    println!("PanelWindow NumMetricsProbe: base_ui_em={p_ui_em:.5}, base_mono_em={p_mono_em:.5}");

    for &scale in &[1.0f32, 1.5, 2.0] {
        screen.set_size(panel.window(), scale, 360, 200);
        screen.advance(16);
        let ph = panel.get_panel_height().ceil().max(120.0) as u32;
        screen.set_size(panel.window(), scale, 360, ph);
        let s = |v: f32| (v * scale).round() as usize;
        screen.advance(16);
        let p_frame = screen.draw();
        if scale < 1.9 {
            save_png(&p_frame, &shots, &format!("panel_{scale:.1}"));
        }
        // “今日”与同排大号金额（panel.slint + readout.slint）基线底边对齐测量
        let measure_panel_today = |f: &Frame| {
            let today_region = BoxPx {
                x0: s(10.0),
                y0: s(10.0),
                x1: s(200.0),
                y1: s(64.0),
            };
            let gap = s(5.0).max(4);
            let clusters = col_clusters(f, white, today_region, 90, gap);
            assert!(
                clusters.len() >= 2,
                "面板今日行 scale={scale} 未找到“今日”与金额簇：{clusters:?}"
            );
            let ui = clusters[0];
            let num = clusters[clusters.len() - 1];
            (ui, num, num.y1 as i32 - ui.y1 as i32)
        };
        p_theme.set_base_ui_em(0.0);
        p_theme.set_base_mono_em(0.0);
        let p_before_frame = screen.draw();
        let (_, _, pt_before) = measure_panel_today(&p_before_frame);

        p_theme.set_base_ui_em(p_ui_em);
        p_theme.set_base_mono_em(p_mono_em);
        let p_after_frame = screen.draw();
        let (ptu, ptn, pt_after) = measure_panel_today(&p_after_frame);
        println!(
            "scale={scale:.1} panel_today: before={pt_before:+}px, after={pt_after:+}px (ui y={}..{}, num y={}..{})",
            ptu.y0, ptu.y1, ptn.y0, ptn.y1
        );
        assert!(
            pt_after.abs() <= 1,
            "面板今日行 scale={scale} 基线底边差超出 1px：{pt_after}px"
        );
        // 余额文字在额度区第一行右侧（“余额”与金额间距 4px；两者在 panel_quota.slint 中同为界面字体）
        let region = BoxPx {
            x0: s(180.0),
            y0: s(68.0),
            x1: s(348.0),
            y1: s(ph as f32 - 8.0),
        };
        let gap = s(2.5).max(2);
        let clusters = col_clusters(&p_frame, white, region, 90, gap);
        assert!(
            clusters.len() >= 2,
            "面板余额行 scale={scale} 未找到“余额”与金额簇：{clusters:?}"
        );
        let pu = clusters[0];
        let pn = clusters[clusters.len() - 1];
        let p_bottom_diff = pn.y1 as i32 - pu.y1 as i32;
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
}
