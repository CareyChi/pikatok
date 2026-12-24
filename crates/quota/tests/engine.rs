use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use jiff::Timestamp;
use model::{Account, QuotaErrorKind, QuotaReport};
use plugin::{
    Environment, LoadedPlugin, OperatingSystem, PluginSource, PluginStatus, parse_manifest,
};
use quota::{
    AttemptLog, Clock, CredentialError, CredentialReader, FetchCtx, HttpClient, HttpRequest,
    HttpResponse, QuotaCommand, QuotaEngine, QuotaError, QuotaOutcome, QuotaSample, RefreshIo,
    SampleError, SampleResponse, ScheduledAccount, SecretError, SecretStore,
    SystemCredentialReader, run_sample,
};

const MANIFEST: &str = r#"
[plugin]
api_version = 1
id = "example"
name = "Example"
version = "1.0.0"
kind = "service"
[[root]]
path = "{home}/client"
[[input]]
id = "api_key"
label = "密钥"
type = "secret"
[[credential]]
id = "login"
from = [{ keychain_service = "Example Agent" }, { root_file = "auth.json" }]
format = "json"
fields = { token = "/token" }
expires_at = { path = "/expires", time = "rfc3339" }
[quota]
hosts = ["api.example.com"]
account = "manual"
[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/usage"
headers = { Authorization = "Bearer {{cred.login.token}}", X-Key = "{{input.api_key}}" }
[[quota.report.window]]
id = "primary"
used_percent = { response = "usage", path = "/percentage" }
"#;

const NOW: &str = "2026-01-01T00:00:00Z";

/// 临时主目录，内含虚构凭据文件。
struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-engine-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("client")).unwrap();
        let fixture = Self(path);
        fixture.login("2027-01-01T00:00:00Z");
        fixture
    }

    fn login(&self, expires: &str) {
        fs::write(
            self.0.join("client/auth.json"),
            format!(r#"{{"token":"fake-token","expires":"{expires}"}}"#),
        )
        .unwrap();
    }

    fn env(&self) -> Environment {
        Environment {
            home: self.0.clone(),
            config: None,
            data: None,
            local_data: None,
            cache: None,
            persisted: None,
            variables: BTreeMap::new(),
            platform: OperatingSystem::Linux,
        }
    }

    fn engine(&self) -> QuotaEngine {
        QuotaEngine::new(
            &[LoadedPlugin {
                id: "example".into(),
                source: PluginSource::Builtin,
                manifest_path: PathBuf::new(),
                status: PluginStatus::Enabled,
                manifest: Some(parse_manifest(MANIFEST).unwrap()),
                access: None,
                digests: None,
                extra_roots: Vec::new(),
                errors: Vec::new(),
            }],
            self.env(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[derive(Default)]
struct Http(Mutex<Vec<HttpRequest>>);

impl HttpClient for Http {
    fn send(&self, request: &HttpRequest, _: Duration) -> Result<HttpResponse, QuotaError> {
        self.0.lock().unwrap().push(request.clone());
        Ok(HttpResponse {
            status: 200,
            location: None,
            body: br#"{"percentage":25}"#.to_vec(),
        })
    }
}

struct Secrets(Result<Option<&'static str>, ()>);

impl SecretStore for Secrets {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
        assert_eq!(name, "entry-1");
        match self.0 {
            Ok(value) => Ok(value.map(str::to_owned)),
            Err(()) => Err(SecretError),
        }
    }
}

/// 测试不得触及钥匙串。
struct Files;

impl CredentialReader for Files {
    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, CredentialError> {
        SystemCredentialReader.read_file(path)
    }

    fn read_keychain(&self, _: &str, _: Option<&str>) -> Result<Option<Vec<u8>>, CredentialError> {
        panic!("非 macOS 环境不读钥匙串")
    }
}

fn account() -> Account {
    Account {
        id: 7,
        plugin_id: "example".into(),
        auto: false,
        label: "示例".into(),
        inputs: BTreeMap::from([("api_key".into(), "fake-ignored".into())]),
        secret_refs: BTreeMap::from([("api_key".into(), "entry-1".into())]),
        refresh_secs: None,
        enabled: true,
        sort: 0,
    }
}

#[test]
fn fetch_reads_secret_and_credential_for_every_query() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let http = Http::default();
    let fetch = |secrets: &Secrets, account: &Account| {
        engine.fetch(
            account,
            &FetchCtx {
                http: &http,
                secrets,
                fs: &Files,
                now: NOW.parse().unwrap(),
            },
        )
    };
    let report = fetch(&Secrets(Ok(Some("fake-key"))), &account()).unwrap();
    assert_eq!(report.windows[0].used_ppm, 250_000);
    assert_eq!(report.fetched_at, NOW.parse::<Timestamp>().unwrap());
    {
        let requests = http.0.lock().unwrap();
        assert_eq!(requests[0].headers["Authorization"], "Bearer fake-token");
        assert_eq!(requests[0].headers["X-Key"], "fake-key");
    }

    for secrets in [Secrets(Ok(None)), Secrets(Err(()))] {
        let failure = fetch(&secrets, &account()).unwrap_err();
        assert_eq!(failure.kind, QuotaErrorKind::CredentialMissing);
    }
    fixture.login(NOW);
    let failure = fetch(&Secrets(Ok(Some("fake-key"))), &account()).unwrap_err();
    assert_eq!(failure.kind, QuotaErrorKind::CredentialExpired);
    fs::remove_file(fixture.0.join("client/auth.json")).unwrap();
    let failure = fetch(&Secrets(Ok(Some("fake-key"))), &account()).unwrap_err();
    assert_eq!(failure.kind, QuotaErrorKind::CredentialMissing);

    let mut unknown = account();
    unknown.plugin_id = "absent".into();
    let failure = fetch(&Secrets(Ok(None)), &unknown).unwrap_err();
    assert_eq!(failure.kind, QuotaErrorKind::BadInput);
    assert_eq!(http.0.lock().unwrap().len(), 1);
}

struct FakeClock(AtomicI64);

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        Timestamp::from_second(self.0.load(Ordering::SeqCst)).unwrap()
    }
}

fn configure() -> QuotaCommand {
    QuotaCommand::Configure {
        accounts: vec![ScheduledAccount {
            account: account(),
            fetched_at: None,
        }],
        default_refresh_secs: 300,
    }
}

/// 一次查询依次发出开始与结果两个事件。
fn query(outcomes: &mpsc::Receiver<QuotaOutcome>) -> Result<QuotaReport, QuotaError> {
    query_for(outcomes, 7)
}

fn query_for(outcomes: &mpsc::Receiver<QuotaOutcome>, id: i64) -> Result<QuotaReport, QuotaError> {
    let wait = Duration::from_secs(5);
    assert!(matches!(
        outcomes.recv_timeout(wait).unwrap(),
        QuotaOutcome::Started { account_id } if account_id == id
    ));
    match outcomes.recv_timeout(wait).unwrap() {
        QuotaOutcome::Finished { account_id, result } if account_id == id => result,
        _ => panic!("缺少结果事件"),
    }
}

struct AccountKeys;

impl SecretStore for AccountKeys {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
        Ok(Some(name.into()))
    }
}

