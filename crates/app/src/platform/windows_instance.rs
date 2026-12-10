use std::{
    ffi::c_void,
    fs::OpenOptions,
    io,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::null_mut,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, ERROR_NO_DATA,
        ERROR_NOT_FOUND, ERROR_OPERATION_ABORTED, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED,
        GetLastError, INVALID_HANDLE_VALUE, LocalFree, SetLastError, WAIT_ABANDONED, WAIT_FAILED,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Globalization::lstrlenW,
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_INBOUND,
        SECURITY_IDENTIFICATION,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, WaitNamedPipeW},
        Threading::{
            CreateEventW, CreateMutexW, GetCurrentProcess, INFINITE, OpenProcessToken,
            ReleaseMutex, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

const STARTUP_TIMEOUT_MS: u32 = 5_000;
const RELEASE_POLL_INTERVAL: Duration = Duration::from_millis(50);

struct LocalAllocation(*mut c_void);

impl LocalAllocation {
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // SAFETY: 指针由对应的 Win32 转换函数分配，且只释放一次。
        unsafe { LocalFree(self.0) };
    }
}

pub(crate) struct Listener {
    pipe: OwnedHandle,
    pipe_name: Vec<u16>,
    sid: String,
    _mutex: OwnedHandle,
    stop: Arc<OwnedHandle>,
}

/// 结束监听线程的等待。
pub(crate) struct Stopper(Arc<OwnedHandle>);

impl Stopper {
    pub(crate) fn stop(&self) -> io::Result<()> {
        // SAFETY: 事件句柄在 Stopper 存活期间有效。
        check(unsafe { SetEvent(self.0.as_raw_handle()) })
    }
}

pub(crate) fn start() -> io::Result<Option<Listener>> {
    start_named("pikatok")
}

/// 轮询等待旧实例释放单实例互斥量，不向已存在实例转发激活；超时返回 `TimedOut`。
pub(crate) fn wait_for_release(timeout: Duration) -> io::Result<()> {
    wait_for_release_named("pikatok", timeout)
}

