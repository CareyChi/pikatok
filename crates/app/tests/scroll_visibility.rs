//! 只用虚构行、离屏软件渲染和窗口事件，验证真实列表与抽屉的滚动条。
use slint::{
    ComponentHandle, LogicalPosition, LogicalSize, ModelRc, VecModel,
    platform::{
        Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
    },
};
use std::{cell::Cell, rc::Rc};

slint::slint! {
    #[edition = "1.19"]
    import { LedgerScrollBar, LedgerData, LedgerView, LedgerDimension } from "../ui/views/ledger.slint";
    import { DetailDrawer } from "../ui/views/request_drawer.slint";
    import { SessionData } from "../ui/views/session.slint";
    import { Theme } from "../ui/theme.slint";
    export { LedgerData, LedgerDimension, SessionData, Theme }
    export component Probe inherits Window {
        in property <int> scene: 0;
        in property <bool> reading: false;
        in property <length> excess;
        in-out property <length> requested;
        in-out property <int> clicks;
        out property <length> side: table.side;
        out property <length> column: table.columns.cost_x;
        out property <length> scroll: root.scene == 2 ? drawer.scroll_offset : table.scroll_offset;
        out property <length> list-top: Theme.control_height + Theme.space_16
            + (root.reading ? 0px : Theme.row_height_table);
        Rectangle {
            visible: root.scene == 0;
            background: #265979;
            TouchArea { clicked => { root.clicks += 1; } }
            LedgerScrollBar {
                x: 10px; y: 10px; height: 100px;
                content-height: 100px + root.excess; visible-height: 100px;
                offset: root.requested;
                scroll-to(v) => { root.requested = v; }
            }
        }
        table := LedgerView {
            visible: root.scene == 1;
            reveal: root.reading ? 1 : 0;
        }
        drawer := DetailDrawer { visible: root.scene == 2; }
    }
}

