use std::{
    fs::{self, File, OpenOptions},
    io,
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        net::UnixDatagram,
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(50);

unsafe extern "C" {
    fn geteuid() -> u32;
}

pub(crate) struct Listener {
    socket: UnixDatagram,
    path: PathBuf,
    startup_lock: File,
    stopped: Arc<AtomicBool>,
}

/// 结束监听线程的等待。
pub(crate) struct Stopper {
    stopped: Arc<AtomicBool>,
    socket: UnixDatagram,
}

impl Stopper {
    pub(crate) fn stop(&self) -> io::Result<()> {
        self.stopped.store(true, Ordering::Release);
        // 关闭读方向使阻塞中与之后的 recv 立即返回。
        self.socket.shutdown(Shutdown::Read)
    }
}

pub(crate) fn start() -> io::Result<Option<Listener>> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未设置 XDG_RUNTIME_DIR"))?;
    start_in(Path::new(&runtime_dir))
}

/// 轮询等待旧实例释放单实例套接字，不向已存在实例发送激活信号；超时返回 `TimedOut`。
pub(crate) fn wait_for_release(timeout: Duration) -> io::Result<()> {
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "未设置 XDG_RUNTIME_DIR"))?;
    wait_for_release_in(Path::new(&runtime_dir), timeout)
}

fn validate_runtime_dir(runtime_dir: &Path) -> io::Result<()> {
    if !runtime_dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "XDG_RUNTIME_DIR 必须是绝对路径",
        ));
    }
    let dir = fs::metadata(runtime_dir)?;
    // SAFETY: geteuid 无参数，返回当前进程的有效用户 ID。
    if !dir.is_dir() || dir.uid() != unsafe { geteuid() } || dir.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "XDG_RUNTIME_DIR 必须是当前用户独占的目录（0700）",
        ));
    }
    Ok(())
}

fn wait_for_release_in(runtime_dir: &Path, timeout: Duration) -> io::Result<()> {
    validate_runtime_dir(runtime_dir)?;
    let path = runtime_dir.join("pikatok.sock");
    let deadline = Instant::now() + timeout;
    loop {
        let client = UnixDatagram::unbound()?;
        match client.connect(&path) {
            Ok(()) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "等待旧进程释放单实例互斥量超时",
            ));
        }
        thread::sleep(RELEASE_POLL_INTERVAL.min(deadline - now));
    }
}

fn start_in(runtime_dir: &Path) -> io::Result<Option<Listener>> {
    validate_runtime_dir(runtime_dir)?;

    let startup_lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(runtime_dir.join("pikatok.lock"))?;
    startup_lock.lock()?;

    let path = runtime_dir.join("pikatok.sock");
    let client = UnixDatagram::unbound()?;
    match client.connect(&path) {
        Ok(()) => {
            client.set_nonblocking(true)?;
            client.send(&[1])?;
            return Ok(None);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            if !fs::symlink_metadata(&path)?.file_type().is_socket() {
                return Err(error);
            }
            fs::remove_file(&path)?;
        }
        Err(error) => return Err(error),
    }
    let socket = UnixDatagram::bind(&path)?;
    startup_lock.unlock()?;
    Ok(Some(Listener {
        socket,
        path,
        startup_lock,
        stopped: Arc::default(),
    }))
}

impl Listener {
    pub(crate) fn stopper(&self) -> io::Result<Stopper> {
        Ok(Stopper {
            stopped: Arc::clone(&self.stopped),
            socket: self.socket.try_clone()?,
        })
    }

    /// 阻塞到收到唤起请求（true）或停止（false），等待期间不定时唤醒。
    pub(crate) fn wait_for_activation(&mut self) -> io::Result<bool> {
        let mut message = [0; 2];
        let received = self.socket.recv(&mut message);
        if self.stopped.load(Ordering::Acquire) {
            return Ok(false);
        }
        match received? {
            1 if message[0] == 1 => Ok(true),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "单实例唤起请求无效",
            )),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // 与启动串行，避免退出时删除后继实例的套接字。
        if let Err(error) = self
            .startup_lock
            .lock()
            .and_then(|()| fs::remove_file(&self.path))
        {
            eprintln!("清理单实例套接字失败：{error}");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::logging::tests::TempDir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn single_instance_linux_delivers_activation_and_recovers_stale_socket() {
        let dir = TempDir::new();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("pikatok.sock");
        drop(UnixDatagram::bind(&path).unwrap());

        let mut primary = start_in(dir.path()).unwrap().unwrap();
        let client = UnixDatagram::unbound().unwrap();
        client.send_to(b"sample", &path).unwrap();
        assert_eq!(
            primary.wait_for_activation().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        for _ in 0..2 {
            assert!(start_in(dir.path()).unwrap().is_none());
            assert!(primary.wait_for_activation().unwrap());
        }
    }

    #[test]
    fn single_instance_linux_wait_stops_without_activation() {
        let dir = TempDir::new();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let mut primary = start_in(dir.path()).unwrap().unwrap();
        let stopper = primary.stopper().unwrap();
        crate::single_instance::tests::wait_stops(
            move || stopper.stop(),
            move || primary.wait_for_activation(),
        );
    }

    #[test]
    fn single_instance_linux_guard_blocks_second_primary_until_drop() {
        let dir = TempDir::new();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let primary = start_in(dir.path()).unwrap().unwrap();
        assert!(start_in(dir.path()).unwrap().is_none());
        drop(primary);
        assert!(!dir.path().join("pikatok.sock").exists());
        assert!(start_in(dir.path()).unwrap().is_some());
    }

    #[test]
    fn single_instance_linux_rejects_shared_directory_and_preserves_regular_file() {
        let dir = TempDir::new();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            matches!(start_in(dir.path()), Err(e) if e.kind() == io::ErrorKind::PermissionDenied)
        );

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("pikatok.sock");
        fs::write(&path, b"sample").unwrap();
        assert!(start_in(dir.path()).is_err());
        assert_eq!(fs::read(path).unwrap(), b"sample");
    }

    #[test]
    fn single_instance_linux_wait_for_release_succeeds_after_primary_drops() {
        let dir = TempDir::new();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let primary = start_in(dir.path()).unwrap().unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(primary);
        });
        wait_for_release_in(dir.path(), Duration::from_secs(2)).unwrap();
        releaser.join().unwrap();
        assert!(start_in(dir.path()).unwrap().is_some());
    }

    #[test]
    fn single_instance_linux_wait_for_release_times_out_while_primary_held() {
        let dir = TempDir::new();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let _primary = start_in(dir.path()).unwrap().unwrap();
        let error = wait_for_release_in(dir.path(), Duration::from_millis(80)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
