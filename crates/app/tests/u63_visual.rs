//! 主窗口的真实控件，虚构数据、软件渲染、可控单调时钟。
//! 设置 PIKATOK_MOTION_SHOTS 保存 2 种主题与 3 种 DPI 的局部像素证据。
use app::bridge::main_window::ui::{
    ClientBarData, ClientItem, LedgerData, LedgerDimension, LedgerRequestItem, MainView,
    MainWindow, OverviewData, PluginRow, PluginsData, RangePreset, Theme, ThemeMode,
};
use slint::platform::{
    Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
    software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, VecModel};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::Path,
    rc::Rc,
    time::Duration,
};
#[derive(Clone)]
struct Rig {
    win: Rc<MinimalSoftwareWindow>,
    time: Rc<Cell<u64>>,
}
impl Platform for Rig {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.win.clone())
    }
    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.time.get())
    }
}
type Crop = (u32, u32, u32, u32);
impl Rig {
    fn draw(&self, (x, y, w, h): Crop, scale: f32) -> (u32, u32, Vec<u8>) {
        slint::platform::update_timers_and_animations();
        let size = self.win.size();
        let stride = size.width as usize;
        let mut buffer = vec![PremultipliedRgbaColor::default(); stride * size.height as usize];
        self.win.request_redraw();
        self.win.draw_if_needed(|r| {
            r.render(&mut buffer, stride);
        });
        let s = |v| (v as f32 * scale).round() as usize;
        let (x, y, w, h) = (s(x), s(y), s(w), s(h));
        let mut out = Vec::with_capacity(w * h * 3);
        for iy in y..y + h {
            for p in &buffer[iy * stride + x..iy * stride + x + w] {
                out.extend([p.red, p.green, p.blue]);
            }
        }
        (w as u32, h as u32, out)
    }
    fn advance(&self, ms: u64) {
        let end = self.time.get() + ms;
        while self.time.get() < end {
            self.time.set((self.time.get() + 8).min(end));
            slint::platform::update_timers_and_animations();
        }
    }
}
struct Series<'a> {
    rig: &'a Rig,
    scale: f32,
    suffix: String,
    dir: Option<&'a Path>,
    failures: &'a RefCell<Vec<String>>,
}
impl Series<'_> {
    fn record(&self, name: &str, crop: Crop, samples: [u64; 4]) {
        self.record_with(name, crop, samples, |_, _, _| {});
    }
    fn record_with(
        &self,
        name: &str,
        crop: Crop,
        samples: [u64; 4],
        mut check: impl FnMut(u64, u32, &[u8]),
    ) {
        let mut previous = self.rig.draw(crop, self.scale).2;
        let mut last = 0;
        let mut changes = 0;
        for t in samples {
            self.rig.advance(t - last);
            let (w, h, rgb) = self.rig.draw(crop, self.scale);
            check(t, w, &rgb);
            if rgb != previous {
                changes += 1;
            }
            if let Some(dir) = self.dir {
                fs::write(
                    dir.join(format!("{name}-{}-{t:03}ms.png", self.suffix)),
                    png(w, h, &rgb),
                )
                .unwrap();
            }
            previous = rgb;
            last = t;
        }
        if changes < 2 {
            self.failures.borrow_mut().push(format!(
                "{name}-{}: only {changes} frame changes",
                self.suffix
            ));
        }
        self.rig.advance(1000);
    }
}
fn pixel(width: u32, rgb: &[u8], scale: f32, x: f32, y: f32) -> [u8; 3] {
    let i = 3 * ((y * scale) as usize * width as usize + (x * scale) as usize);
    rgb[i..i + 3].try_into().unwrap()
}

fn is_yellow_like(c: [u8; 3], yellow: [u8; 3]) -> bool {
    let dist = u32::from(c[0].abs_diff(yellow[0]))
        + u32::from(c[1].abs_diff(yellow[1]))
        + u32::from(c[2].abs_diff(yellow[2]));
    dist < 140
}

/// 扫描整行物理像素高度，返回垂直黄边所在的逻辑 x 坐标（相邻 2px 视为同一条边，避免高 DPI 跳过 1px 竖边）。
fn vertical_yellow_edges(w: u32, rgb: &[u8], scale: f32, yellow: [u8; 3]) -> Vec<f32> {
    let min_hits = (10. * scale).round().max(1.) as usize;
    let h = rgb.len() / 3 / w as usize;
    let y0 = (6. * scale).floor() as usize;
    let y1 = ((32. * scale).ceil() as usize).min(h);
    let mut xs = Vec::new();
    for x in 0..w as usize {
        let hits = (y0..y1)
            .filter(|&y| {
                let i = 3 * (y * w as usize + x);
                is_yellow_like([rgb[i], rgb[i + 1], rgb[i + 2]], yellow)
            })
            .count();
        if hits >= min_hits {
            xs.push(x as f32 / scale);
        }
    }
    let mut edges = Vec::new();
    for x in xs {
        if edges.last().is_none_or(|prev: &f32| x - *prev > 2.) {
            edges.push(x);
        }
    }
    edges
}

