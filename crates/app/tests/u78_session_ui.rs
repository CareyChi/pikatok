//! 真实 MainWindow 的离屏几何、命中与动画证据；所有消息和计量皆为虚构。
//! 设置 PIKATOK_U78_SHOTS 生成完整矩阵，普通测试只跑一个窗口。不会启动桌面后端。

use app::bridge::main_window::ui::{
    ClientBarData, ClientItem, LedgerData, LedgerDimension, LedgerRequestItem, MainWindow,
    OverviewData, RangeBar, SessionData, SessionModelRow, SessionRow, SessionTurn, Theme,
    ThemeMode,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, Model, ModelRc, PhysicalSize, Rgb8Pixel,
    SharedPixelBuffer, SharedString, VecModel,
    platform::{
        Clipboard, EventLoopProxy, Key, Platform, PlatformError, PointerEventButton, WindowAdapter,
        WindowEvent,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::{
    cell::Cell,
    fs,
    io::Write,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type Events = Arc<Mutex<std::collections::VecDeque<Box<dyn FnOnce() + Send>>>>;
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
    thread_local_only: bool,
    clipboard: Rc<std::cell::RefCell<String>>,
}
impl Platform for Screen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.adapter.clone())
    }
    fn duration_since_start(&self) -> Duration {
        Duration::from_millis(self.clock.get())
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        if self.thread_local_only {
            None
        } else {
            Some(Box::new(Pump(self.events.clone())))
        }
    }
    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        if matches!(clipboard, Clipboard::DefaultClipboard) {
            self.clipboard.replace(text.to_owned());
        }
    }
}
impl Screen {
    fn new() -> Self {
        Self::install(false)
    }
    fn install(thread_local_only: bool) -> Self {
        let screen = Self {
            thread_local_only,
            adapter: MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer),
            clock: Rc::new(Cell::new(100)),
            events: Default::default(),
            clipboard: Default::default(),
        };
        slint::platform::set_platform(Box::new(screen.clone())).unwrap();
        screen
    }
    fn resize(&self, window: &MainWindow, scale: f32, width: u32, height: u32) {
        window
            .window()
            .dispatch_event(WindowEvent::ScaleFactorChanged {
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
            self.clock.set((self.clock.get() + 8).min(end));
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
    fn poll(&self, start: Instant) {
        self.clock.set(100 + start.elapsed().as_millis() as u64);
        slint::platform::update_timers_and_animations();
        let next = self.events.lock().unwrap().pop_front();
        if let Some(event) = next {
            event();
        } else {
            std::thread::yield_now();
        }
    }
}

struct Frame {
    size: PhysicalSize,
    pixels: SharedPixelBuffer<Rgb8Pixel>,
}
impl Frame {
    fn ink_edges(&self, scale: f32, area: [f32; 4]) -> usize {
        let [l, t, r, b] = area.map(|v| (v * scale).round() as usize);
        let width = self.size.width as usize;
        let rgb = self.pixels.as_slice();
        let delta = |a: Rgb8Pixel, c: Rgb8Pixel| {
            u16::from(a.r.abs_diff(c.r))
                + u16::from(a.g.abs_diff(c.g))
                + u16::from(a.b.abs_diff(c.b))
        };
        let mut ink = 0;
        for y in t..b.min(self.size.height as usize).saturating_sub(1) {
            for x in l..r.min(width).saturating_sub(1) {
                let i = y * width + x;
                if delta(rgb[i], rgb[i + 1]).max(delta(rgb[i], rgb[i + width])) > 50 {
                    ink += 1;
                }
            }
        }
        ink
    }
    fn ink_bands(&self, scale: f32, area: [f32; 4]) -> usize {
        let [l, t, r, b] = area.map(|v| (v * scale).round() as usize);
        let stride = self.size.width as usize;
        let distance = (scale * 2.).round().max(1.) as usize;
        let rgb = self.pixels.as_slice();
        let mut bands = 0;
        let mut previous = None;
        for y in t..b.min(self.size.height as usize) {
            let edge_count = (l..r.min(stride).saturating_sub(distance))
                .filter(|x| {
                    let a = rgb[y * stride + x];
                    let c = rgb[y * stride + x + distance];
                    u16::from(a.r.abs_diff(c.r))
                        + u16::from(a.g.abs_diff(c.g))
                        + u16::from(a.b.abs_diff(c.b))
                        > 50
                })
                .count();
            if edge_count >= (5.0 * scale).round() as usize {
                if previous.is_none_or(|p| y - p > (4. * scale) as usize) {
                    bands += 1;
                }
                previous = Some(y);
            }
        }
        bands
    }
    /// 检查指定区域是否存在横向 1px hairline 分隔线（浅色与深色都能识别）。
    fn horizontal_hairline_rows(
        &self,
        scale: f32,
        area: [f32; 4],
        hairline: slint::Color,
    ) -> usize {
        let [l, t, r, b] = area.map(|v| (v * scale).round() as usize);
        let stride = self.size.width as usize;
        let rgb = self.pixels.as_slice();
        let span = r.min(stride).saturating_sub(l);
        if span == 0 {
            return 0;
        }
        let target = (hairline.red(), hairline.green(), hairline.blue());
        let mut rows = 0;
        for y in t..b.min(self.size.height as usize) {
            let hits = (l..r.min(stride))
                .filter(|&x| {
                    let p = rgb[y * stride + x];
                    (p.r, p.g, p.b) == target
                })
                .count();
            if hits * 2 >= span {
                rows += 1;
            }
        }
        rows
    }
    fn color_count(&self, scale: f32, area: [f32; 4], c: slint::Color) -> usize {
        let [l, t, r, b] = area.map(|v| (v * scale).round() as usize);
        let stride = self.size.width as usize;
        let rgb = self.pixels.as_slice();
        (t..b.min(self.size.height as usize))
            .flat_map(|y| rgb[y * stride + l..y * stride + r.min(stride)].iter())
            .filter(|p| (p.r, p.g, p.b) == (c.red(), c.green(), c.blue()))
            .count()
    }
    fn body_ink_against(&self, empty: &Self, left: usize, top: usize) -> usize {
        assert_eq!(self.size, empty.size);
        let width = self.size.width as usize;
        let right = width.saturating_sub(290);
        let bottom = (self.size.height as usize).saturating_sub(28);
        let (a, b) = (self.pixels.as_slice(), empty.pixels.as_slice());
        let delta = |l: Rgb8Pixel, r: Rgb8Pixel| {
            u16::from(l.r.abs_diff(r.r))
                + u16::from(l.g.abs_diff(r.g))
                + u16::from(l.b.abs_diff(r.b))
        };
        let mut ink = 0;
        for y in top..bottom {
            for x in left..right.saturating_sub(2) {
                let i = y * width + x;
                // 新出现的局部笔画/轮廓，排除纯底色的变化；区域不包括侧栏、标题、目录和滚动条。
                if delta(a[i], b[i]) > 8 && delta(a[i], a[i + 2]) > delta(b[i], b[i + 2]) + 12 {
                    ink += 1;
                }
            }
        }
        ink
    }
    fn save(&self, folder: &Path, stem: &str) {
        let path = folder.join(format!("{stem}.png"));
        let w = self.size.width;
        let h = self.size.height;
        let stride = w as usize * 3;
        let bytes = self.pixels.as_bytes();
        let mut raw = Vec::with_capacity((stride + 1) * h as usize);
        for row in 0..h as usize {
            raw.push(0);
            raw.extend_from_slice(&bytes[row * stride..(row + 1) * stride]);
        }
        let mut zlib = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 16);
        zlib.extend_from_slice(&[0x78, 0x01]);
        let mut chunks = raw.chunks(65_535).peekable();
        while let Some(chunk) = chunks.next() {
            zlib.push(u8::from(chunks.peek().is_none()));
            let len = chunk.len() as u16;
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&(!len).to_le_bytes());
            zlib.extend_from_slice(chunk);
        }
        let (mut s1, mut s2) = (1u32, 0u32);
        for &b in &raw {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        zlib.extend_from_slice(&((s2 << 16) | s1).to_be_bytes());
        let mut out = Vec::with_capacity(zlib.len() + 64);
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let chunk = |buf: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
            buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
            buf.extend_from_slice(kind);
            buf.extend_from_slice(data);
            let mut crc = 0xFFFF_FFFFu32;
            for &b in kind.iter().chain(data.iter()) {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if crc & 1 != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            buf.extend_from_slice(&(!crc).to_be_bytes());
        };
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", &zlib);
        chunk(&mut out, b"IEND", &[]);
        fs::write(path, out).unwrap();
    }
    // 在按钮组的真实像素中寻找连续的 charge 底色，而不只采信属性给出的动画值。
    fn yellow_run(
        &self,
        scale: f32,
        geom: Geometry,
        yellow: slint::Color,
    ) -> Option<(usize, usize)> {
        let x0 = (geom.group_x * scale).round().max(0.) as usize;
        let x1 =
            (((geom.group_x + geom.side) * scale).ceil() as usize).min(self.size.width as usize);
        let y0 = ((geom.group_y + 3.) * scale).ceil().max(0.) as usize;
        let y1 = (((geom.group_y + 9.) * scale).ceil() as usize).min(self.size.height as usize);
        let mut best = None;
        for y in y0..y1 {
            let mut first = None;
            for x in x0..=x1 {
                let matches = x < x1 && {
                    let p = self.pixels.as_slice()[y * self.size.width as usize + x];
                    (p.r, p.g, p.b) == (yellow.red(), yellow.green(), yellow.blue())
                };
                if matches {
                    first.get_or_insert(x);
                } else if let Some(start) = first.take()
                    && best.is_none_or(|(l, r)| x - start > r - l)
                {
                    best = Some((start, x));
                }
            }
        }
        best.filter(|(l, r)| r - l >= (16. * scale) as usize)
    }
}

#[derive(Debug, Clone, Copy)]
struct Geometry {
    progress: f32,
    overlay: f32,
    group_x: f32,
    group_y: f32,
    section: f32,
    section_h: f32,
    side: f32,
}
impl Geometry {
    fn of(window: &MainWindow) -> Self {
        let d = window.global::<SessionData>();
        Self {
            progress: d.get_progress(),
            overlay: d.get_overlay_y(),
            group_x: d.get_group_x(),
            group_y: d.get_group_y(),
            section: d.get_section_y(),
            section_h: d.get_section_height(),
            side: d.get_sidebar_width(),
        }
    }
}

fn assert_sidebar_group_centered(window: &MainWindow, g: Geometry, sidebar_x: f32) {
    use i_slint_core::{
        accessibility::AccessibleStringProperty,
        items::{AccessibleRole, ItemRc},
        window::WindowInner,
    };
    // 使用真实末钮的可访问几何，不把选中填色的圆角/描边误当作按钮边界。
    let last_label = app::i18n::translate("会话", &[]);
    let mut stack = vec![ItemRc::new_root(
        WindowInner::from_pub(window.window()).component(),
    )];
    while let Some(item) = stack.pop() {
        let mut child = item.first_child();
        while let Some(next) = child {
            child = next.next_sibling();
            stack.push(next);
        }
        if !item.is_visible()
            || item.accessible_role() != AccessibleRole::Button
            || item
                .accessible_string_property(AccessibleStringProperty::Label)
                .is_none_or(|value| value.as_str() != last_label)
        {
            continue;
        }
        let rect = item.geometry();
        let pos = item.map_to_window(rect.origin);
        if (pos.y - g.group_y).abs() > 1.1 || rect.width() == 0. {
            continue;
        }
        let theme = window.global::<Theme>();
        let left = g.group_x - sidebar_x;
        let right = sidebar_x + g.side - (pos.x + rect.width());
        let top = pos.y - g.overlay;
        let bottom = theme.get_control_height() + theme.get_space_16()
            - theme.get_border_width()
            - top
            - rect.height();
        assert!(
            left >= 0. && right >= 0. && (left - right).abs() <= 1.1,
            "{last_label}：侧栏按钮组左右留白 {left}/{right}，{g:?}"
        );
        assert!(
            top >= 0. && bottom >= 0. && (top - bottom).abs() <= 1.1,
            "{last_label}：工具行上下留白 {top}/{bottom}，{g:?}"
        );
        return;
    }
    panic!("侧栏顶端没有找到可见的 {last_label} 按钮：{g:?}");
}

fn rows<T: Clone + 'static>(v: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(v))
}

