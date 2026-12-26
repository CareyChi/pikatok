//! 在同一进程内比较主库和 WAL 的文件版本，内容仍由 SQLite 读取。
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
    wal: Option<(u64, SystemTime, [u8; 32])>,
    header: [u8; 100],
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}
impl SqliteStamp {
    pub(super) fn read(path: &Path) -> Option<Self> {
        Self::read_inner(path, false)
    }

    // 完整快照须有读取前后可比较的版本；WAL 正好被检查点截成零字节时，
    // 文件存在、长度及修改时间仍可区分后续写入，不把 1–31 字节的残缺头当成稳定。
    pub(super) fn read_timing(path: &Path) -> Option<Self> {
        Self::read_inner(path, true)
    }

    fn read_inner(path: &Path, allow_empty_wal: bool) -> Option<Self> {
        if sidecar(path, "-journal").try_exists().ok()? {
            return None;
        }
        let wal = match File::open(sidecar(path, "-wal")) {
            Ok(mut file) => {
                let m = file.metadata().ok()?;
                // 同长度覆写时用 WAL 头中的检查点序号和两段盐值区分代次。
                let mut header = [0; 32];
                if !allow_empty_wal || m.len() != 0 {
                    file.read_exact(&mut header).ok()?;
                }
                Some((m.len(), m.modified().ok()?, header))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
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
            wal,
            header,
        })
    }
}
