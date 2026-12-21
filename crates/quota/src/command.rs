//! 只运行已获准的固定额度命令；不启动 shell，也不传账户数据或动态参数。
use std::{
    ffi::OsStr,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use crate::{
    QuotaError,
    request::{MAX_BODY, error},
};
use model::QuotaErrorKind;

pub trait CommandRunner: Send + Sync {
    fn run(&self, spec: &plugin::QuotaCommand) -> Result<Vec<u8>, QuotaError>;
}

pub struct SystemCommand;

impl CommandRunner for SystemCommand {
    fn run(&self, spec: &plugin::QuotaCommand) -> Result<Vec<u8>, QuotaError> {
        if !spec.is_supported() {
            return Err(error(QuotaErrorKind::BadInput, "未授权的额度命令"));
        }
        let path = resolve(&spec.program, std::env::var_os("PATH").as_deref())?;
        run_bounded(&path, &spec.args, Duration::from_secs(30))
    }
}

fn failed() -> QuotaError {
    error(QuotaErrorKind::ProgramFailed, "本机额度程序未能完成")
}

fn too_large() -> QuotaError {
    error(QuotaErrorKind::BadResponse, "程序输出过大")
}

fn resolve(program: &str, path: Option<&OsStr>) -> Result<PathBuf, QuotaError> {
    let cwd = std::env::current_dir().and_then(std::fs::canonicalize).ok();
    for dir in path.into_iter().flat_map(std::env::split_paths) {
        if !dir.is_absolute()
            || cwd
                .as_ref()
                .is_some_and(|cwd| dir.canonicalize().as_ref().ok() == Some(cwd))
        {
            continue;
        }
        let exe = dir.join(program);
        #[cfg(windows)]
        let exe = if program.to_ascii_lowercase().ends_with(".exe") {
            exe
        } else {
            dir.join(format!("{program}.exe"))
        };
        if !exe.is_file() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(&exe)
                .map_err(|_| failed())?
                .permissions()
                .mode()
                & 0o111
                == 0
            {
                continue;
            }
        }
        // 不接受脚本垫片或借着文件扩展名间接启动的解释器。
        let mut header = [0u8; 4];
        std::fs::File::open(&exe)
            .and_then(|mut f| f.read_exact(&mut header))
            .map_err(|_| failed())?;
        #[cfg(windows)]
        let native = &header[..2] == b"MZ";
        #[cfg(target_os = "macos")]
        let native = matches!(
            u32::from_be_bytes(header),
            0xcafebabe
                | 0xbebafeca
                | 0xcafebabf
                | 0xbfbafeca
                | 0xfeedface
                | 0xcefaedfe
                | 0xfeedfacf
                | 0xcffaedfe
        );
        #[cfg(not(any(windows, target_os = "macos")))]
        let native = header == [0x7f, b'E', b'L', b'F'];
        return if native { Ok(exe) } else { Err(failed()) };
    }
    Err(error(QuotaErrorKind::ProgramMissing, "未找到本机额度程序"))
}

