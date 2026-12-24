//! 真实悬停分派、首扫状态、空账户读取和面板显示；仅窗口适配器与指针是离屏的。

use super::*;
use app::platform::PhysicalPoint;
use slint::{
    EventLoopError, Model,
    platform::{
        EventLoopProxy, Platform, PlatformError, Renderer, WindowAdapter, WindowEvent,
        software_renderer::{RepaintBufferType, SoftwareRenderer},
    },
};

type UiEvent = Box<dyn FnOnce() + Send>;

struct Proxy(Sender<UiEvent>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(&self, event: UiEvent) -> Result<(), EventLoopError> {
        self.0
            .send(event)
            .map_err(|_| EventLoopError::EventLoopTerminated)
    }
}

struct Offscreen {
    events: Sender<UiEvent>,
    maps: Rc<RefCell<Vec<(bool, PhysicalRect)>>>,
}

struct TestWindow {
    window: slint::Window,
    renderer: SoftwareRenderer,
    position: Cell<PhysicalPosition>,
    size: Cell<slint::PhysicalSize>,
    maps: Rc<RefCell<Vec<(bool, PhysicalRect)>>>,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(Rc::new_cyclic(|weak: &Weak<TestWindow>| TestWindow {
            window: slint::Window::new(weak.clone()),
            renderer: SoftwareRenderer::new_with_repaint_buffer_type(RepaintBufferType::NewBuffer),
            position: Cell::default(),
            size: Cell::default(),
            maps: Rc::clone(&self.maps),
        }))
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.events.clone())))
    }
}

impl WindowAdapter for TestWindow {
    fn window(&self) -> &slint::Window {
        &self.window
    }
    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }
    fn position(&self) -> Option<PhysicalPosition> {
        Some(self.position.get())
    }
    fn size(&self) -> slint::PhysicalSize {
        self.size.get()
    }
    fn set_position(&self, pos: WindowPosition) {
        self.position
            .set(pos.to_physical(self.window.scale_factor()));
    }
    fn set_size(&self, size: WindowSize) {
        let scale = self.window.scale_factor();
        self.size.set(size.to_physical(scale));
        self.window.dispatch_event(WindowEvent::Resized {
            size: size.to_logical(scale),
        });
    }
    fn set_visible(&self, visible: bool) -> Result<(), PlatformError> {
        let pos = self.position.get();
        let size = self.size.get();
        self.maps.borrow_mut().push((
            visible,
            PhysicalRect {
                x: pos.x,
                y: pos.y,
                width: size.width as i32,
                height: size.height as i32,
            },
        ));
        Ok(())
    }
}

/// 只推进本线程离屏事件与计时器；不修改系统动画设置，也不提前结束生产渐显。
fn pump_until(events: &Receiver<UiEvent>, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        slint::platform::update_timers_and_animations();
        if ready() {
            return;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        assert!(!remain.is_zero(), "离屏窗口等待状态变更超时");
        let wait = slint::platform::duration_until_next_timer_update()
            .unwrap_or(remain)
            .min(remain);
        match events.recv_timeout(wait) {
            Ok(event) => event(),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => (),
            Err(error) => panic!("离屏事件队列已关闭：{error}"),
        }
    }
}