struct BatchHttp<'a> {
    requests: Mutex<Vec<String>>,
    on_send: &'a (dyn Fn(usize) -> u16 + Sync),
}

impl HttpClient for BatchHttp<'_> {
    fn send(&self, request: &HttpRequest, _: Duration) -> Result<HttpResponse, QuotaError> {
        let mut requests = self.requests.lock().unwrap();
        requests.push(request.headers["X-Key"].clone());
        let status = (self.on_send)(requests.len());
        Ok(HttpResponse {
            status,
            location: None,
            body: if status == 429 {
                Vec::new()
            } else {
                br#"{"percentage":25}"#.to_vec()
            },
        })
    }
}

fn pair(first: Account) -> QuotaCommand {
    let mut second = account();
    second.id = 8;
    second
        .secret_refs
        .insert("api_key".into(), "entry-2".into());
    QuotaCommand::Configure {
        accounts: [first, second]
            .into_iter()
            .map(|account| ScheduledAccount {
                account,
                fetched_at: None,
            })
            .collect(),
        default_refresh_secs: 300,
    }
}

fn refreshing(outcomes: &mpsc::Receiver<QuotaOutcome>, expected: bool) {
    assert!(matches!(
        outcomes.recv_timeout(Duration::from_secs(5)).unwrap(),
        QuotaOutcome::Refreshing(value) if value == expected
    ));
}

fn run_batch(
    clock: &FakeClock,
    http: &BatchHttp<'_>,
    commands: Arc<mpsc::Sender<QuotaCommand>>,
    receiver: mpsc::Receiver<QuotaCommand>,
    test: impl FnOnce(&mpsc::Sender<QuotaCommand>, &mpsc::Receiver<QuotaOutcome>),
) {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let (sender, outcomes) = mpsc::channel();
    thread::scope(|scope| {
        let commands = commands;
        scope.spawn(move || {
            engine.run_with_refresh_status(
                &RefreshIo {
                    http,
                    secrets: &AccountKeys,
                    fs: &Files,
                    clock,
                },
                &receiver,
                &sender,
            );
        });
        test(&commands, &outcomes);
    });
    assert!(outcomes.try_recv().is_err());
}