fn scene(w: &MainWindow) {
    let ledger = w.global::<LedgerData>();
    ledger.set_dimension(LedgerDimension::Session);
    ledger.set_has_snapshot(true);
    ledger.set_unpriced_count("2".into());
    let topics = ["核对分摊比例", "检查导出格式", "整理配色表", "复核空值处理"];
    ledger.set_requests(rows(
        (0..24)
            .map(|n| LedgerRequestItem {
                row_kind: 0,
                group_key: format!("sample-{n}").into(),
                name_text: format!("{} · {:02}", topics[n % 4], n + 1).into(),
                date_text: format!("12-08 10:{:02}", 59 - n).into(),
                cost_text: "$2.48".into(),
                input_text: "25.60K".into(),
                cache_read_text: "180.40K".into(),
                cache_write_text: "4.20K".into(),
                output_text: "6.80K".into(),
                ..Default::default()
            })
            .collect(),
    ));
    let over = w.global::<OverviewData>();
    over.set_loaded(true);
    over.set_quota_loaded(true);
    over.set_cost("$59.52".into());
    over.set_tokens("5.21M".into());
    over.set_requests("326".into());
    over.set_hit_rate("85.8%".into());
    over.set_output_share("3.1%".into());
    let clients = w.global::<ClientBarData>();
    clients.set_items(rows(
        ["全部", "示例客户端", "绘图助手"]
            .into_iter()
            .enumerate()
            .map(|(i, s)| ClientItem {
                plugin_id: if i == 0 {
                    "".into()
                } else {
                    format!("fictional-{i}").into()
                },
                name: s.into(),
                badge: if i == 1 { "A".into() } else { "B".into() },
                cost: ["$59.52", "$31.20", "$28.32"][i].into(),
                ..Default::default()
            })
            .collect(),
    ));
    w.set_chart_bars(rows(
        [0.68, 0.36, 0.80, 0.52, 0.71, 0.40, 0.58]
            .into_iter()
            .enumerate()
            .map(|(i, r)| RangeBar {
                day_label: format!("12/{}", 8 - i).into(),
                tooltip_date: format!("2026-12-{:02}", 8 - i).into(),
                value_text: format!("{:.0}K", r * 1286.).into(),
                ratio: r,
            })
            .collect(),
    ));
    w.set_chart_axis_zero("0".into());
    w.set_chart_metric(1);
    w.set_chart_axis_half("643K".into());
    w.set_chart_axis_max("1.29M".into());
    let d = w.global::<SessionData>();
    d.set_selected_index(0);
    d.set_selected_key("sample-0".into());
    d.set_side_models(rows(
        (0..24)
            .map(|i| {
                SharedString::from(if i % 2 == 0 {
                    "example-large · high"
                } else {
                    "example-small"
                })
            })
            .collect(),
    ));
    d.set_model_label("example-large · high +1".into());
    d.set_model_rows(rows(vec![
        SessionModelRow {
            label: "example-large · high".into(),
            cost: "$1.80".into(),
        },
        SessionModelRow {
            label: "example-small".into(),
            cost: "$0.68".into(),
        },
    ]));
    d.set_cost("$2.48".into());
    d.set_tokens("217.00K".into());
    d.set_hit_rate("85.8%".into());
    d.set_plugin_name("示例助手".into());
    d.set_plugin_id("fictional-reader".into());
    let turns: Vec<_> = (0..8)
        .map(|i| SessionTurn {
            turn: i,
            question: format!("{}：只用虚构的三行样本。", topics[i as usize % 4]).into(),
            answer: "两个明细相加与总计一致。".into(),
            time: format!("10:{:02}", 30 + i).into(),
            steps: if i == 1 {
                "2 步".into()
            } else {
                "1 步".into()
            },
            failed: i == 1,
        })
        .collect();
    let mut body = Vec::new();
    for t in &turns {
        let expanded = false;
        for (kind, text, meta) in [
            (0, t.question.as_str(), t.time.as_str()),
            (1, "示例助手", "10:30 · example-large"),
            (2, "执行过程 · 2 步", "1 个命令"),
            (3, "读取(示例表格)", "3 行"),
            (4, "思考：先核对行数与合计", ""),
            (8, "虚构条目 1：12\n虚构条目 2：18\n合计：30", ""),
            (10, "核对结果", ""),
            (5, t.answer.as_str(), ""),
            (9, "total = 12 + 18", "python"),
            (11, "只有两笔明细参与统计。", ""),
            (13, "", ""),
            (7, "", ""),
        ] {
            // 与生产 projection 一致：默认折叠时不放入成功步骤行。
            if !expanded && matches!(kind, 3 | 4 | 8) && !(t.failed && kind == 3) {
                continue;
            }
            body.push(SessionRow {
                kind,
                turn: t.turn,
                item: body.len() as i32,
                text: text.into(),
                rich: slint::StyledText::from_plain_text(text),
                cells: if kind == 13 {
                    rows(["分项", "数量", "合计"].map(SharedString::from).to_vec())
                } else {
                    ModelRc::default()
                },
                meta: meta.into(),
                expanded,
                failed: t.failed && kind == 3,
                ..Default::default()
            });
        }
    }
    d.set_rows(rows(body));
    d.set_directory(rows(turns));
}

fn click(w: &MainWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    // 事件只发往上面的 MinimalSoftwareWindow，不访问或移动系统指针。
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    w.window().dispatch_event(WindowEvent::PointerPressed {
        position,
        button: PointerEventButton::Left,
    });
    w.window().dispatch_event(WindowEvent::PointerReleased {
        position,
        button: PointerEventButton::Left,
    });
}
fn right_click(w: &MainWindow, x: f32, y: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Right;
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    w.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    w.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
}
fn key(w: &MainWindow, k: Key) {
    let text = SharedString::from(k);
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    w.window().dispatch_event(WindowEvent::KeyReleased { text });
}