struct Rig(Rc<MinimalSoftwareWindow>);
impl Platform for Rig {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn draw(sw: &MinimalSoftwareWindow) -> (usize, Vec<PremultipliedRgbaColor>) {
    let width = sw.size().width as usize;
    let mut image = vec![PremultipliedRgbaColor::default(); width * sw.size().height as usize];
    for _ in 0..3 {
        slint::platform::update_timers_and_animations();
        sw.request_redraw();
        sw.draw_if_needed(|r| {
            r.render(&mut image, width);
        });
    }
    (width, image)
}
fn rgb(frame: &(usize, Vec<PremultipliedRgbaColor>), x: usize, y: usize) -> [u8; 3] {
    let p = frame.1[y * frame.0 + x];
    [p.red, p.green, p.blue]
}
fn gesture(w: &Probe, x: f32, y: f32, dy: f32) {
    let position = LogicalPosition::new(x, y);
    let button = PointerEventButton::Left;
    let win = w.window();
    win.dispatch_event(WindowEvent::PointerMoved { position });
    win.dispatch_event(WindowEvent::PointerPressed { position, button });
    let position = LogicalPosition::new(x, y + dy);
    if dy != 0. {
        win.dispatch_event(WindowEvent::PointerMoved { position });
    }
    win.dispatch_event(WindowEvent::PointerReleased { position, button });
    win.dispatch_event(WindowEvent::PointerExited);
}
#[test]
fn overflow_controls_paint_input_and_geometry() {
    let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Rig(sw.clone()))).unwrap();
    let w = Probe::new().unwrap();
    w.global::<Theme>().set_reduce_motion(true);
    sw.set_size(LogicalSize::new(880., 480.));
    w.show().unwrap();
    let track = w.global::<Theme>().get_charge_off();
    let track = [track.red(), track.green(), track.blue()];
    // 在同一点击点检验真实滑块把事件交还给底层；同时检查不足 1 物理像素的溢出。
    for scale in [1., 1.25, 2.] {
        sw.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        sw.set_size(LogicalSize::new(880., 480.));
        let x = (14.0 * scale) as usize;
        let y = (32.0 * scale) as usize;
        for excess in [-20., 0., 0.4] {
            w.set_excess(excess);
            let frame = draw(&sw);
            assert_eq!(rgb(&frame, x, y), [38, 89, 121], "{scale}x, {excess}");
            assert_eq!(rgb(&frame, x, (104. * scale) as usize), [38, 89, 121]);
            let before = w.get_clicks();
            gesture(&w, 14., 32., 0.);
            assert_eq!(w.get_clicks(), before + 1);
        }
        w.set_excess(if scale == 2. { 0.5 } else { 1.0 });
        assert_ne!(rgb(&draw(&sw), x, y), [38, 89, 121]);
    }
    sw.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: 1. });
    sw.set_size(LogicalSize::new(880., 480.));
    w.set_scene(1);
    let data = w.global::<LedgerData>();
    let calls = Rc::new(Cell::new(0));
    let changed = calls.clone();
    data.on_group_toggled(move |_| changed.set(changed.get() + 1));
    for reading in [false, true] {
        w.set_reading(reading);
        w.global::<SessionData>().set_opened(reading);
        data.set_dimension(if reading {
            LedgerDimension::Session
        } else {
            LedgerDimension::Model
        });
        let set_rows =
            |n| data.set_requests(ModelRc::new(VecModel::from(vec![Default::default(); n])));
        set_rows(if reading { 3 } else { 6 });
        let fit = draw(&sw);
        let edge = (if reading { w.get_side() } else { 880. }) as usize - 4;
        let top = w.get_list_top() as usize;
        let columns = (w.get_column(), w.get_side());
        assert_eq!(rgb(&fit, edge, top + 12), rgb(&fit, edge - 6, top + 12));
        let before = calls.get();
        gesture(&w, edge as f32, top as f32 + 12., 0.);
        assert_eq!(calls.get(), before + 1, "短列表右缘应能选择行");
        set_rows(50);
        let full = draw(&sw);
        assert_eq!(rgb(&full, edge, 440), track, "长列表应显示轨道");
        assert_eq!((w.get_column(), w.get_side()), columns);
        gesture(&w, edge as f32, top as f32 + 8., 75.);
        assert!(w.get_scroll() > 0., "长列表滑块可拖动");
        set_rows(3);
        let fit = draw(&sw);
        assert_ne!(rgb(&fit, edge, 440), track);
        assert_eq!((w.get_column(), w.get_side()), columns);
    }
    w.set_scene(2);
    sw.set_size(LogicalSize::new(880., 1300.));
    let tall = draw(&sw);
    assert_eq!(rgb(&tall, 876, 62), rgb(&tall, 870, 62));
    assert_eq!(rgb(&tall, 876, 950), rgb(&tall, 870, 950));
    let initial_drawer_scroll = w.get_scroll();
    gesture(&w, 876., 62., 0.);
    assert_eq!(
        w.get_scroll(),
        initial_drawer_scroll,
        "抽屉不溢出时点击原滑块区不能改变偏移"
    );
    gesture(&w, 876., 62., 65.);
    assert_eq!(
        w.get_scroll(),
        initial_drawer_scroll,
        "抽屉不溢出时拖动原滑块区不能改变偏移"
    );
    sw.set_size(LogicalSize::new(880., 250.));
    let short = draw(&sw);
    assert_eq!(rgb(&short, 876, 230), track, "抽屉溢出时显示轨道");
    // 比较内容区左上方整个切片，确保显示轨道后原有内容未横移。
    for y in 40..76 {
        for x in 0..300 {
            assert_eq!(rgb(&tall, x, y), rgb(&short, x, y), "({x}, {y})");
        }
    }
    gesture(&w, 876., 46., 65.);
    assert!(w.get_scroll() > 0., "抽屉滑块可拖动");
    w.hide().unwrap();
}
