use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use jiff::{Zoned, civil::Date};

use crate::settings::{DEFAULT_LOG_DAYS, DEFAULT_LOG_MAX_MB};

const BYTES_PER_MB: u64 = 1_048_576;

struct LoggerState {
    days: u32,
    max_bytes: u64,
    last_date: Date,
    total_bytes: u64,
    cleanup_threshold: u64,
    #[cfg(test)]
    cleanup_runs: usize,
}

fn next_cleanup_threshold(total_bytes: u64, max_bytes: u64) -> u64 {
    if total_bytes <= max_bytes {
        max_bytes
    } else {
        total_bytes.saturating_add(max_bytes / 10)
    }
}

pub struct Logger {
    dir: PathBuf,
    state: Mutex<LoggerState>,
}

impl Logger {
    pub fn init(data_dir: &Path) -> io::Result<Self> {
        Self::init_with_limits(data_dir, DEFAULT_LOG_DAYS, DEFAULT_LOG_MAX_MB)
    }

    pub fn init_with_limits(data_dir: &Path, days: u32, max_mb: u32) -> io::Result<Self> {
        Self::init_on_with_bytes(
            data_dir,
            Zoned::now().date(),
            days,
            u64::from(max_mb) * BYTES_PER_MB,
        )
    }

    fn init_on_with_bytes(
        data_dir: &Path,
        today: Date,
        days: u32,
        max_bytes: u64,
    ) -> io::Result<Self> {
        let dir = data_dir.join("logs");
        fs::create_dir_all(&dir)?;
        let total_bytes = cleanup_logs(&dir, today, days, max_bytes)?;
        Ok(Self {
            dir,
            state: Mutex::new(LoggerState {
                days,
                max_bytes,
                last_date: today,
                total_bytes,
                cleanup_threshold: next_cleanup_threshold(total_bytes, max_bytes),
                #[cfg(test)]
                cleanup_runs: 1,
            }),
        })
    }

    /// 更新日志保留天数与合计大小上限，并立即执行清理。
    pub fn set_limits(&self, days: u32, max_mb: u32) -> io::Result<()> {
        self.set_limits_on(Zoned::now().date(), days, u64::from(max_mb) * BYTES_PER_MB)
    }

    fn set_limits_on(&self, today: Date, days: u32, max_bytes: u64) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.days = days;
        state.max_bytes = max_bytes;
        state.last_date = today;
        state.total_bytes = cleanup_logs(&self.dir, today, state.days, state.max_bytes)?;
        state.cleanup_threshold = next_cleanup_threshold(state.total_bytes, state.max_bytes);
        #[cfg(test)]
        {
            state.cleanup_runs += 1;
        }
        Ok(())
    }

    /// 调用方负责过滤令牌、密钥及请求内容，并提供单行文本。
    pub fn write_line(&self, line: &str) -> io::Result<()> {
        self.write_line_on(Zoned::now().date(), line)
    }

    fn write_line_on(&self, date: Date, line: &str) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = format!("{line}\n");
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(format!("{date}.log")))?;
        file.write_all(entry.as_bytes())?;
        drop(file);
        state.total_bytes = state.total_bytes.saturating_add(entry.len() as u64);
        let crossed_day = date != state.last_date;
        if crossed_day {
            state.last_date = date;
        }
        if crossed_day || state.total_bytes > state.cleanup_threshold {
            state.total_bytes = cleanup_logs(&self.dir, date, state.days, state.max_bytes)?;
            state.cleanup_threshold = next_cleanup_threshold(state.total_bytes, state.max_bytes);
            #[cfg(test)]
            {
                state.cleanup_runs += 1;
            }
        }
        Ok(())
    }
}

/// 写入一条更新日志：`<本地时间 HH:MM:SS> 更新：<单行内容>`；失败按现有方式输出到标准错误。
pub fn log_update(logger: &Logger, message: &str) {
    let time = Zoned::now().strftime("%H:%M:%S");
    let single_line = collapse_single_line(message);
    if let Err(error) = logger.write_line(&format!("{time} 更新：{single_line}")) {
        eprintln!("写入应用日志失败：{error}");
    }
}