fn verify(screen: &Screen, scale: f32, mode: ThemeMode, wh: (u32, u32), out: Option<&Path>) {
    let w = MainWindow::new().unwrap();
    w.show().unwrap();
    screen.resize(&w, scale, wh.0, wh.1);
    w.global::<Theme>().set_mode(mode);
    w.global::<Theme>().set_reduce_motion(false);
    scene(&w);
    screen.draw();
    screen.advance(1000);
    let baseline = screen.draw();
    let closed = Geometry::of(&w);
    let sidebar_x = closed.group_x - w.global::<Theme>().get_space_12();
    let text_x = sidebar_x + w.global::<Theme>().get_space_16();
    let tag = format!(
        "{}-{}-{}",
        if mode == ThemeMode::Dark {
            "dark"
        } else {
            "light"
        },
        (100. * scale).round(),
        if wh.0 == 1085 { "min" } else { "wide" }
    );
    if let Some(folder) = out {
        baseline.save(folder, &format!("expand-{tag}-000ms"));
    }
    assert_eq!(closed.progress, 0.);
    assert!(
        closed.section_h > 70. && closed.overlay > closed.section + 80.,
        "{closed:?}"
    );
    assert!(
        closed.group_y >= closed.overlay && closed.side > 150.,
        "{closed:?}"
    );
    let yellow = w.global::<Theme>().get_charge();
    assert!(
        baseline.yellow_run(scale, closed, yellow).is_some(),
        "找不到静止按钮组选中区 {closed:?}"
    );
    let d = w.global::<SessionData>();
    d.set_opened(true);
    screen.draw();
    let mut prev = closed;
    let mut last = 0;
    let mut at64 = None;
    for ms in [32, 64, 96, 128, 160, 192, 256, 320] {
        screen.advance(ms - last);
        let frame = screen.draw();
        let g = Geometry::of(&w);
        if let Some(folder) = out
            && mode == ThemeMode::Light
            && scale == 1.
            && wh == (1085, 678)
        {
            frame.save(folder, &format!("expand-{tag}-{ms:03}ms"));
        }
        if ms == 64 {
            at64 = Some(g);
        }
        if ms == 128 {
            // 前 40% 旧内容刚好淡出、新内容尚未淡入，右侧正文区与侧栏不得出现两层文字重影。
            let right_bands = frame.ink_bands(
                scale,
                [
                    g.side + 24.,
                    g.overlay + 80.,
                    wh.0 as f32 - 24.,
                    wh.1 as f32 - 40.,
                ],
            );
            assert_eq!(
                right_bands, 0,
                "{tag}/128ms: 右侧正文区出现旧数字或新正文重影（检测到 {right_bands} 行笔画）"
            );
            let side_bands = frame.ink_bands(
                scale,
                [text_x, g.overlay + 46., g.side - 12., g.overlay + 112.],
            );
            assert!(
                side_bands <= 3,
                "{tag}/128ms: 侧栏第 0 项出现双层文字重影（检测到 {side_bands} 行笔画）"
            );
        }
        if ms == 192 {
            // 后 60% 淡入中，侧栏旧单行已退出，不得与三行文字叠印。
            let side_bands = frame.ink_bands(
                scale,
                [text_x, g.overlay + 46., g.side - 12., g.overlay + 112.],
            );
            assert!(
                side_bands <= 3,
                "{tag}/192ms: 侧栏第 0 项出现双层文字重影（检测到 {side_bands} 行笔画）"
            );
            let hairline = w.global::<Theme>().get_hairline();
            let leaked_lines = frame.horizontal_hairline_rows(
                scale,
                [
                    g.side + 40.,
                    g.overlay + 120.,
                    wh.0 as f32 - 24.,
                    wh.1 as f32 - 40.,
                ],
                hairline,
            );
            assert_eq!(
                leaked_lines, 0,
                "{tag}/192ms: 右侧详情区内不得出现横向行分隔线（检测到 {leaked_lines} 行）"
            );
        }
        assert!(
            g.progress >= prev.progress
                && g.overlay <= prev.overlay + 0.5
                && g.group_y <= prev.group_y + 0.5,
            "{ms}ms: {prev:?} -> {g:?}"
        );
        assert!(
            (g.section - closed.section).abs() * scale < 1.1
                && (g.section_h - closed.section_h).abs() * scale < 1.1,
            "被覆盖区域不应重新布局: {closed:?} -> {g:?}"
        );
        assert!(
            frame.yellow_run(scale, g, yellow).is_some(),
            "按钮组在 {tag}/{ms}ms 被遮住: {g:?}"
        );
        prev = g;
        last = ms;
    }
    let opened = prev;
    if let Some(folder) = out {
        screen.draw().save(folder, &format!("final-{tag}"));
    }
    assert_sidebar_group_centered(&w, opened, sidebar_x);
    assert!(
        opened.progress >= 0.999
            && closed.overlay - opened.overlay > 80.
            && opened.overlay <= closed.section + 1.,
        "{closed:?} -> {opened:?}"
    );
    let final_pixels = screen.draw();
    for row in [0., 1.] {
        let top = opened.overlay + 44. + row * 70.;
        let bands =
            final_pixels.ink_bands(scale, [text_x + 4., top + 2., opened.side - 12., top + 68.]);
        assert!(
            bands >= 3,
            "{tag}: 侧栏第{row}项的日期/标题/模型应有三行实际墨迹，不是只有点击热区，测得 {bands} 行"
        );
    }
    let panel_width = wh.0 as f32 - opened.side;
    let dir_width = 260.0_f32.max(panel_width * 0.336);
    let toc_left = wh.0 as f32 - dir_width;
    let bubble = w.global::<Theme>().get_session_bubble();
    let y0 = opened.overlay + 92.;
    let y1 = opened.overlay + 248.;
    let visible =
        final_pixels.color_count(scale, [opened.side + 24., y0, toc_left - 24., y1], bubble);
    let cut = final_pixels.color_count(scale, [toc_left - 8., y0, toc_left - 1., y1], bubble);
    assert!(
        visible > (90. * scale) as usize && cut == 0,
        "{tag}: 正文用户气泡须可见并在目录前保留边距，不应让目录压住句尾；正文气泡像素 {visible}，边界违规像素 {cut}"
    );
    // 从已绘制的气泡定位到真实只读正文；Ctrl+A、Ctrl+C 只使用本测试的内存剪贴板。
    let px = final_pixels.pixels.as_slice();
    let stride = final_pixels.size.width as usize;
    let bubble_color = color_px(bubble);
    let (bx, by) = ((y0 * scale) as usize..(y1 * scale) as usize)
        .find_map(|y| {
            (((opened.side + 24.) * scale) as usize..((toc_left - 24.) * scale) as usize)
                .find(|&x| px[y * stride + x] == bubble_color)
                .map(|x| (x as f32 / scale, y as f32 / scale))
        })
        .expect("可见用户气泡");
    screen.clipboard.borrow_mut().clear();
    click(&w, bx + 25., by + 14.);
    let ctrl = SharedString::from(Key::Control);
    w.window()
        .dispatch_event(WindowEvent::KeyPressed { text: ctrl.clone() });
    for ch in ["a", "c"] {
        w.window()
            .dispatch_event(WindowEvent::KeyPressed { text: ch.into() });
        w.window()
            .dispatch_event(WindowEvent::KeyReleased { text: ch.into() });
    }
    w.window()
        .dispatch_event(WindowEvent::KeyReleased { text: ctrl });
    assert!(
        d.get_directory()
            .iter()
            .any(|turn| turn.question.as_str() == screen.clipboard.borrow().as_str()),
        "复制的文字应来自正文，而不是搜索框或侧栏"
    );
    let body_steps = Rc::new(std::cell::RefCell::new(Vec::new()));
    d.on_step_session({
        let body_steps = body_steps.clone();
        move |v| body_steps.borrow_mut().push(v)
    });
    key(&w, Key::DownArrow);
    key(&w, Key::UpArrow);
    assert_eq!(
        *body_steps.borrow(),
        [1, -1],
        "可选择复制的正文仍能切换会话"
    );
    let directory_icon = final_pixels.ink_edges(
        scale,
        [
            opened.side + 13.,
            opened.overlay + 49.,
            opened.side + 32.,
            opened.overlay + 70.,
        ],
    );
    assert!(
        directory_icon >= (8. * scale) as usize,
        "{tag}: 目录按钮只有底色，没有任何文字或图标笔画"
    );
    let forward = at64.unwrap();
    let save_close = out.filter(|_| mode == ThemeMode::Light && scale == 1. && wh == (1085, 678));
    d.set_opened(false);
    let close_0 = screen.draw();
    if let Some(folder) = save_close {
        close_0.save(folder, &format!("close-{tag}-000ms"));
    }
    let close_hairline_check = |f: &Frame, g: Geometry| {
        let hairline = w.global::<Theme>().get_hairline();
        let leaked_lines = f.horizontal_hairline_rows(
            scale,
            [
                g.side + 40.,
                g.overlay + 120.,
                wh.0 as f32 - 24.,
                wh.1 as f32 - 40.,
            ],
            hairline,
        );
        assert_eq!(
            leaked_lines, 0,
            "{tag}/close-160ms: 关闭前半段右侧详情区内不得出现横向行分隔线（检测到 {leaked_lines} 行）"
        );
    };
    if let Some(folder) = save_close {
        let mut c_last = 0;
        for ms in [32, 64, 96, 128, 160, 192, 256, 320] {
            screen.advance(ms - c_last);
            let f = screen.draw();
            f.save(folder, &format!("close-{tag}-{ms:03}ms"));
            if ms == 160 {
                close_hairline_check(&f, Geometry::of(&w));
            }
            if ms == 192 {
                let g = Geometry::of(&w);
                let right_bands = f.ink_bands(
                    scale,
                    [
                        g.side + 24.,
                        g.overlay + 80.,
                        wh.0 as f32 - 24.,
                        wh.1 as f32 - 40.,
                    ],
                );
                assert_eq!(
                    right_bands, 0,
                    "{tag}/close-192ms: 倒放交界处右侧不得有双层重影（检测到 {right_bands} 行笔画）"
                );
            }
            c_last = ms;
        }
        d.set_opened(true);
        screen.draw();
        screen.advance(330);
        screen.draw();
        d.set_opened(false);
        screen.draw();
    } else {
        screen.advance(160);
        let f = screen.draw();
        close_hairline_check(&f, Geometry::of(&w));
        screen.advance(96);
        screen.draw();
    }
    if save_close.is_some() {
        screen.advance(256);
        screen.draw();
    }
    let mirror = Geometry::of(&w);
    assert!(
        (mirror.overlay - forward.overlay).abs() * scale <= 1.1
            && (mirror.group_y - forward.group_y).abs() * scale <= 1.1,
        "同一时间轴：正放64ms与倒放256ms应是同一物理位置 {forward:?}/{mirror:?}"
    );
    d.set_opened(true);
    screen.draw();
    screen.advance(256);
    screen.draw();
    assert!(d.get_progress() >= 0.999, "反向只需走剩余相位");
    // 给关闭动画一个中间点后反向，两个方向都不能在中断帧跳到任一端点。
    d.set_opened(false);
    screen.draw();
    screen.advance(96);
    screen.draw();
    let mid = Geometry::of(&w);
    assert!(mid.progress > 0. && mid.progress < 1.);
    d.set_opened(true);
    screen.draw();
    let reversed = Geometry::of(&w);
    assert!(
        (reversed.overlay - mid.overlay).abs() * scale < 1.1,
        "{mid:?} -> {reversed:?}"
    );
    screen.advance(104);
    screen.draw();
    assert!(
        d.get_progress() >= 0.999,
        "刚关闭96ms就反向，不应重新等待320ms"
    );
    let metric = Rc::new(Cell::new(0));
    w.on_chart_metric_selected({
        let hit = metric.clone();
        move |_| hit.set(hit.get() + 1)
    });
    click(&w, closed.group_x + 65., closed.section + 38.);
    key(&w, Key::Space);
    assert_eq!(metric.get(), 0, "露出命中区的旧读数在详情层下面收到了单击");
    let close_count = Rc::new(Cell::new(0));
    d.on_close_requested({
        let hit = close_count.clone();
        move || hit.set(hit.get() + 1)
    });
    let ledger = w.global::<LedgerData>();
    let picked = Rc::new(std::cell::RefCell::new(Vec::new()));
    ledger.on_group_toggled({
        let picked = picked.clone();
        move |k| picked.borrow_mut().push(k.to_string())
    });
    // 第一行和下一行必须仍命中原来真实的表模型，而不是着色的不可点击副本。
    let row_x = opened.group_x + 36.;
    for y in [opened.overlay + 62., opened.overlay + 132.] {
        click(&w, row_x, y);
    }
    assert_eq!(*picked.borrow(), ["sample-0", "sample-1"]);
    assert_eq!(close_count.get(), 0, "再次点击已选行不得请求关闭");
    let steps = Rc::new(std::cell::RefCell::new(Vec::new()));
    ledger.on_step_selected_row({
        let steps = steps.clone();
        move |v| steps.borrow_mut().push(v)
    });
    d.on_step_session({
        let steps = steps.clone();
        move |v| steps.borrow_mut().push(v)
    });
    key(&w, Key::DownArrow);
    key(&w, Key::UpArrow);
    assert_eq!(
        *steps.borrow(),
        [1, -1],
        "两个方向各命中一次，不能漏发或重复"
    );
    // 选中侧栏其他项不重播整窗展开动画。
    d.set_selected_index(1);
    d.set_selected_key("sample-1".into());
    d.set_transition(d.get_transition() + 1);
    screen.draw();
    screen.advance(80);
    screen.draw();
    assert!((Geometry::of(&w).overlay - opened.overlay).abs() * scale < 1.1);
    assert!(d.get_progress() >= 0.999);
    let jumped = Rc::new(Cell::new(-1));
    d.on_jump_turn({
        let jumped = jumped.clone();
        let weak = w.as_weak();
        move |turn| {
            jumped.set(turn);
            let w = weak.unwrap();
            let d = w.global::<SessionData>();
            d.set_current_turn(turn);
            d.set_jump_row(d.get_rows().iter().position(|r| r.turn == turn).unwrap() as i32);
            d.set_jump_seq(d.get_jump_seq() + 1);
        }
    });
    let toc = LogicalPosition::new(wh.0 as f32 - 70., wh.1 as f32 - 75.);
    click(&w, toc.x, toc.y);
    screen.draw();
    screen.advance(24);
    screen.draw();
    assert!(
        jumped.get() > 0 && !d.get_follow_tail() && d.get_stream_offset() > 0.,
        "目录实点应定位正文：turn={}，offset={}",
        jumped.get(),
        d.get_stream_offset()
    );
    // “↓ 最新”按钮应在对话区右下角（目录左侧），保持紧凑宽度而非铺满整行。
    let latest_frame = screen.draw();
    if let Some(folder) = out
        && mode == ThemeMode::Light
        && scale == 1.
        && wh == (1085, 678)
    {
        latest_frame.save(folder, &format!("latest-{tag}"));
    }
    let latest_right = latest_frame.ink_edges(
        scale,
        [
            toc_left - 110.,
            wh.1 as f32 - 52.,
            toc_left - 20.,
            wh.1 as f32 - 12.,
        ],
    );
    assert!(
        latest_right >= (8. * scale) as usize,
        "{tag}: 不在底部时对话区右下角应显示“↓ 最新”按钮（测得笔画 {latest_right}）"
    );
    let hairline = w.global::<Theme>().get_hairline();
    let latest_left_border = latest_frame.color_count(
        scale,
        [
            opened.side + 12.,
            wh.1 as f32 - 46.,
            opened.side + 120.,
            wh.1 as f32 - 42.,
        ],
        hairline,
    );
    assert!(
        latest_left_border < (30. * scale) as usize,
        "{tag}: “↓ 最新”不应拉宽铺满到对话区左下角（左侧边线像素 {latest_left_border}）"
    );
    let held = d.get_stream_offset();
    d.set_append_seq(d.get_append_seq() + 1);
    screen.draw();
    assert!(
        (d.get_stream_offset() - held).abs() * scale < 1.1,
        "查看旧轮时追加不可移动视图"
    );
    let choice = Rc::new(Cell::new(None));
    ledger.on_dimension_changed({
        let choice = choice.clone();
        move |dim| choice.set(Some(dim))
    });
    let (left, right) = screen.draw().yellow_run(scale, opened, yellow).unwrap();
    click(
        &w,
        (left + right) as f32 / (2. * scale),
        opened.group_y + 13.,
    );
    assert!(d.get_opened() && close_count.get() == 0);
    assert!(
        choice
            .get()
            .is_none_or(|dim| dim == LedgerDimension::Session)
    );
    click(&w, opened.group_x + 16., opened.group_y + 13.);
    assert_eq!(
        choice.get(),
        Some(LedgerDimension::Request),
        "移动后的按钮组仍需能切换维度"
    );
    click(&w, d.get_close_x(), d.get_close_y());
    assert_eq!(close_count.get(), 1, "点右上角的实际关闭按钮");
    key(&w, Key::Escape);
    assert_eq!(close_count.get(), 2, "Esc 必须进入真实详情关闭回调");
    // 点击正文只读文本框获得焦点后，方向键与 Esc 仍应生效。
    steps.borrow_mut().clear();
    click(&w, opened.side + 260., opened.overlay + 140.);
    key(&w, Key::DownArrow);
    key(&w, Key::UpArrow);
    assert_eq!(
        *steps.borrow(),
        [1, -1],
        "点击正文文本框后上下方向键仍应切换会话"
    );
    key(&w, Key::Escape);
    assert_eq!(close_count.get(), 3, "点击正文文本框后 Esc 仍应关闭详情");
    // 阅读器内外的右键均走 Esc；点击标题不会同时触发设置页的开发者手势。
    let title_clicks = Rc::new(Cell::new(0));
    w.on_title_right_clicked({
        let clicks = title_clicks.clone();
        move || clicks.set(clicks.get() + 1)
    });
    let theme = w.global::<Theme>();
    let title = theme.get_titlebar_height();
    let clients = theme.get_client_bar_height();
    let center_x = wh.0 as f32 / 2.;

    steps.borrow_mut().clear();
    choice.set(None);
    for (index, (x, y)) in [
        (center_x, title / 2.),
        (48., title / 2.),
        (48., title + clients / 2.),
        (48., title + clients + theme.get_range_row_height() / 2.),
        (opened.side + 260., opened.overlay + 140.),
        (opened.group_x + 16., opened.group_y + 13.),
        (opened.group_x + 60., opened.overlay + 80.),
        (wh.0 as f32 - 40., wh.1 as f32 - 40.),
        (d.get_close_x(), d.get_close_y()),
    ]
    .into_iter()
    .enumerate()
    {
        right_click(&w, x, y);
        assert_eq!(close_count.get(), 4 + index, "右键 ({x}, {y}) 应关闭详情");
    }
    assert!(steps.borrow().is_empty() && choice.get().is_none());
    assert_eq!(title_clicks.get(), 0);
    d.set_opened(false);
    screen.draw();
    screen.advance(360);
    screen.draw();
    let back = Geometry::of(&w);
    assert!(
        (back.group_y - closed.group_y).abs() * scale < 1.1
            && (back.overlay - closed.overlay).abs() * scale < 1.1,
        "{closed:?} -> {back:?}"
    );
    click(&w, closed.group_x + 65., closed.section + 38.);
    assert_eq!(metric.get(), 1, "收起后原读数应重新命中");
    let count = close_count.get();
    right_click(&w, closed.group_x + 80., wh.1 as f32 - 75.);
    assert_eq!(close_count.get(), count, "详情未打开时右键无动作");
    // 实际滚动单行表，使关闭后的“恢复”不是在零位置重复断言零。
    let wheel = WindowEvent::PointerScrolled {
        position: LogicalPosition::new(closed.group_x + 80., wh.1 as f32 - 75.),
        delta_x: 0.,
        delta_y: -330.,
    };
    w.window().dispatch_event(wheel);
    screen.draw();
    screen.advance(64);
    screen.draw();
    let original = ledger.get_list_offset();
    assert!(original > 15., "原表须真的滚到非零，当前 {original}");
    let slot = (original / 34.).floor() as i32 + 1;
    d.set_selected_index(slot);
    d.set_opened(true);
    screen.draw();
    screen.advance(350);
    screen.draw();
    assert!(
        (d.get_saved_table_offset() - original).abs() * scale <= 1.1,
        "展开过程中必须保留真实滚动锚点：{original} -> {}",
        d.get_saved_table_offset()
    );
    d.set_selected_index(slot + 2);
    screen.draw();
    d.set_opened(false);
    screen.draw();
    screen.advance(350);
    screen.draw();
    assert!(
        (ledger.get_list_offset() - original).abs() * scale <= 1.1,
        "关闭应恢复此前滚动位置：{original} -> {}（保存值 {}）",
        ledger.get_list_offset(),
        d.get_saved_table_offset()
    );
    w.global::<Theme>().set_reduce_motion(true);
    d.set_opened(true);
    screen.draw();
    assert!(d.get_progress() >= 0.999, "减少动画应直接到达终点");
    if let Some(folder) = out
        && scale == 1.
        && wh == (1085, 678)
    {
        d.set_rows(rows(Vec::<SessionRow>::new()));
        d.set_directory(rows(Vec::<SessionTurn>::new()));
        for (name, status, loading) in [
            ("loading", "", true),
            ("empty", "空会话", false),
            ("missing", "日志文件已不存在", false),
            ("error", "读取失败", false),
        ] {
            d.set_loading(loading);
            d.set_status(status.into());
            screen.draw();
            screen.draw().save(folder, &format!("reader-{name}-{tag}"));
        }
    }
    // 用随包实际英文词条，不用人为估算字符宽度；在最小窗口额外扫描分界线以外区域，
    // 确认最右侧 Session 的选中底完整位于侧栏内，最左的 Requests 仍然可点。
    if mode == ThemeMode::Light && scale == 1. && wh == (1085, 678) {
        let english = plugin::parse_manifest(include_str!("../../../plugins/lang-en/plugin.toml"))
            .unwrap()
            .language
            .unwrap();
        assert_eq!(english.messages["会话"], "Session");
        app::i18n::apply(Some(english.messages));
        screen.draw();
        screen.advance(330);
        let frame = screen.draw();
        let en = Geometry::of(&w);
        assert_sidebar_group_centered(&w, en, sidebar_x);
        let wider = Geometry {
            side: en.side + 80.,
            ..en
        };
        let (l, r) = frame.yellow_run(scale, wider, yellow).unwrap();
        assert!(
            l as f32 > en.group_x + 35. && r as f32 <= sidebar_x + en.side,
            "英文按钮组越过会话侧栏：{en:?}，选中底 [{l},{r})"
        );
        choice.set(None);
        click(&w, en.group_x + 16., en.group_y + 13.);
        assert_eq!(choice.get(), Some(LedgerDimension::Request));
        app::i18n::apply(None);
    }
    d.set_opened(false);
    w.set_settings_open(true);
    screen.draw();
    for _ in 0..7 {
        right_click(&w, center_x, title / 2.);
    }
    assert_eq!(title_clicks.get(), 7, "未打开详情时标题应收到每次右键");
    assert_eq!(close_count.get(), count);
    w.hide().unwrap();
}

