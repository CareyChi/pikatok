//! 注册阶段及后台安装检测。只探测清单声明的安装标志，不读取或启动客户端。
use super::{UsageError, load_plugin_registry};
use crossbeam_channel::{Sender, after, select_biased, unbounded};
use model::WriteRequest;
use plugin::{
    Detect, Environment, LoadedPlugin, OperatingSystem, PluginSource, PluginStateRow,
    expand_template,
};
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Observation {
    Present,
    Absent,
    Unknown,
}

#[derive(Default)]
struct Inventory {
    search: Vec<PathBuf>,
    extensions: Vec<String>,
    desktop: Vec<PathBuf>,
    windows_apps: Vec<String>,
    path_incomplete: bool,
    apps_incomplete: bool,
}

impl Inventory {
    fn current(env: &Environment) -> Self {
        let mut snapshot = Self {
            search: std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths)
                .filter(|p| p.is_absolute())
                .collect(),
            extensions: std::env::var("PATHEXT")
                .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
                .split(';')
                .filter(|ext| ext.starts_with('.') && !ext.contains(['/', '\\']))
                .map(str::to_owned)
                .collect(),
            ..Self::default()
        };
        #[cfg(windows)]
        windows::refresh(&mut snapshot);
        if matches!(env.platform, OperatingSystem::Linux) {
            if let Some(data) = &env.data {
                snapshot.desktop.push(data.join("applications"));
            }
            let roots = std::env::var_os("XDG_DATA_DIRS")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
            snapshot.desktop.extend(
                std::env::split_paths(&roots)
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join("applications")),
            );
        }
        snapshot
    }

    fn observe(&self, d: &Detect, env: &Environment) -> Observation {
        let windows = matches!(env.platform, OperatingSystem::Windows);
        let mut incomplete = !d.commands.is_empty() && self.path_incomplete
            || windows && !d.windows_apps.is_empty() && self.apps_incomplete;
        if windows
            && d.windows_apps
                .iter()
                .any(|pat| self.windows_apps.iter().any(|name| app_matches(pat, name)))
        {
            return Observation::Present;
        }
        let mut found = |result| match result {
            Observation::Present => true,
            Observation::Absent => false,
            Observation::Unknown => {
                incomplete = true;
                false
            }
        };
        for name in &d.commands {
            for dir in &self.search {
                if windows {
                    if self.extensions.iter().any(|ext| {
                        let path = if name
                            .to_ascii_lowercase()
                            .ends_with(&ext.to_ascii_lowercase())
                        {
                            dir.join(name)
                        } else {
                            dir.join(format!("{name}{ext}"))
                        };
                        found(marker(&path, false))
                    }) {
                        return Observation::Present;
                    }
                } else if found(marker(&dir.join(name), true)) {
                    return Observation::Present;
                }
            }
        }
        for template in &d.paths {
            let result = match expand_template(template, env) {
                Ok(Some(path)) => marker(&path, false),
                Ok(None) => Observation::Absent, // 平台上未设置的可选路径变量。
                Err(_) => Observation::Unknown,
            };
            if found(result) {
                return Observation::Present;
            }
        }
        if matches!(env.platform, OperatingSystem::Linux)
            && self.desktop.iter().any(|dir| {
                d.linux_desktop
                    .iter()
                    .any(|name| found(marker(&dir.join(name), false)))
            })
        {
            return Observation::Present;
        }
        if incomplete {
            Observation::Unknown
        } else {
            Observation::Absent
        }
    }
}

fn marker(path: &Path, executable: bool) -> Observation {
    match fs::metadata(path) {
        Ok(m) => {
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::PermissionsExt;
                !executable || m.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let executable = {
                let _ = executable;
                true
            };
            if m.is_file() && executable {
                Observation::Present
            } else {
                Observation::Absent
            }
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Observation::Absent
        }
        Err(_) => Observation::Unknown,
    }
}

fn app_matches(pattern: &str, value: &str) -> bool {
    let value = value.to_lowercase();
    let pattern = pattern.to_lowercase();
    pattern
        .strip_suffix('*')
        .map_or(value == pattern, |prefix| value.starts_with(prefix))
}

#[derive(Debug)]
struct Probe {
    decl: Detect,
    last: Option<bool>,
    missed_once: bool,
}

