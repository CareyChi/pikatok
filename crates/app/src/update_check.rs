//! 版本检查、比较与更新包摘要校验（dev-core.md C03、C09；ui.md §4.9）。

use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fmt::Write as _,
    io::{self, ErrorKind, Read},
    time::Duration,
};

use jiff::Timestamp;
use model::QuotaErrorKind;
use quota::{HttpClient, HttpRequest};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::settings::UpdateChannel;
#[cfg(windows)]
pub mod apply;
pub mod download;

/// 版本检查访问的主机，列入设置页的出站主机（architecture.md §6.2）。
pub const API_HOST: &str = "api.github.com";
/// 更新包下载允许的主机列表，列入设置页的出站主机（D133）。
pub use crate::price_update::DOWNLOAD_HOSTS;

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

const UPDATE_TIMEOUT: Duration = Duration::from_secs(20);
const SHA256_BUF_SIZE: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum CheckFailure {
    Network,
    Status(u16),
    Response,
}

/// 通道更新检查结果（ui.md §4.6、§4.9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    /// 通道下暂无可用版本。
    NoRelease,
    /// 当前已是最新版本。
    UpToDate,
    /// 发现可更新的新版本。
    Available(UpdateAvailable),
}

/// 发现的新版本信息，供更新浮窗与更新卡片使用（ui.md §4.1、§4.9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAvailable {
    /// 版本号（不含前缀 `v`，如 `0.1.3` 或 `0.1.3+abcdef12`）。
    pub version: String,
    /// 发行标签（如 `v0.1.3` 或 `v0.1.3+abcdef12`）。
    pub tag: String,
    /// 该版本所属的通道（正式版或每日构建）。
    pub channel: UpdateChannel,
    /// 发行页地址，由校验过的标签拼出。
    pub release_url: String,
    /// 当前平台的更新包资产；Linux 上为 `None`（仅打开发行页）。
    pub asset: Option<UpdateAsset>,
}

/// Windows 更新包资产信息（ui.md §4.9）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateAsset {
    /// 资产文件名，如 `pikatok-0.1.3-windows-x64.zip`。
    pub name: String,
    /// 资产下载地址。
    pub download_url: String,
    /// 资产字节大小。
    pub size: u64,
    /// 期望的 SHA-256 摘要（小写 64 位十六进制）。
    pub sha256: String,
}

/// 通道更新检查失败原因。
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum UpdateCheckError {
    #[error("网络请求失败")]
    Network,
    #[error("服务器返回状态码 {0}")]
    Status(u16),
    #[error("响应内容无效")]
    Response,
    #[error("未找到适配当前平台的更新包：{0}")]
    AssetMissing(String),
    #[error("更新包摘要字段缺失或格式无效")]
    InvalidDigest,
    #[error("当前版本号格式无效")]
    InvalidCurrentVersion,
}

