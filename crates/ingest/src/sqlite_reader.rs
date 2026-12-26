use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Batch, Connection, Error, ErrorCode, OpenFlags, Statement};
use serde_json::{Map, Value};

use crate::{IngestError, Item, ReadResult, ReadStatus};

// 客户端锁住数据库时立即返回，等下一次文件变化再读。
const BUSY_TIMEOUT: Duration = Duration::ZERO;

pub fn read_sqlite(
    path: &Path,
    query: &str,
    cursor_column: &str,
    json_columns: &[String],
    prev_cursor: Option<&serde_json::Value>,
    visit: &mut dyn FnMut(Item<'_>) -> Result<(), IngestError>,
) -> Result<ReadResult, IngestError> {
    read_sqlite_until(
        path,
        query,
        cursor_column,
        json_columns,
        prev_cursor,
        None,
        visit,
    )
}

/// 仅短时用量活动探测使用截止时间；正常导入仍使用原语义。
pub(crate) fn read_sqlite_until(
    path: &Path,
    query: &str,
    cursor_column: &str,
    json_columns: &[String],
    prev_cursor: Option<&serde_json::Value>,
    deadline: Option<std::time::Instant>,
    visit: &mut dyn FnMut(Item<'_>) -> Result<(), IngestError>,
) -> Result<ReadResult, IngestError> {
    let mut result = ReadResult {
        status: ReadStatus::Done,
        reset: false,
        size: 0,
        mtime: jiff::Timestamp::UNIX_EPOCH,
        offset: 0,
        cursor: prev_cursor.cloned(),
        bad_lines: 0,
        last_error: None,
    };
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            result.status = ReadStatus::Inapplicable("数据库文件不存在".into());
            return Ok(result);
        }
        Err(error) => return Err(error.into()),
    };
    result.size = metadata.len();
    result.mtime = jiff::Timestamp::try_from(metadata.modified()?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let opened = if is_checkpointed_wal(path)? {
        open_immutable(path)
    } else {
        open_readonly(path)
    };
    let conn = match opened {
        Ok(conn) => conn,
        Err(error) if is_locked(&error) => {
            result.status = ReadStatus::Locked;
            return Ok(result);
        }
        Err(error) => return Err(error.into()),
    };
    if let Some(deadline) = deadline {
        conn.progress_handler(1000, Some(move || std::time::Instant::now() >= deadline));
    }
    conn.pragma_update(None, "temp_store", "MEMORY")?;
    crate::sqlite_proto::register(&conn)?;
    let mut stmt = match prepare_query(&conn, query) {
        Ok(stmt) => stmt,
        Err(error) => {
            result.status = query_status(error)?;
            return Ok(result);
        }
    };
    let cursor_index = match stmt.column_index(cursor_column) {
        Ok(index) => index,
        Err(error) => {
            result.status = query_status(error)?;
            return Ok(result);
        }
    };
    let columns: Vec<_> = stmt
        .column_names()
        .into_iter()
        .map(|name| (name.to_owned(), json_columns.iter().any(|col| col == name)))
        .collect();

    let cursor = bind_cursor(prev_cursor)?;
    let stem = path.file_stem().and_then(|name| name.to_str());
    let mut params: Vec<(&str, &dyn rusqlite::ToSql)> = vec![(":cursor", &cursor)];
    if stmt.parameter_index(":file_stem")?.is_some() {
        params.push((":file_stem", &stem));
    }
    let mut rows = stmt.query(params.as_slice())?;
    loop {
        let row = match rows.next() {
            Ok(Some(row)) => row,
            Ok(None) => return Ok(result),
            Err(error) => {
                result.status = query_status(error)?;
                result.cursor = prev_cursor.cloned();
                return Ok(result);
            }
        };
        let cursor = column_value(row.get_ref(cursor_index)?)?;
        let mut object = Map::new();
        let mut bad_json = false;
        for (index, (name, parse_json)) in columns.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Text(bytes) if *parse_json => serde_json::from_slice(bytes)
                    .unwrap_or_else(|_| {
                        bad_json = true;
                        Value::Null
                    }),
                value => column_value(value)?,
            };
            object.insert(name.clone(), value);
        }
        if bad_json {
            result.bad_lines += 1;
            result.last_error = Some("非法 JSON 列".into());
        }
        visit(Item {
            value: &Value::Object(object),
            raw: None,
            end_offset: 0,
            cursor: Some(&cursor),
        })?;
        result.cursor = Some(cursor);
    }
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