#[test]
fn rate_limited_refresh_all_emits_no_refresh_status() {
    let start = NOW.parse::<Timestamp>().unwrap().as_second();
    // 第 59 秒查询第二个账户后全局间隔到第 64 秒才结束，另跑一轮验证第 60 秒边界。
    for last_blocked in [55, 59] {
        let clock = FakeClock(AtomicI64::new(start));
        let http = BatchHttp {
            requests: Mutex::default(),
            on_send: &|n| if n == 1 { 429 } else { 200 },
        };
        let (tx, rx) = mpsc::channel();
        run_batch(&clock, &http, Arc::new(tx), rx, |commands, outcomes| {
            commands.send(pair(account())).unwrap();
            assert_eq!(
                query(outcomes).unwrap_err().kind,
                QuotaErrorKind::RateLimited
            );
            query_for(outcomes, 8).unwrap();
            let mut renamed = account();
            renamed.label = "新名称".into();
            renamed.sort = 1;
            commands.send(pair(renamed)).unwrap();
            let mut expected = vec!["entry-1", "entry-2"];
            for second in [5, last_blocked] {
                clock.0.store(start + second, Ordering::SeqCst);
                commands.send(QuotaCommand::RefreshAll).unwrap();
                refreshing(outcomes, true);
                query_for(outcomes, 8).unwrap();
                refreshing(outcomes, false);
                expected.push("entry-2");
                assert_eq!(*http.requests.lock().unwrap(), expected);
            }
            clock.0.store(start + last_blocked + 5, Ordering::SeqCst);
            commands.send(QuotaCommand::RefreshAll).unwrap();
            refreshing(outcomes, true);
            query(outcomes).unwrap();
            query_for(outcomes, 8).unwrap();
            refreshing(outcomes, false);
            expected.extend(["entry-1", "entry-2"]);
            assert_eq!(*http.requests.lock().unwrap(), expected);
        });
    }
}

#[test]
fn changed_inputs_and_replaced_secret_release_cooldown() {
    for replaced_secret in [false, true] {
        let clock = FakeClock(AtomicI64::new(
            NOW.parse::<Timestamp>().unwrap().as_second(),
        ));
        let http = BatchHttp {
            requests: Mutex::default(),
            on_send: &|n| if n == 1 { 429 } else { 200 },
        };
        let (tx, rx) = mpsc::channel();
        run_batch(&clock, &http, Arc::new(tx), rx, |commands, outcomes| {
            commands.send(configure()).unwrap();
            assert_eq!(
                query(outcomes).unwrap_err().kind,
                QuotaErrorKind::RateLimited
            );
            clock.0.fetch_add(5, Ordering::SeqCst);
            if replaced_secret {
                commands.send(QuotaCommand::AccountChanged(7)).unwrap();
            } else {
                let mut changed = configure();
                if let QuotaCommand::Configure { accounts, .. } = &mut changed {
                    accounts[0].account.inputs.clear();
                }
                commands.send(changed).unwrap();
            }
            commands.send(QuotaCommand::Refresh(7)).unwrap();
            refreshing(outcomes, true);
            query(outcomes).unwrap();
            refreshing(outcomes, false);
            assert_eq!(http.requests.lock().unwrap().len(), 2);
        });
    }
}

#[test]
fn refresh_all_requeues_finished_account_and_merges_in_flight_account() {
    let clock = FakeClock(AtomicI64::new(
        NOW.parse::<Timestamp>().unwrap().as_second(),
    ));
    let (tx, rx) = mpsc::channel();
    let tx = Arc::new(tx);
    let trigger = Arc::downgrade(&tx);
    let http = BatchHttp {
        requests: Mutex::default(),
        on_send: &|n| {
            if n == 4 {
                clock.0.fetch_add(5, Ordering::SeqCst);
                trigger
                    .upgrade()
                    .unwrap()
                    .send(QuotaCommand::RefreshAll)
                    .unwrap();
            }
            200
        },
    };
    run_batch(&clock, &http, tx, rx, |commands, outcomes| {
        commands.send(pair(account())).unwrap();
        query(outcomes).unwrap();
        query_for(outcomes, 8).unwrap();
        clock.0.fetch_add(5, Ordering::SeqCst);
        commands.send(QuotaCommand::RefreshAll).unwrap();
        refreshing(outcomes, true);
        query(outcomes).unwrap();
        query_for(outcomes, 8).unwrap();
        query(outcomes).unwrap();
        refreshing(outcomes, false);
        assert_eq!(
            *http.requests.lock().unwrap(),
            ["entry-1", "entry-2", "entry-1", "entry-2", "entry-1"]
        );
    });
}

