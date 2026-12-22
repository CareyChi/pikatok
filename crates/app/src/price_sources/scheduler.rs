//! 定价获取的单线程调度，与应用版本检查使用不同的时钟。

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};

use super::{FetchReport, refresh};
use crate::settings::Settings;

struct Shared {
    minutes: AtomicU64,
    manual: AtomicBool,
    stopped: AtomicBool,
}

/// 所有设置变动和按钮只唤醒一个工作线程，不并发抓取或排队重复手动刷新。
#[derive(Clone)]
pub struct RefreshControl {
    shared: Arc<Shared>,
    wake: Sender<()>,
}

impl RefreshControl {
    pub fn fetch_now(&self) {
        self.shared.manual.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }

    /// 保存有效设置后调用；未改变间隔不会打断计时或触发获取。
    pub fn set_refresh_minutes(&self, minutes: u64) {
        if matches!(minutes, 5 | 10 | 30 | 60)
            && self.shared.minutes.swap(minutes, Ordering::AcqRel) != minutes
        {
            let _ = self.wake.try_send(());
        }
    }
}

pub struct SourceService {
    pub control: RefreshControl,
    thread: Option<JoinHandle<()>>,
}

impl SourceService {
    pub fn spawn(
        dir: PathBuf,
        db: PathBuf,
        announce: impl Fn() + Send + 'static,
        notify: impl Fn(FetchReport) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (settings, _) =
            Settings::load(&dir.join("settings.toml")).map_err(std::io::Error::other)?;
        let (control, rx) = channel(settings.pricing.refresh_minutes);
        let shared = Arc::clone(&control.shared);
        let thread = std::thread::Builder::new()
            .name("pikatok-public-prices".into())
            .spawn(move || {
                let mut last_fetch = None;
                while !shared.stopped.load(Ordering::Acquire) {
                    let now = Instant::now();
                    let wait = wait_time(&shared, last_fetch, now);
                    if !wait.is_zero() {
                        if matches!(rx.recv_timeout(wait), Err(RecvTimeoutError::Disconnected)) {
                            break;
                        }
                        continue;
                    }
                    last_fetch = Some(now);
                    announce();
                    let report = refresh(&dir, &db, || shared.stopped.load(Ordering::Acquire));
                    if !shared.stopped.load(Ordering::Acquire) {
                        notify(report);
                    }
                }
            })?;
        Ok(Self {
            control,
            thread: Some(thread),
        })
    }
}

fn channel(minutes: u64) -> (RefreshControl, Receiver<()>) {
    let (wake, rx) = bounded(1);
    let shared = Arc::new(Shared {
        minutes: AtomicU64::new(minutes),
        manual: AtomicBool::new(false),
        stopped: AtomicBool::new(false),
    });
    (RefreshControl { shared, wake }, rx)
}

fn wait_time(shared: &Shared, last_fetch: Option<Instant>, now: Instant) -> Duration {
    if shared.manual.swap(false, Ordering::AcqRel) {
        return Duration::ZERO;
    }
    let interval = Duration::from_secs(shared.minutes.load(Ordering::Acquire) * 60);
    last_fetch.map_or(Duration::ZERO, |last| {
        interval.saturating_sub(now.saturating_duration_since(last))
    })
}

impl Drop for SourceService {
    fn drop(&mut self) {
        self.control.shared.stopped.store(true, Ordering::Release);
        let _ = self.control.wake.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn price_sources_all_intervals_apply_from_last_fetch_not_settings_edit() {
        let (control, wake) = channel(30);
        let last = Instant::now();
        let after_four = last + Duration::from_secs(240);
        assert!(wait_time(&control.shared, None, last).is_zero()); // 启动立即获取
        for minutes in [5, 10, 30, 60] {
            control.set_refresh_minutes(minutes);
            assert!(wake.try_recv().is_ok());
            assert_eq!(
                wait_time(&control.shared, Some(last), after_four),
                Duration::from_secs(minutes * 60 - 240)
            );
        }
        control.set_refresh_minutes(60);
        assert!(wake.try_recv().is_err()); // 无关设置变更不重置计划
        let after_ten = last + Duration::from_secs(600);
        control.set_refresh_minutes(5);
        assert!(wake.try_recv().is_ok());
        assert!(wait_time(&control.shared, Some(last), after_ten).is_zero()); // 缩短后已逾期
        assert_eq!(
            wait_time(&control.shared, Some(after_ten), after_ten),
            Duration::from_secs(300)
        );
    }

    #[test]
    fn price_sources_manual_and_settings_wake_do_not_overwrite_each_other() {
        let (control, wake) = channel(30);
        let last = Instant::now();
        control.set_refresh_minutes(10);
        control.fetch_now();
        control.fetch_now();
        assert!(wake.try_recv().is_ok());
        assert!(wake.try_recv().is_err());
        assert!(wait_time(&control.shared, Some(last), last).is_zero());
        assert_eq!(
            wait_time(&control.shared, Some(last), last),
            Duration::from_secs(600)
        );
    }
}
