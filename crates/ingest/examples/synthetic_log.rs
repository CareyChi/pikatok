//! 生成 C07 用量日志。运行 `cargo run -p ingest --example synthetic_log --` 查看参数。

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const USAGE: &str = "用法：synthetic_log <输出目录> [--seed N] [--bytes N] [--lines N] [--line-bytes N]（至少指定 --bytes 或 --lines，默认平均行宽 2048 字节）";
const DEFAULT_LINE_BYTES: u64 = 2048;
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024 + 1;
const MODELS: [&str; 3] = ["paper-kite", "paper-moon", "paper-star"];
const INPUTS: [u64; 7] = [1024, 99_999, 100_000, 100_001, 199_999, 200_000, 200_001];

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let directory = PathBuf::from(args.next().ok_or(USAGE)?);
    if directory == Path::new("--help") || directory == Path::new("-h") {
        println!("{USAGE}");
        return Ok(());
    }

    let (mut bytes, mut lines, mut seed, mut line_bytes) = (None, None, None, None);
    while let Some(flag) = args.next() {
        let target = match flag.to_str() {
            Some("--bytes") => &mut bytes,
            Some("--lines") => &mut lines,
            Some("--seed") => &mut seed,
            Some("--line-bytes") => &mut line_bytes,
            _ => return Err(USAGE.into()),
        };
        if target.is_some() {
            return Err(USAGE.into());
        }
        let value = args.next().ok_or(USAGE)?;
        *target = Some(value.to_str().ok_or(USAGE)?.parse()?);
    }

    let start = Instant::now();
    let (lines, bytes) = generate(
        &directory,
        seed.unwrap_or(1),
        bytes,
        lines,
        line_bytes.unwrap_or(DEFAULT_LINE_BYTES),
    )?;
    println!("{lines} 行，{bytes} 字节，耗时 {:?}", start.elapsed());
    Ok(())
}

struct Samples {
    seed: u64,
    outgoing_total: u64,
}

fn next_seed(seed: u64) -> u64 {
    seed.wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407)
}

impl Samples {
    fn write(&mut self, row: u64, line: &mut Vec<u8>) -> io::Result<()> {
        self.seed = next_seed(self.seed);
        let sample = self.seed >> 32;
        if row.is_multiple_of(127) {
            self.outgoing_total = 0;
        }
        self.outgoing_total += 32 + sample % 256;
        let finished = 1_767_225_600 + row % 31_536_000;
        let model = MODELS[(row % MODELS.len() as u64) as usize];
        let project = sample % 12;
        let root = if cfg!(windows) {
            "X:/synthetic"
        } else {
            "/synthetic"
        };
        let input = INPUTS[(row % INPUTS.len() as u64) as usize];
        let outgoing_total = self.outgoing_total;
        line.clear();
        write!(
            line,
            concat!(
                "{{\"kind\":\"sample\",\"request\":\"{:016x}\",\"finished\":{},",
                "\"engine\":\"{}\",\"project\":\"{}/project-{:02}\",",
                "\"incoming\":{:6},\"outgoing_total\":{:6},\"payload\":\""
            ),
            row, finished, model, root, project, input, outgoing_total
        )
    }
}