pub fn log_update_opt(logger: Option<&Logger>, message: &str) {
    if let Some(logger) = logger {
        log_update(logger, message);
    }
}

fn collapse_single_line(text: &str) -> String {
    text.split(['\r', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// 清理 `logs/` 下以日期命名的日志文件，返回清理后的合计字节数（data-model.md §3）。
fn cleanup_logs(log_dir: &Path, today: Date, days: u32, max_bytes: u64) -> io::Result<u64> {
    let max_age = i32::try_from(days).unwrap_or(i32::MAX);
    let mut kept = Vec::new();
    let mut locked_total: u64 = 0;
    for entry in fs::read_dir(log_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".log")) else {
            continue;
        };
        let Ok(date) = stem.parse::<Date>() else {
            continue;
        };
        if stem != date.to_string() {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let size = match entry.metadata() {
            Ok(meta) => meta.len(),
            Err(error) => {
                eprintln!("读取日志文件 {} 信息失败：{error}", name.to_string_lossy());
                continue;
            }
        };
        if today.since(date).map_err(io::Error::other)?.get_days() >= max_age {
            if let Err(error) = fs::remove_file(&path) {
                eprintln!("删除过期日志文件 {} 失败：{error}", name.to_string_lossy());
                locked_total = locked_total.saturating_add(size);
            }
            continue;
        }
        kept.push((date, name, path, size));
    }

    kept.sort_by_key(|(date, _, _, _)| *date);
    let mut total: u64 =
        locked_total.saturating_add(kept.iter().map(|(_, _, _, size)| *size).sum::<u64>());

    if total <= max_bytes {
        return Ok(total);
    }

    // 合计超出上限时，先从最早日期起整文件删除（保留当天文件到最后处理）。
    let mut today_entry = None;
    for (date, name, path, size) in kept {
        if date == today {
            today_entry = Some((name, path, size));
            continue;
        }
        if total > max_bytes {
            match fs::remove_file(&path) {
                Ok(()) => total = total.saturating_sub(size),
                Err(error) => {
                    eprintln!("删除日志文件 {} 失败：{error}", name.to_string_lossy());
                }
            }
        }
    }

    // 只剩当天文件仍超出上限时，按行丢弃较早内容，保留不超过上限的一半。
    if total > max_bytes
        && let Some((name, path, size)) = today_entry
    {
        match truncate_log_to_half(&path, max_bytes / 2) {
            Ok(remaining) => {
                total = total.saturating_sub(size).saturating_add(remaining);
            }
            Err(error) => {
                eprintln!("截断日志文件 {} 失败：{error}", name.to_string_lossy());
            }
        }
    }

    Ok(total)
}

fn truncate_log_to_half(path: &Path, target_bytes: u64) -> io::Result<u64> {
    let bytes = fs::read(path)?;
    let target = usize::try_from(target_bytes).unwrap_or(usize::MAX);
    if bytes.len() <= target {
        return Ok(bytes.len() as u64);
    }
    let min_drop = bytes.len() - target;
    let keep_from = bytes[min_drop - 1..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(bytes.len(), |pos| min_drop - 1 + pos + 1);
    let kept = &bytes[keep_from..];
    fs::write(path, kept)?;
    Ok(kept.len() as u64)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use jiff::civil::date;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("pikatok-k06-{}-{id}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn appends_to_daily_file_and_rotates_at_date_change() {
        let dir = TempDir::new();
        let first = date(2026, 1, 31);
        let next = date(2026, 2, 1);
        let logger = Logger::init_on_with_bytes(dir.path(), first, 7, 1024).unwrap();
        logger.write_line_on(first, "one").unwrap();
        logger.write_line_on(first, "two").unwrap();
        logger.write_line_on(next, "three").unwrap();
        assert_eq!(
            fs::read_to_string(logger.dir.join("2026-01-31.log")).unwrap(),
            "one\ntwo\n"
        );
        assert_eq!(
            fs::read_to_string(logger.dir.join("2026-02-01.log")).unwrap(),
            "three\n"
        );
    }

    #[test]
    fn init_removes_logs_older_than_configured_calendar_days_and_ignores_other_files() {
        let dir = TempDir::new();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        for name in [
            "2026-12-25.log",
            "2026-12-26.log",
            "2027-01-01.log",
            "notes.log",
            "2026-01-01.txt",
        ] {
            fs::write(logs.join(name), "keep").unwrap();
        }
        Logger::init_on_with_bytes(dir.path(), date(2027, 1, 1), 7, 1024).unwrap();
        assert!(!logs.join("2026-12-25.log").exists());
        for name in [
            "2026-12-26.log",
            "2027-01-01.log",
            "notes.log",
            "2026-01-01.txt",
        ] {
            assert!(logs.join(name).is_file(), "{name}");
        }
    }

    #[test]
    fn cleanup_deletes_oldest_files_first_when_total_exceeds_limit() {
        let dir = TempDir::new();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        fs::write(logs.join("2026-12-29.log"), "a".repeat(40)).unwrap();
        fs::write(logs.join("2026-12-30.log"), "b".repeat(40)).unwrap();
        fs::write(logs.join("2026-12-31.log"), "c".repeat(40)).unwrap();
        fs::write(logs.join("notes.log"), "z".repeat(200)).unwrap();

        let logger = Logger::init_on_with_bytes(dir.path(), date(2026, 12, 31), 7, 90).unwrap();
        assert!(!logs.join("2026-12-29.log").exists());
        assert!(logs.join("2026-12-30.log").is_file());
        assert!(logs.join("2026-12-31.log").is_file());
        assert!(logs.join("notes.log").is_file());

        // 写入跨过上限后继续删除最早的 12-30 文件。
        logger
            .write_line_on(date(2026, 12, 31), &"d".repeat(20))
            .unwrap();
        assert!(!logs.join("2026-12-30.log").exists());
        assert!(logs.join("2026-12-31.log").is_file());
    }

    #[test]
    fn truncates_today_log_by_line_to_at_most_half_when_only_today_remains() {
        let dir = TempDir::new();
        let today = date(2026, 12, 31);
        let logger = Logger::init_on_with_bytes(dir.path(), today, 7, 40).unwrap();
        for line in ["line-11111", "line-22222", "line-33333", "line-44444"] {
            logger.write_line_on(today, line).unwrap();
        }
        let content = fs::read_to_string(logger.dir.join("2026-12-31.log")).unwrap();
        assert!(content.len() <= 20, "截断后应不超过上限一半：{content:?}");
        assert_eq!(content, "line-44444\n");
    }

    #[test]
    fn set_limits_cleans_immediately_by_days_and_size() {
        let dir = TempDir::new();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        fs::write(logs.join("2026-12-28.log"), "old-1\n").unwrap();
        fs::write(logs.join("2026-12-30.log"), "old-2\n").unwrap();
        fs::write(logs.join("2026-12-31.log"), "line-a\nline-b\nline-c\n").unwrap();
        fs::write(logs.join("other.log"), "keep-me\n").unwrap();

        let today = date(2026, 12, 31);
        let logger = Logger::init_on_with_bytes(dir.path(), today, 7, 1024).unwrap();
        assert!(logs.join("2026-12-28.log").is_file());

        logger.set_limits_on(today, 3, 1024).unwrap();
        assert!(!logs.join("2026-12-28.log").exists());
        assert!(logs.join("2026-12-30.log").is_file());
        assert!(logs.join("2026-12-31.log").is_file());

        logger.set_limits_on(today, 3, 20).unwrap();
        assert!(!logs.join("2026-12-30.log").exists());
        let content = fs::read_to_string(logs.join("2026-12-31.log")).unwrap();
        assert!(content.len() <= 10, "{content:?}");
        assert_eq!(content, "line-c\n");
        assert_eq!(
            fs::read_to_string(logs.join("other.log")).unwrap(),
            "keep-me\n"
        );
    }

    #[test]
    fn write_across_date_triggers_day_cleanup() {
        let dir = TempDir::new();
        let logger = Logger::init_on_with_bytes(dir.path(), date(2026, 12, 30), 1, 1024).unwrap();
        logger.write_line_on(date(2026, 12, 30), "day-1").unwrap();
        assert!(logger.dir.join("2026-12-30.log").is_file());
        logger.write_line_on(date(2026, 12, 31), "day-2").unwrap();
        assert!(!logger.dir.join("2026-12-30.log").exists());
        assert_eq!(
            fs::read_to_string(logger.dir.join("2026-12-31.log")).unwrap(),
            "day-2\n"
        );
    }

    #[test]
    fn log_update_writes_timestamped_single_line() {
        let dir = TempDir::new();
        let logger = Logger::init(dir.path()).unwrap();
        log_update(&logger, "检查失败：\n第一行\r\n第二行");
        let path = logger.dir.join(format!("{}.log", Zoned::now().date()));
        let content = fs::read_to_string(path).unwrap();
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].contains(" 更新：检查失败： 第一行 第二行"),
            "{}",
            lines[0]
        );
        assert_eq!(lines[0].as_bytes()[2], b':');
        assert_eq!(lines[0].as_bytes()[5], b':');
    }

    #[cfg(windows)]
    #[test]
    fn locked_file_is_skipped_while_other_logs_are_cleaned_and_init_succeeds() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = TempDir::new();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        let locked_path = logs.join("2026-12-20.log");
        let removable_path = logs.join("2026-12-21.log");
        let today_path = logs.join("2026-12-31.log");
        fs::write(&locked_path, "locked-content").unwrap();
        fs::write(&removable_path, "removable-content").unwrap();
        fs::write(&today_path, "today\n").unwrap();

        // 以不共享删除的方式打开文件，模拟被其他程序占用。
        let _guard = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_path)
            .unwrap();

        let logger = Logger::init_on_with_bytes(dir.path(), date(2026, 12, 31), 7, 1024).unwrap();
        assert!(locked_path.is_file(), "被占用的旧日志应被跳过并保留");
        assert!(!removable_path.exists(), "其余过期日志应正常删除");
        assert!(today_path.is_file());
        let expected_total = "locked-content".len() as u64 + "today\n".len() as u64;
        assert_eq!(logger.state.lock().unwrap().total_bytes, expected_total);
    }

    #[test]
    fn still_over_limit_does_not_rescan_on_every_write() {
        let dir = TempDir::new();
        let today = date(2026, 12, 31);
        let next_day = date(2027, 1, 1);
        let logger = Logger::init_on_with_bytes(dir.path(), today, 7, 100).unwrap();

        // 模拟上次清理后合计仍超出上限（120 > 100），下次阈值应为 120 + 100 / 10 = 130。
        {
            let mut state = logger.state.lock().unwrap();
            state.total_bytes = 120;
            state.cleanup_threshold = next_cleanup_threshold(120, 100);
            assert_eq!(state.cleanup_runs, 1);
        }

        // 写入 5 字节（125 <= 130）与再写入 5 字节（130 <= 130）均不触发重新扫描。
        logger.write_line_on(today, "1234").unwrap();
        assert_eq!(logger.state.lock().unwrap().cleanup_runs, 1);
        logger.write_line_on(today, "5678").unwrap();
        assert_eq!(logger.state.lock().unwrap().cleanup_runs, 1);

        // 再写入 2 字节（132 > 130，增加超过上限的十分之一）时触发清理。
        logger.write_line_on(today, "9").unwrap();
        assert_eq!(logger.state.lock().unwrap().cleanup_runs, 2);

        // 跨日与修改设置时均会触发清理。
        logger.write_line_on(next_day, "next").unwrap();
        assert_eq!(logger.state.lock().unwrap().cleanup_runs, 3);
        logger.set_limits_on(next_day, 7, 100).unwrap();
        assert_eq!(logger.state.lock().unwrap().cleanup_runs, 4);
    }
}