impl Probe {
    /// 每次调用均来自独立的检测周期；不确定会中断连续未命中。
    fn changed(&mut self, observation: Observation) -> Option<bool> {
        let confirm = match observation {
            Observation::Absent if !self.missed_once && self.last != Some(false) => {
                self.missed_once = true;
                return None;
            }
            Observation::Absent => Some(false),
            Observation::Present => Some(true),
            Observation::Unknown => None,
        };
        self.missed_once = false;
        let value = confirm?;
        if self.last == Some(value) {
            return None;
        }
        self.last = Some(value);
        Some(value)
    }
}

type Probes = BTreeMap<String, Probe>;

/// 启动时的一次采样，只在本进程内传给后续轮询；退出即丢弃未确认的缺失。
#[derive(Default, Debug)]
pub struct InstallationBaseline(Probes);

pub fn initialize_installations(
    db: &store::Connection,
    db_path: &Path,
    manifests: &[(&str, &str)],
    user_dir: &Path,
    env: &Environment,
) -> Result<InstallationBaseline, UsageError> {
    let (plugins, rows) = load_plugin_registry(db_path, manifests, user_dir)?;
    let inventory = Inventory::current(env);
    let mut baseline = InstallationBaseline(probes(&plugins, &rows));
    let tx = db
        .unchecked_transaction()
        .map_err(store::StoreError::from)?;
    for plugin in plugins.iter().filter(|p| p.authorized()) {
        if let Some(probe) = baseline.0.get_mut(&plugin.id) {
            if let Some(found) = probe.changed(inventory.observe(&probe.decl, env)) {
                store::register_plugin(&tx, &plugin.id, Some(found))?;
            }
        } else if plugin.source == PluginSource::Builtin && !rows.iter().any(|r| r.id == plugin.id)
        {
            store::register_plugin(&tx, &plugin.id, None)?;
        }
    }
    tx.commit().map_err(store::StoreError::from)?;
    Ok(baseline)
}

fn probes(plugins: &[LoadedPlugin], rows: &[PluginStateRow]) -> Probes {
    plugins
        .iter()
        .filter(|p| p.authorized())
        .filter_map(|p| {
            Some((
                p.id.clone(),
                Probe {
                    decl: p.manifest.as_ref()?.detect.clone()?,
                    last: rows
                        .iter()
                        .find(|r| r.id == p.id)
                        .and_then(|r| r.last_detected),
                    missed_once: false,
                },
            ))
        })
        .collect()
}

fn replace_probes(probes: &mut Probes, mut latest: Probes) {
    for (id, probe) in &mut latest {
        if let Some(previous) = probes.remove(id)
            && previous.decl == probe.decl
        {
            // 写线程确认可能仍在路上；检测结果只由本线程更新。重载不是一次独立采样。
            *probe = previous;
        }
    }
    *probes = latest;
}

