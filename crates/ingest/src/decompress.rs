use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;

use zstd::stream::raw::{Decoder, Operation};

use crate::IngestError;

/// 压缩 `jsonl` 解压后的最大允许字节数（512 MiB，plugin-spec.md §4.2）。
pub const MAX_COMPRESSED_JSONL_BYTES: usize = 512 * 1024 * 1024;
/// `json` 文档（压缩时为解压后）的最大允许字节数（64 MiB，plugin-spec.md §4.2）。
pub const MAX_JSON_DOC_BYTES: usize = 64 * 1024 * 1024;

const CHUNK_BYTES: usize = 64 * 1024;

pub fn read_decompressed(path: &Path, compressed: bool) -> Result<Vec<u8>, IngestError> {
    read_decompressed_limited(path, compressed, MAX_COMPRESSED_JSONL_BYTES)
}

/// 读取（并在需要时解压）文件内容；超过 `limit` 字节时立即停止并返回 `IngestError::TooLarge`。
pub fn read_decompressed_limited(
    path: &Path,
    compressed: bool,
    limit: usize,
) -> Result<Vec<u8>, IngestError> {
    let mut file = File::open(path)?;
    let limit_u64 = limit as u64;
    if !compressed {
        if file.metadata()?.len() > limit_u64 {
            return Err(IngestError::TooLarge { limit: limit_u64 });
        }
        let mut output = Vec::new();
        file.take(limit_u64.saturating_add(1))
            .read_to_end(&mut output)?;
        if output.len() > limit {
            return Err(IngestError::TooLarge { limit: limit_u64 });
        }
        return Ok(output);
    }

    let mut in_buf = vec![0u8; CHUNK_BYTES];
    let mut in_pos = 0usize;
    let mut in_len = 0usize;
    let mut eof = false;

    let mut output = Vec::new();
    let mut decoder = Decoder::new().map_err(IngestError::Zstd)?;
    let mut out_buf = vec![0u8; CHUNK_BYTES];

    loop {
        if in_len - in_pos < 4 && !eof {
            refill(&mut file, &mut in_buf, &mut in_pos, &mut in_len, &mut eof)?;
        }
        let avail = &in_buf[in_pos..in_len];
        if avail.is_empty() {
            return Ok(output);
        }

        // 解码器可能等到读满帧头才校验魔数，先检查现有字节以识别短的非 zstd 数据。
        let magic = &avail[..avail.len().min(4)];
        if !([0x28, 0xb5, 0x2f, 0xfd].starts_with(magic)
            || ((0x50..=0x5f).contains(&magic[0]) && [0x2a, 0x4d, 0x18].starts_with(&magic[1..])))
        {
            return Err(IngestError::Zstd(io::Error::new(
                io::ErrorKind::InvalidData,
                "无效的 zstd 帧魔数",
            )));
        }

        let frame_start = output.len();
        loop {
            if in_pos == in_len && !eof {
                refill(&mut file, &mut in_buf, &mut in_pos, &mut in_len, &mut eof)?;
            }
            let status = decoder
                .run_on_buffers(&in_buf[in_pos..in_len], &mut out_buf)
                .map_err(IngestError::Zstd)?;
            in_pos += status.bytes_read;
            if status.bytes_written > limit.saturating_sub(output.len()) {
                return Err(IngestError::TooLarge { limit: limit_u64 });
            }
            output.extend_from_slice(&out_buf[..status.bytes_written]);
            if status.remaining == 0 {
                break;
            }
            if status.bytes_read == 0 && status.bytes_written == 0 {
                let before = in_len - in_pos;
                if !eof {
                    refill(&mut file, &mut in_buf, &mut in_pos, &mut in_len, &mut eof)?;
                }
                if in_len - in_pos == before {
                    // 输入已耗尽且帧尚未结束，丢弃该帧已经解出的数据。
                    output.truncate(frame_start);
                    return Ok(output);
                }
            }
        }
    }
}

fn refill(
    file: &mut File,
    buf: &mut [u8],
    pos: &mut usize,
    len: &mut usize,
    eof: &mut bool,
) -> io::Result<()> {
    if *eof {
        return Ok(());
    }
    let unread = *len - *pos;
    if unread > 0 && *pos > 0 {
        buf.copy_within(*pos..*len, 0);
    }
    *pos = 0;
    *len = unread;
    while *len < buf.len() {
        let read = file.read(&mut buf[*len..])?;
        if read == 0 {
            *eof = true;
            break;
        }
        *len += read;
        if *len >= 4 {
            break;
        }
    }
    Ok(())
}
