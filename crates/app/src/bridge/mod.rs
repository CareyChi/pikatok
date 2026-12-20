//! 界面与后台线程共享的入口；视图负责按变更信号筛选需要刷新的内容。

pub mod main_window;
pub mod panel;
pub mod panel_quota;
pub mod plugin_icons;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use pricing::PriceError;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use store::ChangeSignal;

use crate::settings::{ParseIssue, Settings, SettingsError, WindowSettings};

type RefreshCallback = Box<dyn FnMut(&ChangeSignal) + Send>;

pub enum SettingsResult {
    Loaded(Box<Result<(Settings, Option<ParseIssue>), SettingsError>>),
    Saved(Result<(), SettingsError>),
}

enum SettingsRequest {
    Load,
    Save(Box<Settings>),
}

/// 设置线程与更新服务共享同一份写入状态。
#[derive(Clone, Debug)]
pub struct SettingsFile {
    path: PathBuf,
    handoff_geometry: Arc<Mutex<Option<WindowSettings>>>,
}

impl SettingsFile {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            handoff_geometry: Arc::default(),
        }
    }

    fn save(&self, mut settings: Settings) -> Result<(), SettingsError> {
        let handoff = self.handoff_geometry.lock().unwrap();
        if let Some(geometry) = &*handoff {
            settings.window = geometry.clone();
        }
        settings.save(&self.path)
    }

    pub(crate) fn save_handoff_geometry(
        &self,
        geometry: Option<WindowSettings>,
    ) -> Result<(), SettingsError> {
        let mut handoff = self.handoff_geometry.lock().unwrap();
        let (mut settings, _) = Settings::load(&self.path)?;
        if let Some(geometry) = geometry {
            settings.window = geometry;
        }
        settings.save(&self.path)?;
        // 已经排队的设置快照仍可保存，但不能覆盖新进程即将读到的窗口几何。
        *handoff = Some(settings.window);
        Ok(())
    }

    pub(crate) fn clear_handoff_geometry(&self) {
        *self.handoff_geometry.lock().unwrap() = None;
    }
}

/// 可克隆的设置保存句柄，供界面回调在非界面线程写入 `settings.toml`。
#[derive(Clone)]
pub struct SettingsSaver {
    tx: Sender<SettingsRequest>,
}

impl SettingsSaver {
    #[allow(clippy::result_large_err)]
    pub fn save(&self, settings: Settings) -> Result<(), crossbeam_channel::SendError<Settings>> {
        self.tx
            .send(SettingsRequest::Save(Box::new(settings)))
            .map_err(|error| match error.0 {
                SettingsRequest::Save(settings) => crossbeam_channel::SendError(*settings),
                SettingsRequest::Load => unreachable!(),
            })
    }
}

/// 连接类型由 store 的只读连接推断，避免界面层依赖数据库实现。
pub struct Bridge<C> {
    connection: C,
    scan: Arc<Mutex<Option<Arc<ingest::ScanProgress>>>>,
    pub override_error: Option<PriceError>,
    callbacks: Arc<Mutex<Vec<RefreshCallback>>>,
    settings_tx: Sender<SettingsRequest>,
    pub settings_results: Receiver<SettingsResult>,
    settings_thread: JoinHandle<()>,
    signals_thread: JoinHandle<Result<(), slint::EventLoopError>>,
}

impl<C> Bridge<C> {
    pub fn new(
        connection: C,
        settings_path: PathBuf,
        override_error: Option<PriceError>,
        signals: Receiver<ChangeSignal>,
    ) -> std::io::Result<Self> {
        Self::new_with_settings_file(
            connection,
            SettingsFile::new(settings_path),
            override_error,
            signals,
        )
    }

    pub fn new_with_settings_file(
        connection: C,
        settings_file: SettingsFile,
        override_error: Option<PriceError>,
        signals: Receiver<ChangeSignal>,
    ) -> std::io::Result<Self> {
        let callbacks: Arc<Mutex<Vec<RefreshCallback>>> = Arc::default();
        let (settings_tx, requests) = unbounded();
        let (results, settings_results) = unbounded();
        let settings_thread = thread::Builder::new()
            .name("pikatok-settings".into())
            .spawn(move || {
                for request in requests {
                    let result = match request {
                        SettingsRequest::Load => {
                            SettingsResult::Loaded(Box::new(Settings::load(&settings_file.path)))
                        }
                        SettingsRequest::Save(settings) => {
                            SettingsResult::Saved(settings_file.save(*settings))
                        }
                    };
                    if results.send(result).is_err() {
                        break;
                    }
                }
            })?;
        let dispatch = Arc::clone(&callbacks);
        let scan = Arc::<Mutex<Option<Arc<ingest::ScanProgress>>>>::default();
        let clock = Arc::clone(&scan);
        let signals_thread = thread::Builder::new()
            .name("pikatok-signals".into())
            .spawn(move || {
                dispatch_signals(
                    &signals,
                    &dispatch,
                    || {
                        clock
                            .lock()
                            .expect("扫描进度锁")
                            .as_ref()
                            .is_some_and(|p| p.importing.load(Ordering::Acquire))
                    },
                    slint::invoke_from_event_loop,
                )
            })?;
        Ok(Self {
            connection,
            scan,
            override_error,
            callbacks,
            settings_tx,
            settings_results,
            settings_thread,
            signals_thread,
        })
    }

    pub fn monitor_scan(&self, p: Arc<ingest::ScanProgress>) {
        *self.scan.lock().expect("扫描进度锁") = Some(p);
    }

