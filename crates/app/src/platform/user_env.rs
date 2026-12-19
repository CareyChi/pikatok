//! 插件声明的用户级环境变量（plugin-spec.md §3.5）。
//!
//! 读写在一个后台线程上按提交顺序执行。只有程序装配时启动过该线程才生效；
//! 未启动时（开发工具、测试）[`ensure`]、[`clear`] 与 [`report`] 什么都不做。
//!
//! 设置请求带着读取插件状态之前取得的 [`generation`]；同一变量在此之后已被 [`clear`] 时，
//! 该请求不再生效，更早读到“已启用”的请求不会覆盖用户的手动关闭。

use std::{
    collections::HashMap,
    io,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};

use crossbeam_channel::{Sender, unbounded};

use crate::logging::Logger;

/// 用户级环境变量的读写。
pub trait UserEnvStore: Send + 'static {
    /// 未设置时为 `None`。
    fn read(&mut self, name: &str) -> io::Result<Option<String>>;
    /// `value` 为 `None` 时删除该变量。
    fn write(&mut self, name: &str, value: Option<&str>) -> io::Result<()>;
}

enum Job {
    Ensure {
        name: String,
        value: String,
        generation: u64,
    },
    Clear {
        name: String,
        generation: u64,
    },
}

type Report = Arc<dyn Fn(&str) + Send + Sync>;

struct Handle {
    jobs: Sender<Job>,
    report: Report,
}

static HANDLE: OnceLock<Handle> = OnceLock::new();
/// 已提交的删除次数。
static CLEARS: AtomicU64 = AtomicU64::new(0);

/// 启动读写系统环境变量的后台线程；失败记入程序日志。仅 Windows 生效。
#[cfg(target_os = "windows")]
pub fn start_system(logger: Arc<Logger>) -> io::Result<()> {
    start(powershell::PowerShell, move |line| {
        if let Err(error) = logger.write_line(line) {
            eprintln!("写入日志失败：{error}（{line}）");
        }
    })
}

/// 启动读写系统环境变量的后台线程；失败记入程序日志。仅 Windows 生效。
#[cfg(not(target_os = "windows"))]
pub fn start_system(_logger: Arc<Logger>) -> io::Result<()> {
    Ok(())
}

/// 以指定的读写实现启动后台线程，每个进程只能启动一次。`report` 接收单行的失败原因。
pub fn start(
    mut store: impl UserEnvStore,
    report: impl Fn(&str) + Send + Sync + 'static,
) -> io::Result<()> {
    let (jobs, queue) = unbounded();
    let report: Report = Arc::new(report);
    let thread_report = Arc::clone(&report);
    thread::Builder::new()
        .name("pikatok-user-env".into())
        .spawn(move || {
            let mut cleared = HashMap::new();
            for job in queue {
                if let Err(error) = run(&mut store, &mut cleared, &job) {
                    thread_report(&single_line(&error));
                }
            }
        })?;
    HANDLE
        .set(Handle { jobs, report })
        .map_err(|_| io::Error::new(io::ErrorKind::AlreadyExists, "用户环境变量线程已经启动"))
}

/// 当前的删除代次。调用方须在读取插件状态之前取得，随 [`ensure`] 提交。
pub fn generation() -> u64 {
    CLEARS.load(Ordering::SeqCst)
}

/// 当前用户级的值与 `value` 不同时写入。`generation` 为读取插件状态之前的 [`generation`]；
/// 此后同一变量已被 [`clear`] 时忽略本次请求。
pub fn ensure(name: &str, value: &str, generation: u64) {
    submit(Job::Ensure {
        name: name.to_owned(),
        value: value.to_owned(),
        generation,
    });
}

/// 删除用户级变量。
pub fn clear(name: &str) {
    let generation = CLEARS.fetch_add(1, Ordering::SeqCst) + 1;
    submit(Job::Clear {
        name: name.to_owned(),
        generation,
    });
}

/// 把失败原因记入程序日志。
pub fn report(line: &str) {
    if let Some(handle) = HANDLE.get() {
        (handle.report)(&single_line(line));
    }
}

fn single_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

fn submit(job: Job) {
    if let Some(handle) = HANDLE.get()
        && handle.jobs.send(job).is_err()
    {
        (handle.report)("用户环境变量线程已退出");
    }
}