fn wait_for_release_named(name: &str, timeout: Duration) -> io::Result<()> {
    let sid = current_user_sid()?;
    let security = security_descriptor(&sid)?;
    let attributes = security.attributes();
    let mutex_name = wide(&format!(r"Global\{name}-{sid}"));
    let deadline = Instant::now() + timeout;
    loop {
        // SAFETY: 名称以 NUL 结尾，安全描述符在调用期间有效；不请求初始所有权。
        let (mutex, status) = unsafe {
            SetLastError(0);
            let mutex = CreateMutexW(&attributes, 0, mutex_name.as_ptr());
            (mutex, GetLastError())
        };
        if mutex.is_null() {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: 成功返回的句柄交给 OwnedHandle 在本次探测结束时关闭。
        let mutex = unsafe { OwnedHandle::from_raw_handle(mutex) };
        drop(mutex);
        if status != ERROR_ALREADY_EXISTS {
            return Ok(());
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

fn start_named(name: &str) -> io::Result<Option<Listener>> {
    let sid = current_user_sid()?;
    let security = security_descriptor(&sid)?;
    let attributes = security.attributes();
    let mutex_name = wide(&format!(r"Global\{name}-{sid}"));
    let pipe_path = format!(r"\\.\pipe\{name}-{sid}");
    let pipe_name = wide(&pipe_path);
    // SAFETY: 名称以 NUL 结尾，安全描述符在调用期间有效。
    let (mutex, status) = unsafe {
        SetLastError(0);
        let mutex = CreateMutexW(&attributes, 1, mutex_name.as_ptr());
        (mutex, GetLastError())
    };
    if mutex.is_null() {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // SAFETY: 成功返回的句柄交给 OwnedHandle 关闭。
    let mutex = unsafe { OwnedHandle::from_raw_handle(mutex) };
    if status == ERROR_ALREADY_EXISTS {
        // SAFETY: mutex 持有有效句柄，同步等待主实例建立管道。
        match unsafe { WaitForSingleObject(mutex.as_raw_handle(), STARTUP_TIMEOUT_MS) } {
            WAIT_OBJECT_0 => {}
            WAIT_ABANDONED => {
                release_mutex(&mutex)?;
                return Err(io::Error::other("主实例在初始化期间退出"));
            }
            WAIT_TIMEOUT => return Err(io::ErrorKind::TimedOut.into()),
            WAIT_FAILED => return Err(io::Error::last_os_error()),
            status => return Err(io::Error::other(format!("等待单实例互斥量失败：{status}"))),
        }
        let result = activate(&pipe_path, &pipe_name);
        release_mutex(&mutex)?;
        result?;
        return Ok(None);
    }

    let pipe = create_pipe(&pipe_name, &attributes, FILE_FLAG_FIRST_PIPE_INSTANCE);
    release_mutex(&mutex)?;
    Ok(Some(Listener {
        pipe: pipe?,
        pipe_name,
        sid,
        _mutex: mutex,
        stop: Arc::new(create_event()?),
    }))
}

/// 手动重置、初始未触发的无名事件。
fn create_event() -> io::Result<OwnedHandle> {
    // SAFETY: 创建无名事件，使用默认安全属性。
    let event = unsafe { CreateEventW(null_mut(), 1, 0, null_mut()) };
    if event.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 事件创建成功，交给 OwnedHandle 关闭。
    Ok(unsafe { OwnedHandle::from_raw_handle(event) })
}

fn create_pipe(
    name: &[u16],
    attributes: &SECURITY_ATTRIBUTES,
    flags: u32,
) -> io::Result<OwnedHandle> {
    // SAFETY: 名称以 NUL 结尾，安全属性在调用期间有效。管道只接受本地连接。
    let pipe = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_INBOUND | FILE_FLAG_OVERLAPPED | flags,
            PIPE_REJECT_REMOTE_CLIENTS,
            2,
            0,
            0,
            STARTUP_TIMEOUT_MS,
            attributes,
        )
    };
    if pipe == INVALID_HANDLE_VALUE {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: 成功返回的句柄交给 OwnedHandle 关闭。
        Ok(unsafe { OwnedHandle::from_raw_handle(pipe) })
    }
}

fn activate(path: &str, name: &[u16]) -> io::Result<()> {
    let open_pipe = || {
        OpenOptions::new()
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)
    };
    match open_pipe() {
        Ok(_) => Ok(()),
        Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
            // SAFETY: name 来自 wide，始终以 NUL 结尾。
            check(unsafe { WaitNamedPipeW(name.as_ptr(), STARTUP_TIMEOUT_MS) })?;
            open_pipe()?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

impl Listener {
    pub(crate) fn stopper(&self) -> io::Result<Stopper> {
        Ok(Stopper(Arc::clone(&self.stop)))
    }

    fn stopped(&self) -> io::Result<bool> {
        // SAFETY: 事件句柄由 Listener 持有，超时为 0 只查询状态。
        match unsafe { WaitForSingleObject(self.stop.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }

    /// 阻塞到收到唤起请求（true）或停止（false），等待期间不定时唤醒。
    pub(crate) fn wait_for_activation(&mut self) -> io::Result<bool> {
        if self.stopped()? {
            return Ok(false);
        }
        let pipe = self.pipe.as_raw_handle();
        let event = create_event()?;
        let mut operation = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        // SAFETY: pipe 以重叠方式打开，operation 与事件保持有效直到操作完成。
        if unsafe { ConnectNamedPipe(pipe, &mut operation) } == 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error().map(|code| code as u32) {
                Some(ERROR_IO_PENDING) => {
                    let handles = [self.stop.as_raw_handle(), event.as_raw_handle()];
                    // SAFETY: 两个事件句柄在等待期间有效。
                    let status =
                        unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    let mut bytes = 0;
                    if status == WAIT_OBJECT_0 + 1 {
                        // SAFETY: 操作已完成，读取其结果。
                        check(unsafe { GetOverlappedResult(pipe, &operation, &mut bytes, 0) })?;
                    } else {
                        let failure = (status != WAIT_OBJECT_0).then(io::Error::last_os_error);
                        // SAFETY: 取消后等待该操作完成，内核不会再访问 operation。
                        let cancel = check(unsafe { CancelIoEx(pipe, &operation) });
                        let completion =
                            check(unsafe { GetOverlappedResult(pipe, &operation, &mut bytes, 1) });
                        if let Err(error) = cancel
                            && error.raw_os_error() != Some(ERROR_NOT_FOUND as i32)
                        {
                            return Err(error);
                        }
                        if let Err(error) = completion
                            && error.raw_os_error() != Some(ERROR_OPERATION_ABORTED as i32)
                        {
                            return Err(error);
                        }
                        return failure.map_or(Ok(false), Err);
                    }
                }
                // 客户端可能已连接甚至已退出，连接本身就是唤起请求。
                Some(ERROR_PIPE_CONNECTED | ERROR_NO_DATA) => {}
                _ => return Err(error),
            }
        }
        if self.stopped()? {
            return Ok(false);
        }
        // 先建立新管道实例，再关闭旧句柄，保证管道名在两次请求之间始终存在。
        let security = security_descriptor(&self.sid)?;
        self.pipe = create_pipe(&self.pipe_name, &security.attributes(), 0)?;
        Ok(true)
    }
}

fn release_mutex(mutex: &OwnedHandle) -> io::Result<()> {
    // SAFETY: 成功创建或等待互斥量的当前线程持有所有权。
    check(unsafe { ReleaseMutex(mutex.as_raw_handle()) })
}

fn current_user_sid() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: 输出指针有效，只请求查询当前进程令牌。
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
    // SAFETY: 成功返回的令牌句柄交给 OwnedHandle 关闭。
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut size = 0;
    // SAFETY: 空缓冲区用于查询所需大小。
    let status =
        unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size) };
    if status == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32) {
            return Err(error);
        }
    }
    let mut buffer = vec![TOKEN_USER::default(); (size as usize).div_ceil(size_of::<TOKEN_USER>())];
    let mut sid_text = null_mut();
    // SAFETY: 缓冲区大小和对齐满足 TOKEN_USER，转换时 SID 仍位于有效缓冲区中。
    unsafe {
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        ))?;
        check(ConvertSidToStringSidW(buffer[0].User.Sid, &mut sid_text))?;
    }
    let _allocation = LocalAllocation(sid_text.cast());
    // SAFETY: 转换成功后返回以 NUL 结尾的 SID 字符串。
    let sid = unsafe { std::slice::from_raw_parts(sid_text, lstrlenW(sid_text) as usize) };
    String::from_utf16(sid).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "用户 SID 无效"))
}

