use model::QuotaErrorKind;
use quota::{HttpClient, HttpRequest, HttpResponse, QuotaError, QuotaExecutor};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
    time::Duration,
};

const BASE: &str = r#"
[plugin]
api_version = 1
id = "test"
name = "Test"
version = "1.0.0"
kind = "service"
[[input]]
id = "endpoint"
label = "地址"
type = "url"
required = false
[[input]]
id = "tag"
label = "标签"
type = "text"
required = false
[quota]
hosts = ["api.example.com"]
account = "manual"
"#;

struct Fake {
    responses: Mutex<VecDeque<Result<HttpResponse, QuotaError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}
impl Fake {
    fn new(responses: Vec<HttpResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
            requests: Mutex::new(Vec::new()),
        }
    }
}
impl HttpClient for Fake {
    fn send(&self, request: &HttpRequest, _: Duration) -> Result<HttpResponse, QuotaError> {
        self.requests.lock().unwrap().push(request.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .expect("响应不足")
    }
}
fn response(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        location: None,
        body: body.as_bytes().to_vec(),
    }
}
fn make_manifest(text: &str) -> plugin::Manifest {
    plugin::parse_manifest(&format!("{BASE}{text}")).unwrap()
}
fn fetch(
    manifest: &plugin::Manifest,
    http: &Fake,
    inputs: &BTreeMap<String, String>,
    credentials: &BTreeMap<String, String>,
) -> Result<model::QuotaReport, QuotaError> {
    QuotaExecutor { manifest, http }.fetch(
        inputs,
        credentials,
        "2026-01-01T00:00:00Z".parse().unwrap(),
    )
}
const SIMPLE: &str = r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/data"
[[quota.report.window]]
id = "primary"
used_percent = { response = "first", path = "/percentage" }
"#;

#[test]
fn mapping_percent_ratio_optional_and_each() {
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/data"
[quota.report]
plan = { response = "first", path = "/plan" }
[[quota.report.window]]
each = { response = "first", path = "/windows", where = [{ path = "/enabled", eq = true }] }
id = { key = true }
used = { item = "/used" }
limit = { item = "/limit" }
window_minutes = { item = "/minutes" }
[[quota.report.window]]
id = "absent"
optional = true
used_percent = { response = "first", path = "/missing" }
[[quota.report.balance]]
id = "funds"
amount = { response = "first", path = "/amount" }
currency = "USD"
"#,
    );
    let fake = Fake::new(vec![response(
        200,
        r#"{"plan":"Basic","windows":{"a":{"enabled":true,"used":1,"limit":8,"minutes":60},"b":{"enabled":false}},"amount":"2.5"}"#,
    )]);
    let report = fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new()).unwrap();
    assert_eq!(report.plan.as_deref(), Some("Basic"));
    assert_eq!(report.windows.len(), 1);
    assert_eq!(report.windows[0].used_ppm, 125_000);
    assert_eq!(report.windows[0].label.as_deref(), Some("1h"));
    assert_eq!(report.balances[0].amount.to_string(), "2.5");
}