/// SHA-256 摘要校验失败原因。
#[derive(Debug, thiserror::Error)]
pub enum VerifySha256Error {
    #[error("期望的 SHA-256 摘要格式无效")]
    InvalidFormat,
    #[error("SHA-256 摘要不符：期望 {expected}，实际 {actual}")]
    Mismatch { expected: String, actual: String },
    #[error("读取待校验内容失败：{0}")]
    Io(#[from] io::Error),
}

#[derive(Deserialize)]
struct ReleaseItem {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedVersion {
    base: [u64; 3],
    commit: Option<String>,
}

impl ParsedVersion {
    fn channel(&self) -> UpdateChannel {
        if self.commit.is_some() {
            UpdateChannel::Nightly
        } else {
            UpdateChannel::Release
        }
    }
}

struct CandidateRelease {
    tag: String,
    version: String,
    parsed: ParsedVersion,
    published_at: Timestamp,
    assets: Vec<ReleaseAsset>,
}

/// 按通道检查 GitHub Releases 列表，与当前版本比较并选出当前平台资产（ui.md §4.9）。
pub fn check_update(
    http: &dyn HttpClient,
    channel: UpdateChannel,
    current_version: &str,
    os: &str,
    arch: &str,
    simulate: bool,
) -> Result<UpdateCheckOutcome, UpdateCheckError> {
    let current =
        parse_release_version(current_version).ok_or(UpdateCheckError::InvalidCurrentVersion)?;
    let repository = REPOSITORY.trim_start_matches("https://github.com/");
    let request = HttpRequest {
        method: "GET".into(),
        url: format!("https://{API_HOST}/repos/{repository}/releases?per_page=100"),
        headers: BTreeMap::from([
            ("User-Agent".into(), format!("pikatok/{current_version}")),
            ("Accept".into(), "application/vnd.github+json".into()),
            ("X-GitHub-Api-Version".into(), "2022-11-28".into()),
        ]),
        body: None,
        allow_http: false,
    };
    let response = match http.send(&request, UPDATE_TIMEOUT) {
        Ok(response) => response,
        Err(error) if error.kind == QuotaErrorKind::Network => {
            return Err(UpdateCheckError::Network);
        }
        Err(_) => return Err(UpdateCheckError::Response),
    };
    match response.status {
        200 => select_update(&response.body, channel, &current, os, arch, simulate),
        404 => Ok(UpdateCheckOutcome::NoRelease),
        status => Err(UpdateCheckError::Status(status)),
    }
}

/// 流式计算 `reader` 的 SHA-256 并与 `expected` 比对。
/// `expected` 可带 `sha256:` 前缀或为 64 位十六进制字符串。
pub fn verify_sha256<R: Read>(mut reader: R, expected: &str) -> Result<(), VerifySha256Error> {
    let expected = normalize_sha256(expected, false).ok_or(VerifySha256Error::InvalidFormat)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; SHA256_BUF_SIZE];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(VerifySha256Error::Io(error)),
        }
    }
    let digest = hasher.finalize();
    let mut actual = String::with_capacity(64);
    for byte in digest {
        let _ = write!(actual, "{byte:02x}");
    }
    if actual == expected {
        Ok(())
    } else {
        Err(VerifySha256Error::Mismatch { expected, actual })
    }
}

fn select_update(
    body: &[u8],
    channel: UpdateChannel,
    current: &ParsedVersion,
    os: &str,
    arch: &str,
    simulate: bool,
) -> Result<UpdateCheckOutcome, UpdateCheckError> {
    let items: Vec<ReleaseItem> =
        serde_json::from_slice(body).map_err(|_| UpdateCheckError::Response)?;
    let releases: Vec<CandidateRelease> = items.into_iter().filter_map(parse_candidate).collect();

    // 若当前版本仍在最近 100 条列表中，取其发布时间用于同基准版本比较。
    let current_published_at = releases
        .iter()
        .find(|item| item.parsed == *current)
        .map(|item| item.published_at);

    let best = releases
        .into_iter()
        .filter(|item| match channel {
            UpdateChannel::Release => item.parsed.channel() == UpdateChannel::Release,
            UpdateChannel::Nightly => true,
        })
        .max_by(compare_candidates);

    let Some(best) = best else {
        return Ok(UpdateCheckOutcome::NoRelease);
    };

    if !simulate && !is_newer_than_current(&best, current, current_published_at) {
        return Ok(UpdateCheckOutcome::UpToDate);
    }

    let asset = select_asset(&best, os, arch)?;
    let release_url = format!("{REPOSITORY}/releases/tag/{}", best.tag);
    Ok(UpdateCheckOutcome::Available(UpdateAvailable {
        channel: best.parsed.channel(),
        version: best.version,
        tag: best.tag,
        release_url,
        asset,
    }))
}

fn parse_candidate(item: ReleaseItem) -> Option<CandidateRelease> {
    if item.draft {
        return None;
    }
    let version = item.tag_name.strip_prefix('v')?;
    let parsed = parse_release_version(version)?;
    let expected_prerelease = parsed.commit.is_some();
    if item.prerelease != expected_prerelease {
        return None;
    }
    let published_at: Timestamp = item.published_at?.parse().ok()?;
    Some(CandidateRelease {
        version: version.to_owned(),
        tag: item.tag_name,
        parsed,
        published_at,
        assets: item.assets,
    })
}

