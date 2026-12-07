use std::{fs, sync::Arc, thread, time::Duration};

use app::{
    bridge::Bridge,
    pricing_sync::sync_pricing,
    usage::{UsageConfig, spawn_usage},
};
use crossbeam_channel::bounded;
use jiff::tz::TimeZone;
use plugin::Environment;
use store::ChangeSignal;

#[test]
fn imported_usage_reaches_refresh_callback() {
    let dir = std::env::temp_dir().join(format!("pikatok-bridge-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let logs = dir.join("logs");
    fs::create_dir(&logs).unwrap();
    fs::write(logs.join("synthetic.jsonl"), concat!(
        r#"{"kind":"sample","request":"one","finished":1767225600,"engine":"paper-kite","project":"/synthetic/project-01","incoming":1,"outgoing_total":2}"#,
        "\n"
    )).unwrap();

    slint::BackendSelector::new()
        .backend_name("winit".into())
        .select()
        .unwrap();
    let db = dir.join("pikatok.db");
    let writer = store::spawn_writer(
        store::open(&db).unwrap(),
        pricing::make_pricer(Arc::new(pricing::builtin_price_table().unwrap())),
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
    let worker = thread::spawn(move || {
        let changed = changed_rx.recv_timeout(Duration::from_secs(10));
        let startup = usage.ready.recv_timeout(Duration::from_secs(10));
        let stopped = usage.stop();
        let written = writer.join();
        let finished = bridge.join();
        slint::invoke_from_event_loop(|| slint::quit_event_loop().unwrap()).unwrap();
        (
            changed,
            startup,
            stopped,
            written,
            finished.map_err(|e| e.to_string()),
        )
    });
    slint::run_event_loop_until_quit().unwrap();
    let (changed, startup, stopped, written, finished) = worker.join().unwrap();
    changed.unwrap();
    let startup = startup.unwrap();
    assert!(startup.reread_failures.is_empty() && startup.scan.failures.is_empty());
    assert_eq!(startup.scan.files_read, 1);
    stopped.unwrap();
    written.unwrap();
    finished.unwrap();
    fs::remove_dir_all(dir).unwrap();
}