fn run_bounded(path: &Path, args: &[String], timeout: Duration) -> Result<Vec<u8>, QuotaError> {
    let deadline = Instant::now() + timeout;
    let mut cmd = Command::new(path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == ErrorKind::NotFound {
            error(QuotaErrorKind::ProgramMissing, "未找到本机额度程序")
        } else {
            failed()
        }
    })?;
    let mut stdout = child.stdout.take().expect("已将标准输出设为管道");
    let mut stderr = child.stderr.take().expect("已将标准错误设为管道");
    // 在同一线程轮询两条管道。不会被继承写端的后代阻塞，也不会遗留读取线程。
    let result = (|| {
        let mut buf = [0; 8192];
        let mut bytes = Vec::new();
        let mut diagnostic = false;
        let mut stderr_budget = 256;
        loop {
            if Instant::now() >= deadline {
                return Err(error(QuotaErrorKind::ProgramFailed, "本机额度程序超时"));
            }
            // 先观察退出，再排空已写入管道的输出；避免漏掉临退出的最后一块。
            let status = child.try_wait().map_err(|_| failed())?;
            let out_n = match read_ready(&mut stdout, &mut buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                result => result.map_err(|_| failed())?,
            };
            if bytes.len() + out_n > MAX_BODY {
                return Err(too_large());
            }
            bytes.extend_from_slice(&buf[..out_n]);
            let err_n = match read_ready(&mut stderr, &mut buf) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                result => result.map_err(|_| failed())?,
            };
            let prefix = err_n.min(stderr_budget);
            diagnostic |= buf[..prefix].iter().any(|c| !c.is_ascii_whitespace());
            stderr_budget -= prefix;
            if let Some(status) = status {
                if !status.success() {
                    return Err(if diagnostic {
                        error(
                            QuotaErrorKind::ProgramFailed,
                            "本机额度程序未能完成，已省略诊断文本",
                        )
                    } else {
                        failed()
                    });
                }
                if out_n == 0 {
                    return Ok(bytes);
                }
            }
            if out_n == 0 && err_n == 0 {
                std::thread::sleep(
                    Duration::from_millis(5)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }
    })();
    if result.is_err() {
        stop(&mut child);
    }
    result
}

/// 仅在有数据时读取本进程独占的子进程输出管道；0 表示暂时无数据或写端关闭。
#[cfg(windows)]
fn read_ready<R: std::os::windows::io::AsRawHandle + Read>(
    pipe: &mut R,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    use std::{ffi::c_void, ptr};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn PeekNamedPipe(
            handle: *mut c_void,
            buffer: *mut c_void,
            size: u32,
            read: *mut u32,
            available: *mut u32,
            left: *mut u32,
        ) -> i32;
    }
    let mut available = 0;
    // SAFETY: pipe 持有有效读句柄，输出指针寿命覆盖调用；其余参数按 Windows 接口允许传空。
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut available,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        return if err.kind() == ErrorKind::BrokenPipe {
            Ok(0)
        } else {
            Err(err)
        };
    }
    let n = buf.len().min(available as usize);
    if n == 0 {
        Ok(0)
    } else {
        pipe.read(&mut buf[..n])
    }
}

#[cfg(unix)]
fn read_ready<R: std::os::fd::AsRawFd + Read>(
    pipe: &mut R,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    use std::ffi::{c_int, c_short};
    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }
    #[cfg(target_os = "linux")]
    type Count = std::ffi::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Count = u32;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, count: Count, timeout: c_int) -> c_int;
    }
    let mut fd = PollFd {
        fd: pipe.as_raw_fd(),
        events: 1,
        revents: 0,
    }; // POLLIN
    // SAFETY: poll 的数组长度固定为 1，管道读端在整个调用中有效。零超时，不等待。
    match unsafe { poll(&mut fd, 1, 0) } {
        -1 => Err(std::io::Error::last_os_error()),
        0 => Ok(0),
        _ => pipe.read(buf),
    }
}

