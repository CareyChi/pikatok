mod common;

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use app::{
    accounts::split_account_signals,
    pricing_service::{PricingServiceConfig, spawn_pricing_service, split_pricing_signals},
};
use crossbeam_channel::{Receiver, unbounded};
use model::WriteRequest;
use pricing::make_pricer;
use store::ChangeSignal;

const WAIT: Duration = Duration::from_secs(10);

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pikatok-pricing-service-{}-{time}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    Progress(u64, u64),
    Finished(Result<(), String>),
}

fn config(
    dir: &TestDir,
    writer: crossbeam_channel::Sender<WriteRequest>,
    confirmations: Receiver<ChangeSignal>,
) -> (PricingServiceConfig, Receiver<Event>) {
    let (tx, events) = unbounded();
    let progress = tx.clone();
    (
        PricingServiceConfig {
            data_dir: dir.0.clone(),
            db_path: dir.0.join("pikatok.db"),
            writer,
            confirmations,
            on_progress: Box::new(move |done, total| {
                progress.send(Event::Progress(done, total)).unwrap();
            }),
            on_finished: Box::new(move |result| {
                tx.send(Event::Finished(result)).unwrap();
            }),
        },
        events,
    )
}

#[test]
fn requests_during_reprice_are_combined_and_stop_waits_for_completion() {
    common::init_resources();
    let dir = TestDir::new();
    drop(store::open(dir.0.join("pikatok.db")).unwrap());
    let (writer, writes) = unbounded();
    let (signals, source) = unbounded();
    let (forwarded, confirmations) = split_pricing_signals(source).unwrap();
    let (ui, accounts) = split_account_signals(forwarded).unwrap();
    let (config, events) = config(&dir, writer, confirmations);
    let service = spawn_pricing_service(config).unwrap();

    assert!(writes.recv_timeout(Duration::from_millis(50)).is_err());
    service.control.request_reprice().unwrap();
    assert!(matches!(
        writes.recv_timeout(WAIT).unwrap(),
        WriteRequest::SetSyncPricer { .. }
    ));
    for _ in 0..3 {
        service.control.request_reprice().unwrap();
    }
    signals
        .send(ChangeSignal::AccountChanged { id: 42 })
        .unwrap();
    signals.send(ChangeSignal::PricerApplied).unwrap();
    assert_eq!(accounts.recv_timeout(WAIT).unwrap(), 42);
    assert_eq!(
        ui.recv_timeout(WAIT).unwrap(),
        ChangeSignal::AccountChanged { id: 42 }
    );
    assert_eq!(ui.recv_timeout(WAIT).unwrap(), ChangeSignal::PricerApplied);
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Progress(0, 1));
    assert!(matches!(
        writes.recv_timeout(WAIT).unwrap(),
        WriteRequest::RepriceScoped { .. }
    ));
    signals.send(ChangeSignal::Repriced).unwrap();
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Progress(1, 1));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Finished(Ok(())));

    assert!(matches!(
        writes.recv_timeout(WAIT).unwrap(),
        WriteRequest::SetSyncPricer { .. }
    ));
    let stop = std::thread::spawn(move || service.stop());
    signals.send(ChangeSignal::PricerApplied).unwrap();
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Progress(0, 1));
    assert!(matches!(
        writes.recv_timeout(WAIT).unwrap(),
        WriteRequest::RepriceScoped { .. }
    ));
    signals.send(ChangeSignal::Repriced).unwrap();
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Progress(1, 1));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Finished(Ok(())));
    stop.join().unwrap().unwrap();
    assert!(writes.recv_timeout(WAIT).is_err());
}

#[test]
fn writer_failure_is_reported_and_service_stops() {
    common::init_resources();
    let dir = TestDir::new();
    drop(store::open(dir.0.join("pikatok.db")).unwrap());
    let (writer, writes) = unbounded();
    drop(writes);
    let (_signals, confirmations) = unbounded();
    let (config, events) = config(&dir, writer, confirmations);
    let service = spawn_pricing_service(config).unwrap();
    service.control.request_reprice().unwrap();
    assert_eq!(
        events.recv_timeout(WAIT).unwrap(),
        Event::Finished(Err("写线程已关闭".into()))
    );
    let control = service.control.clone();
    service.stop().unwrap();
    assert!(control.request_reprice().is_err());
}

#[test]
fn real_writer_reports_noop_and_invalid_overrides() {
    common::init_resources();
    let dir = TestDir::new();
    let db = dir.0.join("pikatok.db");
    let writer = store::spawn_writer(
        store::open(&db).unwrap(),
        make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        jiff::tz::TimeZone::UTC,
    )
    .unwrap();
    app::pricing_sync::sync_pricing(&dir.0, &db, &writer.sender, &writer.signals).unwrap();
    let (_ui, confirmations) = split_pricing_signals(writer.signals.clone()).unwrap();
    let (config, events) = config(&dir, writer.sender.clone(), confirmations);
    let service = spawn_pricing_service(config).unwrap();

    service.control.request_reprice().unwrap();
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Progress(0, 0));
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Finished(Ok(())));

    fs::write(app::pricing_sync::overrides_path(&dir.0), "invalid = [").unwrap();
    service.control.request_reprice().unwrap();
    assert_eq!(events.recv_timeout(WAIT).unwrap(), Event::Progress(0, 0));
    assert!(matches!(
        events.recv_timeout(WAIT).unwrap(),
        Event::Finished(Err(_))
    ));

    service.stop().unwrap();
    writer.join().unwrap();
}