fn verify_sidebar_icons(screen: &Screen) {
    let w = MainWindow::new().unwrap();
    app::bridge::main_window::ledger::bind_row_icon_motion(&w);
    w.show().unwrap();
    screen.resize(&w, 1., 1085, 678);
    scene(&w);
    let theme = w.global::<Theme>();
    theme.set_reduce_motion(false);
    let requests = w.global::<LedgerData>().get_requests();
    let d = w.global::<SessionData>();
    let icons = w.global::<app::bridge::main_window::ui::PluginIcons>();
    for (single, id) in [(false, "fictional-all-row"), (true, "fictional-single-row")] {
        let alternate = Rc::new(Cell::new(false));
        let solid = |r, b| {
            let mut image = SharedPixelBuffer::<Rgb8Pixel>::new(8, 8);
            image.make_mut_slice().fill(Rgb8Pixel::new(r, 0, b));
            slint::Image::from_rgb8(image)
        };
        icons.on_icon({
            let alternate = alternate.clone();
            let red = solid(255, 0);
            let blue = solid(0, 255);
            move |plugin| {
                if plugin != id {
                    slint::Image::default()
                } else if alternate.get() {
                    blue.clone()
                } else {
                    red.clone()
                }
            }
        });
        let mut row = requests.row_data(0).unwrap();
        row.group_key = id.into();
        row.model_plugin_id = id.into();
        row.suppress_model_icon = single;
        d.set_selected_key(row.group_key.clone());
        requests.set_row_data(0, row);
        icons.set_revision(icons.get_revision() + 1);
        screen.draw();
        screen.advance(400);

        // 不依赖某个主题颜色：冻结时钟，只替换当前行插件的红/蓝实色图，
        // 同一位置的反向通道差由图标实际透明度决定；错用上一虚拟行的图标不产生差值。
        let opacity = || {
            alternate.set(false);
            icons.set_revision(icons.get_revision() + 1);
            let red = screen.draw();
            alternate.set(true);
            icons.set_revision(icons.get_revision() + 1);
            let blue = screen.draw();
            let g = Geometry::of(&w);
            let stride = red.size.width as usize;
            let bottom = red.size.height as usize;
            let red = red.pixels.as_slice();
            let blue = blue.pixels.as_slice();
            let mut peak = 0;
            for y in (g.overlay as usize + 40)..(g.overlay as usize + 145).min(bottom) {
                for x in 0..(g.side.ceil() as usize).min(stride) {
                    let i = y * stride + x;
                    peak = peak.max(
                        red[i]
                            .r
                            .saturating_sub(blue[i].r)
                            .min(blue[i].b.saturating_sub(red[i].b)),
                    );
                }
            }
            peak
        };
        let closed = if single { 0 } else { 255 };
        assert_eq!(opacity(), closed, "{id}：普通明细状态");
        for opening in [true, false] {
            d.set_opened(opening);
            screen.draw();
            screen.advance(160);
            let middle = opacity();
            let progress = d.get_progress();
            assert!(progress > 0. && progress < 1.);
            assert_eq!(middle, closed, "{id}/{opening}：展开收起不改变图标");
            screen.advance(240);
            assert_eq!(opacity(), closed, "{id} 终点");
            if opening {
                for hidden in [!single, single] {
                    let mut next = requests.row_data(0).unwrap();
                    next.suppress_model_icon = hidden;
                    next.icon_replacement = true;
                    requests.set_row_data(0, next);
                    screen.draw();
                    screen.advance(100);
                    assert!((1..255).contains(&opacity()), "{id} 侧栏筛选中段");
                    screen.advance(100);
                    assert_eq!(opacity(), if hidden { 0 } else { 255 });
                }
            }
        }
    }
    w.hide().unwrap();
}

#[test]
fn reader_moves_one_live_dimension_group_over_unchanged_overview() {
    let screen = Screen::new();
    let folder = std::env::var_os("PIKATOK_U78_SHOTS").map(std::path::PathBuf::from);
    if let Some(out) = &folder {
        fs::create_dir_all(out).unwrap();
    }
    for (mode, scale, wh) in [ThemeMode::Light, ThemeMode::Dark]
        .into_iter()
        .flat_map(|mode| {
            [1., 1.5, 1.75].into_iter().flat_map(move |scale| {
                [(1085, 678), (1360, 860)]
                    .into_iter()
                    .map(move |wh| (mode, scale, wh))
            })
        })
    {
        verify(&screen, scale, mode, wh, folder.as_deref());
        if folder.is_none() {
            break;
        }
    }
    verify_sidebar_icons(&screen);
    session_avatar_fills_its_slot_and_only_tints_monochrome_images(&screen);
    verify_session_tooltip_and_widths(&screen);
    verify_session_lifecycle(&screen, false);
}

// 独立 release 进程，测完整入口：真实窗口组点击回调 → 数据库 → 已授权虚构插件 →
// 有界批次 → 所有生产轮次投影 → Section、ListView 和目录的真实软件渲染。
struct BenchDir(PathBuf);
impl BenchDir {
    fn new() -> Self {
        let base = std::env::temp_dir();
        let name = format!(
            "pikatok-u78-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let p = base.join(name);
        fs::create_dir(&p).unwrap();
        Self(p)
    }
}
impl Drop for BenchDir {
    fn drop(&mut self) {
        let base = std::env::temp_dir().canonicalize().unwrap();
        let Ok(p) = self.0.canonicalize() else {
            return;
        };
        assert_eq!(p.parent(), Some(base.as_path()));
        assert!(
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("pikatok-u78-ui-")
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match fs::remove_dir_all(&p) {
                Ok(()) => return,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) if std::thread::panicking() => {
                    eprintln!(
                        "清理测试临时目录失败（已在 panic 展开中）：{}: {err}",
                        p.display()
                    );
                    return;
                }
                Err(err) => panic!("本测试临时数据库与样本必须清除（{}）：{err}", p.display()),
            }
        }
    }
}

fn bench_data(dir: &Path, mib: usize) -> (PathBuf, usize) {
    let logs = dir.join("logs");
    fs::create_dir(&logs).unwrap();
    let builtin = dir.join("builtin");
    let plug = builtin.join("fictional-measure");
    fs::create_dir_all(&plug).unwrap();
    let quoted = serde_json::to_string(logs.to_str().unwrap()).unwrap();
    let mut manifest = format!(
        "[plugin]\napi_version=1\nid='fictional-measure'\nname='Fictional'\nversion='1.0.0'\nkind='agent'\n[[root]]\npath={quoted}\n[[stream]]\nid='log'\nglobs=['*.jsonl']\nformat='jsonl'\nrule=[]\n"
    );
    for role in ["user", "assistant", "tool_call", "tool_result"] {
        manifest.push_str(&format!("\n[[transcript]]\nstream='log'\nkind='{role}'\nwhen=[{{path='/role',eq='{role}'}}]\ntext={{path='/text'}}\ntool_id={{path='/tid'}}\ntool_name={{path='/name'}}\n"));
    }
    let issues = plugin::validate(
        &plugin::parse_manifest(&manifest).unwrap(),
        &plugin::HostInfo {
            api_version: 1,
            version: env!("CARGO_PKG_VERSION").parse().unwrap(),
            other_ids: Vec::new(),
        },
    );
    assert!(issues.is_empty(), "虚构读者清单不合法：{issues:?}");
    fs::write(plug.join("plugin.toml"), manifest).unwrap();
    app::resources::init(
        &builtin,
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../pricing/data/prices.json"),
    )
    .unwrap();
    let file = logs.join("measure.jsonl");
    let mut out = std::io::BufWriter::new(fs::File::create(&file).unwrap());
    let mut line = Vec::new();
    let count = mib * 64;
    for i in 0..count {
        for (role, length) in [
            ("user", 320),
            ("tool_call", 1504),
            ("tool_result", 7392),
            ("assistant", 7168),
        ] {
            line.clear();
            let tool = if role.starts_with("tool_") {
                format!(",\"tid\":\"t{i}\",\"name\":\"fictional\"")
            } else {
                String::new()
            };
            write!(line, "{{\"role\":\"{role}\"{tool},\"text\":\"{role} {i}: ").unwrap();
            line.resize(length - 3, b'x');
            line.extend_from_slice(b"\"}\n");
            if i == 0 {
                let parsed = serde_json::from_slice::<serde_json::Value>(&line).unwrap();
                assert_eq!(parsed["role"], role);
                if role.starts_with("tool_") {
                    assert_eq!(parsed["tid"], "t0");
                }
            }
            out.write_all(&line).unwrap();
        }
    }
    out.flush().unwrap();
    drop(out);
    assert_eq!(fs::metadata(&file).unwrap().len() as usize, mib * (1 << 20));
    let db_path = dir.join("measure.sqlite");
    let db = store::open(&db_path).unwrap();
    db.execute("INSERT INTO files(plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at) VALUES('fictional-measure','log',?1,'fixture',?2,0,0,0,0,0)",
        (file.to_str().unwrap(),fs::metadata(&file).unwrap().len() as i64)).unwrap();
    db.execute("INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,session,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,cost,currency) VALUES('fictional-measure',?1,X'01',?2,'fictional-model','sample-session',0,0,5,2,0,0,3,0,0,1000,'USD')",
        (db.last_insert_rowid(),jiff::Timestamp::now().as_millisecond())).unwrap();
    drop(db);
    (db_path, count)
}

