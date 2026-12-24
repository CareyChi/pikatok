//! 用量线程在启动与重新加载插件时何时读写插件声明的用户级环境变量（plugin-spec.md §3.5；
//! dev-core.md E08）。读写全部用替身，不启动子进程、不改本机环境。

mod common;

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};

use app::{
    platform::user_env::{self, UserEnvStore},
    usage::{UsageConfig, spawn_usage},
};
use crossbeam_channel::{Receiver, Sender, unbounded};
use model::{ExtraRoot, PluginPatch, WriteRequest};
use plugin::{Environment, OperatingSystem};
use store::WriterHandle;

const WAIT: Duration = Duration::from_secs(10);
const SENTINEL: &str = "EXAMPLE_SENTINEL";
/// 替身读取这个变量时报错。
const BROKEN: &str = "EXAMPLE_BROKEN";

#[derive(Debug, PartialEq)]
enum Event {
    Read(String),
    Write(String, Option<String>),
    Failed(String),
}

struct FakeStore {
    values: HashMap<String, String>,
    events: Sender<Event>,
}

impl UserEnvStore for FakeStore {
    fn read(&mut self, name: &str) -> io::Result<Option<String>> {
        self.events.send(Event::Read(name.into())).unwrap();
        if name == BROKEN {
            return Err(io::Error::other("第一行\n第二行"));
        }
        Ok(self.values.get(name).cloned())
    }

    fn write(&mut self, name: &str, value: Option<&str>) -> io::Result<()> {
        let value = value.map(str::to_owned);
        self.events
            .send(Event::Write(name.into(), value.clone()))
            .unwrap();
        match value {
            Some(value) => self.values.insert(name.into(), value),
            None => self.values.remove(name),
        };
        Ok(())
    }
}

/// 后台线程每个进程只能启动一次；各用例持锁使用，互不干扰。
fn fake() -> MutexGuard<'static, Receiver<Event>> {
    static EVENTS: OnceLock<Mutex<Receiver<Event>>> = OnceLock::new();
    EVENTS
        .get_or_init(|| {
            let (events, received) = unbounded();
            let failed = events.clone();
            let store = FakeStore {
                values: HashMap::new(),
                events,
            };
            user_env::start(store, move |line| {
                failed.send(Event::Failed(line.into())).unwrap();
            })
            .unwrap();
            Mutex::new(received)
        })
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// 读写按提交顺序执行：删除哨兵变量执行到时，此前提交的都已完成。
fn drain(events: &Receiver<Event>) -> Vec<Event> {
    user_env::clear(SENTINEL);
    let mut seen = Vec::new();
    loop {
        match events.recv_timeout(WAIT).unwrap() {
            Event::Write(name, None) if name == SENTINEL => return seen,
            event => seen.push(event),
        }
    }
}

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("pikatok-user-env-{}-{name}", std::process::id()));
        for sub in ["home/.ready", "home/.marker", "config", "manual"] {
            fs::create_dir_all(path.join(sub)).unwrap();
        }
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn header(id: &str) -> String {
    format!(
        "[plugin]\napi_version = 1\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\nkind = \"agent\"\n"
    )
}

fn declaring(id: &str, root: &str, variable: &str) -> String {
    format!(
        "{}[[root]]\npath = \"{{home}}/{root}\"\n[[user_env]]\nname = \"{variable}\"\nvalue = \"1\"\nclear_prompt = \"是否关闭示例能力？\"\n",
        header(id)
    )
}

fn writer(db_path: &Path) -> WriterHandle {
    common::init_resources();
    store::spawn_writer(
        store::open(db_path).unwrap(),
        pricing::make_pricer(Arc::new(app::resources::builtin_prices().clone())),
        jiff::tz::TimeZone::UTC,
    )
    .unwrap()
}

fn save_rows(db_path: &Path, rows: Vec<(&str, bool, Vec<ExtraRoot>)>) {
    let writer = writer(db_path);
    for (id, enabled, extra_roots) in rows {
        writer
            .sender
            .send(WriteRequest::PluginState {
                id: id.into(),
                patch: PluginPatch {
                    enabled: Some(enabled),
                    approved_digest: None,
                    approved_access: None,
                    extra_roots: Some(extra_roots),
                    usage_digest: None,
                    dedup_digest: None,
                },
            })
            .unwrap();
    }
    writer.join().unwrap();
}

