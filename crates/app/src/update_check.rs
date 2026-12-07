//! 手动版本检查：查询仓库的最新正式 Release 并与当前版本比较（dev-core.md C03）。

use std::{collections::BTreeMap, time::Duration};

use model::QuotaErrorKind;
use quota::{HttpClient, HttpRequest};
use serde::Deserialize;

/// 版本检查访问的主机，列入设置页的出站主机（architecture.md §6.2）。
pub const API_HOST: &str = "api.github.com";

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateCheck {
    Latest,
    /// 有新版本，携带其 Release 页面地址。
    Available(String),
    NoRelease,
    Failed(CheckFailure),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CheckFailure {
    Network,
    Status(u16),
    Response,
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
}

/// 请求一次 `releases/latest`（不含草稿与预发布），与 `current` 比较。
pub fn check_latest(http: &dyn HttpClient, current: &str) -> UpdateCheck {
    let repository = REPOSITORY.trim_start_matches("https://github.com/");
    let request = HttpRequest {
        method: "GET".into(),
        url: format!("https://{API_HOST}/repos/{repository}/releases/latest"),
        headers: BTreeMap::from([("User-Agent".into(), "pikatok".into())]),
        body: None,
        allow_http: false,
    };
    let response = match http.send(&request, TIMEOUT) {
        Ok(response) => response,
        Err(error) if error.kind == QuotaErrorKind::Network => {
            return UpdateCheck::Failed(CheckFailure::Network);
        }
        Err(_) => return UpdateCheck::Failed(CheckFailure::Response),
    };
    match response.status {
        200 => compare(&response.body, current),
        404 => UpdateCheck::NoRelease,
        status => UpdateCheck::Failed(CheckFailure::Status(status)),
    }
}

fn compare(body: &[u8], current: &str) -> UpdateCheck {
    let current = parse_version(current).expect("当前版本号须为 X.Y.Z");
    let latest = serde_json::from_slice::<Release>(body)
        .ok()
        .and_then(|release| {
            let version = parse_version(release.tag_name.strip_prefix('v')?)?;
            Some((version, release.tag_name))
        });
    match latest {
        // 页面地址由校验过的标签拼出，不把响应中的任意字符串交给系统打开
        Some((version, tag)) if version > current => {
            UpdateCheck::Available(format!("{REPOSITORY}/releases/tag/{tag}"))
        }
        Some(_) => UpdateCheck::Latest,
        None => UpdateCheck::Failed(CheckFailure::Response),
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

    /// 返回固定结果的客户端，不访问网络。
    struct FakeHttp(Result<(u16, &'static str), QuotaErrorKind>);

    impl HttpClient for FakeHttp {
        fn send(
            &self,
            request: &HttpRequest,
            _timeout: Duration,
        ) -> Result<HttpResponse, QuotaError> {
            assert_eq!(request.method, "GET");
            assert_eq!(
                request.url,
                "https://api.github.com/repos/CareyChi/pikatok/releases/latest"
            );
            assert_eq!(request.headers["User-Agent"], "pikatok");
            assert!(!request.allow_http);
            match self.0 {
                Ok((status, body)) => Ok(HttpResponse {
                    status,
                    location: None,
                    body: body.as_bytes().to_vec(),
                }),
                Err(kind) => Err(QuotaError {
                    kind,
                    message: "虚构错误".into(),
                }),
            }
        }
    }

    fn check(status: u16, body: &'static str) -> UpdateCheck {
        check_latest(&FakeHttp(Ok((status, body))), "1.2.3")
    }

    #[test]
    fn newer_release_links_to_its_page() {
        let body = r#"{"tag_name":"v1.10.0","html_url":"https://example.com/other","assets":[]}"#;
        assert_eq!(
            check(200, body),
            UpdateCheck::Available(
                "https://github.com/CareyChi/pikatok/releases/tag/v1.10.0".into()
            )
        );
    }

    #[test]
    fn versions_compare_by_number() {
        for tag in ["v1.2.4", "v1.3.0", "v2.0.0", "v1.10.0"] {
            let newer = parse_version(&tag[1..]).unwrap() > parse_version("1.2.3").unwrap();
            assert!(newer, "{tag}");
        }
        for body in [
            r#"{"tag_name":"v1.2.3"}"#,
            r#"{"tag_name":"v1.2.2"}"#,
            r#"{"tag_name":"v0.9.9"}"#,
        ] {
            assert_eq!(check(200, body), UpdateCheck::Latest, "{body}");
        }
    }

    #[test]
    fn unreadable_responses_fail() {
        for body in [
            "",
            "<html></html>",
            "{}",
            r#"{"tag_name":null}"#,
            r#"{"tag_name":"1.3.0"}"#,
            r#"{"tag_name":"v1.3"}"#,
            r#"{"tag_name":"v1.3.0.1"}"#,
            r#"{"tag_name":"v1.3.0-rc.1"}"#,
        ] {
            assert_eq!(
                check(200, body),
                UpdateCheck::Failed(CheckFailure::Response),
                "{body}"
            );
        }
    }

    #[test]
    fn statuses_and_transport_errors() {
        assert_eq!(check(404, "{}"), UpdateCheck::NoRelease);
        assert_eq!(
            check(403, "{}"),
            UpdateCheck::Failed(CheckFailure::Status(403))
        );
        for (kind, failure) in [
            (QuotaErrorKind::Network, CheckFailure::Network),
            (QuotaErrorKind::BadResponse, CheckFailure::Response),
        ] {
            assert_eq!(
                check_latest(&FakeHttp(Err(kind)), "1.2.3"),
                UpdateCheck::Failed(failure)
            );
        }
    }
}