fn measure_paint(mib: usize) {
    use app::{
        bridge::{
            Bridge,
            main_window::{
                RangeRulerState,
                range_model::RangeSelection,
                views::{MainViews, SharedSettings, ViewEnv},
            },
        },
        settings::Settings,
        usage::{UsageConfig, spawn_usage},
    };
    let temp = BenchDir::new();
    let (db_path, turn_count) = bench_data(&temp.0, mib);
    let s = Screen::new();
    let w = MainWindow::new().unwrap();
    let (signals_tx, signals) = crossbeam_channel::unbounded();
    let bridge = Bridge::new((), temp.0.join("settings.toml"), None, signals).unwrap();
    let (tx, writes) = crossbeam_channel::unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: temp.0.join("no-usage-plugins"),
        env: plugin::Environment {
            persisted: None,
            home: temp.0.clone(),
            config: None,
            data: None,
            local_data: None,
            cache: None,
            variables: Default::default(),
            platform: if cfg!(windows) {
                plugin::OperatingSystem::Windows
            } else {
                plugin::OperatingSystem::Linux
            },
        },
        sender: tx.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(RangeSelection::All, &settings.get().money);
    let views = MainViews::attach(
        &w,
        &bridge,
        ViewEnv {
            data_dir: temp.0.clone(),
            db_path,
            writer: tx,
            usage: usage.control.clone(),
        },
        settings.clone(),
        &mut ruler,
    );
    w.show().unwrap();
    s.resize(&w, 1., 1085, 678);
    views.window_shown();
    let ledger = w.global::<LedgerData>();
    ledger.invoke_dimension_changed(LedgerDimension::Session);
    let clock = Instant::now();
    let key = loop {
        s.poll(clock);
        if !ledger.get_loading()
            && !ledger.get_revealing()
            && ledger.get_dimension() == LedgerDimension::Session
            && let Some(row) = ledger.get_requests().row_data(0)
            && row.name_text.as_str() == "sample-session"
        {
            break row.group_key;
        }
        assert!(
            clock.elapsed() < Duration::from_secs(20),
            "未收到虚构会话分组"
        );
    };
    s.draw();
    let started = Instant::now();
    ledger.invoke_group_toggled(key);
    let d = w.global::<SessionData>();
    let mut first = None;
    let mut last_frame = started;
    let ending = format!("assistant {}:", turn_count - 1);
    let mut worst_pump = Duration::ZERO;
    let mut worst_frame_gap = Duration::ZERO;
    let mut worst_draw = Duration::ZERO;
    let mut probe_time = Duration::ZERO;
    let mut first_ink = 0;
    // 间隔绘制模拟 60 Hz 的主窗；不会启动、接管或向原生窗口发送事件。
    loop {
        let tick = Instant::now();
        s.poll(clock);
        worst_pump = worst_pump.max(tick.elapsed());
        let toc = d.get_directory();
        let complete = toc.row_count() == turn_count
            && toc
                .row_data(turn_count - 1)
                .is_some_and(|t| t.answer.starts_with(ending.as_str()) && !t.steps.is_empty());
        if complete || last_frame.elapsed() >= Duration::from_millis(16) {
            let draw_start = Instant::now();
            let painted = s.draw();
            std::hint::black_box(painted.pixels.as_bytes());
            worst_draw = worst_draw.max(draw_start.elapsed());
            worst_frame_gap = worst_frame_gap.max(last_frame.elapsed());
            last_frame = Instant::now();
            if d.get_rows().row_count() >= 8 && d.get_progress() > 0.10 && first.is_none() {
                let candidate = started.elapsed();
                let probe = Instant::now();
                let production_rows = d.get_rows();
                // 独立裁掉图像左40%及上70%，即使某个布局观察值尚未发布，标题/侧栏也不能贡献笔画。
                let left = (d.get_group_x() + d.get_sidebar_width() + 48.)
                    .max(painted.size.width as f32 * 0.40)
                    .round() as usize;
                let top = (d.get_overlay_y() + 100.)
                    .max(painted.size.height as f32 * 0.70)
                    .round() as usize;
                d.set_rows(ModelRc::default());
                let blank = s.draw();
                let ink = painted.body_ink_against(&blank, left, top);
                d.set_rows(production_rows);
                s.draw();
                if ink >= 64 {
                    first_ink = ink;
                    first = Some(candidate);
                }
                probe_time += probe.elapsed();
            }
            if complete && first.is_some() {
                break;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(100),
            "读取未完成：{}/{} 轮，状态 {}",
            toc.row_count(),
            turn_count,
            d.get_status()
        );
    }
    // 对照绘制期间后台可能仍在运行，报告原始壁钟，不减去对照而低估。
    let elapsed = started.elapsed();
    println!(
        "SESSION_PAINT mib={mib} turns={turn_count} rows={} first_paint_ms={:.3} complete_paint_ms={:.3} max_dispatch_ms={:.3} max_draw_ms={:.3} max_frame_gap_ms={:.3} first_ink_px={first_ink} control_probe_ms={:.3}",
        d.get_rows().row_count(),
        first.unwrap().as_secs_f64() * 1000.,
        elapsed.as_secs_f64() * 1000.,
        worst_pump.as_secs_f64() * 1000.,
        worst_draw.as_secs_f64() * 1000.,
        worst_frame_gap.as_secs_f64() * 1000.,
        probe_time.as_secs_f64() * 1000.
    );
    if std::env::var_os("PIKATOK_SESSION_MEASURE_SAMPLE").is_some() {
        std::io::stdout().flush().unwrap();
        let mut ack = String::new();
        std::io::stdin().read_line(&mut ack).unwrap();
    }
    d.invoke_close_requested();
    views.window_hidden();
    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    w.hide().unwrap();
}
#[test]
#[ignore = "独立 release 端到端绘制测量"]
fn paint_1_mib() {
    measure_paint(1);
}
#[test]
#[ignore = "独立 release 端到端绘制测量"]
fn paint_20_mib() {
    measure_paint(20);
}
#[test]
#[ignore = "独立 release 端到端绘制测量"]
fn paint_150_mib() {
    measure_paint(150);
}

fn px_delta(a: Rgb8Pixel, b: Rgb8Pixel) -> u16 {
    u16::from(a.r.abs_diff(b.r)) + u16::from(a.g.abs_diff(b.g)) + u16::from(a.b.abs_diff(b.b))
}

fn color_px(c: slint::Color) -> Rgb8Pixel {
    Rgb8Pixel::new(c.red(), c.green(), c.blue())
}

fn verify_session_tooltip_and_widths(screen: &Screen) {
    let w = MainWindow::new().unwrap();
    w.show().unwrap();
    w.global::<Theme>().set_mode(ThemeMode::Light);
    w.global::<Theme>().set_reduce_motion(false);
    scene(&w);
    let d = w.global::<SessionData>();
    d.set_rows(ModelRc::default());
    d.set_status("".into());
    d.set_loading(false);
    d.set_directory_open(true);
    d.set_opened(true);

    let find_dir_x =
        |frame: &Frame, side: f32, y_probe: usize, hairline: Rgb8Pixel, bg: Rgb8Pixel| -> usize {
            let stride = frame.size.width as usize;
            let rgb = frame.pixels.as_slice();
            let start = (side.round() as usize) + 20;
            let end = stride.saturating_sub(20);
            // 找到左侧为 surface、该像素为 hairline、右侧连续出现目录底色 bg 的竖直分界线。
            (start..end)
                .find(|&x| {
                    let p = rgb[y_probe * stride + x];
                    let r1 = rgb[y_probe * stride + x + 1];
                    let r2 = rgb[y_probe * stride + x + 2];
                    px_delta(p, hairline) == 0 && px_delta(r1, bg) == 0 && px_delta(r2, bg) == 0
                })
                .expect("未找到对话目录左边界 hairline")
        };

    let hairline = color_px(w.global::<Theme>().get_hairline());
    let bg = color_px(w.global::<Theme>().get_bg());
    let surface = color_px(w.global::<Theme>().get_surface());

    // 1. P = 835、1150、1550 下的目录宽与聊天记录宽，以及 1150 与 1550 比例一致。
    let mut ratios = Vec::new();
    for (win_w, expected_p) in [(1085u32, 835.0_f32), (1400, 1150.0), (1800, 1550.0)] {
        screen.resize(&w, 1.0, win_w, 678);
        // 不推进 160ms，验证窗口宽度变化时目录宽度即时跟随，无动画滞后。
        let frame = screen.draw();
        let g = Geometry::of(&w);
        if win_w == 1085 {
            // 首次打开先推进完展开动画，后续两次尺寸切换不再等待动画。
            screen.advance(400);
        }
        let frame = if win_w == 1085 { screen.draw() } else { frame };
        let g = if win_w == 1085 { Geometry::of(&w) } else { g };
        let panel_w = win_w as f32 - g.side;
        assert!(
            (panel_w - expected_p).abs() <= 1.0,
            "期望右侧面板宽 {expected_p}，实际 {panel_w}"
        );
        let y_probe = (g.overlay + 140.0).round() as usize;
        let dir_x = find_dir_x(&frame, g.side, y_probe, hairline, bg);
        let chat_w = dir_x as f32 - g.side;
        let dir_w = win_w as f32 - dir_x as f32;
        let expected_dir = 260.0_f32.max(panel_w * 0.336);
        let expected_chat = panel_w - expected_dir;
        assert!(
            (dir_w - expected_dir).abs() <= 2.0 && (chat_w - expected_chat).abs() <= 2.0,
            "P={panel_w}: 实测 dir={dir_w} chat={chat_w}，期望 dir={expected_dir:.2} chat={expected_chat:.2}"
        );
        if win_w != 1085 {
            ratios.push((dir_w / panel_w, chat_w / panel_w));
        }
    }
    assert!(
        (ratios[0].0 - ratios[1].0).abs() < 0.005 && (ratios[0].1 - ratios[1].1).abs() < 0.005,
        "两种宽度下目录与聊天记录比例应相同：{ratios:?}"
    );
    assert!(
        (ratios[0].0 - 0.336).abs() < 0.005 && (ratios[0].1 - 0.664).abs() < 0.005,
        "比例应为 0.336 / 0.664：{ratios:?}"
    );

    // 2. P = 1550 时聊天内容宽不受 820px 上限限制，左右保留 space_24（24px）。
    d.set_rows(rows(vec![SessionRow {
        kind: 7,
        turn: 0,
        item: 0,
        ..Default::default()
    }]));
    screen.draw();
    screen.advance(200);
    let wide_frame = screen.draw();
    let g_wide = Geometry::of(&w);
    let y_probe = (g_wide.overlay + 140.0).round() as usize;
    let dir_x_wide = find_dir_x(&wide_frame, g_wide.side, y_probe, hairline, bg);
    let stride = wide_frame.size.width as usize;
    let rgb = wide_frame.pixels.as_slice();
    let y_start = (g_wide.overlay + 82.0).round() as usize;
    let y_end = (g_wide.overlay + 120.0).round() as usize;
    let x_start = (g_wide.side + 1.0).round() as usize;
    let divider_span = (y_start..y_end)
        .filter_map(|y| {
            let xs: Vec<usize> = (x_start..dir_x_wide)
                .filter(|&x| px_delta(rgb[y * stride + x], hairline) == 0)
                .collect();
            if xs.len() > 200 {
                Some((*xs.first().unwrap(), *xs.last().unwrap()))
            } else {
                None
            }
        })
        .next()
        .expect("未找到 kind=7 分隔线行");
    let divider_w = divider_span.1 - divider_span.0 + 1;
    let left_margin = divider_span.0 as f32 - g_wide.side;
    assert!(
        divider_w > 820,
        "P=1550 时聊天内容宽应去掉 820 上限，实测 {divider_w}px"
    );
    assert!(
        (left_margin - 24.0).abs() <= 1.5,
        "聊天内容左边距应为 space_24(24px)，实测 {left_margin}px"
    );

    // 3. 顶部模型弹框：渐显中途半透明、行数与金额右对齐、单模型显示、淡出保留内容、切换清除、最窄不越界。
    d.set_rows(ModelRc::default());
    screen.resize(&w, 1.0, 1085, 678);
    screen.draw();
    screen.advance(400);
    let base_g = Geometry::of(&w);
    let two_rows = vec![
        SessionModelRow {
            label: "example-alpha · high".into(),
            cost: "$12.34".into(),
        },
        SessionModelRow {
            label: "example-beta".into(),
            cost: "$0.56".into(),
        },
    ];
    d.set_model_rows(rows(two_rows.clone()));
    let hover_out = LogicalPosition::new(base_g.side + 10.0, base_g.overlay + 300.0);
    let hover_in = LogicalPosition::new(base_g.side + 60.0, base_g.overlay + 22.0);
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: hover_out,
    });
    screen.advance(200);
    let base_frame = screen.draw();

    // 悬停进入：60ms 中途采样检查半透明，160ms 完成检查最终态。
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position: hover_in });
    screen.draw();
    screen.advance(60);
    let mid_frame = screen.draw();
    screen.advance(100);
    let full_frame = screen.draw();

    let box_region = (
        (base_g.side + 20.0).round() as usize,
        (base_g.overlay + 38.0).round() as usize,
        base_frame.size.width as usize,
        (base_g.overlay + 180.0).round() as usize,
    );
    let find_tip_box = |frame: &Frame, base: &Frame| -> (usize, usize, usize, usize) {
        let stride = frame.size.width as usize;
        let (a, b) = (frame.pixels.as_slice(), base.pixels.as_slice());
        let mut min_x = usize::MAX;
        let mut min_y = usize::MAX;
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        for y in box_region.1..box_region.3.min(frame.size.height as usize) {
            for x in box_region.0..box_region.2 {
                let i = y * stride + x;
                if px_delta(a[i], b[i]) > 20 {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(min_x <= max_x && min_y <= max_y, "未检测到模型悬停弹框");
        (min_x, min_y, max_x, max_y)
    };
    let tip_box = find_tip_box(&full_frame, &base_frame);
    let (tx0, ty0, tx1, ty1) = (tip_box.0 + 4, tip_box.1 + 4, tip_box.2 - 4, tip_box.3 - 4);
    let stride = full_frame.size.width as usize;
    let (f_px, m_px, b_px) = (
        full_frame.pixels.as_slice(),
        mid_frame.pixels.as_slice(),
        base_frame.pixels.as_slice(),
    );

    // 半透明校验：弹框内部文字像素在 60ms 时应处于底图与终态之间。
    let mut mid_sum = 0f64;
    let mut full_sum = 0f64;
    let mut sample_count = 0usize;
    for y in ty0..=ty1 {
        for x in tx0..=tx1 {
            let i = y * stride + x;
            let df = px_delta(f_px[i], b_px[i]);
            if df > 80 {
                mid_sum += f64::from(px_delta(m_px[i], b_px[i]));
                full_sum += f64::from(df);
                sample_count += 1;
            }
        }
    }
    assert!(
        sample_count > 10,
        "弹框内部有效文字样本过少：{sample_count}"
    );
    let fade_ratio = mid_sum / full_sum;
    assert!(
        fade_ratio > 0.05 && fade_ratio < 0.95,
        "弹框渐显 60ms 时应为半透明，实际插值比例 {fade_ratio:.3}"
    );

    // 行数与金额右对齐校验：收集有文字墨迹的 y 行区间。
    let mut row_bands: Vec<(usize, usize)> = Vec::new();
    for y in ty0..=ty1 {
        let has_ink = (tx0..=tx1).any(|x| px_delta(f_px[y * stride + x], surface) > 40);
        if has_ink {
            if let Some(last) = row_bands.last_mut()
                && y <= last.1 + 2
            {
                last.1 = y;
            } else {
                row_bands.push((y, y));
            }
        }
    }
    assert_eq!(
        row_bands.len(),
        2,
        "2 条 model_rows 应渲染 2 行文字：{row_bands:?}"
    );
    let mid_x = (tx0 + tx1) / 2;
    let mut right_edges = Vec::new();
    for (y0, y1) in &row_bands {
        let mut has_left = false;
        let mut max_right = 0usize;
        for y in *y0..=*y1 {
            for x in tx0..=tx1 {
                if px_delta(f_px[y * stride + x], surface) > 40 {
                    if x < mid_x {
                        has_left = true;
                    } else {
                        max_right = max_right.max(x);
                    }
                }
            }
        }
        assert!(
            has_left && max_right > mid_x,
            "每行应同时含左侧模型名与右侧金额"
        );
        right_edges.push(max_right);
    }
    assert!(
        right_edges[0].abs_diff(right_edges[1]) <= 1,
        "各行金额右边缘应对齐：{right_edges:?}"
    );

    // 淡出中途（60ms）保留原内容且半透明。
    w.window().dispatch_event(WindowEvent::PointerMoved {
        position: hover_out,
    });
    screen.draw();
    screen.advance(60);
    let fade_out_mid = screen.draw();
    let fo_px = fade_out_mid.pixels.as_slice();
    let mut out_mid_sum = 0f64;
    for y in ty0..=ty1 {
        for x in tx0..=tx1 {
            let i = y * stride + x;
            if px_delta(f_px[i], b_px[i]) > 80 {
                out_mid_sum += f64::from(px_delta(fo_px[i], b_px[i]));
            }
        }
    }
    let out_ratio = out_mid_sum / full_sum;
    assert!(
        out_ratio > 0.05 && out_ratio < 0.95,
        "弹框淡出 60ms 时应保留内容并半透明，实际插值比例 {out_ratio:.3}"
    );

    // 只有 1 个模型时也显示。
    d.set_model_rows(rows(vec![SessionModelRow {
        label: "example-only".into(),
        cost: "$3.45".into(),
    }]));
    w.window()
        .dispatch_event(WindowEvent::PointerMoved { position: hover_in });
    screen.draw();
    screen.advance(200);
    let single_frame = screen.draw();
    let single_box = find_tip_box(&single_frame, &base_frame);
    let s_px = single_frame.pixels.as_slice();
    let mut single_bands: Vec<(usize, usize)> = Vec::new();
    for y in single_box.1 + 4..=single_box.3 - 4 {
        let has_ink = (single_box.0 + 4..=single_box.2 - 4)
            .any(|x| px_delta(s_px[y * stride + x], surface) > 40);
        if has_ink {
            if let Some(last) = single_bands.last_mut()
                && y <= last.1 + 2
            {
                last.1 = y;
            } else {
                single_bands.push((y, y));
            }
        }
    }
    assert_eq!(
        single_bands.len(),
        1,
        "单模型弹框应渲染 1 行：{single_bands:?}"
    );

    // 切换会话清空 model_rows 时立即移除旧内容，不留残影。
    d.set_model_rows(ModelRc::default());
    let cleared_frame = screen.draw();
    let c_px = cleared_frame.pixels.as_slice();
    let leftover = (single_box.1..=single_box.3)
        .flat_map(|y| (single_box.0..=single_box.2).map(move |x| y * stride + x))
        .filter(|&i| px_delta(c_px[i], b_px[i]) > 20)
        .count();
    assert_eq!(leftover, 0, "清空 model_rows 后不应残留旧会话弹框像素");

    // 最窄窗口（P=835）下超长模型名不超出 SessionPanel 右边界。
    d.set_model_rows(rows(vec![SessionModelRow {
        label: "example-very-long-model-name-".repeat(8).into(),
        cost: "$99.99".into(),
    }]));
    screen.draw();
    screen.advance(200);
    let long_frame = screen.draw();
    let long_box = find_tip_box(&long_frame, &base_frame);
    assert!(
        long_box.2 <= 1085 - 24 + 1,
        "超长模型名弹框不得超出面板右侧（right={}）",
        long_box.2
    );

    // B1：对话目录当前项保持 charge_off，非当前项悬停色为 hover_fill，不同于当前项且更接近底色 bg（更弱）。
    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        w.global::<Theme>().set_mode(mode);
        w.global::<Theme>().set_reduce_motion(true);
        screen.resize(&w, 1.0, 1085, 678);
        d.set_current_turn(0);
        let overlay = d.get_overlay_y();
        let side = d.get_sidebar_width();
        // 先将指针移到正文空白处，确保目录卡片无悬停。
        w.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(side + 40.0, overlay + 200.0),
        });
        screen.advance(32);
        let theme = w.global::<Theme>();
        let m_hairline = color_px(theme.get_hairline());
        let m_bg = color_px(theme.get_bg());
        let m_charge_off = color_px(theme.get_charge_off());
        let m_hover_fill = color_px(theme.get_hover_fill());
        let idle = screen.draw();
        let dir_x = find_dir_x(
            &idle,
            side,
            (overlay + 200.0).round() as usize,
            m_hairline,
            m_bg,
        );
        let sample_x = dir_x + 12;
        let stride = idle.size.width as usize;
        let idle_px = idle.pixels.as_slice();
        let scan_start = (overlay + 115.0).round() as usize;
        let scan_end = idle.size.height as usize - 10;
        let cur_ys: Vec<usize> = (scan_start..scan_end)
            .filter(|&y| px_delta(idle_px[y * stride + sample_x], m_charge_off) <= 2)
            .collect();
        assert!(
            !cur_ys.is_empty(),
            "{mode:?}: 未找到当前目录项 charge_off 底色（dir_x={dir_x}）"
        );
        let cur_top = *cur_ys.first().unwrap();
        let cur_bottom = *cur_ys.last().unwrap();
        let cur_mid = (cur_top + cur_bottom) / 2;
        let other_y = cur_bottom + 24;
        assert!(
            other_y < scan_end,
            "{mode:?}: 第 2 项目录采样坐标越界（cur_bottom={cur_bottom}）"
        );
        assert!(
            px_delta(idle_px[other_y * stride + sample_x], m_bg) <= 2,
            "{mode:?}: 未悬停的非当前目录项应为 bg 底色"
        );

        w.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new((dir_x + 40) as f32, other_y as f32),
        });
        screen.advance(32);
        let hovered = screen.draw();
        let hov_px = hovered.pixels.as_slice();
        let cur_color = hov_px[cur_mid * stride + sample_x];
        let hov_color = hov_px[other_y * stride + sample_x];
        assert!(
            px_delta(cur_color, m_charge_off) <= 2,
            "{mode:?}: 当前目录项应保持 charge_off：{cur_color:?} vs {m_charge_off:?}"
        );
        assert!(
            px_delta(hov_color, m_hover_fill) <= 2,
            "{mode:?}: 非当前目录项悬停应使用 hover_fill：{hov_color:?} vs {m_hover_fill:?}"
        );
        let rgb_dist = |a: Rgb8Pixel, b: Rgb8Pixel| -> u32 {
            u32::from(a.r.abs_diff(b.r))
                + u32::from(a.g.abs_diff(b.g))
                + u32::from(a.b.abs_diff(b.b))
        };
        let hov_vs_bg = rgb_dist(hov_color, m_bg);
        let cur_vs_bg = rgb_dist(cur_color, m_bg);
        assert!(
            hov_color != cur_color && hov_vs_bg < cur_vs_bg,
            "{mode:?}: 目录悬停色应不同于当前项且更弱（hover_dist={hov_vs_bg}, current_dist={cur_vs_bg}）"
        );
    }

    w.hide().unwrap();
}