    pub fn connection(&self) -> &C {
        &self.connection
    }

    pub fn on_refresh(&self, callback: impl FnMut(&ChangeSignal) + Send + 'static) {
        self.callbacks
            .lock()
            .expect("刷新回调锁已损坏")
            .push(Box::new(callback));
    }

    pub fn load_settings(&self) -> Result<(), crossbeam_channel::SendError<()>> {
        self.settings_tx
            .send(SettingsRequest::Load)
            .map_err(|_| crossbeam_channel::SendError(()))
    }

    #[allow(clippy::result_large_err)]
    pub fn save_settings(
        &self,
        settings: Settings,
    ) -> Result<(), crossbeam_channel::SendError<Settings>> {
        self.settings_saver().save(settings)
    }

    pub fn settings_saver(&self) -> SettingsSaver {
        SettingsSaver {
            tx: self.settings_tx.clone(),
        }
    }

    /// 调用前先停止写线程，使变更信号通道关闭。
    pub fn join(self) -> Result<(), Box<dyn std::error::Error>> {
        drop(self.settings_tx);
        self.settings_thread
            .join()
            .map_err(|_| std::io::Error::other("设置线程发生 panic"))?;
        self.signals_thread
            .join()
            .map_err(|_| std::io::Error::other("变更信号线程发生 panic"))??;
        Ok(())
    }
}

/// 将后台变更信号转入界面事件循环；退出阶段事件循环已结束时视为正常停止，其余错误照常返回。
fn dispatch_signals(
    signals: &Receiver<ChangeSignal>,
    dispatch: &Arc<Mutex<Vec<RefreshCallback>>>,
    importing: impl Fn() -> bool,
    mut invoke: impl FnMut(Box<dyn FnOnce() + Send>) -> Result<(), slint::EventLoopError>,
) -> Result<(), slint::EventLoopError> {
    let mut last = None::<Instant>;
    let mut deferred = false;
    loop {
        let deadline = last.map(|t| t + Duration::from_secs(1));
        let signal = if deferred && deadline.is_some_and(|d| Instant::now() >= d) {
            deferred = false;
            last = Some(Instant::now());
            ChangeSignal::RollupRebuilt
        } else if deferred {
            match signals.recv_deadline(deadline.expect("等待批次已有截止点")) {
                Ok(signal) => signal,
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => continue,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    deferred = false;
                    ChangeSignal::RollupRebuilt
                }
            }
        } else {
            match signals.recv() {
                Ok(signal) => signal,
                Err(_) => break,
            }
        };
        if matches!(
            signal,
            ChangeSignal::Usage { .. }
                | ChangeSignal::FileReset { .. }
                | ChangeSignal::SessionNamesChanged { .. }
        ) && (importing() || deferred)
        {
            if deadline.is_some_and(|d| Instant::now() < d) {
                deferred = true;
                continue;
            }
            last = Some(Instant::now());
        }
        let callbacks = Arc::clone(dispatch);
        match invoke(Box::new(move || {
            for callback in callbacks.lock().expect("刷新回调锁已损坏").iter_mut() {
                callback(&signal);
            }
        })) {
            Ok(()) => {}
            Err(slint::EventLoopError::EventLoopTerminated) => break,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_loop_terminated_ends_signal_dispatch_cleanly() {
        let (tx, rx) = unbounded();
        tx.send(ChangeSignal::Repriced).unwrap();
        tx.send(ChangeSignal::RollupRebuilt).unwrap();
        drop(tx);

        let result = dispatch_signals(
            &rx,
            &Arc::default(),
            || false,
            |_| Err(slint::EventLoopError::EventLoopTerminated),
        );
        assert!(result.is_ok());
    }

    #[test]
    fn importing_dispatches_first_and_final_changes_without_replaying_each_batch() {
        let (tx, rx) = unbounded();
        for id in ["a", "b", "c"] {
            tx.send(ChangeSignal::Usage {
                plugin_id: id.into(),
                days: Default::default(),
            })
            .unwrap();
        }
        // 混合同一批和不同插件的名称通知，不额外启动读取；末尾重建信号保证最终名称可见。
        for id in ["a", "b", "c"] {
            tx.send(ChangeSignal::SessionNamesChanged {
                plugin_id: id.into(),
            })
            .unwrap();
        }
        tx.send(ChangeSignal::FileReset {
            plugin_id: "a".into(),
            stream_id: "s".into(),
        })
        .unwrap();
        tx.send(ChangeSignal::Repriced).unwrap();
        drop(tx);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::clone(&seen);
        let callbacks: Arc<Mutex<Vec<RefreshCallback>>> =
            Arc::new(Mutex::new(vec![Box::new(move |signal| {
                output.lock().unwrap().push(match signal {
                    ChangeSignal::Usage { .. } => "first",
                    ChangeSignal::Repriced => "repriced",
                    ChangeSignal::RollupRebuilt => "final",
                    _ => "other",
                });
            })]));
        dispatch_signals(
            &rx,
            &callbacks,
            || true,
            |cb| {
                cb();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["first", "repriced", "final"]);
    }

    #[test]
    fn other_event_loop_errors_are_not_swallowed() {
        let (tx, rx) = unbounded();
        tx.send(ChangeSignal::Repriced).unwrap();
        drop(tx);

        let result = dispatch_signals(
            &rx,
            &Arc::default(),
            || false,
            |_| Err(slint::EventLoopError::NoEventLoopProvider),
        );
        assert!(matches!(
            result,
            Err(slint::EventLoopError::NoEventLoopProvider)
        ));
    }
}
