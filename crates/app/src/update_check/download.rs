//! 更新包的下载、摘要校验与解压到暂存目录（C09b）。

use std::{
    fs::{self, File},
    io::{self, ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

use zip::ZipArchive;

use crate::price_update::DOWNLOAD_HOSTS;

/// 单次网络读取的停滞超时（ui.md §4.9）。
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// 允许跟随的最大重定向次数。
const MAX_REDIRECTS: usize = 5;
/// 流式读写缓冲区大小（64 KiB）。
const IO_BUF_SIZE: usize = 64 * 1024;
/// 解压后总大小相对压缩包大小的上限倍数。
const MAX_EXTRACT_RATIO: u64 = 20;
/// 下载更新包大小的绝对上限（512 MiB）。
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
/// 解压后总大小的绝对上限（1 GiB）。
const MAX_EXTRACT_BYTES: u64 = 1024 * 1024 * 1024;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 更新包下载进度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub downloaded: u64,
    pub total: u64,
}

/// 更新包下载、校验或解压失败原因。
#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("下载失败：{0}")]
    Network(String),
    #[error("下载超时")]
    Timeout,
    #[error("更新包大小不符：期望 {expected} 字节，实际 {actual} 字节")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("更新包校验失败")]
    ChecksumMismatch,
    #[error("更新包包含非法路径：{0}")]
    PathTraversal(String),
    #[error("更新包内容不完整：{0}")]
    InvalidPackage(String),
    #[error("已取消更新")]
    Cancelled,
    #[error("读写暂存文件失败：{0}")]
    Io(#[from] io::Error),
}

/// 下载更新包到 `staging_dir` 内的临时文件，校验大小与 SHA-256 后解压到新子目录。
///
/// 返回解压后的包根目录路径（内含 `pikatok.exe`、`data/builtin/` 等）。
pub fn download_and_extract(
    update: &super::UpdateAvailable,
    staging_dir: &Path,
    progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
) -> Result<PathBuf, DownloadError> {
    download_and_extract_with(
        update,
        staging_dir,
        progress,
        cancel,
        STALL_TIMEOUT,
        true,
        is_allowed_download_url,
    )
}

fn download_and_extract_with(
    update: &super::UpdateAvailable,
    staging_dir: &Path,
    progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
    stall_timeout: Duration,
    https_only: bool,
    url_allowed: impl Fn(&str) -> bool,
) -> Result<PathBuf, DownloadError> {
    check_cancelled(cancel)?;
    let Some(asset) = update.asset.as_ref() else {
        return Err(DownloadError::InvalidPackage(
            "缺少当前平台的更新包信息".into(),
        ));
    };
    if asset.size == 0 {
        return Err(DownloadError::InvalidPackage("更新包大小无效".into()));
    }
    if asset.size > MAX_DOWNLOAD_BYTES {
        return Err(DownloadError::InvalidPackage(format!(
            "更新包大小超出上限（{} 字节，上限 {} 字节）",
            asset.size, MAX_DOWNLOAD_BYTES
        )));
    }

    fs::create_dir_all(staging_dir)?;

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let archive_path = staging_dir.join(format!("download-{pid}-{seq}.zip.part"));
    let _archive_guard = TempFileGuard::new(archive_path.clone());

    download_to_file(
        &asset.download_url,
        asset.size,
        &archive_path,
        progress,
        cancel,
        stall_timeout,
        https_only,
        &url_allowed,
    )?;

    check_cancelled(cancel)?;
    let verify_file = File::open(&archive_path)?;
    match super::verify_sha256(verify_file, &asset.sha256) {
        Ok(()) => {}
        Err(
            super::VerifySha256Error::Mismatch { .. } | super::VerifySha256Error::InvalidFormat,
        ) => {
            return Err(DownloadError::ChecksumMismatch);
        }
        Err(super::VerifySha256Error::Io(err)) => return Err(DownloadError::Io(err)),
    }

    check_cancelled(cancel)?;
    let extract_dir = staging_dir.join(format!("extract-{pid}-{seq}"));
    fs::create_dir_all(&extract_dir)?;
    let mut dir_guard = TempDirGuard::new(extract_dir.clone());

    extract_zip(&archive_path, asset.size, &extract_dir, cancel)?;

    if !extract_dir.join("pikatok.exe").is_file() {
        return Err(DownloadError::InvalidPackage(
            "更新包缺少 pikatok.exe".into(),
        ));
    }

    dir_guard.disarm();
    Ok(extract_dir)
}

#[allow(clippy::too_many_arguments)]
fn download_to_file(
    initial_url: &str,
    expected_size: u64,
    dest_path: &Path,
    progress: &mut dyn FnMut(Progress),
    cancel: &AtomicBool,
    stall_timeout: Duration,
    https_only: bool,
    url_allowed: &impl Fn(&str) -> bool,
) -> Result<(), DownloadError> {
    if !url_allowed(initial_url) {
        return Err(DownloadError::Network("下载地址不受信任".into()));
    }

    let mut builder = ureq::Agent::config_builder()
        .https_only(https_only)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(stall_timeout))
        .timeout_send_request(Some(stall_timeout))
        .timeout_recv_response(Some(stall_timeout))
        .timeout_per_read(Some(stall_timeout));
    if !https_only {
        builder = builder.proxy(None);
    }
    let agent = builder.build().new_agent();

    let user_agent = format!("pikatok/{}", env!("CARGO_PKG_VERSION"));
    let mut current_url = initial_url.to_owned();
    let mut response = None;

    for _ in 0..=MAX_REDIRECTS {
        check_cancelled(cancel)?;
        let request = ureq::http::Request::builder()
            .method("GET")
            .uri(current_url.as_str())
            .header("User-Agent", user_agent.as_str())
            .body(())
            .map_err(|err| DownloadError::Network(err.to_string()))?;
        let resp = agent.run(request).map_err(map_ureq_error)?;
        let status = resp.status().as_u16();
        match status {
            200 => {
                response = Some(resp);
                break;
            }
            301 | 302 | 303 | 307 | 308 => {
                let Some(location) = resp
                    .headers()
                    .get("location")
                    .and_then(|value| value.to_str().ok())
                else {
                    return Err(DownloadError::Network("重定向缺少目标地址".into()));
                };
                if !url_allowed(location) {
                    return Err(DownloadError::Network("重定向地址不受信任".into()));
                }
                current_url = location.to_owned();
            }
            _ => {
                return Err(DownloadError::Network(format!("服务器返回状态码 {status}")));
            }
        }
    }

    let Some(mut response) = response else {
        return Err(DownloadError::Network("重定向次数过多".into()));
    };

    let mut file = File::create(dest_path)?;
    let mut reader = response.body_mut().as_reader();
    let mut buf = [0u8; IO_BUF_SIZE];
    let mut downloaded: u64 = 0;

    loop {
        check_cancelled(cancel)?;
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                check_cancelled(cancel)?;
                downloaded = downloaded.saturating_add(n as u64);
                if downloaded > expected_size {
                    return Err(DownloadError::SizeMismatch {
                        expected: expected_size,
                        actual: downloaded,
                    });
                }
                file.write_all(&buf[..n])?;
                if downloaded < expected_size {
                    progress(Progress {
                        downloaded,
                        total: expected_size,
                    });
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(map_read_error(&err)),
        }
    }

    file.flush()?;
    if downloaded != expected_size {
        return Err(DownloadError::SizeMismatch {
            expected: expected_size,
            actual: downloaded,
        });
    }

    // 满格表示下载确已结束，而不只是最后一块字节刚到。
    progress(Progress {
        downloaded,
        total: expected_size,
    });
    Ok(())
}

