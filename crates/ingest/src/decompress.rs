use std::{fs, io, path::Path};

use zstd::stream::raw::{Decoder, Operation};

use crate::IngestError;

pub fn read_decompressed(path: &Path, compressed: bool) -> Result<Vec<u8>, IngestError> {
    let bytes = fs::read(path)?;
    if !compressed || bytes.is_empty() {
        return Ok(bytes);
    }

    let mut input = bytes.as_slice();
    let mut output = Vec::new();
    let mut decoder = Decoder::new().map_err(IngestError::Zstd)?;
    let mut buffer = vec![0; 64 * 1024];

    loop {
        // 解码器可能等到读满帧头才校验魔数，先检查现有字节以识别短的非 zstd 数据。
        let magic = &input[..input.len().min(4)];
        if magic.is_empty()
            || !([0x28, 0xb5, 0x2f, 0xfd].starts_with(magic)
                || ((0x50..=0x5f).contains(&magic[0])
                    && [0x2a, 0x4d, 0x18].starts_with(&magic[1..])))
        {
            return Err(IngestError::Zstd(io::Error::new(
                io::ErrorKind::InvalidData,
                "无效的 zstd 帧魔数",
            )));
        }

        let frame_start = output.len();
        loop {
            let status = decoder
                .run_on_buffers(input, &mut buffer)
                .map_err(IngestError::Zstd)?;
            input = &input[status.bytes_read..];
            output.extend_from_slice(&buffer[..status.bytes_written]);
            if status.remaining == 0 {
                break;
            }
            if status.bytes_read == 0 && status.bytes_written == 0 {
                // 输入已耗尽且帧尚未结束，丢弃该帧已经解出的数据。
                output.truncate(frame_start);
                return Ok(output);
            }
        }
        if input.is_empty() {
            return Ok(output);
        }
    }
}
