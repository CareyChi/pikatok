//! 手动价格表更新：下载最新正式 Release 的附件，与当前内置层比较，确认后保存（pricing.md §8.1）。

use std::{
    collections::BTreeMap,
    path::Path,
    time::{Duration, Instant},
};

use model::QuotaErrorKind;
use pricing::{ModelChange, PendingUpdate, PriceError, PriceTable, UPDATE_FILE, save_update};
use quota::{HttpClient, HttpRequest};

use crate::{pricing_sync::load_builtin, update_check::CheckFailure};

/// 价格表下载访问的主机：附件地址所在主机与其重定向到的附件存储主机。
/// 列入设置页的出站主机（architecture.md §6.2），重定向只跟随到这些主机。
pub const DOWNLOAD_HOSTS: [&str; 2] = ["github.com", "release-assets.githubusercontent.com"];

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
/// 全部跳转合计的超时。
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REDIRECTS: usize = 3;

#[derive(Debug, PartialEq, Eq)]
pub enum PriceCheck {
    NoChanges,
    Available(Box<AvailableUpdate>),
    /// 没有正式 Release，或最新 Release 没有价格表附件。
    NotPublished,
    Failed(CheckFailure),
}

/// 待用户确认的更新。
#[derive(Debug, PartialEq, Eq)]
pub struct AvailableUpdate {
    /// 比较时的内置层。
    base: PriceTable,
    pending: PendingUpdate,
}

