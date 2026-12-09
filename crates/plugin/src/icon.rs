//! 插件图标的解码与约束（plugin-spec.md §3.1）。清单校验与界面走同一条解码路径。

use std::io::Cursor;
use std::ops::RangeInclusive;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

const MAX_BASE64_LEN: usize = 32 * 1024;
const SIDE_RANGE: RangeInclusive<u32> = 16..=128;
/// 解码器可分配的字节上限，约束 iCCP 等辅助块的解压体积。
const DECODE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// 解码后的正方形图标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginIconRgba {
    /// 边长（像素）。
    pub size: u32,
    /// 按行排列的 RGBA8 像素，非预乘。
    pub rgba: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum IconError {
    #[error("图标的 base64 长度超过 32 KiB")]
    TooLong,
    #[error("图标不是标准字母表带填充的单行 base64")]
    Base64(#[from] base64::DecodeError),
    #[error("图标不是可解码的 PNG")]
    Png(#[from] png::DecodingError),
    #[error("图标不是正方形：{width}×{height}")]
    NotSquare { width: u32, height: u32 },
    #[error("图标边长必须为 16 至 128 px，实际为 {0} px")]
    Size(u32),
}

/// 解码清单中的 `icon`。
pub fn decode_icon(base64: &str) -> Result<PluginIconRgba, IconError> {
    if base64.len() > MAX_BASE64_LEN {
        return Err(IconError::TooLong);
    }
    let mut decoder = png::Decoder::new(Cursor::new(STANDARD.decode(base64)?));
    decoder.set_limits(png::Limits {
        bytes: DECODE_LIMIT_BYTES,
    });
    // 输出只会是 8 位的 RGBA 或灰度加透明度。
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info()?;
    let (width, height) = reader.info().size();
    if width != height {
        return Err(IconError::NotSquare { width, height });
    }
    if !SIDE_RANGE.contains(&width) {
        return Err(IconError::Size(width));
    }
    let len = reader
        .output_buffer_size()
        .expect("read_info 已确认输出缓冲区大小可表示");
    let mut pixels = vec![0; len];
    let rgba = match reader.next_frame(&mut pixels)?.color_type {
        png::ColorType::Rgba => pixels,
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        other => unreachable!("带 ALPHA 变换的输出不会是 {other:?}"),
    };
    Ok(PluginIconRgba { size: width, rgba })
}