// WAL 模式的库已全部检查点：没有 `-shm`，且 `-wal` 不存在或为空。
// 客户端正常退出会清理这两个文件，此时只读连接无法创建 `-shm`（Windows 上报 disk I/O error）。
pub(crate) fn is_checkpointed_wal(path: &Path) -> io::Result<bool> {
    if sibling(path, "-shm").try_exists()? {
        return Ok(false);
    }
    match fs::metadata(sibling(path, "-wal")) {
        Ok(metadata) if metadata.len() > 0 => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    // 文件头第 18、19 字节为 2 表示 WAL 模式；回滚日志模式的库仍需加锁读取。
    let mut header = Vec::with_capacity(20);
    fs::File::open(path)?.take(20).read_to_end(&mut header)?;
    Ok(header.len() == 20 && header[18] == 2 && header[19] == 2)
}

fn file_uri(path: &Path, query: &str) -> rusqlite::Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| Error::InvalidPath(path.into()))?;
    let mut uri = String::from("file:");
    for byte in text.bytes() {
        write!(uri, "%{byte:02X}").unwrap();
    }
    uri.push('?');
    uri.push_str(query);
    Ok(uri)
}

// 不加锁、不访问 `-wal` 与 `-shm`：库内容已完整，且不会在客户端目录创建任何文件。
pub(crate) fn open_immutable(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        file_uri(path, "mode=ro&immutable=1")?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
}

pub(crate) fn open_readonly(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
    if sibling(path, "-shm").exists() {
        // 使用客户端现有的 WAL 索引，禁止 SQLite 创建或更新该文件。
        let uri = file_uri(path, "readonly_shm=1")?;
        let conn = Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        Ok(conn)
    } else {
        let conn = Connection::open_with_flags(path, flags)?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // 没有共享索引时，SQLite 在连接私有内存中建立 WAL 索引。
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        Ok(conn)
    }
}

pub(crate) fn prepare_query<'a>(
    conn: &'a Connection,
    query: &str,
) -> rusqlite::Result<Statement<'a>> {
    let mut batch = Batch::new(conn, query);
    let stmt = batch.next()?.ok_or(Error::InvalidQuery)?;
    if !stmt.readonly() || batch.next()?.is_some() {
        return Err(Error::InvalidQuery);
    }
    Ok(stmt)
}

fn bind_cursor(cursor: Option<&Value>) -> rusqlite::Result<SqlValue> {
    match cursor {
        None => Ok(SqlValue::Integer(0)),
        Some(Value::Number(number)) if number.is_i64() => {
            Ok(SqlValue::Integer(number.as_i64().unwrap()))
        }
        Some(Value::Number(number)) if number.is_f64() => {
            Ok(SqlValue::Real(number.as_f64().unwrap()))
        }
        Some(Value::String(text)) => Ok(SqlValue::Text(text.clone())),
        _ => Err(Error::InvalidParameterName(":cursor".into())),
    }
}

pub(crate) fn column_value(value: ValueRef<'_>) -> rusqlite::Result<Value> {
    Ok(match value {
        ValueRef::Integer(number) => Value::from(number),
        ValueRef::Real(number) => Value::from(number),
        ValueRef::Text(bytes) => Value::from(std::str::from_utf8(bytes).map_err(Error::Utf8Error)?),
        ValueRef::Blob(_) | ValueRef::Null => Value::Null,
    })
}

fn is_locked(error: &Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn query_status(error: Error) -> Result<ReadStatus, IngestError> {
    if is_locked(&error) {
        return Ok(ReadStatus::Locked);
    }
    let reason = match error {
        Error::SqlInputError { msg, .. } => msg,
        Error::SqliteFailure(code, message) if code.code == ErrorCode::Unknown => {
            message.unwrap_or_else(|| code.to_string())
        }
        Error::InvalidColumnName(_) => error.to_string(),
        error => return Err(error.into()),
    };
    Ok(ReadStatus::Inapplicable(reason))
}