/// 接收最新授权清单；只有定时到期才计为下一轮，关闭通道立即退出。
pub(super) struct Monitor {
    updates: Option<Sender<Probes>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Monitor {
    pub(super) fn start(
        env: Environment,
        writer: Sender<WriteRequest>,
        plugins: &[LoadedPlugin],
        rows: &[PluginStateRow],
        mut baseline: InstallationBaseline,
    ) -> Result<Self, UsageError> {
        replace_probes(&mut baseline.0, probes(plugins, rows));
        Self::start_every(env, writer, baseline.0, Duration::from_secs(30))
    }

    fn start_every(
        env: Environment,
        writer: Sender<WriteRequest>,
        mut probes: Probes,
        interval: Duration,
    ) -> Result<Self, UsageError> {
        let (tx, updates) = unbounded::<Probes>();
        let worker = thread::Builder::new().name("pikatok-installations".into()).spawn(move || {
            let mut timer = after(interval);
            loop {
                select_biased! {
                    recv(updates) -> next => match next {
                        Ok(next) => replace_probes(&mut probes, next),
                        Err(_) => break,
                    },
                    recv(timer) -> _ => {
                        if !probes.is_empty() {
                            let inventory = Inventory::current(&env);
                            for (id, probe) in &mut probes {
                                if let Some(found) = probe.changed(inventory.observe(&probe.decl, &env))
                                    && writer.send(WriteRequest::PluginRegistered { id:id.clone(), installed:Some(found) }).is_err() {
                                    return;
                                }
                            }
                        }
                        timer = after(interval);
                    },
                }
            }
        }).map_err(UsageError::Spawn)?;
        Ok(Self {
            updates: Some(tx),
            worker: Some(worker),
        })
    }

    pub(super) fn reload(
        &self,
        plugins: &[LoadedPlugin],
        rows: &[PluginStateRow],
    ) -> Result<(), UsageError> {
        self.updates
            .as_ref()
            .unwrap()
            .send(probes(plugins, rows))
            .map_err(|_| UsageError::Closed)
    }
}
impl Drop for Monitor {
    fn drop(&mut self) {
        self.updates.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests {
    use super::*;
    use plugin::PluginStatus;
    #[test]
    fn startup_and_background_observe_install_uninstall_reinstall_without_executing_client() {
        let temp = crate::logging::tests::TempDir::new();
        let home = temp.path();
        let fixture = r#"[plugin]
api_version=1
id="example"
name="Example"
version="1.0.0"
kind="agent"
[detect]
paths=["{home}/program.marker"]
"#;
        let builtin = [("example", fixture)];
        let user_dir = home.join("plugins");
        let path = home.join("fixture.db");
        let db = store::open(&path).unwrap();
        let mut env = Environment::current().unwrap();
        env.home = home.to_owned();
        let baseline = initialize_installations(&db, &path, &builtin, &user_dir, &env).unwrap();
        let (plugins, rows) = load_plugin_registry(&path, &builtin, &user_dir).unwrap();
        assert_eq!(plugins[0].status, PluginStatus::Disabled);
        assert!(rows.is_empty(), "启动仅一次缺失，不落库");
        let writer = store::spawn_writer(
            db,
            pricing::make_pricer(std::sync::Arc::new(pricing::PriceTable { models: vec![] })),
            jiff::tz::TimeZone::UTC,
        )
        .unwrap();
        // 全新库的汇总时区尚未记录，写线程先重建汇总再处理插件事件。
        assert!(matches!(
            writer.signals.recv_timeout(Duration::from_secs(4)),
            Ok(store::ChangeSignal::RollupRebuilt)
        ));
        let monitor = Monitor::start_every(
            env,
            writer.sender.clone(),
            baseline.0,
            Duration::from_millis(25),
        )
        .unwrap();
        let verify = |enabled, installed| {
            assert!(
                matches!(writer.signals.recv_timeout(Duration::from_secs(4)),Ok(store::ChangeSignal::PluginChanged {id}) if id=="example")
            );
            let (plugins, rows) = load_plugin_registry(&path, &builtin, &user_dir).unwrap();
            assert_eq!(plugins[0].status == PluginStatus::Enabled, enabled);
            assert_eq!(rows[0].last_detected, Some(installed));
        };
        verify(false, false);
        let marker = home.join("program.marker");
        std::fs::write(&marker, []).unwrap();
        verify(true, true);
        writer
            .sender
            .send(WriteRequest::PluginState {
                id: "example".into(),
                patch: model::PluginPatch {
                    enabled: Some(false),
                    approved_digest: None,
                    approved_access: None,
                    extra_roots: None,
                    usage_digest: None,
                    dedup_digest: None,
                },
            })
            .unwrap();
        verify(false, true);
        std::fs::remove_file(&marker).unwrap();
        verify(false, false);
        std::fs::write(marker, []).unwrap();
        verify(true, true);
        assert!(
            writer
                .signals
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );
        drop(monitor);
        writer.join().unwrap();
    }

    #[test]
    fn missing_registry_source_does_not_reverse_manual_choice_but_confirmed_reinstall_does() {
        // 虚构 Windows 卸载项快照；实际的采样、确认状态机及 SQLite 注册转换。
        let temp = crate::logging::tests::TempDir::new();
        let db = store::open(temp.path().join("probe.db")).unwrap();
        let mut env = Environment::current().unwrap();
        env.platform = OperatingSystem::Windows;
        let mut probe = Probe {
            decl: Detect {
                commands: vec![],
                paths: vec![],
                windows_apps: vec!["Example App*".into()],
                linux_desktop: vec![],
            },
            last: None,
            missed_once: false,
        };
        let present = Inventory {
            windows_apps: vec!["Example App 1.0".into()],
            apps_incomplete: true,
            ..Default::default()
        };
        let unreadable = Inventory {
            apps_incomplete: true,
            ..Default::default()
        };
        let absent = Inventory::default();
        let run = |probe: &mut Probe, inv: &Inventory| {
            if let Some(value) = probe.changed(inv.observe(&probe.decl, &env)) {
                store::register_plugin(&db, "example", Some(value)).unwrap();
            }
            db.query_row(
                "SELECT enabled,last_detected FROM plugins WHERE id='example'",
                [],
                |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?)),
            )
            .unwrap()
        };
        assert_eq!(run(&mut probe, &present), (true, true));
        db.execute(
            "UPDATE plugins SET enabled=0, enabled_origin='user' WHERE id='example'",
            [],
        )
        .unwrap();
        let before = db.total_changes();
        for inv in [
            &unreadable,
            &present,
            &absent,
            &present,
            &absent,
            &unreadable,
            &absent,
        ] {
            assert_eq!(run(&mut probe, inv), (false, true));
        }
        assert_eq!(db.total_changes(), before);
        assert_eq!(run(&mut probe, &absent), (false, false));
        assert_eq!(run(&mut probe, &present), (true, true));
    }