/// 列表行悬停：60 ms 进入终值；移开后 60 ms 仍为中间值、130 ms 回到静止底色。
fn verify_ledger_row_hover(rig: &Rig, win: &MainWindow, scale: f32) {
    let theme = win.global::<Theme>();
    let rest = color(theme.get_surface());
    let hovered = color(theme.get_bg());
    let sample = || {
        let (w, _, rgb) = rig.draw((40, 412, 40, 26), scale);
        pixel(w, &rgb, scale, 10., 12.)
    };
    let distance = |a: [u8; 3], b: [u8; 3]| {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum::<u32>()
    };
    pointer(win, 100., 10.);
    rig.draw((40, 412, 40, 26), scale);
    rig.advance(200);
    assert_eq!(sample(), rest, "静止列表行应为 surface 底色");

    pointer(win, 100., 425.);
    rig.draw((40, 412, 40, 26), scale);
    rig.advance(60);
    assert_eq!(sample(), hovered, "悬停 60ms 后列表行底色应已到终值");

    pointer(win, 100., 10.);
    rig.draw((40, 412, 40, 26), scale);
    rig.advance(60);
    let mid = sample();
    assert!(
        distance(hovered, mid) > 0
            && distance(mid, rest) > 0
            && distance(hovered, mid) + distance(mid, rest) == distance(hovered, rest),
        "移开 60ms 后应处于中间值：{hovered:?} -> {mid:?} -> {rest:?}"
    );
    rig.advance(70);
    assert_eq!(sample(), rest, "移开 130ms 后列表行底色应回到原色");
}
fn color(c: slint::Color) -> [u8; 3] {
    [c.red(), c.green(), c.blue()]
}

/// 对旧行的退出与新行的进入分别比较起点、中间、终点，不接受仅“画面有变化”。
fn verify_hover_crossfade(rig: &Rig, win: &MainWindow, scale: f32) {
    let sample = || {
        let (w, _, rgb) = rig.draw((490, 170, 30, 62), scale);
        [8., 50.].map(|y| pixel(w, &rgb, scale, 14., y))
    };
    pointer(win, 320., 178.);
    rig.draw((490, 170, 30, 62), scale);
    rig.advance(160);
    let before = sample();
    assert_eq!(
        before[0],
        color(win.global::<Theme>().get_charge_off()),
        "指针所在行必须取悬停底色"
    );
    pointer(win, 320., 220.);
    rig.draw((490, 170, 30, 62), scale);
    rig.advance(45);
    let during = sample();
    rig.advance(160);
    let after = sample();
    assert_eq!(
        before[0], after[1],
        "悬停底色应从第 1 行移到第 2 行，{before:?}/{after:?}"
    );
    assert_eq!(before[1], after[0], "两行的静止底色应相同");
    let distance = |a: [u8; 3], b: [u8; 3]| {
        a.into_iter()
            .zip(b)
            .map(|(x, y)| u32::from(x.abs_diff(y)))
            .sum::<u32>()
    };
    for i in 0..2 {
        assert!(
            distance(before[i], during[i]) > 0
                && distance(during[i], after[i]) > 0
                && distance(before[i], during[i]) + distance(during[i], after[i])
                    == distance(before[i], after[i]),
            "第 {i} 行未沿正确方向渐变：{before:?}/{during:?}/{after:?}"
        );
    }
}