/// 候选版本排序：先比主.次.修订，再比发布时间，时间也相同时正式版优先于每日构建。
fn compare_candidates(a: &CandidateRelease, b: &CandidateRelease) -> Ordering {
    a.parsed
        .base
        .cmp(&b.parsed.base)
        .then_with(|| a.published_at.cmp(&b.published_at))
        .then_with(|| a.parsed.commit.is_none().cmp(&b.parsed.commit.is_none()))
}

/// 按 ui.md §4.9 判定候选版本是否高于当前版本。
fn is_newer_than_current(
    candidate: &CandidateRelease,
    current: &ParsedVersion,
    current_published_at: Option<Timestamp>,
) -> bool {
    match candidate.parsed.base.cmp(&current.base) {
        Ordering::Greater => true,
        Ordering::Less => false,
        Ordering::Equal => {
            let published_later =
                current_published_at.is_none_or(|current_ts| candidate.published_at > current_ts);
            if candidate.parsed.commit.is_some() {
                candidate.parsed.commit != current.commit && published_later
            } else {
                current.commit.is_some() && published_later
            }
        }
    }
}

fn select_asset(
    release: &CandidateRelease,
    os: &str,
    arch: &str,
) -> Result<Option<UpdateAsset>, UpdateCheckError> {
    if os == "linux" {
        return Ok(None);
    }
    if os != "windows" {
        return Err(UpdateCheckError::AssetMissing(format!(
            "不支持的系统：{os}"
        )));
    }
    let Some(arch_suffix) = asset_arch(arch) else {
        return Err(UpdateCheckError::AssetMissing(format!(
            "不支持的架构：{arch}"
        )));
    };
    // 开发版资产文件名中 `+` 写作 `-`（dev-core.md §9.2）。
    let asset_version = release.version.replace('+', "-");
    let expected_name = format!("pikatok-{asset_version}-windows-{arch_suffix}.zip");
    let Some(asset) = release
        .assets
        .iter()
        .find(|item| item.name == expected_name)
    else {
        return Err(UpdateCheckError::AssetMissing(expected_name));
    };
    if asset.size == 0 || !asset.browser_download_url.starts_with("https://") {
        return Err(UpdateCheckError::Response);
    }
    let Some(sha256) = asset
        .digest
        .as_deref()
        .and_then(|digest| normalize_sha256(digest, true))
    else {
        return Err(UpdateCheckError::InvalidDigest);
    };
    Ok(Some(UpdateAsset {
        name: asset.name.clone(),
        download_url: asset.browser_download_url.clone(),
        size: asset.size,
        sha256,
    }))
}

fn asset_arch(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" | "x64" => Some("x64"),
        "aarch64" | "arm64" => Some("arm64"),
        _ => None,
    }
}

/// 校验并归一化 SHA-256 摘要为 64 位小写十六进制。
/// `require_prefix` 为 `true` 时要求带 `sha256:` 前缀（GitHub Releases `digest` 字段格式）。
fn normalize_sha256(text: &str, require_prefix: bool) -> Option<String> {
    let hex = if require_prefix {
        text.strip_prefix("sha256:")?
    } else {
        text.strip_prefix("sha256:").unwrap_or(text)
    };
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(hex.to_ascii_lowercase())
}

/// 解析 `X.Y.Z` 或 `X.Y.Z+<8位十六进制提交>`。
fn parse_release_version(text: &str) -> Option<ParsedVersion> {
    if let Some((base_text, commit)) = text.split_once('+') {
        let base = parse_version(base_text)?;
        if commit.len() != 8 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        Some(ParsedVersion {
            base,
            commit: Some(commit.to_ascii_lowercase()),
        })
    } else {
        Some(ParsedVersion {
            base: parse_version(text)?,
            commit: None,
        })
    }
}

/// `主.次.修订号`，按三段数值比较大小。
fn parse_version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.').map(|part| part.parse().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

#[cfg(test)]
mod tests {
    use quota::{HttpResponse, QuotaError};

    use super::*;

    /// 供 `check_update` 测试使用的模拟客户端，校验请求参数且不访问网络。
    struct FakeReleasesHttp {
        expected_user_agent: String,
        reply: Result<(u16, String), QuotaErrorKind>,
    }

    impl FakeReleasesHttp {
        fn ok(current_version: &str, body: impl Into<String>) -> Self {
            Self {
                expected_user_agent: format!("pikatok/{current_version}"),
                reply: Ok((200, body.into())),
            }
        }