fn verify_session_lifecycle(s: &Screen, rapid: bool) {
    use app::{
        bridge::{
            Bridge,
            main_window::{
                RangeRulerState,
                range_model::RangeSelection,
                ui::LedgerStatusFilter,
                views::{MainViews, SharedSettings, ViewEnv},
            },
        },
        settings::Settings,
        usage::{UsageConfig, spawn_usage},
    };
    let temp = BenchDir::new();
    let (db_path, _) = bench_data(&temp.0, 1);
    let now_ms = jiff::Timestamp::now().as_millisecond();
    {
        let db = store::open(&db_path).unwrap();
        let file_id: i64 = db
            .query_row("SELECT id FROM files LIMIT 1", [], |r| r.get(0))
            .unwrap();
        db.execute(
            "INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,session,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,cost,currency) VALUES('fictional-other',?1,X'02',?2,'fictional-model','other-session',0,0,5,2,0,0,3,0,0,2000,'USD')",
            (file_id, now_ms),
        )
        .unwrap();
    }
    if rapid {
        let db = store::open(&db_path).unwrap();
        let file = temp.0.join("logs").join("last.jsonl");
        fs::write(&file, "{\"role\":\"user\",\"text\":\"快切终点的独有问题\"}\n{\"role\":\"assistant\",\"text\":\"快切终点的独有回答\"}\n").unwrap();
        db.execute(
            "INSERT INTO files(plugin_id,stream_id,path,file_key,size,mtime,offset,bad_records,inapplicable,read_at) VALUES('fictional-measure','log',?1,'rapid-last',?2,0,0,0,0,0)",
            (file.to_str().unwrap(), fs::metadata(&file).unwrap().len() as i64),
        ).unwrap();
        db.execute(
            "INSERT INTO usage_events(plugin_id,file_id,dedup,ts,model,session,subagent,granularity,input,cache_read,cache_write_5m,cache_write_1h,output,reasoning,status,cost,currency) VALUES('fictional-measure',?1,X'03',?2,'fictional-model','rapid-final',0,0,7,3,0,0,4,0,0,1500,'USD')",
            (db.last_insert_rowid(), now_ms - 1500),
        ).unwrap();
    }
    let w = MainWindow::new().unwrap();
    let (signals_tx, signals) = crossbeam_channel::unbounded();
    let bridge = Bridge::new((), temp.0.join("settings.toml"), None, signals).unwrap();
    let (tx, writes) = crossbeam_channel::unbounded();
    let usage = spawn_usage(UsageConfig {
        db_path: db_path.clone(),
        builtin: Vec::new(),
        user_plugin_dir: temp.0.join("no-usage-plugins"),
        env: plugin::Environment {
            persisted: None,
            home: temp.0.clone(),
            config: None,
            data: None,
            local_data: None,
            cache: None,
            variables: Default::default(),
            platform: if cfg!(windows) {
                plugin::OperatingSystem::Windows
            } else {
                plugin::OperatingSystem::Linux
            },
        },
        sender: tx.clone(),
        passive: None,
    })
    .unwrap();
    let settings = SharedSettings::new(Settings::default(), bridge.settings_saver());
    let mut ruler = RangeRulerState::new(RangeSelection::All, &settings.get().money);
    let views = MainViews::attach(
        &w,
        &bridge,
        ViewEnv {
            data_dir: temp.0.clone(),
            db_path,
            writer: tx,
            usage: usage.control.clone(),
        },
        settings.clone(),
        &mut ruler,
    );
    w.show().unwrap();
    s.resize(&w, 1., 1085, 678);
    views.window_shown();
    let ledger = w.global::<LedgerData>();
    let d = w.global::<SessionData>();
    let clients = w.global::<ClientBarData>();
    ledger.invoke_dimension_changed(LedgerDimension::Session);
    let clock = Instant::now();
    let wait_loaded = || loop {
        s.poll(clock);
        if !ledger.get_loading() && !ledger.get_revealing() && ledger.get_requests().row_count() > 0
        {
            break;
        }
        assert!(
            clock.elapsed() < Duration::from_secs(10),
            "等待会话列表超时"
        );
    };
    wait_loaded();
    let wait_settled = || loop {
        s.poll(clock);
        if !ledger.get_loading() && !ledger.get_revealing() {
            break;
        }
        assert!(
            clock.elapsed() < Duration::from_secs(10),
            "等待会话列表超时"
        );
    };
    if rapid {
        let find = |id: &str| {
            ledger
                .get_requests()
                .iter()
                .find(|r| r.name_text.as_str() == id)
                .unwrap()
                .group_key
        };
        let keys = ["other-session", "sample-session", "rapid-final"].map(find);
        let start = Instant::now();
        for selected in &keys {
            ledger.invoke_group_toggled(selected.clone());
            s.poll(clock);
            assert_eq!(d.get_selected_key(), *selected);
        }
        let selection_ms = start.elapsed().as_millis();
        assert!(selection_ms < 300, "三次切换超出 300ms：{selection_ms}");
        let mut got_end = None;
        loop {
            s.poll(clock);
            d.invoke_poll();
            assert_eq!(d.get_selected_key(), keys[2]);
            let rows = d.get_rows();
            assert!(
                !rows.iter().any(|r| r.text.contains("user 0:")
                    || r.text.contains("assistant 0:")
                    || r.text.contains("Token")),
                "最新会话显示了旧读取或旧计量行"
            );
            if !d.get_loading() && rows.iter().any(|r| r.text.contains("快切终点的独有回答"))
            {
                let arrived = *got_end.get_or_insert_with(Instant::now);
                if arrived.elapsed() >= Duration::from_millis(300) {
                    break;
                }
            }
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "最终合成会话正文未到达：status={} rows={}",
                d.get_status(),
                rows.row_count()
            );
        }
        eprintln!(
            "真实隔离 Reader + UI 事件：三次选择 {selection_ms}ms，末次就绪后观察 300ms，未见旧正文回流。"
        );
    }
    let other_key = ledger
        .get_requests()
        .iter()
        .find(|r| r.name_text.as_str() == "other-session")
        .expect("应有 other-session")
        .group_key;
    ledger.invoke_group_toggled(other_key.clone());
    s.poll(clock);
    assert!(d.get_opened());
    assert_eq!(d.get_selected_key(), other_key);
    let seq_before = d.get_transition();

    // 1. 再次点击已选会话不关闭、不重新切换。
    ledger.invoke_group_toggled(other_key.clone());
    s.poll(clock);
    assert!(d.get_opened(), "再次点击已选会话不得关闭");
    assert_eq!(d.get_selected_key(), other_key);
    assert_eq!(d.get_transition(), seq_before);

    // 2. 筛选（切到 fictional-measure 插件）后 other-session 消失，应自动选中第一条。
    clients.invoke_plugin_selected("fictional-measure".into());
    wait_loaded();
    assert!(d.get_opened(), "仍有结果时应保持打开并选中第一条");
    let first_key = ledger.get_requests().row_data(0).unwrap().group_key;
    assert_eq!(d.get_selected_key(), first_key);
    assert_ne!(d.get_selected_key(), other_key);

    // 筛选到无结果（未计价筛选）时应自动关闭。
    ledger.invoke_status_filter_changed(LedgerStatusFilter::Unpriced);
    wait_settled();
    assert!(!d.get_opened(), "筛选后无结果时应自动关闭详情");

    // 3. 重新打开后隐藏窗口（close_session(true)），清空视图并退出读取线程释放缓存。
    ledger.invoke_status_filter_changed(LedgerStatusFilter::All);
    wait_loaded();
    let reopen_key = ledger.get_requests().row_data(0).unwrap().group_key;
    ledger.invoke_group_toggled(reopen_key);
    s.poll(clock);
    assert!(d.get_opened());
    views.window_hidden();
    assert!(!d.get_opened(), "隐藏窗口后应关闭会话详情");
    assert_eq!(d.get_rows().row_count(), 0, "隐藏窗口后应释放视图行缓存");
    assert_eq!(d.get_selected_key(), "", "隐藏窗口后应清空选中会话");

    drop(views);
    drop(settings);
    usage.stop().unwrap();
    drop((signals_tx, writes));
    bridge.join().unwrap();
    w.hide().unwrap();
}

