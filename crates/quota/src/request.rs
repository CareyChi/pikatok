use std::{
    collections::BTreeMap,
    io::Read,
    time::{Duration, Instant},
};

use model::{QuotaErrorKind, QuotaReport};
use plugin::{InputType, Manifest, QuotaRequest, Template};
use serde_json::Value;

pub(crate) const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct QuotaError {
    pub kind: QuotaErrorKind,
    pub message: String,
}

pub(crate) fn error(kind: QuotaErrorKind, message: &str) -> QuotaError {
    QuotaError {
        kind,
        message: message.to_owned(),
    }
}

#[derive(Clone)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
    /// 主机规则判定本请求走明文 HTTP；为假时传输层只发 HTTPS。
    pub allow_http: bool,
}

pub struct HttpResponse {
    pub status: u16,
    pub location: Option<String>,
    pub body: Vec<u8>,
}

pub trait HttpClient: Send + Sync {
    fn send(&self, request: &HttpRequest, timeout: Duration) -> Result<HttpResponse, QuotaError>;
}

pub struct UreqClient;

impl HttpClient for UreqClient {
    fn send(&self, request: &HttpRequest, timeout: Duration) -> Result<HttpResponse, QuotaError> {
        let agent = request_agent(request, timeout);
        send_with_agent(&agent, request)
    }
}

fn request_agent(request: &HttpRequest, timeout: Duration) -> ureq::Agent {
    let builder = ureq::Agent::config_builder()
        .https_only(!request.allow_http)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(timeout));
    let builder = if request.allow_http {
        builder.proxy(None)
    } else {
        builder
    };
    builder.build().new_agent()
}

fn send_with_agent(agent: &ureq::Agent, request: &HttpRequest) -> Result<HttpResponse, QuotaError> {
    let mut builder = ureq::http::Request::builder()
        .method(request.method.as_str())
        .uri(request.url.as_str());
    for (name, value) in &request.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let request = builder
        .body(request.body.as_deref().unwrap_or_default())
        .map_err(|_| error(QuotaErrorKind::BadInput, "请求无效"))?;
    let mut response = agent
        .run(request)
        .map_err(|_| error(QuotaErrorKind::Network, "请求失败"))?;
    let status = response.status().as_u16();
    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let mut body = Vec::new();
    response
        .body_mut()
        .as_reader()
        .take((MAX_BODY + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| error(QuotaErrorKind::Network, "读取响应失败"))?;
    if body.len() > MAX_BODY {
        return Err(error(QuotaErrorKind::BadResponse, "响应过大"));
    }
    Ok(HttpResponse {
        status,
        location,
        body,
    })
}

pub struct QuotaExecutor<'a> {
    pub manifest: &'a Manifest,
    pub http: &'a dyn HttpClient,
}

