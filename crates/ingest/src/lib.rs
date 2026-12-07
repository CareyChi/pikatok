//! 提供本地用量记录的发现与导入。

mod decompress;
mod json_doc;
mod jsonl;
mod sqlite_reader;
mod types;

pub use decompress::read_decompressed;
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