/// 将虚构的阅读器数据交给正式 Slint 视图、时钟和软件渲染器；验证显示边界，不冒用桌面会话。
#[test]
#[ignore = "explicit frame-by-frame session acceptance"]
fn batch3_session_transition_frames() {
    use app::bridge::main_window::ui::SessionStagger;

    let screen = Screen::new();
    let folder = std::env::var_os("PIKATOK_BATCH3_SESSION_SHOTS").map(PathBuf::from);
    if let Some(dir) = &folder {
        fs::create_dir_all(dir).unwrap();
    }
    for (mode, name) in [(ThemeMode::Light, "light"), (ThemeMode::Dark, "dark")] {
        let w = MainWindow::new().unwrap();
        w.show().unwrap();
        screen.resize(&w, 1., 1085, 678);
        w.global::<Theme>().set_mode(mode);
        scene(&w);
        let d = w.global::<SessionData>();
        let data = |title: &str| {
            rows(
                (0..12)
                    .map(|i| {
                        let text = if i == 0 {
                            format!("{title}：{}", "首条很长，中英文 mixed. ".repeat(20))
                        } else {
                            format!("{title} · 第 {i} 条虚构消息")
                        };
                        SessionRow {
                            kind: if i == 0 { 0 } else { 5 },
                            turn: 0,
                            item: i,
                            rich: slint::StyledText::from_plain_text(&text),
                            text: text.into(),
                            ..Default::default()
                        }
                    })
                    .collect(),
            )
        };
        let toc = |name: &str| {
            rows(
                (0..3)
                    .map(|i| SessionTurn {
                        turn: i,
                        question: format!("{name}目录 {}", i + 1).into(),
                        answer: format!("{} 号虚构答复", i + 1).into(),
                        ..Default::default()
                    })
                    .collect(),
            )
        };
        d.on_directory_slot(|i| i);
        d.on_append_stagger(|_, _, _, _| SessionStagger {
            rank: -1,
            started: 0,
        });
        let weak = w.as_weak();
        d.on_clear_previous(move || {
            if let Some(w) = weak.upgrade() {
                w.global::<SessionData>().set_previous(ModelRc::default());
                w.global::<SessionData>()
                    .set_previous_directory(ModelRc::default());
            }
        });
        let snap = |label: &str| {
            let frame = screen.draw();
            if let Some(dir) = &folder {
                frame.save(dir, &format!("session-{name}-{label}"));
            }
            frame
        };
        d.set_rows(ModelRc::default());
        d.set_directory(ModelRc::default());
        d.set_status("".into());
        d.set_loading(true);
        d.set_opened(true);
        screen.draw();
        screen.advance(480);
        let empty = snap("00-loading");
        assert!(!d.get_presented(), "loading is not a presented transcript");
        d.set_loading(false);
        d.set_directory(toc("青禾"));
        d.set_rows(data("青禾"));
        screen.draw();
        screen.advance(55);
        snap("01-first-open-55ms");
        screen.advance(500);
        let settled = screen.draw();
        assert!(d.get_presented());
        assert!(
            settled.body_ink_against(&empty, 405, 240) > 40,
            "message glyphs must appear"
        );

        // 三行退场耗时 120 + 2×20 = 160ms，约第 107ms 开放下一批。
        d.set_previous(d.get_rows());
        d.set_previous_directory(d.get_directory());
        d.set_previous_directory_top(0);
        d.set_previous_directory_bottom(2);
        d.set_previous_top(0);
        d.set_previous_bottom(2);
        d.set_presented(false);
        d.set_selected_key("B".into());
        d.set_directory(toc("早到乙"));
        d.set_rows(data("早到乙"));
        d.set_transition(d.get_transition() + 1);
        screen.draw();
        screen.advance(80);
        snap("02-before-gate-80ms");
        assert!(
            !d.get_presented(),
            "new rows arrived but are gated before two thirds"
        );
        screen.advance(38);
        snap("03-overlap-118ms");
        assert!(
            d.get_presented(),
            "new rows must start before the old layer ends"
        );
        assert!(
            d.get_previous().row_count() > 0,
            "overlap requires old rows"
        );
        screen.advance(64);
        assert_eq!(d.get_previous().row_count(), 0, "exit snapshot expired");

        // 300ms 内选择三次，只为最终选择送达迟到数据；不使用休眠和真实用户文件。
        d.set_previous(d.get_rows());
        d.set_previous_directory(d.get_directory());
        d.set_previous_directory_top(0);
        d.set_previous_directory_bottom(2);
        d.set_previous_bottom(2);
        d.set_presented(false);
        d.set_rows(ModelRc::default());
        d.set_directory(ModelRc::default());
        d.set_loading(true);
        for (i, key) in ["C", "D", "E"].iter().enumerate() {
            d.set_selected_key((*key).into());
            d.set_continue_exit(i != 0);
            d.set_transition(d.get_transition() + 1);
            screen.draw();
            screen.advance(32);
        }
        screen.advance(160);
        snap("04-after-gate-still-loading");
        assert!(
            !d.get_presented(),
            "elapsed gate cannot substitute missing data"
        );
        d.set_loading(false);
        d.set_directory(toc("末次戊"));
        d.set_rows(data("末次戊"));
        screen.draw();
        screen.advance(65);
        snap("05-late-enter");
        assert!(d.get_presented());
        assert_eq!(d.get_selected_key(), "E");
        assert!(d.get_rows().row_data(0).unwrap().text.starts_with("末次戊"));

        // 两批重叠的虚构输入验证实际事件与绘制；后端范围记账另有 RevealWaves 回归测试。
        let windows = Rc::new(std::cell::RefCell::new(Vec::<(i32, i64)>::new()));
        let starts = windows.clone();
        let weak = w.as_weak();
        d.on_append_wave(move |now, _| {
            let window = weak.upgrade().unwrap();
            starts
                .borrow_mut()
                .push((window.global::<SessionData>().get_reveal_row(), now));
        });
        let queried = windows.clone();
        d.on_append_stagger(move |index, toc, old, _| {
            if !toc
                && !old
                && let Some((_, started)) = queried.borrow().iter().find(|(row, _)| *row == index)
            {
                return SessionStagger {
                    rank: 0,
                    started: *started,
                };
            }
            SessionStagger {
                rank: -1,
                started: 0,
            }
        });
        let cleared = windows.clone();
        d.on_clear_append_waves(move |_| cleared.borrow_mut().clear());
        let short = |i: i32| {
            let text = format!("追加示例第 {i} 条");
            SessionRow {
                kind: 5,
                turn: 0,
                item: i,
                rich: slint::StyledText::from_plain_text(&text),
                text: text.into(),
                ..Default::default()
            }
        };
        screen.advance(500);
        let live = Rc::new(VecModel::from(vec![short(0)]));
        d.set_rows(live.clone().into());
        screen.draw();
        for i in 1..=2 {
            d.set_reveal_row(i);
            live.push(short(i));
            d.set_reveal_seq(d.get_reveal_seq() + 1);
            screen.draw();
            screen.advance(50);
        }
        {
            let marks = windows.borrow();
            assert_eq!(marks.len(), 2);
            assert!((40..=65).contains(&(marks[1].1 - marks[0].1)));
        }
        snap("06-overlapping-append");
        for i in 3..65 {
            live.push(short(i));
        }
        screen.draw();
        w.window().dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(565., 430.),
            delta_x: 0.,
            delta_y: -290.,
        });
        screen.advance(48);
        snap("07-scroll");
        assert!(
            windows.borrow().is_empty(),
            "scroll must stop reveal immediately"
        );
        assert!(d.get_stream_offset() > 0., "body must scroll");
        w.global::<Theme>().set_reduce_motion(true);
        screen.draw();
        screen.advance(8);
        snap("06-reduce-motion");
        d.set_rows(ModelRc::default());
        d.set_directory(ModelRc::default());
        for (label, msg) in [
            ("07-empty", "会话没有可显示的消息"),
            ("08-error", "读取失败"),
        ] {
            d.set_status(msg.into());
            screen.advance(8);
            let frame = snap(label);
            assert!(
                frame.body_ink_against(&empty, 405, 240) > 5,
                "status must be drawn: {msg}"
            );
        }
        w.hide().unwrap();
    }
}