impl AvailableUpdate {
    pub fn changes(&self) -> &[ModelChange] {
        &self.pending.changes
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PriceApply {
    Saved,
    /// 内置层在检查之后发生了变化，未保存，需重新检查。
    Stale,
}

/// 下载价格表并与数据目录对应的内置层比较。
pub fn check_price_update(http: &dyn HttpClient, data_dir: &Path) -> PriceCheck {
    let bytes = match download(http) {
        Ok(bytes) => bytes,
        Err(result) => return result,
    };
    let layer = load_builtin(data_dir);
    match layer.check_update(&bytes) {
        Ok(pending) if pending.changes.is_empty() => PriceCheck::NoChanges,
        Ok(pending) => PriceCheck::Available(Box::new(AvailableUpdate {
            base: layer.table,
            pending,
        })),
        Err(error) => {
            eprintln!("下载的价格表无效：{error}");
            PriceCheck::Failed(CheckFailure::Response)
        }
    }
}

/// 保存用户确认的更新。
pub fn apply_price_update(
    data_dir: &Path,
    update: &AvailableUpdate,
) -> Result<PriceApply, PriceError> {
    if load_builtin(data_dir).table != update.base {
        return Ok(PriceApply::Stale);
    }
    save_update(data_dir.join(UPDATE_FILE), &update.pending)?;
    Ok(PriceApply::Saved)
}

/// 响应体上限由传输层执行，内容上限由 `check_update` 执行。
fn download(http: &dyn HttpClient) -> Result<Vec<u8>, PriceCheck> {
    let mut request = HttpRequest {
        method: "GET".into(),
        url: format!("{REPOSITORY}/releases/latest/download/prices.json"),
        headers: BTreeMap::from([("User-Agent".into(), "pikatok".into())]),
        body: None,
        allow_http: false,
    };
    let deadline = Instant::now() + TIMEOUT;
    let network = PriceCheck::Failed(CheckFailure::Network);
    let invalid = PriceCheck::Failed(CheckFailure::Response);
    for _ in 0..=MAX_REDIRECTS {
        let Some(timeout) = deadline.checked_duration_since(Instant::now()) else {
            return Err(network);
        };
        let response = match http.send(&request, timeout) {
            Ok(response) => response,
            Err(error) if error.kind == QuotaErrorKind::Network => return Err(network),
            Err(_) => return Err(invalid),
        };
        match response.status {
            200 => return Ok(response.body),
            404 => return Err(PriceCheck::NotPublished),
            301 | 302 | 303 | 307 | 308 => match response.location {
                Some(location) if allowed(&location) => request.url = location,
                _ => return Err(invalid),
            },
            status => return Err(PriceCheck::Failed(CheckFailure::Status(status))),
        }
    }
    Err(invalid)
}

fn allowed(url: &str) -> bool {
    url.strip_prefix("https://")
        .and_then(|rest| rest.split(['/', '?', '#']).next())
        .is_some_and(|host| DOWNLOAD_HOSTS.contains(&host))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::PathBuf,
        sync::{
            Mutex,
            atomic::{AtomicU64, Ordering},
        },
    };

    use jiff::civil::date;
    use pricing::UPDATE_MAX_BYTES;
    use quota::{HttpResponse, QuotaError};

    use super::*;

    const LATEST: &str = "https://github.com/CareyChi/pikatok/releases/latest/download/prices.json";
    const TAGGED: &str = "https://github.com/CareyChi/pikatok/releases/download/v9.0.0/prices.json";
    const STORED: &str = "https://release-assets.githubusercontent.com/example?sig=fictional";

    type Reply = Result<(u16, Option<&'static str>, Vec<u8>), QuotaErrorKind>;

    /// 按顺序返回固定响应并记录请求地址，不访问网络。
    struct FakeHttp {
        replies: Mutex<Vec<Reply>>,
        urls: Mutex<Vec<String>>,
    }

    impl FakeHttp {
        fn new(replies: impl IntoIterator<Item = Reply>) -> Self {
            Self {
                replies: Mutex::new(replies.into_iter().collect()),
                urls: Mutex::default(),
            }
        }

        fn serving(body: &str) -> Self {
            Self::new([
                Ok((302, Some(TAGGED), Vec::new())),
                Ok((302, Some(STORED), Vec::new())),
                Ok((200, None, body.as_bytes().to_vec())),
            ])
        }

        fn urls(&self) -> Vec<String> {
            self.urls.lock().unwrap().clone()
        }
    }

    impl HttpClient for FakeHttp {
        fn send(
            &self,
            request: &HttpRequest,
            timeout: Duration,
        ) -> Result<HttpResponse, QuotaError> {
            assert_eq!(request.method, "GET");
            assert_eq!(request.headers["User-Agent"], "pikatok");
            assert!(!request.allow_http);
            assert!(timeout <= TIMEOUT);
            self.urls.lock().unwrap().push(request.url.clone());
            match self.replies.lock().unwrap().remove(0) {
                Ok((status, location, body)) => Ok(HttpResponse {
                    status,
                    location: location.map(str::to_owned),
                    body,
                }),
                Err(kind) => Err(QuotaError {
                    kind,
                    message: "虚构错误".into(),
                }),
            }
        }
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            crate::resources::init_from_repository();
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "pikatok-price-update-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn prices(checked: &str, input: &str) -> String {
        format!(
            r#"{{"models": [{{
  "id": "example-alpha",
  "name": "Example Alpha",
  "match": ["example-alpha"],
  "provider": "example",
  "currency": "USD",
  "basis": "prompt_total",
  "source_url": "https://example.com/pricing",
  "checked": "{checked}",
  "prices": [
    {{"from": "2026-01-01", "service_tier": "standard", "input": "{input}", "output": "2.00"}}
  ]
}}]}}"#
        )
    }

    fn available(http: &FakeHttp, data_dir: &Path) -> Box<AvailableUpdate> {
        match check_price_update(http, data_dir) {
            PriceCheck::Available(update) => update,
            other => panic!("应有可用更新：{other:?}"),
        }
    }

    #[test]
    fn follows_asset_redirects_then_saves_confirmed_update() {
        let dir = TempDir::new();
        let http = FakeHttp::serving(&prices("2026-01-01", "1.00"));
        let update = available(&http, &dir.0);
        assert_eq!(http.urls(), [LATEST, TAGGED, STORED]);
        assert_eq!(
            update.changes(),
            [ModelChange::Added {
                id: "example-alpha".into(),
                name: "Example Alpha".into(),
                checked: date(2026, 1, 1),
            }]
        );
        // 确认前不写文件
        assert!(!dir.0.join(UPDATE_FILE).exists());
        assert_eq!(
            apply_price_update(&dir.0, &update).unwrap(),
            PriceApply::Saved
        );

        let same = FakeHttp::serving(&prices("2026-01-01", "1.00"));
        assert_eq!(check_price_update(&same, &dir.0), PriceCheck::NoChanges);

        let newer = FakeHttp::serving(&prices("2026-02-01", "3.00"));
        assert_eq!(
            available(&newer, &dir.0).changes(),
            [ModelChange::Replaced {
                id: "example-alpha".into(),
                name: "Example Alpha".into(),
                previous: date(2026, 1, 1),
                checked: date(2026, 2, 1),
            }]
        );
    }

    #[test]
    fn changed_builtin_layer_discards_pending_update() {
        let dir = TempDir::new();
        let update = available(&FakeHttp::serving(&prices("2026-01-01", "1.00")), &dir.0);
        let other = prices("2026-03-01", "5.00");
        fs::write(dir.0.join(UPDATE_FILE), &other).unwrap();

        assert_eq!(
            apply_price_update(&dir.0, &update).unwrap(),
            PriceApply::Stale
        );
        assert_eq!(fs::read_to_string(dir.0.join(UPDATE_FILE)).unwrap(), other);
    }

    #[test]
    fn statuses_and_transport_errors() {
        let dir = TempDir::new();
        let check = |reply: Reply| check_price_update(&FakeHttp::new([reply]), &dir.0);
        assert_eq!(check(Ok((404, None, Vec::new()))), PriceCheck::NotPublished);
        assert_eq!(
            check(Ok((503, None, Vec::new()))),
            PriceCheck::Failed(CheckFailure::Status(503))
        );
        assert_eq!(
            check(Err(QuotaErrorKind::Network)),
            PriceCheck::Failed(CheckFailure::Network)
        );
        assert_eq!(
            check(Err(QuotaErrorKind::BadResponse)),
            PriceCheck::Failed(CheckFailure::Response)
        );
        // 已有 Release 但没有该附件时，跳转后返回 404
        let missing = FakeHttp::new([
            Ok((302, Some(TAGGED), Vec::new())),
            Ok((404, None, Vec::new())),
        ]);
        assert_eq!(
            check_price_update(&missing, &dir.0),
            PriceCheck::NotPublished
        );
    }

    #[test]
    fn redirects_stay_on_listed_https_hosts() {
        let dir = TempDir::new();
        for location in [
            None,
            Some("https://example.com/prices.json"),
            Some("http://github.com/prices.json"),
            Some("https://github.com.example.com/prices.json"),
            Some("https://github.com@example.com/prices.json"),
            Some("/prices.json"),
        ] {
            let http = FakeHttp::new([Ok((302, location, Vec::new()))]);
            assert_eq!(
                check_price_update(&http, &dir.0),
                PriceCheck::Failed(CheckFailure::Response),
                "{location:?}"
            );
            assert_eq!(http.urls(), [LATEST], "{location:?}");
        }

        let looping =
            FakeHttp::new(std::iter::repeat_with(|| Ok((302, Some(TAGGED), Vec::new()))).take(4));
        assert_eq!(
            check_price_update(&looping, &dir.0),
            PriceCheck::Failed(CheckFailure::Response)
        );
        assert_eq!(looping.urls().len(), 4);
    }

    #[test]
    fn invalid_or_oversized_content_fails() {
        let dir = TempDir::new();
        let oversized = vec![b'#'; UPDATE_MAX_BYTES + 1];
        for body in [b"<html></html>".to_vec(), vec![0xff, 0xfe], oversized] {
            let http = FakeHttp::new([Ok((200, None, body))]);
            assert_eq!(
                check_price_update(&http, &dir.0),
                PriceCheck::Failed(CheckFailure::Response)
            );
        }
        assert!(!dir.0.join(UPDATE_FILE).exists());
    }
}
