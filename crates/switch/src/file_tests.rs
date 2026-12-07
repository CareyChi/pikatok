use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use jiff::Timestamp;
use model::SwitchLogEntry;

use super::{detect_external_change, read_config, replace_file, write_config};
use crate::{SwitchError, Target};

pub(crate) struct TestDir(pub(crate) PathBuf);

impl TestDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-switch-{}-{}-{}",
            std::process::id(),
            Timestamp::now().as_nanosecond(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn config(&self) -> PathBuf {
        self.0.join("client").join("config.example")
    }

    fn with_config(content: &str) -> Self {
        let dir = Self::new();
        fs::create_dir(dir.0.join("client")).unwrap();
        fs::write(dir.config(), content).unwrap();
        dir
    }

    pub(crate) fn data(&self) -> PathBuf {
        self.0.join("data")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

pub(crate) fn at(second: i64) -> Timestamp {
    Timestamp::from_second(1_800_000_000 + second).unwrap()
}

pub(crate) fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn write(dir: &TestDir, content: &str, second: i64) -> Result<String, SwitchError> {
    let file = read_config(&dir.config()).unwrap();
    write_config(
        &file,
        content.as_bytes(),
        &dir.data(),
        Target::Codex,
        at(second),
    )
}

/// 原文件内容未变，目录里没有残留的临时文件。
fn assert_untouched(dir: &TestDir, content: &str) {
    assert_eq!(fs::read_to_string(dir.config()).unwrap(), content);
    assert_eq!(names(&dir.0.join("client")), ["config.example"]);
}

#[test]
fn digest_mismatch_yields_an_external_change_entry() {
    let dir = TestDir::with_config("abc");
    let file = read_config(&dir.config()).unwrap();
    assert_eq!(
        file.digest(),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let last = SwitchLogEntry {
        target: "codex".into(),
        profile_id: Some(7),
        ts: at(0),
        hash_before: "earlier".into(),
        hash_after: file.digest(),
        written_keys: vec!["model".into()],
    };
    assert_eq!(detect_external_change(None, &file, at(1)), None);
    assert_eq!(detect_external_change(Some(&last), &file, at(1)), None);

    fs::write(dir.config(), "abcd").unwrap();
    let changed = read_config(&dir.config()).unwrap();
    assert_eq!(
        detect_external_change(Some(&last), &changed, at(2)),
        Some(SwitchLogEntry {
            target: "codex".into(),
            profile_id: None,
            ts: at(2),
            hash_before: file.digest(),
            hash_after: changed.digest(),
            written_keys: vec!["model".into()],
        })
    );

    // 删除文件同样是外部修改；空文件与不存在的摘要不同。
    fs::remove_file(dir.config()).unwrap();
    let missing = read_config(&dir.config()).unwrap();
    assert_eq!(missing.content(), None);
    assert_eq!(missing.digest(), "");
    assert!(detect_external_change(Some(&last), &missing, at(3)).is_some());
    fs::write(dir.config(), "").unwrap();
    assert_ne!(read_config(&dir.config()).unwrap().digest(), "");
}

#[test]
fn write_backs_up_the_original_and_replaces_it() {
    let dir = TestDir::with_config("original");
    let digest = write(&dir, "updated", 0).unwrap();
    assert_untouched(&dir, "updated");
    assert_eq!(digest, read_config(&dir.config()).unwrap().digest());
    let backups = dir.data().join("backups").join("codex");
    let saved = names(&backups);
    assert_eq!(saved, ["20270115T080000.000000000Z.bak"]);
    assert_eq!(
        fs::read_to_string(backups.join(&saved[0])).unwrap(),
        "original"
    );
}

#[test]
fn writing_a_missing_file_creates_directories_without_backup() {
    let dir = TestDir::new();
    write(&dir, "created", 0).unwrap();
    assert_untouched(&dir, "created");
    assert!(!dir.data().exists());
}

#[test]
fn rotation_keeps_the_latest_twenty_backups_per_target() {
    let dir = TestDir::with_config("0");
    let other = dir.data().join("backups").join("claude_code");
    let backups = dir.data().join("backups").join("codex");
    fs::create_dir_all(&other).unwrap();
    fs::create_dir_all(&backups).unwrap();
    fs::write(other.join("20200101T000000.000000000Z.bak"), "other").unwrap();
    fs::write(backups.join("notes.bak"), "keep").unwrap();
    for second in 1..=25 {
        write(&dir, &second.to_string(), second).unwrap();
    }
    let saved = names(&backups);
    assert_eq!(saved.len(), 21);
    assert!(saved.contains(&"notes.bak".to_owned()));
    // 第 n 次写入备份的是第 n-1 次的内容，保留第 6 到 25 次。
    assert_eq!(fs::read_to_string(backups.join(&saved[0])).unwrap(), "5");
    assert_eq!(fs::read_to_string(backups.join(&saved[19])).unwrap(), "24");
    assert_eq!(names(&other).len(), 1);

    // 时钟回拨时，本次备份不被轮转删除。
    write(&dir, "rewound", -100).unwrap();
    let saved = names(&backups);
    assert_eq!(saved.len(), 21);
    assert_eq!(fs::read_to_string(backups.join(&saved[0])).unwrap(), "25");
}

#[test]
fn change_after_read_is_not_overwritten() {
    let dir = TestDir::with_config("original");
    let file = read_config(&dir.config()).unwrap();
    fs::write(dir.config(), "edited elsewhere").unwrap();
    let result = write_config(&file, b"updated", &dir.data(), Target::Codex, at(0));
    assert!(matches!(result, Err(SwitchError::ChangedSinceRead(_))));
    assert_untouched(&dir, "edited elsewhere");
    assert!(!dir.data().exists());
}

#[test]
fn failed_backup_leaves_the_original() {
    let dir = TestDir::with_config("original");
    fs::write(dir.data(), "not a directory").unwrap();
    assert!(matches!(
        write(&dir, "updated", 0),
        Err(SwitchError::Io { .. })
    ));
    assert_untouched(&dir, "original");
}

#[test]
fn partial_write_leaves_the_original() {
    let dir = TestDir::with_config("original");
    let result = replace_file(&dir.config(), None, at(0), |output| {
        output.write_all(b"partial")?;
        Err(io::Error::other("磁盘已满"))
    });
    assert!(result.is_err());
    assert_untouched(&dir, "original");
}

#[test]
fn read_only_file_is_not_replaced() {
    let dir = TestDir::with_config("original");
    let writable = fs::metadata(dir.config()).unwrap().permissions();
    let mut read_only = writable.clone();
    read_only.set_readonly(true);
    fs::set_permissions(dir.config(), read_only).unwrap();
    let result = write(&dir, "updated", 0);
    fs::set_permissions(dir.config(), writable).unwrap();
    assert!(matches!(result, Err(SwitchError::ReadOnly(_))));
    assert_untouched(&dir, "original");
    assert!(!dir.data().exists());
}

#[cfg(unix)]
#[test]
fn new_file_is_private_and_existing_permissions_are_kept() {
    use std::os::unix::fs::PermissionsExt;

    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let dir = TestDir::new();
    write(&dir, "created", 0).unwrap();
    assert_eq!(mode(&dir.config()), 0o600);

    fs::set_permissions(dir.config(), fs::Permissions::from_mode(0o640)).unwrap();
    write(&dir, "updated", 1).unwrap();
    assert_eq!(mode(&dir.config()), 0o640);
    let backups = dir.data().join("backups").join("codex");
    assert_eq!(mode(&backups.join(&names(&backups)[0])), 0o640);
}

#[cfg(windows)]
#[test]
fn failed_replacement_of_a_held_file_leaves_the_original() {
    use std::os::windows::fs::OpenOptionsExt;

    const SHARE_READ: u32 = 1;
    let dir = TestDir::with_config("original");
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ)
        .open(dir.config())
        .unwrap();
    let result = write(&dir, "updated", 0);
    drop(held);
    assert!(matches!(result, Err(SwitchError::Io { .. })));
    assert_untouched(&dir, "original");
}

#[test]
fn symlinked_config_keeps_the_link_and_updates_its_target() {
    let dir = TestDir::new();
    fs::create_dir(dir.0.join("client")).unwrap();
    let real = dir.0.join("real.example");
    fs::write(&real, "original").unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&real, dir.config());
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&real, dir.config());
    match linked {
        Ok(()) => {}
        Err(error)
            if error.kind() == io::ErrorKind::PermissionDenied
                || error.raw_os_error() == Some(1314) =>
        {
            writeln!(io::stderr(), "符号链接权限不足，跳过").unwrap();
            return;
        }
        Err(error) => panic!("创建符号链接失败：{error}"),
    }
    write(&dir, "updated", 0).unwrap();
    assert!(fs::symlink_metadata(dir.config()).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&real).unwrap(), "updated");

    fs::remove_file(&real).unwrap();
    assert!(read_config(&dir.config()).is_err());
}