impl QuotaExecutor<'_> {
    pub fn fetch(
        &self,
        inputs: &BTreeMap<String, String>,
        credentials: &BTreeMap<String, String>,
        now: jiff::Timestamp,
    ) -> Result<QuotaReport, QuotaError> {
        self.fetch_with_commands(inputs, credentials, now, None)
    }

    pub(crate) fn fetch_with_commands(
        &self,
        inputs: &BTreeMap<String, String>,
        credentials: &BTreeMap<String, String>,
        now: jiff::Timestamp,
        commands: Option<&dyn crate::CommandRunner>,
    ) -> Result<QuotaReport, QuotaError> {
        let quota = self
            .manifest
            .quota
            .as_ref()
            .ok_or_else(|| error(QuotaErrorKind::BadInput, "缺少额度配置"))?;
        let mut responses = BTreeMap::new();
        let visible_inputs: BTreeMap<_, _> = self
            .manifest
            .input
            .iter()
            .filter(|input| !matches!(input.r#type, InputType::Secret))
            .filter_map(|input| {
                inputs
                    .get(&input.id)
                    .map(|value| (input.id.clone(), Value::String(value.clone())))
            })
            .collect();
        for request in &quota.request {
            let mut sensitive = false;
            let mut built = prepare(
                self.manifest,
                request,
                inputs,
                credentials,
                &responses,
                &mut sensitive,
            )?;
            let (plaintext, original) =
                check_url(&built.url, &quota.hosts, self.manifest, inputs, sensitive)?;
            built.allow_http = plaintext;
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut redirects = 0;
            let response = loop {
                let timeout = deadline
                    .checked_duration_since(Instant::now())
                    .ok_or_else(|| error(QuotaErrorKind::Network, "请求超时"))?;
                let response = self.http.send(&built, timeout).map_err(|mut failure| {
                    redact(&mut failure.message, self.manifest, inputs, credentials);
                    failure
                })?;
                if response.body.len() > MAX_BODY {
                    return Err(error(QuotaErrorKind::BadResponse, "响应过大"));
                }
                if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
                    if redirects == 3 {
                        return Err(error(QuotaErrorKind::HttpStatus, "重定向次数过多"));
                    }
                    let location = response
                        .location
                        .as_deref()
                        .ok_or_else(|| error(QuotaErrorKind::BadResponse, "重定向缺少地址"))?;
                    let next = redirect_url(&built.url, location)?;
                    let (plaintext, target) =
                        check_url(&next, &quota.hosts, self.manifest, inputs, sensitive)?;
                    if target != original {
                        return Err(error(QuotaErrorKind::HostNotAllowed, "重定向主机不匹配"));
                    }
                    if plaintext && !built.allow_http {
                        return Err(error(QuotaErrorKind::BadInput, "重定向不得降级为 HTTP"));
                    }
                    built.allow_http = plaintext;
                    built.url = next;
                    if response.status == 303
                        || (matches!(response.status, 301 | 302) && built.method == "POST")
                    {
                        built.method = "GET".into();
                        built.body = None;
                        built
                            .headers
                            .retain(|key, _| !key.eq_ignore_ascii_case("content-type"));
                    }
                    redirects += 1;
                    continue;
                }
                break response;
            };
            let success = (200..300).contains(&response.status);
            let json: Value = serde_json::from_slice(&response.body).map_err(|_| {
                if success {
                    error(QuotaErrorKind::BadResponse, "响应不是 JSON")
                } else {
                    status_error(response.status)
                }
            })?;
            self.check_rules(
                &request.id,
                Some(response.status),
                &json,
                &responses,
                &visible_inputs,
                (inputs, credentials),
            )?;
            if !success {
                return Err(status_error(response.status));
            }
            responses.insert(request.id.clone(), json);
        }
        for spec in &quota.command {
            if !spec.is_supported() {
                return Err(error(QuotaErrorKind::BadInput, "未授权的额度命令"));
            }
            let runner = commands
                .ok_or_else(|| error(QuotaErrorKind::ProgramFailed, "未启用额度程序执行器"))?;
            let body = runner.run(spec)?;
            if body.len() > MAX_BODY {
                return Err(error(QuotaErrorKind::BadResponse, "程序输出过大"));
            }
            let json = serde_json::from_slice(&body)
                .map_err(|_| error(QuotaErrorKind::BadResponse, "程序输出不是 JSON"))?;
            self.check_rules(
                &spec.id,
                None,
                &json,
                &responses,
                &visible_inputs,
                (inputs, credentials),
            )?;
            responses.insert(spec.id.clone(), json);
        }
        crate::mapping::map_report(&quota.report, &responses, &visible_inputs, now)
    }
    /// 本机程序的错误仅保留类别，不把响应原文字段作为可持久化的错误文案。
    fn check_rules(
        &self,
        request_id: &str,
        status: Option<u16>,
        json: &Value,
        responses: &BTreeMap<String, Value>,
        visible_inputs: &BTreeMap<String, Value>,
        user_data: (&BTreeMap<String, String>, &BTreeMap<String, String>),
    ) -> Result<(), QuotaError> {
        let (inputs, credentials) = user_data;
        let scope = plugin::Scope {
            record: json,
            inputs: Some(visible_inputs),
            responses: Some(responses),
            ..Default::default()
        };
        for rule in self
            .manifest
            .quota
            .as_ref()
            .and_then(|q| q.error.as_deref())
            .unwrap_or_default()
        {
            if rule.request.as_ref().is_some_and(|id| id != request_id)
                || rule
                    .status
                    .as_ref()
                    .is_some_and(|codes| status.is_none_or(|s| !codes.contains(&s)))
            {
                continue;
            }
            let mut matched = true;
            for condition in rule.when.as_deref().unwrap_or_default() {
                if !plugin::eval_condition(condition, &scope)
                    .map_err(|_| error(QuotaErrorKind::BadResponse, "错误条件求值失败"))?
                {
                    matched = false;
                    break;
                }
            }
            if matched {
                let mut message = if status.is_some()
                    && let Some(expr) = &rule.message
                {
                    match plugin::eval_field(
                        expr,
                        &scope,
                        &mut plugin::DeltaState::default(),
                        plugin::FieldType::String,
                        false,
                    )
                    .map_err(|_| error(QuotaErrorKind::BadResponse, "错误说明求值失败"))?
                    {
                        Some(plugin::Value::String(value)) => value,
                        _ => "服务端返回错误".to_owned(),
                    }
                } else {
                    "服务端返回错误".to_owned()
                };
                redact(&mut message, self.manifest, inputs, credentials);
                return Err(QuotaError {
                    kind: rule.kind,
                    message,
                });
            }
        }
        Ok(())
    }
}

