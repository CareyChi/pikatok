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
use store::ChangeSignal;

use crate::settings::{ParseIssue, Settings, SettingsError};

type RefreshCallback = Box<dyn FnMut(&ChangeSignal) + Send>;

pub enum SettingsResult {
    Loaded(Box<Result<(Settings, Option<ParseIssue>), SettingsError>>),
    Saved(Result<(), SettingsError>),
}

enum SettingsRequest {
    Load,
    Save(Box<Settings>),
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
        let callbacks: Arc<Mutex<Vec<RefreshCallback>>> = Arc::default();
        let (settings_tx, requests) = unbounded();
        let (results, settings_results) = unbounded();
        let settings_thread = thread::Builder::new()
            .name("pikatok-settings".into())
            .spawn(move || {
                for request in requests {
                    let result = match request {
                        SettingsRequest::Load => {
                            SettingsResult::Loaded(Box::new(Settings::load(&settings_path)))
                        }
                        SettingsRequest::Save(settings) => {
                            SettingsResult::Saved(settings.save(&settings_path))
                        }
                    };
                    if results.send(result).is_err() {
                        break;
                    }
                }
            })?;
        let dispatch = Arc::clone(&callbacks);
        let signals_thread = thread::Builder::new()
            .name("pikatok-signals".into())
            .spawn(move || {
                dispatch_signals(signals, &dispatch, |task| {
                    slint::invoke_from_event_loop(task)
                })
            })?;
        Ok(Self {
            connection,
            override_error,
            callbacks,
            settings_tx,
            settings_results,
            settings_thread,
            signals_thread,
        })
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
    signals: Receiver<ChangeSignal>,
    dispatch: &Arc<Mutex<Vec<RefreshCallback>>>,
    mut invoke: impl FnMut(Box<dyn FnOnce() + Send>) -> Result<(), slint::EventLoopError>,
) -> Result<(), slint::EventLoopError> {
    for signal in signals {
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

        let result = dispatch_signals(rx, &Arc::default(), |_| {
            Err(slint::EventLoopError::EventLoopTerminated)
        });
        assert!(result.is_ok());
    }

    #[test]
    fn other_event_loop_errors_are_not_swallowed() {
        let (tx, rx) = unbounded();
        tx.send(ChangeSignal::Repriced).unwrap();
        drop(tx);

        let result = dispatch_signals(rx, &Arc::default(), |_| {
            Err(slint::EventLoopError::NoEventLoopProvider)
        });
        assert!(matches!(
            result,
            Err(slint::EventLoopError::NoEventLoopProvider)
        ));
    }
}