        fn status(current_version: &str, status: u16) -> Self {
            Self {
                expected_user_agent: format!("pikatok/{current_version}"),
                reply: Ok((status, "{}".into())),
            }
        }

        fn err(current_version: &str, kind: QuotaErrorKind) -> Self {
            Self {
                expected_user_agent: format!("pikatok/{current_version}"),
                reply: Err(kind),
            }
        }
    }

    impl HttpClient for FakeReleasesHttp {
        fn send(
            &self,
            request: &HttpRequest,
            timeout: Duration,
        ) -> Result<HttpResponse, QuotaError> {
            assert_eq!(request.method, "GET");
            assert_eq!(
                request.url,
                "https://api.github.com/repos/CareyChi/pikatok/releases?per_page=100"
            );
            assert_eq!(request.headers["User-Agent"], self.expected_user_agent);
            assert_eq!(request.headers["Accept"], "application/vnd.github+json");
            assert_eq!(request.headers["X-GitHub-Api-Version"], "2022-11-28");
            assert_eq!(timeout, UPDATE_TIMEOUT);
            assert!(!request.allow_http);
            match &self.reply {
                Ok((status, body)) => Ok(HttpResponse {
                    status: *status,
                    location: None,
                    body: body.as_bytes().to_vec(),
                }),
                Err(kind) => Err(QuotaError {
                    kind: *kind,
                    message: "虚构错误".into(),
                }),
            }
        }
    }

    const SAMPLE_SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn release_json(
        tag: &str,
        prerelease: bool,
        draft: bool,
        published_at: &str,
        assets: &[(&str, u64, Option<&str>)],
    ) -> serde_json::Value {
        let assets: Vec<_> = assets
            .iter()
            .map(|(name, size, digest)| {
                serde_json::json!({
                    "name": name,
                    "browser_download_url": format!("https://example.com/releases/download/{tag}/{name}"),
                    "size": size,
                    "digest": digest,
                })
            })
            .collect();
        serde_json::json!({
            "tag_name": tag,
            "prerelease": prerelease,
            "draft": draft,
            "published_at": published_at,
            "assets": assets,
        })
    }

    #[test]
    fn release_channel_compares_semver_and_ignores_prerelease_and_draft() {
        let digest = format!("sha256:{SAMPLE_SHA256}");
        let body = serde_json::Value::Array(vec![
            release_json(
                "v1.3.0",
                false,
                true,
                "2026-12-10T12:00:00Z",
                &[("pikatok-1.3.0-windows-x64.zip", 1024, Some(&digest))],
            ),
            release_json(
                "v1.2.5+abcdef12",
                true,
                false,
                "2026-12-10T11:00:00Z",
                &[(
                    "pikatok-1.2.5-abcdef12-windows-x64.zip",
                    1024,
                    Some(&digest),
                )],
            ),
            release_json(
                "v1.2.4",
                false,
                false,
                "2026-12-10T10:00:00Z",
                &[("pikatok-1.2.4-windows-x64.zip", 2048, Some(&digest))],
            ),
        ])
        .to_string();

        // 更高正式版：忽略草稿 v1.3.0 与预发行 v1.2.5+abcdef12，命中 v1.2.4
        let outcome = check_update(
            &FakeReleasesHttp::ok("1.2.3", &body),
            UpdateChannel::Release,
            "1.2.3",
            "windows",
            "x86_64",
            false,
        )
        .unwrap();
        assert_eq!(
            outcome,
            UpdateCheckOutcome::Available(UpdateAvailable {
                version: "1.2.4".into(),
                tag: "v1.2.4".into(),
                channel: UpdateChannel::Release,
                release_url: "https://github.com/CareyChi/pikatok/releases/tag/v1.2.4".into(),
                asset: Some(UpdateAsset {
                    name: "pikatok-1.2.4-windows-x64.zip".into(),
                    download_url:
                        "https://example.com/releases/download/v1.2.4/pikatok-1.2.4-windows-x64.zip"
                            .into(),
                    size: 2048,
                    sha256: SAMPLE_SHA256.into(),
                }),
            })
        );

        // 相同或更低：返回已是最新
        for current in ["1.2.4", "1.2.5", "2.0.0"] {
            let outcome = check_update(
                &FakeReleasesHttp::ok(current, &body),
                UpdateChannel::Release,
                current,
                "windows",
                "x86_64",
                false,
            )
            .unwrap();
            assert_eq!(outcome, UpdateCheckOutcome::UpToDate, "{current}");
        }

        // 只有预发行版本时，正式版通道返回暂无可用版本
        let prerelease_only = serde_json::Value::Array(vec![release_json(
            "v1.2.5+abcdef12",
            true,
            false,
            "2026-12-10T11:00:00Z",
            &[(
                "pikatok-1.2.5-abcdef12-windows-x64.zip",
                1024,
                Some(&digest),
            )],
        )])
        .to_string();
        assert_eq!(
            check_update(
                &FakeReleasesHttp::ok("1.2.3", prerelease_only),
                UpdateChannel::Release,
                "1.2.3",
                "windows",
                "x86_64",
                false,
            )
            .unwrap(),
            UpdateCheckOutcome::NoRelease
        );
    }