fn stop(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    // 使用当前测试二进制作干净的子进程；不依赖外部 CLI、真实账户或 PATH 内容。
    fn child_args(test: &str) -> Vec<String> {
        vec![
            "--exact".into(),
            format!("command::tests::{test}"),
            "--nocapture".into(),
        ]
    }

    fn invoked_as_child(name: &str) -> bool {
        let flag = child_args(name);
        std::env::args().skip(1).eq(flag)
    }

    #[test]
    fn slow_child_fixture() {
        if invoked_as_child("slow_child_fixture") {
            std::thread::sleep(Duration::from_secs(5));
        }
    }

    #[test]
    fn bytes_child_fixture() {
        // --skip 的值不是测试名，只把合成负载长度送入本次子进程。
        let args = std::env::args().collect::<Vec<_>>();
        if let Some(n) = args
            .windows(2)
            .filter(|pair| pair[0] == "--skip")
            .find_map(|pair| pair[1].strip_prefix("quota-fixture-bytes-"))
        {
            let size = n.parse::<usize>().unwrap();
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&vec![b'x'; size]).unwrap();
            stdout.flush().unwrap();
            // 避免测试框架在有效负载之后追加耗时等不定长文字。
            std::process::exit(0);
        }
    }

    #[test]
    fn stdout_limit_accepts_exact_size_and_rejects_one_more_byte() {
        let path = std::env::current_exe().unwrap();
        let output = |n| {
            let mut args = child_args("bytes_child_fixture");
            args.extend(["--skip".into(), format!("quota-fixture-bytes-{n}")]);
            run_bounded(&path, &args, Duration::from_secs(10))
        };
        // 测量当前平台测试框架实际写出的前缀，不依赖其版本、换行或显示格式。
        let header = output(0).unwrap();
        let payload_size = MAX_BODY - header.len();
        let exact = output(payload_size).unwrap();
        assert_eq!(exact.len(), MAX_BODY);
        assert_eq!(&exact[..header.len()], header);
        assert!(exact[header.len()..].iter().all(|&byte| byte == b'x'));
        assert_eq!(
            output(payload_size + 1).unwrap_err().kind,
            QuotaErrorKind::BadResponse
        );
    }

    #[test]
    fn resolver_rejects_non_native_file_header() {
        let dir = std::env::temp_dir().join(format!(
            "pikatok-quota-header-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let program = "fictional-quota";
        let file = dir.join(format!("{program}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&file, b"plain text fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let result = resolve(program, Some(dir.as_os_str()));
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(dir).unwrap();
        assert_eq!(result.unwrap_err().kind, QuotaErrorKind::ProgramFailed);
    }

    #[test]
    fn resolver_skips_absolute_current_directory() {
        let exe = std::env::current_exe().unwrap();
        let dir = exe.parent().unwrap();
        let program = exe.file_name().unwrap().to_str().unwrap();
        if invoked_as_child("resolver_skips_absolute_current_directory") {
            assert_eq!(
                resolve(program, Some(dir.as_os_str())).unwrap_err().kind,
                QuotaErrorKind::ProgramMissing
            );
        } else {
            // 同一个真二进制先作为普通 PATH 项可找到，再仅在子进程中改成当前目录。
            assert_eq!(resolve(program, Some(dir.as_os_str())).unwrap(), exe);
            let child = Command::new(&exe)
                .args(child_args("resolver_skips_absolute_current_directory"))
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(
                child.status.success(),
                "{}",
                String::from_utf8_lossy(&child.stderr)
            );
        }
    }

    #[test]
    fn actual_process_errors_and_timeout_without_shell() {
        let path = std::env::current_exe().unwrap();
        let budget = Duration::from_secs(10);
        assert!(
            !run_bounded(&path, &["--list".into()], budget)
                .unwrap()
                .is_empty()
        );
        let flag = "--fictional-quota-diagnostic-marker";
        let diagnostic = run_bounded(&path, &[flag.into()], budget).unwrap_err();
        assert_eq!(diagnostic.kind, QuotaErrorKind::ProgramFailed);
        assert_eq!(diagnostic.message, "本机额度程序未能完成，已省略诊断文本");
        assert!(
            !diagnostic
                .message
                .contains("fictional-quota-diagnostic-marker")
        );
        assert_eq!(
            run_bounded(
                &path,
                &child_args("slow_child_fixture"),
                Duration::from_millis(100)
            )
            .unwrap_err()
            .kind,
            QuotaErrorKind::ProgramFailed
        );
        assert_eq!(
            resolve("fictional-quota-binary", None).unwrap_err().kind,
            QuotaErrorKind::ProgramMissing
        );
        assert_eq!(
            resolve("fictional-quota-binary", Some(OsStr::new(".")))
                .unwrap_err()
                .kind,
            QuotaErrorKind::ProgramMissing
        );
    }
}