fn security_descriptor(sid: &str) -> io::Result<LocalAllocation> {
    let sddl = wide(&format!("D:P(A;;GA;;;{sid})"));
    let mut descriptor = null_mut();
    // SAFETY: 输入以 NUL 结尾，输出指针有效。
    check(unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            null_mut(),
        )
    })?;
    Ok(LocalAllocation(descriptor))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn check(status: i32) -> io::Result<()> {
    if status == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_instance_windows_rejects_second_primary_and_delivers_activation() {
        let name = format!("pikatok-k08-test-{}", std::process::id());
        let mut primary = start_named(&name).unwrap().unwrap();
        for _ in 0..2 {
            assert!(start_named(&name).unwrap().is_none());
            assert!(primary.wait_for_activation().unwrap());
        }
        drop(primary);
        assert!(start_named(&name).unwrap().is_some());
    }

    #[test]
    fn single_instance_windows_wait_stops_without_activation() {
        let name = format!("pikatok-k08-stop-test-{}", std::process::id());
        let mut primary = start_named(&name).unwrap().unwrap();
        let stopper = primary.stopper().unwrap();
        crate::single_instance::tests::wait_stops(
            move || stopper.stop(),
            move || primary.wait_for_activation(),
        );
    }

    #[test]
    fn single_instance_windows_wait_for_release_succeeds_after_primary_drops() {
        let name = format!("pikatok-c09k-release-test-{}", std::process::id());
        let primary = start_named(&name).unwrap().unwrap();
        let releaser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            drop(primary);
        });
        wait_for_release_named(&name, Duration::from_secs(2)).unwrap();
        releaser.join().unwrap();
        assert!(start_named(&name).unwrap().is_some());
    }

    #[test]
    fn single_instance_windows_wait_for_release_times_out_while_primary_held() {
        let name = format!("pikatok-c09k-timeout-test-{}", std::process::id());
        let _primary = start_named(&name).unwrap().unwrap();
        let error = wait_for_release_named(&name, Duration::from_millis(80)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