    #[test]
    fn simulate_update_uses_best_candidate_even_when_same_or_older() {
        let body = serde_json::json!([
            release_json("v1.2.3", false, false, "2026-12-10T09:00:00Z", &[]),
            release_json("v1.2.4", false, false, "2026-12-10T10:00:00Z", &[]),
            release_json("v1.2.5+abcdef12", true, false, "2026-12-10T11:00:00Z", &[]),
        ])
        .to_string();

        for current in ["1.2.4", "1.2.5"] {
            let outcome = check_update(
                &FakeReleasesHttp::ok(current, &body),
                UpdateChannel::Release,
                current,
                "linux",
                "x86_64",
                true,
            )
            .unwrap();
            let UpdateCheckOutcome::Available(available) = outcome else {
                panic!("模拟更新应返回可用发行版，实际为 {outcome:?}");
            };
            assert_eq!(available.version, "1.2.4");
            assert_eq!(available.asset, None);
        }

        assert_eq!(
            check_update(
                &FakeReleasesHttp::ok("1.2.4", &body),
                UpdateChannel::Release,
                "1.2.4",
                "windows",
                "x86_64",
                true,
            ),
            Err(UpdateCheckError::AssetMissing(
                "pikatok-1.2.4-windows-x64.zip".into()
            ))
        );
    }

    #[test]
    fn empty_release_list_returns_no_release_with_or_without_simulation() {
        for simulate in [false, true] {
            assert_eq!(
                check_update(
                    &FakeReleasesHttp::ok("1.2.4", "[]"),
                    UpdateChannel::Release,
                    "1.2.4",
                    "windows",
                    "x86_64",
                    simulate,
                ),
                Ok(UpdateCheckOutcome::NoRelease)
            );
        }
    }