#[test]
fn templates_and_chained_requests_preserve_encoding() {
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/first"
[[quota.request]]
id = "second"
method = "POST"
url = "https://api.example.com/{{response.first:/id}}"
query = { value = "{{response.first:/id}}", omitted = "{{input.tag}}" }
headers = { Authorization = "Bearer {{cred.login.token}}", Optional = { value = "{{input.tag}}", if_input = "tag" } }
body = { id = "{{response.first:/id}}" }
[[quota.report.window]]
id = "primary"
used_percent = { response = "second", path = "/percentage" }
"#,
    );
    let fake = Fake::new(vec![
        response(200, r#"{"id":"a/b"}"#),
        response(200, r#"{"percentage":1}"#),
    ]);
    fetch(
        &manifest,
        &fake,
        &BTreeMap::new(),
        &BTreeMap::from([("login.token".into(), "fake-secret".into())]),
    )
    .unwrap();
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests[1].url, "https://api.example.com/a%2Fb?value=a%2Fb");
    assert_eq!(
        requests[1].headers.get("Authorization").unwrap(),
        "Bearer fake-secret"
    );
    assert_eq!(
        requests[1].body.as_deref(),
        Some(br#"{"id":"a/b"}"#.as_slice())
    );
}

#[test]
fn rejects_forbidden_hosts_controls_and_cross_host_redirect() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake::new(vec![HttpResponse {
        status: 302,
        location: Some("https://other.example.com/".into()),
        body: vec![],
    }]);
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err()
            .kind,
        QuotaErrorKind::HostNotAllowed
    );
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/data"
headers = { Authorization = "{{cred.login.token}}" }
[[quota.report.window]]
id = "primary"
used_percent = { response = "first", path = "/percentage" }
"#,
    );
    let fake = Fake::new(vec![]);
    assert_eq!(
        fetch(
            &manifest,
            &fake,
            &BTreeMap::new(),
            &BTreeMap::from([("login.token".into(), "bad\r\nheader".into())])
        )
        .unwrap_err()
        .kind,
        QuotaErrorKind::BadInput
    );
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn non_json_errors_are_classified_by_status() {
    let manifest = make_manifest(SIMPLE);
    for (status, body, expected) in [
        (429, "", QuotaErrorKind::RateLimited),
        (429, "<html>Busy</html>", QuotaErrorKind::RateLimited),
        (401, "", QuotaErrorKind::CredentialRejected),
        (403, "Forbidden", QuotaErrorKind::CredentialRejected),
        (500, "", QuotaErrorKind::HttpStatus),
    ] {
        let fake = Fake::new(vec![response(status, body)]);
        assert_eq!(
            fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
                .unwrap_err()
                .kind,
            expected,
            "HTTP {status} {body}"
        );
    }
}

#[test]
fn status_errors_stop_sequence_and_repeated_calls_are_independent() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake::new(vec![
        response(401, "{}"),
        response(429, "{}"),
        response(200, r#"{"percentage":50}"#),
    ]);
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err()
            .kind,
        QuotaErrorKind::CredentialRejected
    );
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err()
            .kind,
        QuotaErrorKind::RateLimited
    );
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap()
            .windows[0]
            .used_ppm,
        500_000
    );
    assert_eq!(fake.requests.lock().unwrap().len(), 3);
}

#[test]
fn invalid_and_duplicate_mapping_are_errors() {
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/data"
[[quota.report.window]]
each = { response = "first", path = "/items" }
id = { item = "/id" }
used_percent = { item = "/percentage" }
"#,
    );
    let fake = Fake::new(vec![
        response(
            200,
            r#"{"items":[{"id":"a","percentage":1},{"id":"a","percentage":2}]}"#,
        ),
        response(200, r#"{"items":[{"id":"b","percentage":-1}]}"#),
    ]);
    for _ in 0..2 {
        assert_eq!(
            fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
                .unwrap_err()
                .kind,
            QuotaErrorKind::BadResponse
        );
    }
}

#[test]
fn missing_credential_bad_status_and_partial_failure_do_not_continue() {
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/first"
headers = { Authorization = "{{cred.login.token}}" }
[[quota.request]]
id = "second"
method = "GET"
url = "https://api.example.com/second"
[[quota.report.window]]
id = "primary"
used_percent = { response = "second", path = "/percentage" }
"#,
    );
    let fake = Fake::new(vec![response(503, "{}")]);
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err()
            .kind,
        QuotaErrorKind::CredentialMissing
    );
    assert!(fake.requests.lock().unwrap().is_empty());
    assert_eq!(
        fetch(
            &manifest,
            &fake,
            &BTreeMap::new(),
            &BTreeMap::from([("login.token".into(), "fake-secret".into())])
        )
        .unwrap_err()
        .kind,
        QuotaErrorKind::HttpStatus
    );
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn transport_errors_are_redacted_and_reported_without_retry() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake {
        responses: Mutex::new(VecDeque::from([Err(QuotaError {
            kind: QuotaErrorKind::Network,
            message: "timeout fake-secret".into(),
        })])),
        requests: Mutex::new(Vec::new()),
    };
    let error = fetch(
        &manifest,
        &fake,
        &BTreeMap::new(),
        &BTreeMap::from([("login.token".into(), "fake-secret".into())]),
    )
    .unwrap_err();
    assert_eq!(error.kind, QuotaErrorKind::Network);
    assert!(!error.message.contains("fake-secret"));
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn concurrent_executions_keep_responses_separate() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake::new(vec![
        response(200, r#"{"percentage":20}"#),
        response(200, r#"{"percentage":80}"#),
    ]);
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
                .unwrap()
                .windows[0]
                .used_ppm
        });
        let second = scope.spawn(|| {
            fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
                .unwrap()
                .windows[0]
                .used_ppm
        });
        [first.join().unwrap(), second.join().unwrap()]
    });
    assert!(results.contains(&200_000));
    assert!(results.contains(&800_000));
}

