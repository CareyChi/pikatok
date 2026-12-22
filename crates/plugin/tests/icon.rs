use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use plugin::{
    HostInfo, IconError, ValidationRule, Violation, decode_icon, parse_manifest, validate,
};
use png::{BitDepth, ColorType};

/// 生成一张 PNG 并编码为 base64；`data` 是整幅图像的原始扫描行数据。
fn encode(
    (width, height): (u32, u32),
    color: ColorType,
    depth: BitDepth,
    palette: Option<&[u8]>,
    trns: Option<&[u8]>,
    data: &[u8],
) -> String {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(color);
    encoder.set_depth(depth);
    if let Some(palette) = palette {
        encoder.set_palette(palette.to_vec());
    }
    if let Some(trns) = trns {
        encoder.set_trns(trns.to_vec());
    }
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(data).unwrap();
    writer.finish().unwrap();
    STANDARD.encode(bytes)
}

fn rgba_icon(width: u32, height: u32) -> String {
    let data = [10, 20, 30, 40].repeat((width * height) as usize);
    encode(
        (width, height),
        ColorType::Rgba,
        BitDepth::Eight,
        None,
        None,
        &data,
    )
}

fn violations(icon: &str) -> Vec<Violation> {
    let text = format!(
        "[plugin]\napi_version=1\nid='example'\nname='Example'\nversion='1.0.0'\nkind='agent'\nicon='''{icon}'''\n"
    );
    let host = HostInfo {
        api_version: 1,
        version: "1.0.0".parse().unwrap(),
        other_ids: Vec::new(),
    };
    validate(&parse_manifest(&text).unwrap(), &host)
}

fn rejected(icon: &str) -> IconError {
    let found = violations(icon);
    assert!(
        matches!(
            found.as_slice(),
            [v] if v.rule == ValidationRule::Icon && v.location == "plugin.icon"
        ),
        "{found:?}"
    );
    decode_icon(icon).unwrap_err()
}

#[test]
fn monochrome_flag_is_optional_and_strictly_boolean() {
    let manifest =
        "[plugin]\napi_version=1\nid='example'\nname='Example'\nversion='1.0.0'\nkind='agent'\n";
    assert!(!parse_manifest(manifest).unwrap().plugin.icon_monochrome);
    for value in [true, false] {
        let text = format!("{manifest}icon_monochrome = {value}\n");
        assert_eq!(parse_manifest(&text).unwrap().plugin.icon_monochrome, value);
    }
    for value in ["'true'", "1"] {
        assert!(parse_manifest(&format!("{manifest}icon_monochrome = {value}\n")).is_err());
    }
}

#[test]
fn valid_icons_at_both_size_limits() {
    for side in [16, 128] {
        let icon = rgba_icon(side, side);
        assert_eq!(violations(&icon), vec![]);
        let decoded = decode_icon(&icon).unwrap();
        assert_eq!(decoded.size, side);
        assert_eq!(
            decoded.rgba,
            [10, 20, 30, 40].repeat((side * side) as usize)
        );
    }
}

#[test]
fn rejects_text_that_is_not_padded_single_line_base64() {
    let valid = rgba_icon(16, 16);
    let (head, tail) = valid.split_at(8);
    for icon in ["不是 base64".to_owned(), format!("{head}\n{tail}")] {
        assert!(matches!(rejected(&icon), IconError::Base64(_)));
    }
    let unpadded = STANDARD.encode(b"ab").trim_end_matches('=').to_owned();
    assert!(matches!(rejected(&unpadded), IconError::Base64(_)));
}

#[test]
fn rejects_data_that_is_not_png() {
    let icon = STANDARD.encode(b"GIF89a not a png file");
    assert!(matches!(rejected(&icon), IconError::Png(_)));
}

#[test]
fn rejects_non_square_and_out_of_range_sizes() {
    assert!(matches!(
        rejected(&rgba_icon(32, 16)),
        IconError::NotSquare {
            width: 32,
            height: 16
        }
    ));
    for side in [15, 129] {
        assert!(matches!(
            rejected(&rgba_icon(side, side)),
            IconError::Size(s) if s == side
        ));
    }
}

#[test]
fn rejects_base64_longer_than_32_kib() {
    // 伪随机像素让压缩后的合法图像仍超过长度上限。
    let mut state = 1_u32;
    let data: Vec<u8> = (0..128 * 128 * 4)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let icon = encode(
        (128, 128),
        ColorType::Rgba,
        BitDepth::Eight,
        None,
        None,
        &data,
    );
    assert!(icon.len() > 32 * 1024);
    assert!(matches!(rejected(&icon), IconError::TooLong));
}

/// 解码 16×16 图像并确认每个像素等于 `expected`。
fn assert_uniform(icon: &str, expected: [u8; 4]) {
    assert_eq!(decode_icon(icon).unwrap().rgba, expected.repeat(256));
}