#[test]
#[ignore = "explicit isolated reader race acceptance"]
fn batch3_session_real_reader_rapid_switch() {
    verify_session_lifecycle(&Screen::new(), true);
}

fn session_avatar_fills_its_slot_and_only_tints_monochrome_images(screen: &Screen) {
    let window = MainWindow::new().unwrap();
    window.show().unwrap();
    screen.resize(&window, 1.0, 1200, 850);
    scene(&window);
    let theme = window.global::<Theme>();
    theme.set_mode(ThemeMode::Dark);
    theme.set_reduce_motion(true);
    let side = theme.get_client_icon_size().round() as usize;
    let source = [221, 31, 141];
    // 正方形画布左半不透明、右半透明；使用真实尺寸避免采样边缘混色。
    let mut bitmap = SharedPixelBuffer::<slint::Rgba8Pixel>::new(side as u32, side as u32);
    for (index, pixel) in bitmap.make_mut_slice().iter_mut().enumerate() {
        if index % side < side / 2 {
            *pixel = slint::Rgba8Pixel::new(source[0], source[1], source[2], 255);
        }
    }
    let image = slint::Image::from_rgba8(bitmap);
    let icons = window.global::<app::bridge::main_window::ui::PluginIcons>();
    icons.on_icon(move |id| {
        if id == "fictional-reader" {
            image.clone()
        } else {
            slint::Image::default()
        }
    });
    let mono = Rc::new(Cell::new(false));
    icons.on_monochrome({
        let mono = mono.clone();
        move |_| mono.get()
    });
    window.global::<SessionData>().set_opened(true);
    screen.draw();
    screen.advance(650);
    let frame = screen.draw();
    let raw = frame.pixels.as_slice();
    let stride = frame.size.width as usize;
    let rgb = |p: Rgb8Pixel| [p.r, p.g, p.b];
    let origin = raw
        .iter()
        .enumerate()
        .find(|(i, p)| {
            rgb(**p) == source
                && i % stride + side <= stride
                && i / stride + side <= frame.size.height as usize
                && rgb(raw[*i + side / 2 - 1]) == source
                && rgb(raw[*i + (side - 1) * stride]) == source
        })
        .map(|(i, _)| i)
        .expect("彩色头像应以原色铺满整格高度");
    let ink = origin + (side / 2) * stride + side / 4;
    let hole = origin + (side / 2) * stride + 3 * side / 4;
    let bg = rgb(raw[hole]);
    assert_ne!(bg, source);
    assert_ne!(bg, [255, 255, 255], "透明像素不能出现白底");
    mono.set(true);
    icons.set_revision(icons.get_revision() + 1);
    let tinted = screen.draw();
    let text = theme.get_text();
    assert_eq!(
        rgb(tinted.pixels.as_slice()[ink]),
        [text.red(), text.green(), text.blue()]
    );
    assert_eq!(rgb(tinted.pixels.as_slice()[hole]), bg);
    window.hide().unwrap();
}

#[test]
fn session_tool_row_hover_transitions_smoothly_and_crossfades() {
    // 本用例仅同步驱动当前线程的 UI 和虚拟时钟；跨线程事件代理留给真实阅读器。
    let screen = Screen::install(true);
    let w = MainWindow::new().unwrap();
    w.show().unwrap();
    screen.resize(&w, 1.0, 1200, 850);
    scene(&w);
    let theme = w.global::<Theme>();
    theme.set_reduce_motion(false);

    let d = w.global::<SessionData>();
    d.set_rows(rows(vec![
        SessionRow {
            kind: 3,
            turn: 0,
            item: 0,
            text: "tool-a".into(),
            rich: slint::StyledText::from_plain_text("tool-a"),
            ..Default::default()
        },
        SessionRow {
            kind: 3,
            turn: 0,
            item: 1,
            text: "tool-b".into(),
            rich: slint::StyledText::from_plain_text("tool-b"),
            ..Default::default()
        },
    ]));
    d.set_directory_open(false);
    d.set_opened(true);
    screen.draw();
    screen.advance(500);
    let g = Geometry::of(&w);

    // 工具行位于标题栏(44)+分隔线(1)+工具栏(36)+分隔线(1)=82px 之下，每行高 32px，行间留 4px。
    let row0_y = g.overlay + 82.0 + 16.0;
    let row1_y = g.overlay + 82.0 + 36.0 + 16.0;
    // 取消息区右侧空白处，避开行内图标、文字与滚动条。
    let sample_x = 1200.0 - 80.0;
    let move_to = |x: f32, y: f32| {
        w.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
    };
    let pixel_at = |frame: &Frame, x: f32, y: f32| -> Rgb8Pixel {
        let stride = frame.size.width as usize;
        frame.pixels.as_slice()[y.round() as usize * stride + x.round() as usize]
    };

    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        theme.set_mode(mode);
        let surface = color_px(theme.get_surface());
        let hover = color_px(theme.get_hover_surface());

        w.window().dispatch_event(WindowEvent::PointerExited);
        screen.advance(450);
        let idle = screen.draw();
        assert_eq!(pixel_at(&idle, sample_x, row0_y), surface, "{mode:?}");
        assert_eq!(pixel_at(&idle, sample_x, row1_y), surface, "{mode:?}");

        // 目录收起时图标仍需有墨迹，切换文字可读性不能改变其像素（包括抗锯齿边缘）。
        let icon = [g.side + 22., g.overlay + 54., g.side + 38., g.overlay + 72.];
        assert!(idle.ink_edges(1., icon) >= 8, "{mode:?}: 目录图标应可见");
        assert!(w.get_enhanced_readability());
        w.set_enhanced_readability(false);
        let legacy = screen.draw();
        let [l, t, r, b] = icon.map(|v| v.round() as usize);
        let stride = idle.size.width as usize;
        for y in t..b {
            let row = (y * stride + l)..(y * stride + r);
            assert_eq!(
                &idle.pixels.as_slice()[row.clone()],
                &legacy.pixels.as_slice()[row],
                "{mode:?}: 目录图标不应随文字提亮"
            );
        }
        w.set_enhanced_readability(true);

        // 进入动画（40ms ease-out）的起点与中间帧。
        move_to(sample_x, row0_y);
        let start = screen.draw();
        assert_eq!(pixel_at(&start, sample_x, row0_y), surface, "{mode:?}");
        screen.advance(20);
        let mid_in = screen.draw();
        let p0 = pixel_at(&mid_in, sample_x, row0_y);
        assert_ne!(p0, surface, "{mode:?}: 进入 20ms 应已离开底色");
        assert_ne!(p0, hover, "{mode:?}: 进入 20ms 不应直接跳到悬停色");
        screen.advance(120);
        let settled = screen.draw();
        assert_eq!(pixel_at(&settled, sample_x, row0_y), hover, "{mode:?}");
        assert_eq!(pixel_at(&settled, sample_x, row1_y), surface, "{mode:?}");

        // 相邻工具行之间交叉渐变：新行进入 40ms，旧行离开 200ms。
        move_to(sample_x, row1_y);
        screen.advance(20);
        let cross = screen.draw();
        for (idx, y) in [row0_y, row1_y].into_iter().enumerate() {
            let p = pixel_at(&cross, sample_x, y);
            assert_ne!(p, surface, "{mode:?}: 交叉帧行 {idx} 不应等于底色");
            assert_ne!(p, hover, "{mode:?}: 交叉帧行 {idx} 不应等于悬停色");
        }
        screen.advance(120);
        let after_enter = screen.draw();
        let leave_mid = pixel_at(&after_enter, sample_x, row0_y);
        assert_ne!(leave_mid, surface, "{mode:?}: 离开 140ms 尚未结束");
        assert_ne!(leave_mid, hover, "{mode:?}: 离开 140ms 应已开始淡出");
        assert_eq!(pixel_at(&after_enter, sample_x, row1_y), hover, "{mode:?}");

        // 离开途中改向回到原行：从当前程度接续，不跳回底色。
        w.window().dispatch_event(WindowEvent::PointerExited);
        screen.advance(120);
        let leaving = screen.draw();
        let mid_leave = pixel_at(&leaving, sample_x, row1_y);
        assert_ne!(mid_leave, surface, "{mode:?}: 离开 120ms 应在中间态");
        assert_ne!(mid_leave, hover, "{mode:?}: 离开 120ms 应已开始淡出");
        move_to(sample_x, row1_y);
        let reversed = screen.draw();
        assert_eq!(
            pixel_at(&reversed, sample_x, row1_y),
            mid_leave,
            "{mode:?}: 中途改向应从当前程度接续"
        );
        screen.advance(240);
        let reset = screen.draw();
        assert_eq!(pixel_at(&reset, sample_x, row1_y), hover, "{mode:?}");
        assert_eq!(pixel_at(&reset, sample_x, row0_y), surface, "{mode:?}");
    }

    w.hide().unwrap();
}