    #[test]
    fn nightly_channel_handles_same_base_commit_and_timestamp() {
        let digest = format!("sha256:{SAMPLE_SHA256}");

        // 同基准版本、不同提交、发布时间更晚 -> 有更新
        let newer_commit = serde_json::Value::Array(vec![
            release_json(
                "v0.1.3+22222222",
                true,
                false,
                "2026-12-10T11:00:00Z",
                &[(
                    "pikatok-0.1.3-22222222-windows-x64.zip",
                    4096,
                    Some(&digest),
                )],
            ),
            release_json(
                "v0.1.3+11111111",
                true,
                false,
                "2026-12-10T10:00:00Z",
                &[(
                    "pikatok-0.1.3-11111111-windows-x64.zip",
                    4096,
                    Some(&digest),
                )],
            ),
        ])
        .to_string();
        let outcome = check_update(
            &FakeReleasesHttp::ok("0.1.3+11111111", &newer_commit),
            UpdateChannel::Nightly,
            "0.1.3+11111111",
            "windows",
            "x64",
            false,
        )
        .unwrap();
        assert!(matches!(
            outcome,
            UpdateCheckOutcome::Available(UpdateAvailable {
                ref version,
                channel: UpdateChannel::Nightly,
                ..
            }) if version == "0.1.3+22222222"
        ));

        // 已经是最新提交（同版本同提交）-> 已是最新
        assert_eq!(
            check_update(
                &FakeReleasesHttp::ok("0.1.3+22222222", &newer_commit),
                UpdateChannel::Nightly,
                "0.1.3+22222222",
                "windows",
                "x64",
                false,
            )
            .unwrap(),
            UpdateCheckOutcome::UpToDate
        );

        // 同基准版本、不同提交、但候选发布时间早于当前 -> 已是最新
        let older_candidate = serde_json::Value::Array(vec![
            release_json("v0.1.3+22222222", true, false, "2026-12-10T11:00:00Z", &[]),
            release_json("v0.1.3+11111111", true, false, "2026-12-10T10:00:00Z", &[]),
        ])
        .to_string();
        assert_eq!(
            check_update(
                &FakeReleasesHttp::ok("0.1.3+22222222", older_candidate),
                UpdateChannel::Nightly,
                "0.1.3+22222222",
                "windows",
                "x64",
                false,
            )
            .unwrap(),
            UpdateCheckOutcome::UpToDate
        );

        // 当前是每日构建，同基准版本的正式版发布时间更晚 -> 可升级到正式版
        let stable_later = serde_json::Value::Array(vec![
            release_json(
                "v0.1.3",
                false,
                false,
                "2026-12-10T12:00:00Z",
                &[("pikatok-0.1.3-windows-x64.zip", 4096, Some(&digest))],
            ),
            release_json("v0.1.3+11111111", true, false, "2026-12-10T10:00:00Z", &[]),
        ])
        .to_string();
        let outcome = check_update(
            &FakeReleasesHttp::ok("0.1.3+11111111", stable_later),
            UpdateChannel::Nightly,
            "0.1.3+11111111",
            "windows",
            "x64",
            false,
        )
        .unwrap();
        assert!(matches!(
            outcome,
            UpdateCheckOutcome::Available(UpdateAvailable {
                ref version,
                channel: UpdateChannel::Release,
                ..
            }) if version == "0.1.3"
        ));
    }

    #[test]
    fn asset_selection_covers_x64_arm64_linux_missing_and_digest() {
        let digest = format!("sha256:{}", SAMPLE_SHA256.to_ascii_uppercase());
        let body = serde_json::Value::Array(vec![release_json(
            "v0.2.0",
            false,
            false,
            "2026-12-10T10:00:00Z",
            &[
                ("pikatok-0.2.0-windows-x64.zip", 1000, Some(&digest)),
                ("pikatok-0.2.0-windows-arm64.zip", 2000, Some(&digest)),
            ],
        )])
        .to_string();

        // Windows arm64（aarch64 与 arm64 均可）
        for arch in ["aarch64", "arm64"] {
            let outcome = check_update(
                &FakeReleasesHttp::ok("0.1.0", &body),
                UpdateChannel::Release,
                "0.1.0",
                "windows",
                arch,
                false,
            )
            .unwrap();
            let UpdateCheckOutcome::Available(available) = outcome else {
                panic!("应返回 Available");
            };
            let asset = available.asset.unwrap();
            assert_eq!(asset.name, "pikatok-0.2.0-windows-arm64.zip");
            assert_eq!(asset.size, 2000);
            assert_eq!(asset.sha256, SAMPLE_SHA256);
        }

        // Linux 不选资产，只返回发行页地址
        let outcome = check_update(
            &FakeReleasesHttp::ok("0.1.0", &body),
            UpdateChannel::Release,
            "0.1.0",
            "linux",
            "x86_64",
            false,
        )
        .unwrap();
        assert_eq!(
            outcome,
            UpdateCheckOutcome::Available(UpdateAvailable {
                version: "0.2.0".into(),
                tag: "v0.2.0".into(),
                channel: UpdateChannel::Release,
                release_url: "https://github.com/CareyChi/pikatok/releases/tag/v0.2.0".into(),
                asset: None,
            })
        );

        // 缺少对应架构资产
        let x64_only = serde_json::Value::Array(vec![release_json(
            "v0.2.0",
            false,
            false,
            "2026-12-10T10:00:00Z",
            &[("pikatok-0.2.0-windows-x64.zip", 1000, Some(&digest))],
        )])
        .to_string();
        assert_eq!(
            check_update(
                &FakeReleasesHttp::ok("0.1.0", x64_only),
                UpdateChannel::Release,
                "0.1.0",
                "windows",
                "aarch64",
                false,
            ),
            Err(UpdateCheckError::AssetMissing(
                "pikatok-0.2.0-windows-arm64.zip".into()
            ))
        );

        // 摘要缺失或格式非法
        for bad_digest in [None, Some("md5:1234"), Some("sha256:not-a-valid-hex")] {
            let bad_body = serde_json::Value::Array(vec![release_json(
                "v0.2.0",
                false,
                false,
                "2026-12-10T10:00:00Z",
                &[("pikatok-0.2.0-windows-x64.zip", 1000, bad_digest)],
            )])
            .to_string();
            assert_eq!(
                check_update(
                    &FakeReleasesHttp::ok("0.1.0", bad_body),
                    UpdateChannel::Release,
                    "0.1.0",
                    "windows",
                    "x86_64",
                    false,
                ),
                Err(UpdateCheckError::InvalidDigest)
            );
        }
    }