#[test]
fn decodes_palette_png_with_and_without_transparency() {
    // 1 位调色板，全部取索引 1。
    let palette = [0, 0, 0, 200, 100, 50];
    let data = [0xff; 32];
    for (trns, alpha) in [(None, 255), (Some([255, 128].as_slice()), 128)] {
        let icon = encode(
            (16, 16),
            ColorType::Indexed,
            BitDepth::One,
            Some(&palette),
            trns,
            &data,
        );
        assert_uniform(&icon, [200, 100, 50, alpha]);
    }
}

#[test]
fn decodes_grayscale_rgb_and_sixteen_bit_png() {
    type Case = (
        ColorType,
        BitDepth,
        Option<&'static [u8]>,
        &'static [u8],
        [u8; 4],
    );
    let cases: [Case; 7] = [
        (
            ColorType::Grayscale,
            BitDepth::Eight,
            None,
            &[90],
            [90, 90, 90, 255],
        ),
        (
            ColorType::Grayscale,
            BitDepth::Eight,
            Some(&[0, 90]),
            &[90],
            [90, 90, 90, 0],
        ),
        (
            ColorType::GrayscaleAlpha,
            BitDepth::Eight,
            None,
            &[90, 7],
            [90, 90, 90, 7],
        ),
        (
            ColorType::Rgb,
            BitDepth::Eight,
            None,
            &[1, 2, 3],
            [1, 2, 3, 255],
        ),
        (
            ColorType::Rgb,
            BitDepth::Eight,
            Some(&[0, 1, 0, 2, 0, 3]),
            &[1, 2, 3],
            [1, 2, 3, 0],
        ),
        (
            ColorType::Grayscale,
            BitDepth::Sixteen,
            None,
            &[90, 1],
            [90, 90, 90, 255],
        ),
        (
            ColorType::Rgba,
            BitDepth::Sixteen,
            None,
            &[1, 9, 2, 9, 3, 9, 4, 9],
            [1, 2, 3, 4],
        ),
    ];
    for (color, depth, trns, pixel, expected) in cases {
        let icon = encode((16, 16), color, depth, None, trns, &pixel.repeat(256));
        assert_uniform(&icon, expected);
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// 把一个块插到 IHDR 之后。
fn with_chunk(png: &[u8], kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    const AFTER_IHDR: usize = 8 + 4 + 4 + 13 + 4;
    let mut chunk = Vec::new();
    chunk.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
    chunk.extend_from_slice(kind);
    chunk.extend_from_slice(body);
    chunk.extend_from_slice(&crc32(&chunk[4..]).to_be_bytes());
    [&png[..AFTER_IHDR], &chunk, &png[AFTER_IHDR..]].concat()
}

/// 压缩后很小、解压后远超解码上限的 zlib 流：8 MiB 全零灰度图的 IDAT 数据。
fn zlib_bomb() -> Vec<u8> {
    let mut png_bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut png_bytes, 4096, 2048);
    encoder.set_color(ColorType::Grayscale);
    encoder.set_depth(BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&vec![0; 4096 * 2048]).unwrap();
    writer.finish().unwrap();
    let mut stream = Vec::new();
    let mut rest = &png_bytes[8..];
    while !rest.is_empty() {
        let len = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        if &rest[4..8] == b"IDAT" {
            stream.extend_from_slice(&rest[8..8 + len]);
        }
        rest = &rest[12 + len..];
    }
    assert!(stream.len() < 16 * 1024);
    stream
}

/// png 库在超过解码上限时丢弃 iCCP、且不展开 zTXt：图标照常解码，像素不受影响。
#[test]
fn decodes_icon_with_decompression_bomb_auxiliary_chunks() {
    let valid = STANDARD.decode(rgba_icon(16, 16)).unwrap();
    let bomb = zlib_bomb();
    let iccp = with_chunk(&valid, b"iCCP", &[b"p\0\0".as_slice(), &bomb].concat());
    let ztxt = with_chunk(&valid, b"zTXt", &[b"k\0\0".as_slice(), &bomb].concat());
    for icon in [iccp, ztxt].map(|bytes| STANDARD.encode(bytes)) {
        assert_eq!(violations(&icon), vec![]);
        assert_eq!(
            decode_icon(&icon).unwrap().rgba,
            [10, 20, 30, 40].repeat(256)
        );
    }
}

#[test]
fn rejects_empty_icon_and_truncated_png() {
    assert!(matches!(rejected(""), IconError::Png(_)));
    let valid = STANDARD.decode(rgba_icon(16, 16)).unwrap();
    let truncated = STANDARD.encode(&valid[..valid.len() - 30]);
    assert!(matches!(rejected(&truncated), IconError::Png(_)));
}