fn status_error(status: u16) -> QuotaError {
    let kind = match status {
        401 | 403 => QuotaErrorKind::CredentialRejected,
        429 => QuotaErrorKind::RateLimited,
        _ => QuotaErrorKind::HttpStatus,
    };
    error(kind, "服务端返回 HTTP 错误")
}

fn redact(
    message: &mut String,
    manifest: &Manifest,
    inputs: &BTreeMap<String, String>,
    credentials: &BTreeMap<String, String>,
) {
    for secret in credentials.values().chain(
        manifest
            .input
            .iter()
            .filter(|input| matches!(input.r#type, InputType::Secret))
            .filter_map(|input| inputs.get(&input.id)),
    ) {
        if !secret.is_empty() {
            *message = message.replace(secret, "[已隐藏]");
        }
    }
}

fn percent_encode(text: &str) -> String {
    let mut result = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            result.push(char::from(byte));
        } else {
            use std::fmt::Write;
            let _ = write!(result, "%{byte:02X}");
        }
    }
    result
}

#[derive(Clone, Copy)]
enum Target {
    Url,
    Query,
    Header,
    Body,
}

fn substitute(
    template: &str,
    target: Target,
    manifest: &Manifest,
    inputs: &BTreeMap<String, String>,
    credentials: &BTreeMap<String, String>,
    responses: &BTreeMap<String, Value>,
    sensitive: &mut bool,
) -> Result<String, QuotaError> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        rest = &rest[start + 2..];
        let end = rest
            .find("}}")
            .ok_or_else(|| error(QuotaErrorKind::BadInput, "无效模板"))?;
        let key = &rest[..end];
        rest = &rest[end + 2..];
        let mut is_url = false;
        let value = if let Some(id) = key.strip_prefix("input.") {
            if let Some(input) = manifest.input.iter().find(|i| i.id == id) {
                is_url = matches!(input.r#type, InputType::Url);
            }
            inputs
                .get(id)
                .filter(|v| !v.is_empty())
                .cloned()
                .ok_or_else(|| error(QuotaErrorKind::CredentialMissing, "输入缺失"))?
        } else if let Some(id) = key.strip_prefix("cred.") {
            *sensitive = true;
            credentials
                .get(id)
                .cloned()
                .ok_or_else(|| error(QuotaErrorKind::CredentialMissing, "凭据缺失"))?
        } else if let Some(reference) = key.strip_prefix("response.") {
            let (id, pointer) = reference
                .split_once(':')
                .ok_or_else(|| error(QuotaErrorKind::BadResponse, "响应引用无效"))?;
            match responses.get(id).and_then(|v| v.pointer(pointer)) {
                Some(Value::String(value)) => value.clone(),
                Some(Value::Number(value)) => value.to_string(),
                _ => return Err(error(QuotaErrorKind::BadResponse, "响应字段缺失或类型错误")),
            }
        } else {
            return Err(error(QuotaErrorKind::BadInput, "模板引用无效"));
        };
        match target {
            Target::Header => {
                if value.chars().any(char::is_control) {
                    return Err(error(QuotaErrorKind::BadInput, "请求头含控制字符"));
                }
                out.push_str(&value);
            }
            Target::Body => out.push_str(&value),
            Target::Query => out.push_str(&percent_encode(&value)),
            Target::Url if is_url => out.push_str(value.trim_end_matches('/')),
            Target::Url => {
                let authority = out
                    .strip_prefix("https://")
                    .or_else(|| out.strip_prefix("http://"))
                    .is_some_and(|part| !part.contains(['/', '?', '#']));
                if authority {
                    if !value.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-'
                    }) {
                        return Err(error(QuotaErrorKind::BadInput, "主机输入无效"));
                    }
                    out.push_str(&value);
                } else {
                    out.push_str(&percent_encode(&value));
                }
            }
        }
    }
    out.push_str(rest);
    if matches!(target, Target::Header) && out.chars().any(char::is_control) {
        return Err(error(QuotaErrorKind::BadInput, "请求头含控制字符"));
    }
    Ok(out)
}

