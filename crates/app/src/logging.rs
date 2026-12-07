use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

use jiff::{Zoned, civil::Date};

pub struct Logger {
    dir: PathBuf,
}

impl Logger {
    pub fn init(data_dir: &Path) -> io::Result<Self> {
        Self::init_on(data_dir, Zoned::now().date())
    }

    fn init_on(data_dir: &Path, today: Date) -> io::Result<Self> {
        let dir = data_dir.join("logs");
        fs::create_dir_all(&dir)?;
        cleanup_expired(&dir, today)?;
        Ok(Self { dir })
    }

    /// 调用方负责过滤令牌、密钥及请求内容，并提供单行文本。
    pub fn write_line(&self, line: &str) -> io::Result<()> {
        self.write_line_on(Zoned::now().date(), line)
    }

    fn write_line_on(&self, date: Date, line: &str) -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join(format!("{date}.log")))?;
        file.write_all(format!("{line}\n").as_bytes())
    }
}

pub fn cleanup_expired(log_dir: &Path, today: Date) -> io::Result<()> {
    for entry in fs::read_dir(log_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".log")) else {
            continue;
        };
        let Ok(date) = stem.parse::<Date>() else {
            continue;
        };
        if stem == date.to_string()
            && today.since(date).map_err(io::Error::other)?.get_days() >= 7
            && entry.file_type()?.is_file()
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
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
        let logger = Logger::init_on(dir.path(), first).unwrap();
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
    fn init_removes_logs_older_than_seven_calendar_days() {
        let dir = TempDir::new();
        let logs = dir.path().join("logs");
        fs::create_dir(&logs).unwrap();
        for name in [
            "2026-12-25.log",
            "2026-12-26.log",
            "2027-01-01.log",
            "notes.log",
        ] {
            fs::write(logs.join(name), "").unwrap();
        }
        Logger::init_on(dir.path(), date(2027, 1, 1)).unwrap();
        assert!(!logs.join("2026-12-25.log").exists());
        for name in ["2026-12-26.log", "2027-01-01.log", "notes.log"] {
            assert!(logs.join(name).is_file());
        }
    }
}