    #[test]
    fn check_update_handles_http_and_input_errors() {
        assert_eq!(
            check_update(
                &FakeReleasesHttp::status("0.1.0", 404),
                UpdateChannel::Release,
                "0.1.0",
                "windows",
                "x86_64",
                false,
            ),
            Ok(UpdateCheckOutcome::NoRelease)
        );
        assert_eq!(
            check_update(
                &FakeReleasesHttp::status("0.1.0", 403),
                UpdateChannel::Release,
                "0.1.0",
                "windows",
                "x86_64",
                false,
            ),
            Err(UpdateCheckError::Status(403))
        );
        assert_eq!(
            check_update(
                &FakeReleasesHttp::err("0.1.0", QuotaErrorKind::Network),
                UpdateChannel::Release,
                "0.1.0",
                "windows",
                "x86_64",
                false,
            ),
            Err(UpdateCheckError::Network)
        );
        assert_eq!(
            check_update(
                &FakeReleasesHttp::err("0.1.0", QuotaErrorKind::BadResponse),
                UpdateChannel::Release,
                "0.1.0",
                "windows",
                "x86_64",
                false,
            ),
            Err(UpdateCheckError::Response)
        );
        assert_eq!(
            check_update(
                &FakeReleasesHttp::ok("0.1.0", "not json"),
                UpdateChannel::Release,
                "0.1.0",
                "windows",
                "x86_64",
                false,
            ),
            Err(UpdateCheckError::Response)
        );
        assert_eq!(
            check_update(
                &FakeReleasesHttp::ok("bad", "[]"),
                UpdateChannel::Release,
                "bad",
                "windows",
                "x86_64",
                false,
            ),
            Err(UpdateCheckError::InvalidCurrentVersion)
        );
    }

    #[test]
    fn verify_sha256_streaming_match_mismatch_and_invalid_format() {
        // 超过单次 64 KiB 缓冲的流式输入
        let payload = vec![b'a'; 150 * 1024];
        let mut expected_hasher = Sha256::new();
        expected_hasher.update(&payload);
        let expected_hex: String = expected_hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        // 相符（纯 hex 与带 sha256: 前缀、大小写不敏感）
        verify_sha256(payload.as_slice(), &expected_hex).unwrap();
        verify_sha256(
            payload.as_slice(),
            &format!("sha256:{}", expected_hex.to_ascii_uppercase()),
        )
        .unwrap();

        // 不符
        let wrong = "0".repeat(64);
        assert!(matches!(
            verify_sha256(payload.as_slice(), &wrong),
            Err(VerifySha256Error::Mismatch { ref expected, ref actual })
                if expected == &wrong && actual == &expected_hex
        ));

        // 格式错误
        for invalid in [
            "",
            "sha256:",
            "sha256:1234",
            &format!("md5:{expected_hex}"),
            &format!("sha256:{}g", "0".repeat(63)),
        ] {
            assert!(
                matches!(
                    verify_sha256(payload.as_slice(), invalid),
                    Err(VerifySha256Error::InvalidFormat)
                ),
                "{invalid}"
            );
        }
    }
}
