//! 提供本地用量记录的发现与导入。

mod decompress;
mod json_doc;
mod jsonl;
mod sqlite_proto;
mod sqlite_reader;
pub mod transcript;
mod types;
mod usage_probe;
pub use usage_probe::{UsageProbeCache, has_recent_usage};

pub use decompress::{
    MAX_COMPRESSED_JSONL_BYTES, MAX_JSON_DOC_BYTES, read_decompressed, read_decompressed_limited,
};
pub use json_doc::{load_json_document, select_records};
pub use jsonl::read_jsonl;
pub use sqlite_reader::read_sqlite;
pub use types::{FileStamp, IngestError, Item, ReadResult, ReadStatus};

mod discovery;
mod watcher;
pub use discovery::{DiscoveredFile, Discovery};
pub use watcher::Watcher;

mod rules;
pub use rules::{FileContext, Output, Prefilter, StreamRunner};

mod engine;
pub use engine::{FileFailure, FileKeyFn, ScanProgress, ScanReport, UsageEngine, UsageSink};