/// 启动用量线程再重新加载一次插件，返回两个阶段各自的读写。
fn start_and_reload(
    dir: &TestDir,
    mut builtin: Vec<(String, String)>,
    events: &Receiver<Event>,
) -> (Vec<Event>, Vec<Event>) {
    // 标记插件：重新加载前把它的根目录配置写坏，收到解析错误即表示重新加载已经处理到。
    let marker = dir.0.join("config/marker.json");
    fs::write(&marker, r#"{"dir":".marker"}"#).unwrap();
    builtin.push((
        "marker".into(),
        format!(
            "{}[[root]]\njson_file = \"{}\"\npointer = \"/dir\"\n",
            header("marker"),
            marker.to_str().unwrap().replace('\\', "/")
        ),
    ));
    // 用户插件声明变量即加载失败，不得读写。
    let user_plugin = dir.0.join("plugins/user-flag");
    fs::create_dir_all(&user_plugin).unwrap();
    fs::write(
        user_plugin.join("plugin.toml"),
        declaring("user-flag", ".ready", "EXAMPLE_USER"),
    )
    .unwrap();

    let writer = writer(&dir.0.join("pikatok.db"));
    let usage = spawn_usage(UsageConfig {
        db_path: dir.0.join("pikatok.db"),
        builtin,
        user_plugin_dir: dir.0.join("plugins"),
        env: Environment {
            persisted: None,
            home: dir.0.join("home"),
            config: None,
            data: None,
            local_data: None,
            cache: None,
            variables: Default::default(),
            platform: OperatingSystem::Windows,
        },
        sender: writer.sender.clone(),
        passive: None,
    })
    .unwrap();
    usage.ready.recv_timeout(WAIT).unwrap();
    let startup = drain(events);
    assert!(usage.errors.is_empty());
    fs::write(&marker, "{").unwrap();
    usage.control.reload_plugins().unwrap();
    usage.errors.recv_timeout(WAIT).unwrap();
    let reload = drain(events);
    usage.stop().unwrap();
    writer.join().unwrap();
    (startup, reload)
}

#[test]
fn enabled_plugins_with_a_root_set_differing_values() {
    let events = fake();
    let dir = TestDir::new("enabled");
    let manual = ExtraRoot {
        id: None,
        path: dir.0.join("manual"),
    };
    save_rows(
        &dir.0.join("pikatok.db"),
        vec![("manual-flag", true, vec![manual])],
    );
    let builtin = [
        ("broken-flag", ".ready", BROKEN),
        // 自动根目录不存在，只有手动添加的根目录
        ("manual-flag", ".absent", "EXAMPLE_MANUAL"),
        ("no-root-flag", ".absent", "EXAMPLE_NO_ROOT"),
        ("ready-flag", ".ready", "EXAMPLE_FLAG"),
    ]
    .map(|(id, root, variable)| (id.to_owned(), declaring(id, root, variable)));

    let (startup, reload) = start_and_reload(&dir, builtin.to_vec(), &events);

    let read = |name: &str| Event::Read(name.into());
    let set = |name: &str| Event::Write(name.into(), Some("1".into()));
    // 失败原因合成一行记录，之后的读写照常执行。
    let failed = || Event::Failed("读取用户环境变量 EXAMPLE_BROKEN 失败：第一行 第二行".to_owned());
    assert_eq!(
        startup,
        [
            read(BROKEN),
            failed(),
            read("EXAMPLE_MANUAL"),
            set("EXAMPLE_MANUAL"),
            read("EXAMPLE_FLAG"),
            set("EXAMPLE_FLAG"),
        ]
    );
    // 值已相同时只读不写
    assert_eq!(
        reload,
        [
            read(BROKEN),
            failed(),
            read("EXAMPLE_MANUAL"),
            read("EXAMPLE_FLAG"),
        ]
    );
}

#[test]
fn plugins_that_are_not_enabled_are_never_touched() {
    let events = fake();
    let dir = TestDir::new("disabled");
    save_rows(
        &dir.0.join("pikatok.db"),
        vec![
            ("off-flag", false, Vec::new()),
            ("user-flag", true, Vec::new()),
        ],
    );
    let builtin = vec![
        (
            "off-flag".to_owned(),
            declaring("off-flag", ".ready", "EXAMPLE_OFF"),
        ),
        (
            "failed-flag".to_owned(),
            declaring("failed-flag", ".ready", "EXAMPLE_FAILED")
                .replace("api_version = 1", "api_version = 99"),
        ),
    ];

    let (startup, reload) = start_and_reload(&dir, builtin, &events);

    assert_eq!(startup, []);
    assert_eq!(reload, []);
}

/// 手动关闭时，排在删除之后、但在删除之前读取插件状态的设置不得生效；之后读取的照常设置。
#[test]
fn an_ensure_decided_before_a_clear_does_not_override_it() {
    const RACE: &str = "EXAMPLE_RACE";
    let events = fake();
    let stale = user_env::generation();
    user_env::clear(RACE);
    user_env::ensure(RACE, "1", stale);

    assert_eq!(drain(&events), [Event::Write(RACE.into(), None)]);

    user_env::ensure(RACE, "1", user_env::generation());

    assert_eq!(
        drain(&events),
        [
            Event::Read(RACE.into()),
            Event::Write(RACE.into(), Some("1".into())),
        ]
    );
}