/// 校验下载地址与重定向目标：仅允许 HTTPS、默认端口 443，且主机在白名单内。
fn is_allowed_download_url(url: &str) -> bool {
    let Ok(uri) = url.parse::<ureq::http::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("https") {
        return false;
    }
    let Some(authority) = uri.authority() else {
        return false;
    };
    if authority.as_str().contains('@') {
        return false;
    }
    if let Some(port) = authority.port_u16()
        && port != 443
    {
        return false;
    }
    let host = authority.host();
    DOWNLOAD_HOSTS
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
}

fn extract_zip(
    archive_path: &Path,
    archive_size: u64,
    extract_dir: &Path,
    cancel: &AtomicBool,
) -> Result<(), DownloadError> {
    let file = File::open(archive_path)?;
    let mut archive = ZipArchive::new(file).map_err(map_zip_error)?;
    let max_extracted = archive_size
        .saturating_mul(MAX_EXTRACT_RATIO)
        .min(MAX_EXTRACT_BYTES);
    let mut total_extracted: u64 = 0;
    let mut buf = [0u8; IO_BUF_SIZE];

    for i in 0..archive.len() {
        check_cancelled(cancel)?;
        let mut entry = archive.by_index(i).map_err(map_zip_error)?;
        let raw_name = entry.name().map_err(map_zip_error)?.into_owned();
        let rel_path = safe_relative_path(&raw_name)?;

        if entry.is_symlink() {
            return Err(DownloadError::InvalidPackage(format!(
                "更新包不允许包含符号链接：{raw_name}"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170000;
            if kind != 0 && kind != 0o100000 && kind != 0o040000 {
                return Err(DownloadError::InvalidPackage(format!(
                    "更新包包含不支持的文件类型：{raw_name}"
                )));
            }
        }

        let dest = extract_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&dest)?;
            continue;
        }

        if total_extracted.saturating_add(entry.size()) > max_extracted {
            return Err(DownloadError::InvalidPackage(
                "更新包解压后大小超出上限".into(),
            ));
        }

        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = File::create(&dest)?;
        loop {
            check_cancelled(cancel)?;
            match entry.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total_extracted = total_extracted.saturating_add(n as u64);
                    if total_extracted > max_extracted {
                        return Err(DownloadError::InvalidPackage(
                            "更新包解压后大小超出上限".into(),
                        ));
                    }
                    out.write_all(&buf[..n])?;
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => return Err(DownloadError::Io(err)),
            }
        }
        out.flush()?;
    }

    Ok(())
}

