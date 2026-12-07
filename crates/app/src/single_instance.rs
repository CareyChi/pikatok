use std::io;

use crate::platform::instance;

pub enum Startup {
    Primary(SingleInstance),
    ActivatedExisting,
}

pub struct SingleInstance(instance::Listener);

/// 从其他线程结束 [`SingleInstance::wait_for_activation`]。
pub struct Stopper(instance::Stopper);

impl Stopper {
    pub fn stop(&self) -> io::Result<()> {
        self.0.stop()
    }
}

/// 取得主实例监听器，或通知当前主实例后返回。
pub fn start() -> io::Result<Startup> {
    Ok(match instance::start()? {
        Some(listener) => Startup::Primary(SingleInstance(listener)),
        None => Startup::ActivatedExisting,
    })
}

impl SingleInstance {
    /// 在把监听器交给等待线程前取得停止句柄。
    pub fn stopper(&self) -> io::Result<Stopper> {
        self.0.stopper().map(Stopper)
    }

    /// 阻塞等待一次唤起请求，在调用线程执行回调。停止后返回 false。
    pub fn wait_for_activation(&mut self, on_activation: impl FnOnce()) -> io::Result<bool> {
        let activated = self.0.wait_for_activation()?;
        if activated {
            on_activation();
        }
        Ok(activated)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{thread, time::Duration};

    pub(crate) fn wait_stops(
        stop: impl FnOnce() -> io::Result<()>,
        wait: impl FnOnce() -> io::Result<bool> + Send + 'static,
    ) {
        let (started, starting) = crossbeam_channel::bounded(1);
        let (done, finishing) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            started.send(()).unwrap();
            done.send(wait()).unwrap();
        });
        starting.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(
            finishing.recv_timeout(Duration::from_millis(150)),
            Err(crossbeam_channel::RecvTimeoutError::Timeout)
        ));
        stop().unwrap();
        assert!(
            !finishing
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap()
        );
        worker.join().unwrap();
    }
}