fn run(
    store: &mut impl UserEnvStore,
    cleared: &mut HashMap<String, u64>,
    job: &Job,
) -> Result<(), String> {
    match job {
        Job::Ensure {
            name,
            value,
            generation,
        } => {
            if cleared
                .get(name)
                .is_some_and(|cleared| generation < cleared)
            {
                return Ok(());
            }
            let current = store
                .read(name)
                .map_err(|error| format!("读取用户环境变量 {name} 失败：{error}"))?;
            if current.as_deref() == Some(value) {
                return Ok(());
            }
            store
                .write(name, Some(value))
                .map_err(|error| format!("设置用户环境变量 {name} 失败：{error}"))
        }
        Job::Clear { name, generation } => {
            cleared.insert(name.clone(), *generation);
            store
                .write(name, None)
                .map_err(|error| format!("删除用户环境变量 {name} 失败：{error}"))
        }
    }
}

#[cfg(target_os = "windows")]
mod powershell {
    use std::{
        io::{self, Read},
        os::windows::process::CommandExt,
        process::{Command, Stdio},
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    use super::UserEnvStore;

    /// 写入会向全部顶层窗口广播变更，留出余量。
    const TIMEOUT: Duration = Duration::from_secs(30);
    /// 变量名与值经子进程的环境变量传给脚本，不拼进命令文本。
    const NAME: &str = "PIKATOK_USER_ENV_NAME";
    const VALUE: &str = "PIKATOK_USER_ENV_VALUE";

    const READ: &str = "[Console]::Out.Write([string][Environment]::GetEnvironmentVariable($env:PIKATOK_USER_ENV_NAME, 'User'))";
    const SET: &str = "[Environment]::SetEnvironmentVariable($env:PIKATOK_USER_ENV_NAME, $env:PIKATOK_USER_ENV_VALUE, 'User')";
    const DELETE: &str =
        "[Environment]::SetEnvironmentVariable($env:PIKATOK_USER_ENV_NAME, $null, 'User')";

    pub struct PowerShell;

    impl UserEnvStore for PowerShell {
        fn read(&mut self, name: &str) -> io::Result<Option<String>> {
            let value = run(READ, &[(NAME, name)], TIMEOUT)?;
            // Windows 没有值为空的环境变量，空输出即未设置。
            Ok((!value.is_empty()).then_some(value))
        }

        fn write(&mut self, name: &str, value: Option<&str>) -> io::Result<()> {
            match value {
                Some(value) => run(SET, &[(NAME, name), (VALUE, value)], TIMEOUT),
                None => run(DELETE, &[(NAME, name)], TIMEOUT),
            }
            .map(drop)
        }
    }

    /// 在独立线程读完管道，子进程输出超过管道缓冲时不会阻塞。
    fn collect(mut pipe: impl Read + Send + 'static) -> JoinHandle<io::Result<Vec<u8>>> {
        thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
    }

    fn finish(reader: JoinHandle<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
        reader
            .join()
            .map_err(|_| io::Error::other("读取 PowerShell 输出的线程异常退出"))?
    }

    /// 执行脚本并返回标准输出；超时后结束子进程。
    fn run(script: &str, variables: &[(&str, &str)], timeout: Duration) -> io::Result<String> {
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n\
             [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)\n\
             {script}"
        );
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .envs(variables.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let stdout = collect(child.stdout.take().expect("标准输出已设为管道"));
        let stderr = collect(child.stderr.take().expect("标准错误已设为管道"));
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill()?;
                child.wait()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "PowerShell 执行超时",
                ));
            }
            thread::sleep(Duration::from_millis(50));
        };
        let stdout = finish(stdout)?;
        let stderr = finish(stderr)?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "PowerShell 执行失败（{status}）：{}",
                String::from_utf8_lossy(&stderr).trim()
            )));
        }
        String::from_utf8(stdout).map_err(io::Error::other)
    }

    #[cfg(test)]
    mod tests {
        use super::run;

        /// 输出远超管道缓冲时不得阻塞到超时。不读写任何环境变量。
        #[test]
        fn output_larger_than_the_pipe_buffer_is_read_completely() {
            let output = run(
                "[Console]::Out.Write('x' * 200000)",
                &[],
                std::time::Duration::from_secs(180),
            )
            .unwrap();
            assert_eq!(output.len(), 200_000);
        }
    }
}