#[test]
fn tray_hover_opens_empty_panel_during_import_and_survives_late_startup_warmup() {
    let (events_tx, events) = unbounded::<UiEvent>();
    let maps = Rc::new(RefCell::new(Vec::new()));
    slint::platform::set_platform(Box::new(Offscreen {
        events: events_tx,
        maps: Rc::clone(&maps),
    }))
    .unwrap();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    resources::init(
        &root.join("../../plugins"),
        &root.join("../pricing/data/prices.json"),
    )
    .unwrap();
    let dir = std::env::temp_dir().join(format!(
        "pikatok-tray-hover-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond()
    ));
    std::fs::create_dir(&dir).unwrap();
    let db_path = dir.join("pikatok.db");
    let db = store::open(&db_path).unwrap();
    assert!(store::query_accounts(&db).unwrap().is_empty());
    let (signals_tx, signals) = unbounded();
    let bridge = Bridge::new(db, dir.join("settings.toml"), None, signals).unwrap();
    let panel = PanelWindow::new().unwrap();
    let main = MainWindow::new().unwrap();
    let settings = Settings::default();
    let quota_ui = panel_quota::attach(
        &panel,
        None,
        &bridge,
        QuotaUiConfig {
            data_dir: dir.clone(),
            db_path: db_path.clone(),
            money: settings.money.clone(),
        },
    )
    .unwrap();
    let (writer, _requests) = unbounded();
    let service = spawn_quota_service(QuotaServiceConfig {
        db_path: db_path.clone(),
        writer,
        account_changes: crossbeam_channel::never(),
        plugins: Vec::new(),
        env: plugin::Environment {
            persisted: None,
            home: dir.clone(),
            data: None,
            local_data: None,
            config: None,
            cache: None,
            variables: Default::default(),
            platform: plugin::OperatingSystem::Windows,
        },
        settings: settings.clone(),
        io: QuotaIo {
            notify: Box::new(|_, _| panic!("离屏测试不能发送系统通知")),
            ..QuotaIo::system()
        },
        on_started: Box::new(|_| panic!("空库不应查询任何账户")),
        on_attempt: Arc::new(|_| {}),
    })
    .unwrap();
    let popup = Rc::new(RefCell::new(PanelPopup::default()));
    let mut tray_panel = TrayPanel {
        panel: panel.as_weak(),
        main: main.as_weak(),
        popup: Rc::clone(&popup),
        controller: Rc::new(RefCell::new(PanelController::new(
            &settings.money,
            database_query(db_path, jiff::tz::TimeZone::system()),
        ))),
        quota_ui: Rc::new(RefCell::new(Some(quota_ui))),
        quota: service.control.clone(),
        shown: PanelFrame::default(),
    };
    let missing = PhysicalRect {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };
    let work = app::platform::windows::query_monitor_work_area(missing).unwrap();
    let inside_work = |bounds: PhysicalRect| {
        bounds.width > 0
            && bounds.height > 0
            && bounds.x >= work.x
            && bounds.y >= work.y
            && bounds.right() <= work.right()
            && bounds.bottom() <= work.bottom()
    };
    let icon = PhysicalRect {
        x: work.x + 3 * work.width / 4,
        y: work.y + 3 * work.height / 4,
        width: 20,
        height: 20,
    };
    let point = PhysicalPoint {
        x: icon.x + 10,
        y: icon.y + 10,
    };
    let stale = PhysicalRect {
        x: work.x + 12,
        y: work.y + 12,
        ..icon
    };
    let progress = ingest::ScanProgress::default();
    progress
        .files_total
        .store(4, std::sync::atomic::Ordering::Relaxed);
    progress
        .files_done
        .store(1, std::sync::atomic::Ordering::Relaxed);
    for (desc, event, cached, scanning, accounts_loaded) in [
        (
            "冷启动，空账户结果尚未返回，首次扫描",
            icon,
            None,
            true,
            false,
        ),
        ("隐藏区事件矩形，空账户", icon, Some(stale), false, true),
        ("隐藏区后备矩形，首次扫描", missing, Some(icon), true, true),
        (
            "启动后图标换位置，首次扫描",
            missing,
            Some(stale),
            true,
            true,
        ),
    ] {
        if accounts_loaded {
            pump_until(&events, || panel.get_quota_ready());
        }
        assert_eq!(panel.get_quota_ready(), accounts_loaded, "{desc}");
        assert_eq!(panel.get_quota_groups().row_count(), 0);
        let anchor = app::tray::icon_event_anchor(event, cached, point);
        let action = TrayAction::HoverEnter(anchor);
        tray_panel.open(action, !scanning, &progress);
        let bounds = panel_rect(&panel);
        assert_eq!(
            maps.borrow().last(),
            Some(&(true, bounds)),
            "{desc}：应先完整定位再显示"
        );
        assert!(inside_work(bounds), "{desc}: {bounds:?} 不在 {work:?} 中");
        if icon.y - work.y > bounds.height + 32 {
            assert!(bounds.bottom() <= point.y, "{desc}：面板应位于隐藏图标上方");
        }
        assert_eq!(panel.get_importing(), scanning, "{desc}");
        if scanning {
            assert_eq!(panel.get_import_ratio(), 0.25);
        }
        assert!(
            panel.get_panel_visible() && panel.window().is_visible() && !main.window().is_visible(),
            "{desc}"
        );
        // 已排队的预热可能晚于托盘回调；再次收到悬停也不能让真实窗口与 visible 标志脱节。
        prime_hidden_panel(&panel);
        tray_panel.open(action, !scanning, &progress);
        for _ in 0..2 {
            check_panel_pointer(&panel, &popup, Some(point));
            assert!(
                popup.borrow().visible && panel.get_panel_visible() && panel.window().is_visible(),
                "{desc}：停在图标上不应收起，期望显示={}，窗口实际显示={}，最后映射={:?}",
                popup.borrow().visible,
                panel.window().is_visible(),
                maps.borrow().last()
            );
        }
        pump_until(&events, || popup.borrow().opacity >= 1.0);
        assert!(panel.window().is_visible() && !popup.borrow().fade.running());
        assert!(
            inside_work(panel_rect(&panel)),
            "{desc}：空账户回报后仍在工作区内"
        );
        eprintln!("{desc}: work={work:?} anchor={anchor:?} bounds={bounds:?}");
        // 反例：离开真实边界后第一次检查即收起，不靠禁用离开检测蒙混过关。
        let outside = Some(PhysicalPoint {
            x: work.x - 30,
            y: work.y - 30,
        });
        check_panel_pointer(&panel, &popup, outside);
        assert!(!popup.borrow().visible && !panel.get_panel_visible());
        hide_panel(&panel, &popup, Duration::ZERO);
    }
    drop(tray_panel);
    service.stop().unwrap();
    drop(signals_tx);
    bridge.join().unwrap();
    drop((panel, main));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn diagonal_move_from_icon_to_panel_keeps_panel_open_and_leaving_hides_immediately() {
    let rect = |x: i32, y: i32, width: i32, height: i32| PhysicalRect {
        x,
        y,
        width,
        height,
    };
    let pt = |x: i32, y: i32| PhysicalPoint { x, y };
    // 四个方向：(面板, 图标, 斜向移入面板途中的空隙点, 离开点)
    let cases = [
        // 底部任务栏
        (
            rect(1552, 792, 360, 240),
            rect(1700, 1040, 24, 32),
            pt(1580, 1036),
            pt(1551, 1036),
        ),
        // 顶部任务栏
        (
            rect(100, 100, 360, 240),
            rect(260, 60, 24, 24),
            pt(120, 90),
            pt(120, 80),
        ),
        // 左侧任务栏
        (
            rect(100, 100, 360, 240),
            rect(60, 200, 24, 24),
            pt(90, 110),
            pt(90, 341),
        ),
        // 右侧任务栏
        (
            rect(100, 100, 360, 240),
            rect(480, 200, 24, 24),
            pt(470, 330),
            pt(470, 99),
        ),
    ];
    for (panel, icon, diagonal, outside) in cases {
        let mut hover = app::platform::PanelHover::default();
        assert!(hover.enter(icon));
        assert!(
            !hover.tick(Some(panel), Some(diagonal)),
            "斜向途中点 {diagonal:?} 不应收起面板 {panel:?}（图标 {icon:?}）"
        );
        assert!(
            hover.tick(Some(panel), Some(outside)),
            "离开点 {outside:?} 第一次检查即应收起面板 {panel:?}（图标 {icon:?}）"
        );
    }
}