#[test]
fn run_follows_the_injected_clock_and_stops() {
    let fixture = Fixture::new();
    let engine = fixture.engine();
    let http = Http::default();
    let start: Timestamp = NOW.parse().unwrap();
    let clock = FakeClock(AtomicI64::new(start.as_second()));
    let (commands, receiver) = mpsc::channel();
    let (sender, outcomes) = mpsc::channel();
    thread::scope(|scope| {
        // 发送端移入本闭包：断言失败时随之关闭，额度线程能够退出。
        let commands = commands;
        let (engine, http, clock) = (&engine, &http, &clock);
        scope.spawn(move || {
            engine.run(
                &RefreshIo {
                    http,
                    secrets: &Secrets(Ok(Some("fake-key"))),
                    fs: &Files,
                    clock,
                },
                &receiver,
                &sender,
            );
        });
        commands.send(configure()).unwrap();
        assert_eq!(query(&outcomes).unwrap().fetched_at, start);

        clock.0.fetch_add(300, Ordering::SeqCst);
        commands.send(configure()).unwrap();
        assert_eq!(query(&outcomes).unwrap().fetched_at, clock.now());

        commands.send(QuotaCommand::Refresh(7)).unwrap();
        commands.send(QuotaCommand::RefreshAll).unwrap();
        commands.send(QuotaCommand::PanelOpened).unwrap();
        clock.0.fetch_add(60, Ordering::SeqCst);
        commands.send(configure()).unwrap();
        assert_eq!(query(&outcomes).unwrap().fetched_at, clock.now());
        commands.send(QuotaCommand::Stop).unwrap();
    });
    assert!(outcomes.try_recv().is_err());
    assert_eq!(http.0.lock().unwrap().len(), 3);
}

#[derive(Default)]
struct Attempts(Mutex<Vec<Timestamp>>);

impl AttemptLog for Attempts {
    fn record(&self, at: Timestamp) {
        self.0.lock().unwrap().push(at);
    }
}

#[test]
fn run_uses_persisted_attempt_time_for_first_round() {
    let fixture = Fixture::new();
    let start: Timestamp = NOW.parse().unwrap();
    let log = Arc::new(Attempts::default());
    let engine = fixture.engine().with_attempt_log(Some(start), log.clone());
    let http = Http::default();
    let clock = FakeClock(AtomicI64::new(start.as_second() + 30));
    let (commands, receiver) = mpsc::channel();
    let (sender, outcomes) = mpsc::channel();
    thread::scope(|scope| {
        let commands = commands;
        let (engine, http, clock) = (&engine, &http, &clock);
        scope.spawn(move || {
            engine.run(
                &RefreshIo {
                    http,
                    secrets: &Secrets(Ok(Some("fake-key"))),
                    fs: &Files,
                    clock,
                },
                &receiver,
                &sender,
            );
        });
        commands.send(configure()).unwrap();
        commands.send(QuotaCommand::Refresh(7)).unwrap();
        assert!(outcomes.recv_timeout(Duration::from_millis(50)).is_err());
        clock.0.store(start.as_second() + 60, Ordering::SeqCst);
        commands.send(configure()).unwrap();
        assert_eq!(query(&outcomes).unwrap().fetched_at, clock.now());
        commands.send(QuotaCommand::Stop).unwrap();
    });
    assert_eq!(*log.0.lock().unwrap(), vec![clock.now()]);
    assert_eq!(http.0.lock().unwrap().len(), 1);
}

#[test]
fn run_ends_when_command_senders_are_dropped() {
    let fixture = Fixture::new();
    let (commands, receiver) = mpsc::channel();
    let (sender, _outcomes) = mpsc::channel();
    drop(commands);
    fixture.engine().run(
        &RefreshIo {
            http: &Http::default(),
            secrets: &Secrets(Ok(None)),
            fs: &Files,
            clock: &quota::SystemClock,
        },
        &receiver,
        &sender,
    );
}

#[test]
fn sample_returns_requests_and_report_without_keychain() {
    let fixture = Fixture::new();
    let manifest = parse_manifest(MANIFEST).unwrap();
    let mut env = fixture.env();
    env.platform = OperatingSystem::Macos;
    let mut sample = QuotaSample {
        inputs: BTreeMap::from([("api_key".into(), "fake-key".into())]),
        env,
        roots: vec![fixture.0.join("client")],
        now: NOW.parse().unwrap(),
        responses: vec![SampleResponse {
            request: "usage".into(),
            status: 200,
            body: br#"{"percentage":10}"#.to_vec(),
        }],
    };
    let run = run_sample(&manifest, &sample).unwrap();
    assert_eq!(run.requests.len(), 1);
    assert_eq!(run.requests[0].headers["X-Key"], "fake-key");
    assert_eq!(
        run.requests[0].headers["Authorization"],
        "Bearer fake-token"
    );
    assert_eq!(run.result.unwrap().windows[0].used_ppm, 100_000);

    sample.responses.clear();
    assert!(matches!(
        run_sample(&manifest, &sample),
        Err(SampleError::MissingResponse(id)) if id == "usage"
    ));
}