#[test]
fn percentage_rounds_once_and_caps_at_one_hundred() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake::new(vec![
        response(200, r#"{"percentage":"0.00005"}"#),
        response(200, r#"{"percentage":"0.00015"}"#),
        response(200, r#"{"percentage":101}"#),
    ]);
    for expected in [0, 2, 1_000_000] {
        assert_eq!(
            fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
                .unwrap()
                .windows[0]
                .used_ppm,
            expected
        );
    }
}

#[test]
fn url_input_cannot_receive_client_credentials() {
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "{{input.endpoint}}/data"
headers = { Authorization = "{{cred.login.token}}" }
[[quota.report.window]]
id = "primary"
used_percent = { response = "first", path = "/percentage" }
"#,
    );
    let fake = Fake::new(vec![]);
    let inputs = BTreeMap::from([("endpoint".into(), "https://other.example.com".into())]);
    let secrets = BTreeMap::from([("login.token".into(), "fake-secret".into())]);
    assert_eq!(
        fetch(&manifest, &fake, &inputs, &secrets).unwrap_err().kind,
        QuotaErrorKind::HostNotAllowed
    );
    assert!(fake.requests.lock().unwrap().is_empty());
}

fn data_request(url: &str, headers: &str) -> plugin::Manifest {
    make_manifest(&format!(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "{url}"
headers = {{ {headers} }}
[[quota.report.window]]
id = "primary"
used_percent = {{ response = "first", path = "/percentage" }}
"#
    ))
}

const VIA_INPUT: &str = "{{input.endpoint}}/data";
const CLIENT_CREDENTIAL: &str = r#"Authorization = "{{cred.login.token}}""#;

fn redirect(location: &str) -> HttpResponse {
    HttpResponse {
        status: 302,
        location: Some(location.into()),
        body: vec![],
    }
}

fn endpoint(value: &str) -> BTreeMap<String, String> {
    BTreeMap::from([("endpoint".into(), value.into())])
}

/// 请求在发送前被拒绝时返回错误种类。
fn refused(url: &str, headers: &str, input: &str) -> QuotaErrorKind {
    let fake = Fake::new(vec![]);
    let credentials = BTreeMap::from([("login.token".into(), "fake-secret".into())]);
    let kind = fetch(
        &data_request(url, headers),
        &fake,
        &endpoint(input),
        &credentials,
    )
    .unwrap_err()
    .kind;
    assert!(fake.requests.lock().unwrap().is_empty());
    kind
}

/// 返回实际发出的各个地址与明文标记。
fn sent(url: &str, input: &str, responses: Vec<HttpResponse>) -> Vec<(String, bool)> {
    let fake = Fake::new(responses);
    fetch(
        &data_request(url, ""),
        &fake,
        &endpoint(input),
        &BTreeMap::new(),
    )
    .unwrap();
    let requests = fake.requests.lock().unwrap();
    requests
        .iter()
        .map(|request| (request.url.clone(), request.allow_http))
        .collect()
}

fn ok() -> HttpResponse {
    response(200, r#"{"percentage":10}"#)
}

#[test]
fn http_url_input_allows_plaintext_to_its_host_and_port() {
    for (input, url) in [
        ("http://127.0.0.1:3000/", "http://127.0.0.1:3000/data"),
        ("http://relay.example.com", "http://relay.example.com/data"),
        ("http://[::1]:3000", "http://[::1]:3000/data"),
    ] {
        assert_eq!(sent(VIA_INPUT, input, vec![ok()]), [(url.into(), true)]);
    }
    assert_eq!(
        sent(VIA_INPUT, "https://relay.example.com", vec![ok()]),
        [("https://relay.example.com/data".into(), false)]
    );
}

#[test]
fn plaintext_requires_an_http_input_with_the_same_host_and_port() {
    assert_eq!(
        refused(
            "http://relay.example.com/data",
            "",
            "https://relay.example.com:80"
        ),
        QuotaErrorKind::BadInput
    );
    for url in [
        "http://relay.example.com:8081/data",
        "http://other.example.com:8080/data",
    ] {
        assert_eq!(
            refused(url, "", "http://relay.example.com:8080"),
            QuotaErrorKind::HostNotAllowed
        );
    }
}

#[test]
fn http_input_without_port_does_not_cover_port_443() {
    assert_eq!(
        refused(
            "https://relay.example.com/data",
            "",
            "http://relay.example.com"
        ),
        QuotaErrorKind::HostNotAllowed
    );
}

#[test]
fn declared_hosts_stay_https_only() {
    // `hosts` 中未写端口即 443，明文地址的缺省端口 80 不在其中。
    assert_eq!(
        refused("http://api.example.com/data", "", ""),
        QuotaErrorKind::HostNotAllowed
    );
    assert_eq!(
        refused(VIA_INPUT, "", "http://api.example.com:443"),
        QuotaErrorKind::BadInput
    );
}

#[test]
fn client_credentials_never_travel_over_plaintext() {
    assert_eq!(
        refused(VIA_INPUT, CLIENT_CREDENTIAL, "http://relay.example.com"),
        QuotaErrorKind::HostNotAllowed
    );
    assert_eq!(
        refused(VIA_INPUT, CLIENT_CREDENTIAL, "http://api.example.com"),
        QuotaErrorKind::HostNotAllowed
    );
    assert_eq!(
        refused(VIA_INPUT, CLIENT_CREDENTIAL, "http://api.example.com:443"),
        QuotaErrorKind::BadInput
    );
}

#[test]
fn https_redirect_never_downgrades_to_http() {
    let fake = Fake::new(vec![redirect("http://relay.example.com:8443/next")]);
    let error = fetch(
        &data_request("https://relay.example.com:8443/data", ""),
        &fake,
        &endpoint("http://relay.example.com:8443"),
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert_eq!(error.kind, QuotaErrorKind::BadInput);
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn plaintext_redirects_stay_on_the_same_host_and_port() {
    let input = "http://relay.example.com:8080";
    assert_eq!(
        sent(
            VIA_INPUT,
            input,
            vec![
                redirect("/next"),
                redirect("//relay.example.com:8080/other"),
                redirect("https://relay.example.com:8080/secure"),
                ok()
            ]
        ),
        [
            ("http://relay.example.com:8080/data".into(), true),
            ("http://relay.example.com:8080/next".into(), true),
            ("http://relay.example.com:8080/other".into(), true),
            ("https://relay.example.com:8080/secure".into(), false),
        ]
    );
    for (responses, kind, count) in [
        (
            vec![redirect("http://relay.example.com:9090/")],
            QuotaErrorKind::HostNotAllowed,
            1,
        ),
        (
            (0..4).map(|_| redirect("/next")).collect(),
            QuotaErrorKind::HttpStatus,
            4,
        ),
    ] {
        let fake = Fake::new(responses);
        let error = fetch(
            &data_request(VIA_INPUT, ""),
            &fake,
            &endpoint(input),
            &BTreeMap::new(),
        )
        .unwrap_err();
        assert_eq!(error.kind, kind);
        assert_eq!(fake.requests.lock().unwrap().len(), count);
    }
}

#[test]
fn plaintext_authority_input_is_restricted() {
    let fake = Fake::new(vec![]);
    let mut inputs = endpoint("http://relay.example.com");
    inputs.insert("tag".into(), ":8080".into());
    let error = fetch(
        &data_request("{{input.endpoint}}{{input.tag}}/data", ""),
        &fake,
        &inputs,
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert_eq!(error.kind, QuotaErrorKind::BadInput);
    assert!(fake.requests.lock().unwrap().is_empty());
}

#[test]
fn ordered_error_rule_and_secret_message_are_handled() {
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/data"
[[quota.error]]
request = "first"
status = [200]
when = [{ path = "/ok", eq = false }]
kind = "rejected"
message = { path = "/error" }
[[quota.report.window]]
id = "primary"
used_percent = { response = "first", path = "/percentage" }
"#,
    );
    let fake = Fake::new(vec![response(
        200,
        r#"{"ok":false,"error":"invalid fake-secret"}"#,
    )]);
    let error = fetch(
        &manifest,
        &fake,
        &BTreeMap::new(),
        &BTreeMap::from([("login.token".into(), "fake-secret".into())]),
    )
    .unwrap_err();
    assert_eq!(error.kind, QuotaErrorKind::Rejected);
    assert!(!error.message.contains("fake-secret"));
}

#[test]
fn redirect_relative_path_and_invalid_port_are_checked() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake::new(vec![
        HttpResponse {
            status: 302,
            location: Some("../next?x=1".into()),
            body: vec![],
        },
        response(200, r#"{"percentage":10}"#),
    ]);
    fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new()).unwrap();
    assert_eq!(
        fake.requests.lock().unwrap()[1].url,
        "https://api.example.com/next?x=1"
    );
    let fake = Fake::new(vec![HttpResponse {
        status: 302,
        location: Some("https://api.example.com:444/".into()),
        body: vec![],
    }]);
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err()
            .kind,
        QuotaErrorKind::HostNotAllowed
    );
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn bad_json_and_oversized_responses_fail() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake::new(vec![
        response(200, "not json"),
        HttpResponse {
            status: 200,
            location: None,
            body: vec![b' '; 1024 * 1024 + 1],
        },
    ]);
    for _ in 0..2 {
        assert_eq!(
            fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
                .unwrap_err()
                .kind,
            QuotaErrorKind::BadResponse
        );
    }
}

#[test]
fn overflow_port_and_redirect_limit_do_not_send_extra_requests() {
    let manifest = make_manifest(SIMPLE);
    let fake = Fake::new(vec![HttpResponse {
        status: 302,
        location: Some("https://api.example.com:65536/".into()),
        body: vec![],
    }]);
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err()
            .kind,
        QuotaErrorKind::BadInput
    );
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
    let fake = Fake::new(
        (0..4)
            .map(|_| HttpResponse {
                status: 302,
                location: Some("/next".into()),
                body: vec![],
            })
            .collect(),
    );
    assert_eq!(
        fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
            .unwrap_err()
            .kind,
        QuotaErrorKind::HttpStatus
    );
    assert_eq!(fake.requests.lock().unwrap().len(), 4);
}

#[test]
fn unexpected_currency_and_invalid_limit_are_rejected() {
    let manifest = make_manifest(
        r#"
[[quota.request]]
id = "first"
method = "GET"
url = "https://api.example.com/data"
[[quota.report.window]]
id = "primary"
used = { response = "first", path = "/used" }
limit = { response = "first", path = "/limit" }
unit = "money"
currency = { response = "first", path = "/currency" }
"#,
    );
    let fake = Fake::new(vec![
        response(200, r#"{"used":1,"limit":2,"currency":"EUR"}"#),
        response(200, r#"{"used":1,"limit":0,"currency":"USD"}"#),
    ]);
    for _ in 0..2 {
        assert_eq!(
            fetch(&manifest, &fake, &BTreeMap::new(), &BTreeMap::new())
                .unwrap_err()
                .kind,
            QuotaErrorKind::BadResponse
        );
    }
}