fn pointer(win: &MainWindow, x: f32, y: f32) {
    win.window().dispatch_event(WindowEvent::PointerMoved {
        position: LogicalPosition::new(x, y),
    });
}
fn press(win: &MainWindow, x: f32, y: f32, down: bool) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    win.window().dispatch_event(if down {
        WindowEvent::PointerPressed { position, button }
    } else {
        WindowEvent::PointerReleased { position, button }
    });
}
fn measure_strokes(rig: &Rig, win: &MainWindow, scale: f32, metric: usize) -> (usize, usize) {
    win.window()
        .dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
    rig.win.set_size(PhysicalSize::new(
        (1160. * scale) as u32,
        (720. * scale) as u32,
    ));
    win.set_chart_metric(metric as i32);
    rig.draw((0, 0, 1, 1), scale);
    rig.advance(1000);
    rig.draw((0, 0, 1, 1), scale);
    rig.advance(240);
    let (width, height, pixels) = rig.draw((0, 0, 776, 225), scale);
    let c = win.global::<Theme>().get_charge();
    let rgb = [c.red(), c.green(), c.blue()];
    let matches = |x: usize, y: usize| {
        let i = 3 * (width as usize * y + x);
        pixels[i..i + 3] == rgb
    };
    let l = |p: f32| (p * scale).round() as usize;
    let horizontal = (l(92.)..l(110.)).filter(|&y| matches(l(32.), y)).count();
    let x = 16. + (1160. - 48.) * 2. / 3. * [0., 14., 28., 42., 51.][metric] / 60.;
    let vertical = (l(x - 7.)..l(x + 8.))
        .filter(|&x| matches(x, (height as usize) - l(48.)))
        .count();
    (vertical, horizontal)
}
#[test]
fn production_motion_frames() {
    let rig = Rig {
        win: MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer),
        time: Rc::new(Cell::new(1000)),
    };
    slint::platform::set_platform(Box::new(rig.clone())).unwrap();
    let output = std::env::var_os("PIKATOK_MOTION_SHOTS").map(std::path::PathBuf::from);
    if let Some(p) = &output {
        fs::create_dir_all(p).unwrap();
    }
    let items: Vec<_> = ["", "L", "M", "N", "P"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| ClientItem {
            plugin_id: id.into(),
            name: if i == 0 { "全部" } else { id }.into(),
            badge: id.into(),
            color_idx: i as i32,
            cost: format!("${}", 20 - i).into(),
        })
        .collect();
    let configs: &[(f32, ThemeMode, &str)] = if output.is_some() {
        &[
            (1., ThemeMode::Light, "light"),
            (1.5, ThemeMode::Light, "light"),
            (1.75, ThemeMode::Light, "light"),
            (1., ThemeMode::Dark, "dark"),
            (1.5, ThemeMode::Dark, "dark"),
            (1.75, ThemeMode::Dark, "dark"),
        ]
    } else {
        &[(1., ThemeMode::Light, "light")]
    };
    let failures = RefCell::new(Vec::new());
    for &(scale, mode, tag) in configs {
        let win = MainWindow::new().unwrap();
        win.show().unwrap();
        win.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
        rig.win.set_size(PhysicalSize::new(
            (1160. * scale) as u32,
            (720. * scale) as u32,
        ));
        win.global::<Theme>().set_mode(mode);
        let clients = win.global::<ClientBarData>();
        clients.set_items(ModelRc::new(VecModel::from(items.clone())));
        let ledger = win.global::<LedgerData>();
        ledger.set_requests(ModelRc::new(VecModel::from(vec![
            LedgerRequestItem {
                name_text: "分组 A".into(),
                date_text: "12-07 10:30".into(),
                cost_text: "$1.50".into(),
                ..Default::default()
            };
            8
        ])));
        let over = win.global::<OverviewData>();
        over.set_loaded(true);
        over.set_cost("$180.32".into());
        over.set_tokens("5.15M".into());
        over.set_requests("326".into());
        over.set_hit_rate("98.2%".into());
        over.set_output_share("4.0%".into());
        let s = Series {
            rig: &rig,
            scale,
            suffix: format!("{tag}-{}", (scale * 100.) as u32),
            dir: output.as_deref(),
            failures: &failures,
        };
        rig.draw((0, 0, 1, 1), scale);
        rig.advance(1000);
        if (scale - 1.0).abs() < f32::EPSILON {
            let mut evidence = String::from("dpi\tmetric\treadout_px\tclient_px\n");
            for dpi in [100, 125, 150, 175, 200] {
                for metric in 0..5 {
                    let (readout, client) = measure_strokes(&rig, &win, dpi as f32 / 100., metric);
                    evidence.push_str(&format!("{dpi}\t{metric}\t{readout}\t{client}\n"));
                }
            }
            if let Some(dir) = &output {
                fs::write(dir.join(format!("U70-stroke-{tag}.tsv")), &evidence).unwrap();
            }
            for row in evidence.lines().skip(1) {
                let cells: Vec<usize> = row.split('\t').map(|n| n.parse().unwrap()).collect();
                if cells[2] == 0 || cells[2] != cells[3] {
                    failures
                        .borrow_mut()
                        .push(format!("{tag} 像素线宽不一致：{row}"));
                }
            }
            measure_strokes(&rig, &win, scale, 0);
        }
        // 短值与长值需要明显不同字号；刚切换的同一节拍不能先跳动旧字型。
        for (direction, value) in [
            ("short-long", "$123,456,789,012.34"),
            ("long-short", "$180.32"),
        ] {
            let crop = (23, 182, 165, 40);
            let before = rig.draw(crop, scale).2;
            over.set_cost(value.into());
            let immediate = rig.draw(crop, scale).2;
            rig.advance(65);
            let during = rig.draw(crop, scale).2;
            rig.advance(200);
            let after = rig.draw(crop, scale).2;
            if before != immediate || during == before || during == after || after == before {
                failures
                    .borrow_mut()
                    .push(format!("{} 读数字号交接 {direction} 未衔接", s.suffix));
            }
        }
        pointer(&win, 1138., 20.);
        s.record("U64-hover", (1040, 0, 120, 40), [15, 45, 75, 105]);
        win.window().dispatch_event(WindowEvent::PointerExited);
        win.set_active_view(MainView::Pricing);
        s.record("U65-navigation", (0, 0, 330, 40), [20, 70, 140, 215]);
        win.set_active_view(MainView::Overview);
        rig.draw((0, 0, 1, 1), scale);
        rig.advance(1000);
        win.set_active_preset(RangePreset::ThisMonth);
        let theme = win.global::<Theme>();
        let yellow = color(theme.get_charge());
        let fill = color(theme.get_charge_off());
        s.record_with(
            "U66-range",
            (0, 104, 520, 38),
            [20, 70, 140, 215],
            |time, w, rgb| {
                let get = |x, y| pixel(w, rgb, scale, x, y);
                let edges = vertical_yellow_edges(w, rgb, scale, yellow);
                assert_eq!(
                    edges.len(),
                    2,
                    "第 {time}ms 整个画面里应只有一组完整的左右黄边，实际 {edges:?}"
                );
                if time == 70 {
                    // 中途帧选中框正跨过 136 处的空隙：空隙内能看到上、下两条黄边。
                    let top = (4..10).any(|y| is_yellow_like(get(136., y as f32), yellow));
                    let bottom = (26..32).any(|y| is_yellow_like(get(136., y as f32), yellow));
                    assert!(
                        top && bottom,
                        "第 70ms 经过 136 空隙时应能看到上、下两条黄边（top={top}, bottom={bottom}）"
                    );
                }
            },
        );
        // 终点 frame：完整黄框与目标按钮（本月）边界一致。
        let (end_w, _, end_rgb) = rig.draw((0, 104, 520, 38), scale);
        let end_edges = vertical_yellow_edges(end_w, &end_rgb, scale, yellow);
        assert_eq!(end_edges.len(), 2, "终点应只有一组左右黄边：{end_edges:?}");
        assert!(
            (215.0..=222.0).contains(&end_edges[0]) && (258.0..=268.0).contains(&end_edges[1]),
            "终点黄框应与“本月”按钮边界一致，实际 {end_edges:?}"
        );
        clients.set_selected_plugin_id("N".into());
        s.record_with(
            "U68-client",
            (0, 40, 425, 65),
            [35, 130, 255, 410],
            |time, w, rgb| {
                let at = |x, y| pixel(w, rgb, scale, x, y);
                let line: Vec<_> = (1..425).filter(|x| at(*x as f32, 63.3) == yellow).collect();
                let ends = (*line.first().expect("底部亮条"), *line.last().unwrap());
                match time {
                    35 => {
                        assert!(
                            ends.0 <= 2 && (105..=109).contains(&ends.1),
                            "收底时不能提前滑动：{ends:?}"
                        );
                        assert!(
                            at(15., 4.) != fill && at(15., 52.) == fill && at(258., 52.) != fill
                        );
                    }
                    130 | 255 => {
                        let limits = if time == 130 {
                            (2..100, 100..195)
                        } else {
                            (145..245, 230..325)
                        };
                        assert!(
                            limits.0.contains(&ends.0) && limits.1.contains(&ends.1),
                            "第 {time}ms 的条位置：{ends:?}"
                        );
                        assert!(
                            (4..410).step_by(12).all(|x| at(x as f32, 61.) != fill),
                            "平移时不可以先展开底色"
                        );
                    }
                    _ => {
                        assert!((251..=253).contains(&ends.0) && (322..=324).contains(&ends.1));
                        assert!(
                            at(258., 4.) != fill && at(258., 52.) == fill && at(15., 52.) != fill,
                            "最后一段应只在新项向上展开"
                        );
                    }
                }
            },
        );
        let (w, _, rgb) = rig.draw((0, 40, 425, 65), scale);
        assert_eq!(
            pixel(w, &rgb, scale, 258., 3.),
            fill,
            "最终新项顶边以内必须已填满"
        );
        assert_ne!(pixel(w, &rgb, scale, 15., 52.), fill, "旧项没有残留");
        pointer(&win, 145., 72.);
        press(&win, 145., 72., true);
        pointer(&win, 336., 72.);
        rig.draw((0, 40, 425, 65), scale);
        if !clients.get_drag_moved() {
            failures
                .borrow_mut()
                .push(format!("{} 真实拖拽未到达阈值", s.suffix));
        }
        s.record("U69-insert", (0, 40, 425, 65), [16, 52, 108, 162]);
        press(&win, 336., 72., false);
        win.window().dispatch_event(WindowEvent::PointerExited);
        win.set_chart_metric(3);
        over.set_requests("361".into());
        s.record("U70-readouts", (0, 148, 775, 80), [18, 65, 138, 217]);
        ledger.set_dimension(LedgerDimension::Session);
        ledger.set_status_filter(app::bridge::main_window::ui::LedgerStatusFilter::Unpriced);
        s.record("U65-ledger", (0, 330, 1160, 64), [18, 66, 139, 215]);
        verify_ledger_row_hover(&rig, &win, scale);
        // 启停及相邻让位不构造轨迹；由 client_bar 集成测试驱动真实插件写入并取帧。
        win.set_settings_open(true);
        let plugins = win.global::<PluginsData>();
        plugins.set_loading(false);
        plugins.set_rows(ModelRc::new(VecModel::from(
            ["L", "M", "N", "P"]
                .iter()
                .enumerate()
                .map(|(i, id)| PluginRow {
                    id: (*id).into(),
                    name: format!("Example {id}").into(),
                    badge: (*id).into(),
                    group_head: i == 0,
                    enabled: true,
                    usage: true,
                    ..Default::default()
                })
                .collect::<Vec<_>>(),
        )));
        rig.draw((0, 0, 1, 1), scale);
        rig.advance(300);
        verify_hover_crossfade(&rig, &win, scale);
        pointer(&win, 320., 178.);
        press(&win, 320., 178., true);
        // 先在原行越过拖动阈值，再经过相邻行进入目标行；记录实际命中而不是直接写状态。
        for y in [187., 219., 264.] {
            pointer(&win, 320., y);
            rig.draw((145, 148, 440, 150), scale);
            rig.advance(8);
        }
        if plugins.get_dragging_id().as_str() != "L" || plugins.get_drop_target_id().as_str() != "N"
        {
            failures.borrow_mut().push(format!(
                "{} 设置拖动目标不符：source={} target={} pointer=({},{})",
                s.suffix,
                plugins.get_dragging_id(),
                plugins.get_drop_target_id(),
                plugins.get_drag_x(),
                plugins.get_drag_y()
            ));
        }
        s.record("U69-settings", (145, 148, 440, 150), [16, 52, 108, 162]);
        press(&win, 320., 264., false);
        rig.advance(220);
        win.hide().unwrap();
    }
    let failures = failures.into_inner();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn png(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    fn crc(data: &[u8]) -> u32 {
        !data.iter().fold(u32::MAX, |mut crc, &byte| {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            }
            crc
        })
    }
    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
        out.extend((data.len() as u32).to_be_bytes());
        let body = [kind.as_slice(), data].concat();
        out.extend(&body);
        out.extend(crc(&body).to_be_bytes());
    }
    let raw: Vec<u8> = rgb
        .chunks(width as usize * 3)
        .flat_map(|row| std::iter::once(0).chain(row.iter().copied()))
        .collect();
    let mut zlib = vec![0x78, 0x01];
    let blocks = raw.chunks(0xFFFF).count();
    for (index, block) in raw.chunks(0xFFFF).enumerate() {
        zlib.push(u8::from(index + 1 == blocks));
        zlib.extend((block.len() as u16).to_le_bytes());
        zlib.extend((!(block.len() as u16)).to_le_bytes());
        zlib.extend(block);
    }
    let (a, b) = raw.iter().fold((1_u32, 0_u32), |(a, b), &byte| {
        let a = (a + u32::from(byte)) % 65_521;
        (a, (b + a) % 65_521)
    });
    zlib.extend(((b << 16) | a).to_be_bytes());

    let mut header = Vec::new();
    header.extend(width.to_be_bytes());
    header.extend(height.to_be_bytes());
    header.extend([8, 2, 0, 0, 0]);
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    chunk(&mut out, b"IHDR", &header);
    chunk(&mut out, b"IDAT", &zlib);
    chunk(&mut out, b"IEND", &[]);
    out
}