fn template_value<'a>(
    template: &'a Template,
    inputs: &BTreeMap<String, String>,
) -> Option<&'a str> {
    match template {
        Template::Plain(v) => Some(v),
        Template::Conditional(v) => inputs
            .get(&v.if_input)
            .filter(|v| !v.is_empty())
            .map(|_| v.value.as_str()),
    }
}

fn prepare(
    manifest: &Manifest,
    request: &QuotaRequest,
    inputs: &BTreeMap<String, String>,
    credentials: &BTreeMap<String, String>,
    responses: &BTreeMap<String, Value>,
    sensitive: &mut bool,
) -> Result<HttpRequest, QuotaError> {
    let mut url = substitute(
        &request.url,
        Target::Url,
        manifest,
        inputs,
        credentials,
        responses,
        sensitive,
    )?;
    let mut headers = BTreeMap::new();
    for (target, values) in [
        (Target::Query, request.query.as_ref()),
        (Target::Header, request.headers.as_ref()),
    ] {
        for (key, template) in values.into_iter().flatten() {
            let Some(text) = template_value(template, inputs) else {
                continue;
            };
            let result = substitute(
                text,
                target,
                manifest,
                inputs,
                credentials,
                responses,
                sensitive,
            );
            let value = match result {
                Err(e)
                    if e.kind == QuotaErrorKind::CredentialMissing
                        && text
                            .split("{{input.")
                            .skip(1)
                            .filter_map(|p| p.split_once("}}").map(|(id, _)| id))
                            .any(|id| {
                                manifest
                                    .input
                                    .iter()
                                    .any(|i| i.id == id && i.required == Some(false))
                                    && inputs.get(id).is_none_or(String::is_empty)
                            }) =>
                {
                    continue;
                }
                value => value?,
            };
            match target {
                Target::Query => {
                    url.push(if url.contains('?') { '&' } else { '?' });
                    url.push_str(&percent_encode(key));
                    url.push('=');
                    url.push_str(&value);
                }
                Target::Header => {
                    headers.insert(key.clone(), value);
                }
                _ => unreachable!(),
            }
        }
    }
    fn body_value(
        value: &toml::Value,
        manifest: &Manifest,
        inputs: &BTreeMap<String, String>,
        credentials: &BTreeMap<String, String>,
        responses: &BTreeMap<String, Value>,
        sensitive: &mut bool,
    ) -> Result<Value, QuotaError> {
        Ok(match value {
            toml::Value::String(text) => Value::String(substitute(
                text,
                Target::Body,
                manifest,
                inputs,
                credentials,
                responses,
                sensitive,
            )?),
            toml::Value::Array(values) => Value::Array(
                values
                    .iter()
                    .map(|v| body_value(v, manifest, inputs, credentials, responses, sensitive))
                    .collect::<Result<_, _>>()?,
            ),
            toml::Value::Table(values) => Value::Object(
                values
                    .iter()
                    .map(|(k, v)| {
                        Ok((
                            k.clone(),
                            body_value(v, manifest, inputs, credentials, responses, sensitive)?,
                        ))
                    })
                    .collect::<Result<_, QuotaError>>()?,
            ),
            _ => serde_json::to_value(value)
                .map_err(|_| error(QuotaErrorKind::BadInput, "请求体无效"))?,
        })
    }
    let body = request
        .body
        .as_ref()
        .map(|body| {
            let mut values = serde_json::Map::new();
            for (key, value) in body {
                values.insert(
                    key.clone(),
                    body_value(value, manifest, inputs, credentials, responses, sensitive)?,
                );
            }
            serde_json::to_vec(&values).map_err(|_| error(QuotaErrorKind::BadInput, "请求体无效"))
        })
        .transpose()?;
    if body.is_some() {
        headers.insert("Content-Type".into(), "application/json".into());
    }
    Ok(HttpRequest {
        method: match request.method {
            plugin::HttpMethod::GET => "GET",
            plugin::HttpMethod::POST => "POST",
        }
        .into(),
        url,
        headers,
        body,
        allow_http: false,
    })
}

