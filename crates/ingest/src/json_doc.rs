use std::path::Path;

use crate::{IngestError, MAX_JSON_DOC_BYTES, read_decompressed_limited};

pub fn load_json_document(path: &Path, compressed: bool) -> Result<serde_json::Value, IngestError> {
    let bytes = read_decompressed_limited(path, compressed, MAX_JSON_DOC_BYTES)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn select_records<'a>(
    doc: &'a serde_json::Value,
    pointer: &str,
) -> Result<Vec<&'a serde_json::Value>, IngestError> {
    if pointer.is_empty() {
        return Ok(vec![doc]);
    }

    let pointer_error = |reason| IngestError::RecordPointer {
        pointer: pointer.to_owned(),
        reason,
    };

    // serde_json 会保留未知的波浪号转义，按 RFC 6901 先拒绝这些转义。
    if pointer
        .match_indices('~')
        .any(|(index, _)| !matches!(pointer.as_bytes().get(index + 1), Some(b'0' | b'1')))
    {
        return Err(pointer_error("包含非法转义"));
    }

    let target = doc
        .pointer(pointer)
        .ok_or_else(|| pointer_error("找不到目标"))?;
    let records = target
        .as_array()
        .ok_or_else(|| pointer_error("目标不是数组"))?;
    Ok(records.iter().collect())
}
