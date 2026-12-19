//! 只有已检查点且没有活动共享索引的库才有静止快径。非空 WAL 的提交由 SQLite
//! 自行取得一致快照；绝不用自行读取的 SHM 值取代 SQLite 对活数据库的游标查询。
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    time::SystemTime,
};
#[derive(PartialEq, Eq)]
pub(super) struct SqliteStamp {
    size: u64,
    modified: SystemTime,
    header: [u8; 100],
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}
impl SqliteStamp {
    pub(super) fn read(path: &Path) -> Option<Self> {
        // 客户端可能仍在内存映射中发布新的代次。即便 WAL 当下大小为0，只要
        // SHM 仍在，就保守读 SQLite；这也覆盖两个时间点之间连续写入再 TRUNCATE。
        if sidecar(path, "-journal").try_exists().ok()?
            || sidecar(path, "-shm").try_exists().ok()?
        {
            return None;
        }
        match std::fs::metadata(sidecar(path, "-wal")) {
            Ok(m) if m.len() == 0 => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return None,
        }
        let mut db = File::open(path).ok()?;
        let m = db.metadata().ok()?;
        let mut header = [0; 100];
        db.read_exact(&mut header).ok()?;
        if &header[..16] != b"SQLite format 3\0" {
            return None;
        }
        Some(Self {
            size: m.len(),
            modified: m.modified().ok()?,
            header,
        })
    }
}
