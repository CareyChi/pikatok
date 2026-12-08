#[derive(Debug)]
pub struct FileStamp {
    pub file_key: String,
    pub size: u64,
    pub mtime: jiff::Timestamp,
    pub offset: u64,
}

#[derive(Debug)]
pub struct Item<'a> {
    pub value: &'a serde_json::Value,
    pub raw: Option<&'a [u8]>,
    pub end_offset: u64,
    pub cursor: Option<&'a serde_json::Value>,
}

#[derive(Debug)]
pub enum ReadStatus {
    Done,
    Locked,
    Inapplicable(String),
}

#[derive(Debug)]
pub struct ReadResult {
    pub status: ReadStatus,
    pub reset: bool,
    pub size: u64,
    pub mtime: jiff::Timestamp,
    pub offset: u64,
    pub cursor: Option<serde_json::Value>,
    pub bad_lines: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    #[error("文件操作失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("zstd 解压失败: {0}")]
    Zstd(#[source] std::io::Error),
    #[error("SQLite 操作失败: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON 处理失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("记录访问失败: {0}")]
    Visit(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("插件清单或表达式无效: {0}")]
    Manifest(String),
    #[error("文件监听失败: {0}")]
    Watch(String),
    #[error("记录数组指针 {pointer:?} 无效：{reason}")]
    RecordPointer {
        pointer: String,
        reason: &'static str,
    },
    #[error("文件超过大小上限（{limit} 字节）")]
    TooLarge { limit: u64 },
    #[error("导入已取消")]
    Cancelled,
}