/// 返回是否明文 HTTP 与主机、端口；未写端口时按协议取 80 或 443。
fn url_address(url: &str) -> Result<(bool, (String, u16)), QuotaError> {
    let uri: ureq::http::Uri = url
        .parse()
        .map_err(|_| error(QuotaErrorKind::BadInput, "地址无效"))?;
    let (plaintext, default_port) = match uri.scheme_str() {
        Some("https") => (false, 443),
        Some("http") => (true, 80),
        _ => return Err(error(QuotaErrorKind::BadInput, "仅允许 HTTPS")),
    };
    let authority = uri
        .authority()
        .ok_or_else(|| error(QuotaErrorKind::BadInput, "地址缺少主机"))?;
    let invalid = || error(QuotaErrorKind::BadInput, "主机或端口无效");
    if authority.as_str().contains('@') {
        return Err(invalid());
    }
    let host = authority.host();
    let suffix = &authority.as_str()[host.len()..];
    let port = if suffix.is_empty() {
        default_port
    } else {
        suffix
            .strip_prefix(':')
            .and_then(|port| port.parse().ok())
            .ok_or_else(invalid)?
    };
    Ok((plaintext, (host.to_ascii_lowercase(), port)))
}

/// 按主机规则检查地址（plugin-spec.md §6.4），返回是否明文 HTTP 与主机、端口。
///
/// 明文 HTTP 只发往以 `http://` 填写的 `url` 输入的主机与端口，且该地址不在
/// `hosts` 中、请求不含客户端凭据。
fn check_url(
    url: &str,
    hosts: &[String],
    manifest: &Manifest,
    inputs: &BTreeMap<String, String>,
    sensitive: bool,
) -> Result<(bool, (String, u16)), QuotaError> {
    let (plaintext, address) = url_address(url)?;
    // `hosts` 条目按 HTTPS 解释：未写端口时只允许 443。
    let declared = hosts.iter().any(|entry| {
        url_address(&format!("https://{entry}")).is_ok_and(|(_, entry)| entry == address)
    });
    // 与本地址相同的各个 `url` 输入是否以 `http://` 填写。
    let entered: Vec<bool> = manifest
        .input
        .iter()
        .filter(|i| matches!(i.r#type, InputType::Url))
        .filter_map(|i| url_address(inputs.get(&i.id)?).ok())
        .filter(|(_, input)| *input == address)
        .map(|(plaintext, _)| plaintext)
        .collect();
    // 客户端凭据不发往 `url` 输入带来的主机。
    if !declared && (sensitive || entered.is_empty()) {
        return Err(error(QuotaErrorKind::HostNotAllowed, "主机未授权"));
    }
    if plaintext && (sensitive || declared || !entered.contains(&true)) {
        return Err(error(QuotaErrorKind::BadInput, "仅允许 HTTPS"));
    }
    Ok((plaintext, address))
}

fn redirect_url(current: &str, location: &str) -> Result<String, QuotaError> {
    if location.starts_with("https://") || location.starts_with("http://") {
        return Ok(location.to_owned());
    }
    let uri: ureq::http::Uri = current
        .parse()
        .map_err(|_| error(QuotaErrorKind::BadInput, "地址无效"))?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| error(QuotaErrorKind::BadInput, "地址无效"))?;
    if location.starts_with("//") {
        return Ok(format!("{scheme}:{location}"));
    }
    let authority = uri
        .authority()
        .ok_or_else(|| error(QuotaErrorKind::BadInput, "地址缺少主机"))?;
    let (path, query) = location
        .split_once('?')
        .map_or((location, None), |(path, query)| (path, Some(query)));
    let path = if path.is_empty() {
        uri.path().to_owned()
    } else if path.starts_with('/') {
        path.to_owned()
    } else {
        let base = uri.path().rsplit_once('/').map_or("", |(base, _)| base);
        format!("{base}/{path}")
    };
    let mut segments = Vec::new();
    for segment in path.strip_prefix('/').unwrap_or(&path).split('/') {
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    let mut normalized = format!("/{}", segments.join("/"));
    if (path.ends_with('/') || path.ends_with("/.") || path.ends_with("/.."))
        && !normalized.ends_with('/')
    {
        normalized.push('/');
    }
    if let Some(query) = query {
        normalized.push('?');
        normalized.push_str(query);
    }
    Ok(format!("{scheme}://{authority}{normalized}"))
}

#[cfg(test)]
mod command_mapping_tests {
    use super::*;
    use serde_json::json;

    fn manifest() -> Manifest {
        plugin::parse_manifest(include_str!("../../../plugins/antigravity/plugin.toml")).unwrap()
    }

    fn valid_body() -> Value {
        let mut body: Value = serde_json::from_str(include_str!(
            "../../../plugins/antigravity/fixtures/quota/no-reset/usage.json"
        ))
        .unwrap();
        // 每个用例单独改变一组的名称或窗口，不受样本中其他完整组影响。
        body.pointer_mut("/command/data/groups")
            .unwrap()
            .as_array_mut()
            .unwrap()
            .truncate(1);
        body
    }

    struct Fake(Value);

    impl HttpClient for Fake {
        fn send(&self, _: &HttpRequest, _: Duration) -> Result<HttpResponse, QuotaError> {
            panic!("命令测试不应发出网络请求")
        }
    }

    impl crate::CommandRunner for Fake {
        fn run(&self, _: &plugin::QuotaCommand) -> Result<Vec<u8>, QuotaError> {
            Ok(serde_json::to_vec(&self.0).unwrap())
        }
    }

    fn fetch(manifest: &Manifest, body: Value) -> Result<QuotaReport, QuotaError> {
        let fake = Fake(body);
        let empty = BTreeMap::new();
        QuotaExecutor {
            manifest,
            http: &fake,
        }
        .fetch_with_commands(&empty, &empty, jiff::Timestamp::UNIX_EPOCH, Some(&fake))
    }

    #[test]
    fn command_error_ignores_response_message_expression() {
        let mut manifest = manifest();
        let rules = manifest.quota.as_mut().unwrap().error.as_mut().unwrap();
        rules[0].message = Some(toml::from_str("path = '/detail'").unwrap());
        let body = json!({"status": "FAILED", "detail": "private-synthetic-marker"});
        let failure = fetch(&manifest, body).unwrap_err();
        assert_eq!(failure.kind, QuotaErrorKind::Rejected);
        assert_eq!(failure.message, "服务端返回错误");
    }

    #[test]
    fn declared_group_cannot_be_missing_or_blank() {
        let mut manifest = manifest();
        let groups = "/command/data/groups";
        let mut body = valid_body();
        *body.pointer_mut(groups).unwrap() = json!([]);
        assert_eq!(
            fetch(&manifest, body).unwrap_err().kind,
            QuotaErrorKind::BadResponse
        );
        for window in manifest
            .quota
            .as_mut()
            .unwrap()
            .report
            .window
            .as_mut()
            .unwrap()
        {
            window.optional = Some(true);
        }
        for name in [
            None,
            Some(json!(null)),
            Some(json!("")),
            Some(json!(" \t\u{3000}")),
        ] {
            let mut body = valid_body();
            let group = body.pointer_mut(groups).unwrap()[0]
                .as_object_mut()
                .unwrap();
            group.remove("name");
            if let Some(name) = name {
                group.insert("name".into(), name);
            }
            assert_eq!(
                fetch(&manifest, body).unwrap_err().kind,
                QuotaErrorKind::BadResponse
            );
        }
        for window in manifest
            .quota
            .as_mut()
            .unwrap()
            .report
            .window
            .as_mut()
            .unwrap()
        {
            window.group = None;
        }
        let report = fetch(&manifest, valid_body()).unwrap();
        assert_eq!(report.windows.len(), 2);
        assert!(report.windows.iter().all(|w| w.group.is_none()));
    }

    #[test]
    fn optional_fraction_rejects_present_non_numbers_but_allows_absent_bucket() {
        let mut manifest = manifest();
        for window in manifest
            .quota
            .as_mut()
            .unwrap()
            .report
            .window
            .as_mut()
            .unwrap()
        {
            window.optional = Some(true);
        }
        let buckets = "/command/data/groups/0/buckets";
        for bad in [json!("0.5"), json!("NaN"), Value::Null, json!(true)] {
            let mut body = valid_body();
            body.pointer_mut(buckets).unwrap()[0]["remaining_fraction"] = bad;
            assert_eq!(
                fetch(&manifest, body).unwrap_err().kind,
                QuotaErrorKind::BadResponse
            );
        }
        let mut body = valid_body();
        body.pointer_mut(buckets)
            .unwrap()
            .as_array_mut()
            .unwrap()
            .remove(0);
        let report = fetch(&manifest, body).unwrap();
        assert_eq!(report.windows.len(), 1);
        assert_eq!(report.windows[0].id, "orchid-s");
    }
}

#[cfg(test)]
mod transport_tests {
    use super::{HttpClient, HttpRequest, QuotaErrorKind, UreqClient, send_with_agent};
    use std::{
        collections::BTreeMap,
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        thread,
        time::Duration,
    };

    fn listener() -> TcpListener {
        TcpListener::bind("127.0.0.1:0").unwrap()
    }

    fn request(listener: &TcpListener) -> HttpRequest {
        HttpRequest {
            method: "GET".into(),
            url: format!("http://{}/data", listener.local_addr().unwrap()),
            headers: BTreeMap::new(),
            body: None,
            allow_http: false,
        }
    }

    fn agent(timeout: Duration) -> ureq::Agent {
        ureq::Agent::config_builder()
            .https_only(false)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .build()
            .new_agent()
    }

    fn read_headers(stream: &mut TcpStream) {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).unwrap();
            bytes.push(byte[0]);
        }
    }

    #[test]
    fn loopback_reads_status_headers_and_body() {
        let listener = listener();
        let request = request(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_headers(&mut stream);
            stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /next\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
        });
        let response = send_with_agent(&agent(Duration::from_secs(3)), &request).unwrap();
        assert_eq!(response.status, 302);
        assert_eq!(response.location.as_deref(), Some("/next"));
        assert_eq!(response.body, b"{}");
        server.join().unwrap();
    }

    #[test]
    fn loopback_timeout_is_network_error() {
        let listener = listener();
        let request = request(&listener);
        let (release, received) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_headers(&mut stream);
            received.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let result = send_with_agent(&agent(Duration::from_millis(150)), &request);
        release.send(()).unwrap();
        server.join().unwrap();
        assert_eq!(result.err().unwrap().kind, QuotaErrorKind::Network);
    }

    #[test]
    fn loopback_interrupted_body_is_network_error() {
        let listener = listener();
        let request = request(&listener);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_headers(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\nConnection: close\r\n\r\nshort",
                )
                .unwrap();
        });
        let result = send_with_agent(&agent(Duration::from_secs(3)), &request);
        server.join().unwrap();
        assert_eq!(result.err().unwrap().kind, QuotaErrorKind::Network);
    }

    #[test]
    fn production_client_rejects_plain_http() {
        let listener = listener();
        let request = request(&listener);
        let result = UreqClient.send(&request, Duration::from_secs(1));
        assert_eq!(result.err().unwrap().kind, QuotaErrorKind::Network);
    }

    #[test]
    fn production_client_disables_proxy_for_allowed_plain_http() {
        let listener = listener();
        let mut request = request(&listener);
        request.allow_http = true;
        let agent = super::request_agent(&request, Duration::from_secs(1));
        assert!(agent.config().proxy().is_none());
    }

    #[test]
    fn production_client_sends_allowed_plain_http() {
        let listener = listener();
        let mut request = request(&listener);
        request.allow_http = true;
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_headers(&mut stream);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .unwrap();
        });
        let response = UreqClient.send(&request, Duration::from_secs(3)).unwrap();
        assert_eq!(response.body, b"{}");
        server.join().unwrap();
    }
}
