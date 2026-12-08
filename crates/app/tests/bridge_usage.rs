mod common;

use std::{
    collections::VecDeque,
    fs,
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use app::{
    bridge::Bridge,
    pricing_sync::sync_pricing,
    usage::{UsageConfig, spawn_usage},
};
use crossbeam_channel::bounded;
use jiff::tz::TimeZone;
use plugin::Environment;
use slint::{
    EventLoopError,
    platform::{
        EventLoopProxy, Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use store::ChangeSignal;

type Events = Arc<Mutex<VecDeque<Box<dyn FnOnce() + Send>>>>;

struct Proxy(Events);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }

    fn invoke_from_event_loop(
        &self,
        event: Box<dyn FnOnce() + Send>,
    ) -> Result<(), EventLoopError> {
        self.0.lock().unwrap().push_back(event);
        Ok(())
    }
}

struct Offscreen {
    window: Rc<MinimalSoftwareWindow>,
    events: Events,
}

impl Platform for Offscreen {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(Arc::clone(&self.events))))
    }
}

/// 在测试线程上执行排队的界面事件，直到 `ready` 给出结果或超时。
fn pump_until<T>(
    events: &Events,
    mut ready: impl FnMut() -> Option<T>,
    timeout: Duration,
) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        let pending: Vec<_> = events.lock().unwrap().drain(..).collect();
        for event in pending {
            event();
        }
        if let Some(value) = ready() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn imported_usage_reaches_refresh_callback() {
    common::init_resources();
    let dir = std::env::temp_dir().join(format!("pikatok-bridge-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let logs = dir.join("logs");
    fs::create_dir(&logs).unwrap();
    fs::write(logs.join("synthetic.jsonl"), concat!(
        r#"{"kind":"sample","request":"one","finished":1767225600,"engine":"paper-kite","project":"/synthetic/project-01","incoming":1,"outgoing_total":2}"#,
        "\n"
    )).unwrap();

    let events: Events = Arc::default();
    slint::platform::set_platform(Box::new(Offscreen {
        window: MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer),
        events: Arc::clone(&events),
    }))
    .unwrap();
    let db = dir.join("pikatok.db");
    let writer = store::spawn_writer(
        store::open(&db).unwrap(),
        pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        TimeZone::UTC,
    )
    .unwrap();
    let report = sync_pricing(&dir, &db, &writer.sender, &writer.signals).unwrap();
    let bridge = Bridge::new(
        store::open_read_only(&db).unwrap(),
        dir.join("settings.toml"),
        report.override_error,
        writer.signals.clone(),
    )
    .unwrap();
    let (changed_tx, changed_rx) = bounded(1);
    bridge.on_refresh(move |signal| {
        if matches!(signal, ChangeSignal::Usage { .. }) {
            let _ = changed_tx.try_send(());
        }
    });
    let mut env = Environment::current().unwrap();
    env.variables.clear();
    env.variables.insert(
        "PIKATOK_SYNTHETIC_LOG_DIR".into(),
        logs.to_str().unwrap().into(),
    );
    let usage = spawn_usage(UsageConfig {
        db_path: db,
        builtin: vec![(
            "paper-observatory".into(),
            include_str!("../../ingest/tests/fixtures/synthetic/plugin.toml").into(),
        )],
        user_plugin_dir: dir.join("plugins"),
        env,
        sender: writer.sender.clone(),
        passive: None,
    })
    .unwrap();
    let changed = pump_until(
        &events,
        || changed_rx.try_recv().ok(),
        Duration::from_secs(10),
    );
    let startup = usage.ready.recv_timeout(Duration::from_secs(10));
    let stopped = usage.stop();
    let written = writer.join();
    let finished = bridge.join();

    assert!(changed.is_some(), "10 s 内未收到用量刷新信号");
    let startup = startup.unwrap();
    assert!(startup.reread_failures.is_empty() && startup.scan.failures.is_empty());
    assert_eq!(startup.scan.files_read, 1);
    stopped.unwrap();
    written.unwrap();
    finished.unwrap();
    fs::remove_dir_all(dir).unwrap();
}