fn generate(
    directory: &Path,
    seed: u64,
    bytes: Option<u64>,
    lines: Option<u64>,
    line_bytes: u64,
) -> Result<(u64, u64), Box<dyn Error>> {
    let mut samples = Samples {
        seed,
        outgoing_total: 0,
    };
    let mut line = Vec::new();
    samples.write(0, &mut line)?;
    let ending = b"\"}\n";
    let base = (line.len() + ending.len()) as u64;
    if !(base..=MAX_LINE_BYTES).contains(&line_bytes) {
        return Err(format!("平均行宽必须为 {base} 至 {MAX_LINE_BYTES} 字节").into());
    }
    let lines = match (lines, bytes) {
        (Some(lines), _) => lines,
        (None, Some(bytes)) => (bytes / line_bytes).max(bytes.div_ceil(MAX_LINE_BYTES)),
        (None, None) => return Err(USAGE.into()),
    };
    if lines == 0 {
        return Err(format!("行数必须大于 0，每行至少需要 {base} 字节").into());
    }
    let minimum = base.checked_mul(lines).ok_or("目标日志大小超出范围")?;
    let bytes = match bytes {
        Some(bytes) => bytes,
        None => line_bytes
            .checked_mul(lines)
            .ok_or("目标日志大小超出范围")?,
    };
    if bytes < minimum || bytes.div_ceil(lines) > MAX_LINE_BYTES {
        return Err(format!(
            "指定行数无法生成 {bytes} 字节，每行范围为 {base} 至 {MAX_LINE_BYTES} 字节"
        )
        .into());
    }
    let extra = bytes - minimum;
    let padding = extra / lines;
    let remainder = extra % lines;

    fs::create_dir_all(directory)?;
    let path = directory.join("synthetic.jsonl");
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    let mut payload = [0; 4096];
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    // 余数字节恰好落在重放行前时，把此前一条普通行的额外字节移到重放行。
    let split_duplicate = remainder != 0 && remainder.is_multiple_of(101);
    for row in 0..lines {
        // 每隔 101 行重放上一条事件，累计值与请求 ID 均保持原样。
        if row != 0 && !row.is_multiple_of(101) {
            samples.write(row, &mut line)?;
        }
        writer.write_all(&line)?;
        let has_extra_byte = if split_duplicate {
            (row < remainder && row != remainder - 2) || row == remainder
        } else {
            row < remainder
        };
        let mut remaining = padding as usize + usize::from(has_extra_byte);
        let mut seed = samples.seed.rotate_left(32);
        while remaining > 0 {
            let chunk = remaining.min(payload.len());
            for byte in &mut payload[..chunk] {
                seed = next_seed(seed);
                *byte = alphabet[(seed >> 58) as usize];
            }
            writer.write_all(&payload[..chunk])?;
            remaining -= chunk;
        }
        writer.write_all(ending)?;
    }
    writer.flush()?;
    Ok((lines, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ingest::{FileContext, Output, ReadStatus, StreamRunner, read_jsonl};
    use model::DuplicatePolicy;
    use plugin::{FileInfo, HostInfo, parse_manifest, validate};

    #[test]
    fn generated_log_validates_and_emits_every_line() -> Result<(), Box<dyn Error>> {
        let directory = std::env::temp_dir().join(format!(
            "pikatok-synthetic-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&directory)?;
        struct TestDir(PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let directory = TestDir(directory);
        let target = 140 * DEFAULT_LINE_BYTES + 101;
        let (_, bytes) = generate(
            &directory.0,
            42,
            Some(target),
            Some(140),
            DEFAULT_LINE_BYTES,
        )?;
        let path = directory.0.join("synthetic.jsonl");
        assert_eq!(fs::metadata(&path)?.len(), target);
        assert!(generate(&directory.0, 42, None, Some(2), DEFAULT_LINE_BYTES).is_err());

        let generated = fs::read_to_string(&path)?;
        let lines: Vec<_> = generated.lines().collect();
        assert_eq!(lines[100], lines[101]);
        assert!(lines.iter().all(|line| line.ends_with("\"}")));
        let first: serde_json::Value = serde_json::from_str(lines[0])?;
        let second: serde_json::Value = serde_json::from_str(lines[1])?;
        let payload = first["payload"].as_str().unwrap();
        assert!(payload.len() > 1800);
        assert!(
            payload
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        );
        assert_ne!(first["payload"], second["payload"]);

        let repeat = directory.0.join("repeat");
        assert_eq!(
            generate(&repeat, 42, Some(target), Some(140), DEFAULT_LINE_BYTES)?,
            (140, target)
        );
        assert_eq!(
            fs::read(repeat.join("synthetic.jsonl"))?,
            generated.as_bytes()
        );

        assert_eq!(
            generate(
                &directory.0.join("bytes"),
                42,
                Some(4097),
                None,
                DEFAULT_LINE_BYTES
            )?,
            (2, 4097)
        );
        assert_eq!(
            generate(&directory.0.join("lines"), 42, None, Some(3), 512)?,
            (3, 1536)
        );
        assert_eq!(
            generate(
                &directory.0.join("small"),
                42,
                Some(512),
                None,
                DEFAULT_LINE_BYTES
            )?,
            (1, 512)
        );

        let manifest = parse_manifest(include_str!("../tests/fixtures/synthetic/plugin.toml"))?;
        let violations = validate(
            &manifest,
            &HostInfo {
                api_version: 1,
                version: env!("CARGO_PKG_VERSION").parse()?,
                other_ids: Vec::new(),
            },
        );
        assert!(violations.is_empty(), "{violations:?}");
        let runner = StreamRunner::new(&manifest.plugin.id, &manifest.stream[0])?;
        let prefilter = runner.prefilter().expect("清单定义了必需字面量");
        let mut context = FileContext::default();
        let mut output = Output::default();
        let read = read_jsonl(
            &path,
            false,
            None,
            "synthetic",
            &|raw| prefilter.accepts(raw),
            &mut |item| {
                runner.process(
                    &item,
                    FileInfo {
                        path: &path,
                        relative: Path::new("synthetic.jsonl"),
                    },
                    &mut context,
                    &mut output,
                );
                Ok(())
            },
        )?;
        assert!(matches!(read.status, ReadStatus::Done));
        assert_eq!(
            (read.offset, read.bad_lines, output.bad_records),
            (bytes, 0, 0)
        );
        assert_eq!(output.records.len(), 140);
        let records = &output.records;
        assert_eq!(records[100].0.dedup, records[101].0.dedup);
        assert_eq!(records[101].1, DuplicatePolicy::Ignore);
        assert_eq!(records[101].0.tokens.output, 0);
        assert!(records[127].0.tokens.output >= 32 && records[127].0.tokens.output < 288);
        let inputs: Vec<u64> = records[..7]
            .iter()
            .map(|(record, _)| record.tokens.input)
            .collect();
        assert_eq!(
            inputs,
            [1024, 99_999, 100_000, 100_001, 199_999, 200_000, 200_001]
        );
        Ok(())
    }

    #[test]
    fn impossible_size_is_rejected_before_writing() {
        let directory = Path::new("unused-synthetic-output");
        assert!(generate(directory, 1, None, Some(0), DEFAULT_LINE_BYTES).is_err());
        assert!(generate(directory, 1, Some(10), Some(1), DEFAULT_LINE_BYTES).is_err());
        assert!(
            generate(
                directory,
                1,
                Some(MAX_LINE_BYTES + 1),
                Some(1),
                DEFAULT_LINE_BYTES
            )
            .is_err()
        );
        assert!(generate(directory, 1, None, Some(1), 0).is_err());
        assert!(generate(directory, 1, None, Some(1), MAX_LINE_BYTES + 1).is_err());
        assert!(generate(directory, 1, None, Some(u64::MAX), DEFAULT_LINE_BYTES).is_err());
    }
}