/// 校验并规范化压缩包条目路径，拒绝 `..`、`.`、绝对路径、盘符、反斜杠穿越与空段。
fn safe_relative_path(raw: &str) -> Result<PathBuf, DownloadError> {
    if raw.is_empty() || raw.contains('\0') || raw.starts_with('/') || raw.starts_with('\\') {
        return Err(DownloadError::PathTraversal(raw.to_owned()));
    }
    let trimmed = raw.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return Err(DownloadError::PathTraversal(raw.to_owned()));
    }
    let mut path = PathBuf::new();
    for segment in trimmed.split(['/', '\\']) {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains(':') {
            return Err(DownloadError::PathTraversal(raw.to_owned()));
        }
        let mut components = Path::new(segment).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(part)), None) => path.push(part),
            _ => return Err(DownloadError::PathTraversal(raw.to_owned())),
        }
    }
    Ok(path)
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), DownloadError> {
    if cancel.load(Ordering::Relaxed) {
        Err(DownloadError::Cancelled)
    } else {
        Ok(())
    }
}

fn map_ureq_error(err: ureq::Error) -> DownloadError {
    match err {
        ureq::Error::Timeout(_) => DownloadError::Timeout,
        other => DownloadError::Network(other.to_string()),
    }
}

fn map_read_error(err: &io::Error) -> DownloadError {
    if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
        || err
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<ureq::Error>())
            .is_some_and(|inner| matches!(inner, ureq::Error::Timeout(_)))
    {
        DownloadError::Timeout
    } else {
        DownloadError::Network(err.to_string())
    }
}

fn map_zip_error(err: zip::result::ZipError) -> DownloadError {
    match err {
        zip::result::ZipError::Io(io_err) => DownloadError::Io(io_err),
        other => DownloadError::InvalidPackage(format!("更新包损坏：{other}")),
    }
}

struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(path)
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct TempDirGuard {
    path: PathBuf,
    active: bool,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fmt::Write as _,
        io::{Cursor, Read, Write},
        net::{TcpListener, TcpStream},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    use sha2::{Digest, Sha256};
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    use super::*;
    use crate::{
        settings::UpdateChannel,
        update_check::{UpdateAsset, UpdateAvailable},
    };

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "pikatok-download-test-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let digest = Sha256::digest(bytes);
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(hex, "{byte:02x}");
        }
        hex
    }

    fn build_zip(entries: &[(&str, &[u8], Option<u32>, CompressionMethod)]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            for (name, content, unix_mode, method) in entries {
                let mut options = SimpleFileOptions::default().compression_method(*method);
                if let Some(mode) = unix_mode {
                    options = options.unix_permissions(*mode);
                }
                if name.ends_with('/') {
                    writer.add_directory(*name, options).unwrap();
                } else {
                    writer.start_file(*name, options).unwrap();
                    writer.write_all(content).unwrap();
                }
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    fn valid_package_zip() -> Vec<u8> {
        build_zip(&[
            (
                "pikatok.exe",
                b"MZ-fake-binary",
                None,
                CompressionMethod::Deflated,
            ),
            ("data/builtin/", b"", None, CompressionMethod::Stored),
            (
                "data/builtin/prices.json",
                br#"{"models":[]}"#,
                None,
                CompressionMethod::Deflated,
            ),
        ])
    }

    fn make_update(url: String, size: u64, sha256: String) -> UpdateAvailable {
        UpdateAvailable {
            version: "0.2.0".into(),
            tag: "v0.2.0".into(),
            channel: UpdateChannel::Release,
            release_url: "https://example.com/releases/tag/v0.2.0".into(),
            asset: Some(UpdateAsset {
                name: "pikatok-0.2.0-windows-x64.zip".into(),
                download_url: url,
                size,
                sha256,
            }),
        }
    }

    fn read_http_request(stream: &mut TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut buf = Vec::new();
        while !buf.ends_with(b"\r\n\r\n") {
            let mut byte = [0u8; 1];
            if stream.read(&mut byte).unwrap() == 0 {
                break;
            }
            buf.push(byte[0]);
        }
    }

    fn spawn_static_server(payload: Vec<u8>) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&payload);
        });
        (format!("http://{addr}/pikatok.zip"), handle)
    }

    fn is_loopback_url(url: &str) -> bool {
        url.starts_with("http://127.0.0.1:")
    }

    fn has_temp_part_files(dir: &Path) -> bool {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.ends_with(".zip.part"))
            })
    }

    #[test]
    fn allowed_url_enforces_https_and_host_allowlist() {
        assert!(is_allowed_download_url(
            "https://github.com/CareyChi/pikatok/releases/download/v0.2.0/pikatok.zip"
        ));
        assert!(is_allowed_download_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/123"
        ));
        assert!(is_allowed_download_url("https://GitHub.com:443/pkg.zip"));

        for rejected in [
            "http://github.com/pkg.zip",
            "https://example.com/pkg.zip",
            "https://github.com.example.com/pkg.zip",
            "https://github.com@example.com/pkg.zip",
            "https://github.com:8443/pkg.zip",
            "https://objects.githubusercontent.com/pkg.zip",
            "/relative/pkg.zip",
        ] {
            assert!(!is_allowed_download_url(rejected), "{rejected}");
        }
    }

    #[test]
    fn downloads_verifies_and_extracts_valid_package() {
        let dir = TestDir::new();
        let zip_bytes = valid_package_zip();
        let sha = sha256_hex(&zip_bytes);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let redirect_target = format!("http://{addr}/final.zip");
        let payload = zip_bytes.clone();
        let server = thread::spawn(move || {
            // 第一次请求返回 302 重定向，第二次返回 200 正文。
            let (mut stream1, _) = listener.accept().unwrap();
            read_http_request(&mut stream1);
            let resp1 = format!(
                "HTTP/1.1 302 Found\r\nLocation: {redirect_target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream1.write_all(resp1.as_bytes()).unwrap();

            let (mut stream2, _) = listener.accept().unwrap();
            read_http_request(&mut stream2);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream2.write_all(header.as_bytes()).unwrap();
            stream2.write_all(&payload).unwrap();
        });

        let update = make_update(
            format!("http://{addr}/start.zip"),
            zip_bytes.len() as u64,
            sha,
        );
        let cancel = AtomicBool::new(false);
        let mut events = Vec::new();
        let extracted = download_and_extract_with(
            &update,
            &dir.0,
            &mut |p| events.push(p),
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap();
        server.join().unwrap();

        assert_eq!(
            fs::read(extracted.join("pikatok.exe")).unwrap(),
            b"MZ-fake-binary"
        );
        assert_eq!(
            fs::read(extracted.join("data/builtin/prices.json")).unwrap(),
            br#"{"models":[]}"#
        );
        assert!(!events.is_empty());
        assert_eq!(
            events.last().copied(),
            Some(Progress {
                downloaded: zip_bytes.len() as u64,
                total: zip_bytes.len() as u64,
            })
        );
        assert!(!has_temp_part_files(&dir.0));
    }

    #[test]
    fn rejects_size_mismatch_and_cleans_temp_file() {
        let dir = TestDir::new();
        let zip_bytes = valid_package_zip();
        let sha = sha256_hex(&zip_bytes);

        // 实际字节数少于期望
        let (url, server) = spawn_static_server(zip_bytes.clone());
        let update = make_update(url, zip_bytes.len() as u64 + 10, sha.clone());
        let cancel = AtomicBool::new(false);
        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(matches!(
            err,
            DownloadError::SizeMismatch { expected, actual }
                if expected == zip_bytes.len() as u64 + 10 && actual == zip_bytes.len() as u64
        ));
        assert!(!has_temp_part_files(&dir.0));

        // 实际字节数多于期望
        let (url, server) = spawn_static_server(zip_bytes.clone());
        let update = make_update(url, zip_bytes.len() as u64 - 1, sha);
        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        server.join().unwrap();
        assert!(matches!(err, DownloadError::SizeMismatch { .. }));
        assert!(!has_temp_part_files(&dir.0));
    }

    #[test]
    fn rejects_checksum_mismatch_with_fixed_message() {
        let dir = TestDir::new();
        let zip_bytes = valid_package_zip();
        let (url, server) = spawn_static_server(zip_bytes.clone());
        let wrong_sha = "0".repeat(64);
        let update = make_update(url, zip_bytes.len() as u64, wrong_sha);
        let cancel = AtomicBool::new(false);

        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        server.join().unwrap();

        assert!(matches!(err, DownloadError::ChecksumMismatch));
        assert_eq!(err.to_string(), "更新包校验失败");
        assert!(!has_temp_part_files(&dir.0));
    }

    #[test]
    fn rejects_path_traversal_entries() {
        for bad_name in [
            "../x",
            "a/../../x",
            "/etc/passwd",
            r"..\evil.exe",
            r"C:\evil.exe",
            r"\Windows\evil.exe",
        ] {
            let dir = TestDir::new();
            let zip_bytes = build_zip(&[
                ("pikatok.exe", b"ok", None, CompressionMethod::Stored),
                (bad_name, b"bad", None, CompressionMethod::Stored),
            ]);
            let sha = sha256_hex(&zip_bytes);
            let (url, server) = spawn_static_server(zip_bytes.clone());
            let update = make_update(url, zip_bytes.len() as u64, sha);
            let cancel = AtomicBool::new(false);

            let err = download_and_extract_with(
                &update,
                &dir.0,
                &mut |_| {},
                &cancel,
                Duration::from_secs(3),
                false,
                is_loopback_url,
            )
            .unwrap_err();
            server.join().unwrap();

            assert!(
                matches!(err, DownloadError::PathTraversal(_)),
                "条目 {bad_name} 应报路径穿越，实际：{err:?}"
            );
            assert!(!has_temp_part_files(&dir.0));
        }
    }

    #[test]
    fn rejects_symlink_entries() {
        let dir = TestDir::new();
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let options =
                SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
            writer.start_file("pikatok.exe", options).unwrap();
            writer.write_all(b"ok").unwrap();
            writer
                .add_symlink("link.txt", "target.txt", options)
                .unwrap();
            writer.finish().unwrap();
        }
        let zip_bytes = cursor.into_inner();
        let sha = sha256_hex(&zip_bytes);
        let (url, server) = spawn_static_server(zip_bytes.clone());
        let update = make_update(url, zip_bytes.len() as u64, sha);
        let cancel = AtomicBool::new(false);

        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        server.join().unwrap();

        assert!(
            matches!(err, DownloadError::InvalidPackage(ref msg) if msg.contains("符号链接")),
            "实际：{err:?}"
        );
        assert!(!has_temp_part_files(&dir.0));
    }

    #[test]
    fn rejects_zip_exceeding_decompression_limit() {
        let dir = TestDir::new();
        // 高度可压缩的全零数据：128 KiB 压缩后仅约数百字节，解压比远超 20 倍。
        let zeros = vec![0u8; 128 * 1024];
        let zip_bytes = build_zip(&[
            ("pikatok.exe", b"ok", None, CompressionMethod::Deflated),
            ("big.bin", &zeros, None, CompressionMethod::Deflated),
        ]);
        assert!(
            (zeros.len() as u64) > (zip_bytes.len() as u64) * MAX_EXTRACT_RATIO,
            "测试夹具解压比应超过 20 倍"
        );
        let sha = sha256_hex(&zip_bytes);
        let (url, server) = spawn_static_server(zip_bytes.clone());
        let update = make_update(url, zip_bytes.len() as u64, sha);
        let cancel = AtomicBool::new(false);

        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        server.join().unwrap();

        assert!(
            matches!(err, DownloadError::InvalidPackage(ref msg) if msg.contains("上限")),
            "实际：{err:?}"
        );
        assert!(!has_temp_part_files(&dir.0));
    }

    #[test]
    fn rejects_package_missing_executable() {
        let dir = TestDir::new();
        let zip_bytes = build_zip(&[(
            "data/builtin/prices.json",
            br#"{"models":[]}"#,
            None,
            CompressionMethod::Stored,
        )]);
        let sha = sha256_hex(&zip_bytes);
        let (url, server) = spawn_static_server(zip_bytes.clone());
        let update = make_update(url, zip_bytes.len() as u64, sha);
        let cancel = AtomicBool::new(false);

        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        server.join().unwrap();

        assert!(
            matches!(err, DownloadError::InvalidPackage(ref msg) if msg.contains("pikatok.exe")),
            "实际：{err:?}"
        );
    }

    #[test]
    fn stall_timeout_triggers_on_stalled_body_stream() {
        let dir = TestDir::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            // 先发送部分字节，再停滞等待释放。
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\npart",
            );
            let _ = stream.flush();
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
        });

        let update = make_update(format!("http://{addr}/stall.zip"), 1024, "a".repeat(64));
        let cancel = AtomicBool::new(false);
        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_millis(150),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        let _ = release_tx.send(());
        server.join().unwrap();

        assert!(
            matches!(err, DownloadError::Timeout),
            "停滞超时应返回 Timeout，实际：{err:?}"
        );
        assert!(!has_temp_part_files(&dir.0));
    }

    #[test]
    fn cancels_during_download_and_removes_temp_file() {
        let dir = TestDir::new();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let chunk = vec![b'x'; 16 * 1024];
        let total = (chunk.len() * 4) as u64;
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_http_request(&mut stream);
            let header =
                format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n");
            if stream.write_all(header.as_bytes()).is_ok()
                && stream.write_all(&chunk).is_ok()
                && stream.flush().is_ok()
            {
                let _ = release_rx.recv_timeout(Duration::from_secs(3));
            }
        });

        let update = make_update(format!("http://{addr}/cancel.zip"), total, "a".repeat(64));
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_in_cb = Arc::clone(&cancel);
        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {
                // 收到第一批进度后立即取消。
                cancel_in_cb.store(true, Ordering::Relaxed);
            },
            &cancel,
            Duration::from_secs(3),
            false,
            is_loopback_url,
        )
        .unwrap_err();
        let _ = release_tx.send(());
        server.join().unwrap();

        assert!(
            matches!(err, DownloadError::Cancelled),
            "取消应返回 Cancelled，实际：{err:?}"
        );
        assert!(!has_temp_part_files(&dir.0));
    }

    #[test]
    fn rejects_asset_exceeding_max_download_bytes_without_request() {
        let dir = TestDir::new();
        let update = make_update(
            "http://127.0.0.1:1/too-large.zip".into(),
            MAX_DOWNLOAD_BYTES + 1,
            "a".repeat(64),
        );
        let cancel = AtomicBool::new(false);
        let requested = AtomicBool::new(false);

        let err = download_and_extract_with(
            &update,
            &dir.0,
            &mut |_| {},
            &cancel,
            Duration::from_secs(3),
            false,
            |_| {
                requested.store(true, Ordering::SeqCst);
                true
            },
        )
        .unwrap_err();

        assert!(
            matches!(err, DownloadError::InvalidPackage(ref msg) if msg.contains("上限")),
            "超限应返回明确错误，实际：{err:?}"
        );
        assert!(!requested.load(Ordering::SeqCst), "超限时不得发起下载请求");
        assert!(!has_temp_part_files(&dir.0));
    }
}