    #[test]
    fn a_reload_or_restart_cannot_confirm_a_single_missing_sample() {
        let temp = crate::logging::tests::TempDir::new();
        let dir = temp.path();
        let db_path = dir.join("example.db");
        let db = store::open(&db_path).unwrap();
        let mut env = Environment::current().unwrap();
        env.home = dir.to_owned();
        let list = [(
            "example",
            "[plugin]\napi_version=1\nid='example'\nname='Example'\nkind='agent'\nversion='1.0.0'\n[detect]\npaths=['{home}/payload']",
        )];
        let user = dir.join("plugins");
        let marker = dir.join("payload");
        std::fs::write(&marker, []).unwrap();
        initialize_installations(&db, &db_path, &list, &user, &env).unwrap();
        std::fs::remove_file(&marker).unwrap();
        let value = || {
            db.query_row(
                "SELECT last_detected FROM plugins WHERE id='example'",
                [],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
        };
        let mut start = initialize_installations(&db, &db_path, &list, &user, &env).unwrap();
        let (plug, rows) = load_plugin_registry(&db_path, &list, &user).unwrap();
        for _ in 0..4 {
            replace_probes(&mut start.0, probes(&plug, &rows));
        }
        assert!(value());
        drop(start);
        drop(initialize_installations(&db, &db_path, &list, &user, &env).unwrap());
        assert!(value(), "两次进程启动之间不共享未确认的缺失");
    }

    #[test]
    fn marker_requires_payload_instead_of_empty_directory_or_leftover_data() {
        let temp = crate::logging::tests::TempDir::new();
        let home = temp.path();
        let mut env = Environment::current().unwrap();
        env.home = home.into();
        env.platform = OperatingSystem::Windows;
        let mut d = Detect {
            commands: vec!["app".into()],
            paths: vec!["{home}/bundle".into(), "{home}/bundle/bin/feature".into()],
            windows_apps: vec!["App Name *".into(), "Vendor.App_*".into()],
            linux_desktop: vec!["example.desktop".into()],
        };
        let mut inv = Inventory {
            search: vec![home.into()],
            extensions: vec![".CMD".into()],
            ..Default::default()
        };
        std::fs::create_dir(home.join("bundle")).unwrap();
        assert_eq!(inv.observe(&d, &env), Observation::Absent);
        std::fs::write(home.join("bundle/leftover.log"), []).unwrap();
        std::fs::write(home.join("bundle/settings.json"), []).unwrap();
        assert_eq!(inv.observe(&d, &env), Observation::Absent);
        std::fs::create_dir(home.join("bundle/bin")).unwrap();
        std::fs::write(home.join("bundle/bin/feature"), []).unwrap();
        inv.path_incomplete = true;
        assert_eq!(inv.observe(&d, &env), Observation::Present);
        std::fs::remove_file(home.join("bundle/bin/feature")).unwrap();
        assert_eq!(inv.observe(&d, &env), Observation::Unknown);
        inv.path_incomplete = false;
        std::fs::write(home.join("app.CMD"), []).unwrap();
        assert_eq!(inv.observe(&d, &env), Observation::Present);
        std::fs::remove_file(home.join("app.CMD")).unwrap();
        for name in ["App Name 2.0", "Vendor.App_1_x64"] {
            inv.windows_apps = vec![name.into()];
            assert_eq!(inv.observe(&d, &env), Observation::Present);
        }
        inv.windows_apps = vec!["App NameX".into()];
        inv.apps_incomplete = true;
        assert_eq!(inv.observe(&d, &env), Observation::Unknown);
        d.windows_apps.clear();
        assert_eq!(
            inv.observe(&d, &env),
            Observation::Absent,
            "未声明此来源，不受其错误影响"
        );
        env.platform = OperatingSystem::Linux;
        inv.desktop.push(home.into());
        std::fs::write(home.join("example.desktop"), []).unwrap();
        assert_eq!(inv.observe(&d, &env), Observation::Present);
    }
}
