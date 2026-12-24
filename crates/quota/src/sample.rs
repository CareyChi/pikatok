//! 以模拟响应与虚构凭据运行一次查询编排，供额度样本测试使用（plugin-spec.md §9.2）。

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use jiff::Timestamp;
use model::{Account, QuotaReport};
use plugin::{Environment, InputType, Manifest, ResolvedRoot};

use crate::{
    CredentialError, CredentialReader, FetchCtx, HttpClient, HttpRequest, HttpResponse, QuotaError,
    SecretError, SecretStore, SystemCredentialReader, engine::fetch_manifest,
};

pub struct SampleResponse {
    /// 清单中的请求 id。
    pub request: String,
    pub status: u16,
    pub body: Vec<u8>,
}

pub struct QuotaSample {
    /// 账户输入值，密钥为虚构值。
    pub inputs: BTreeMap<String, String>,
    /// 路径模板与环境变量全部指向样本目录，不得取自本机环境。
    pub env: Environment,
    /// 凭据的样本根目录，按查找顺序排列。
    pub roots: Vec<PathBuf>,
    pub now: Timestamp,
    pub responses: Vec<SampleResponse>,
}

pub struct SampleRun {
    /// 实际发出的请求，含虚构密钥原值。
    pub requests: Vec<HttpRequest>,
    pub result: Result<QuotaReport, QuotaError>,
}

#[derive(Debug, thiserror::Error)]
pub enum SampleError {
    #[error("样本缺少请求 {0} 的模拟响应")]
    MissingResponse(String),
    #[error("命令替身与调用不匹配：{0}")]
    CommandMismatch(String),
}

struct SampleHttp<'a> {
    ids: Vec<&'a str>,
    responses: &'a [SampleResponse],
    requests: Mutex<Vec<HttpRequest>>,
}

impl SampleHttp<'_> {
    fn response(&self, id: &str) -> Option<&SampleResponse> {
        self.responses
            .iter()
            .find(|response| response.request == id)
    }
}

impl HttpClient for SampleHttp<'_> {
    fn send(&self, request: &HttpRequest, _: Duration) -> Result<HttpResponse, QuotaError> {
        let mut requests = self.requests.lock().expect("样本请求记录锁");
        // 模拟响应不带重定向地址，发送序号即清单中的请求序号。
        let id = self.ids[requests.len()];
        requests.push(request.clone());
        let response = self
            .response(id)
            .ok_or_else(|| crate::request::error(model::QuotaErrorKind::Network, "缺少模拟响应"))?;
        Ok(HttpResponse {
            status: response.status,
            location: None,
            body: response.body.clone(),
        })
    }
}

struct SampleSecrets<'a>(&'a BTreeMap<String, String>);

impl SecretStore for SampleSecrets<'_> {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
        Ok(self.0.get(name).cloned())
    }
}

/// 只读样本中的文件，不访问钥匙串。
struct SampleFiles;

impl CredentialReader for SampleFiles {
    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, CredentialError> {
        SystemCredentialReader.read_file(path)
    }

    fn read_keychain(&self, _: &str, _: Option<&str>) -> Result<Option<Vec<u8>>, CredentialError> {
        Ok(None)
    }
}

/// 静态命令替身，绝不退回本机进程。
struct SampleCommands {
    values: BTreeMap<String, Result<Vec<u8>, model::QuotaErrorKind>>,
    calls: Mutex<Vec<String>>,
}

impl crate::CommandRunner for SampleCommands {
    fn run(&self, spec: &plugin::QuotaCommand) -> Result<Vec<u8>, QuotaError> {
        self.calls.lock().expect("命令记录锁").push(spec.id.clone());
        self.values
            .get(&spec.id)
            .cloned()
            .unwrap_or(Err(model::QuotaErrorKind::ProgramFailed))
            .map_err(|kind| crate::request::error(kind, "模拟额度程序失败"))
    }
}

pub fn run_sample(manifest: &Manifest, sample: &QuotaSample) -> Result<SampleRun, SampleError> {
    run_sample_commands(manifest, sample, BTreeMap::new())
}

fn run_sample_commands(
    manifest: &Manifest,
    sample: &QuotaSample,
    values: BTreeMap<String, Result<Vec<u8>, model::QuotaErrorKind>>,
) -> Result<SampleRun, SampleError> {
    let commands = SampleCommands {
        values,
        calls: Mutex::new(Vec::new()),
    };
    let http = SampleHttp {
        ids: manifest
            .quota
            .iter()
            .flat_map(|quota| &quota.request)
            .map(|request| request.id.as_str())
            .collect(),
        responses: &sample.responses,
        requests: Mutex::new(Vec::new()),
    };
    let account = Account {
        id: 0,
        plugin_id: manifest.plugin.id.clone(),
        auto: false,
        label: manifest.plugin.name.clone(),
        inputs: sample.inputs.clone(),
        secret_refs: manifest
            .input
            .iter()
            .filter(|input| matches!(input.r#type, InputType::Secret))
            .map(|input| (input.id.clone(), input.id.clone()))
            .collect(),
        refresh_secs: None,
        enabled: true,
        sort: 0,
    };
    let roots = sample_roots(sample);
    let result = fetch_manifest(
        manifest,
        &roots,
        &sample.env,
        &account,
        &FetchCtx {
            http: &http,
            secrets: &SampleSecrets(&sample.inputs),
            fs: &SampleFiles,
            now: sample.now,
        },
        Some(&commands),
    );
    let requests = http.requests.lock().expect("样本请求记录锁").clone();
    if let Some(id) = http
        .ids
        .iter()
        .take(requests.len())
        .find(|id| http.response(id).is_none())
    {
        return Err(SampleError::MissingResponse((*id).to_owned()));
    }
    let mut calls = commands.calls.into_inner().expect("命令记录锁");
    calls.sort_unstable();
    if !calls.iter().eq(commands.values.keys()) {
        return Err(SampleError::CommandMismatch(calls.join(",")));
    }
    Ok(SampleRun { requests, result })
}

fn sample_roots(sample: &QuotaSample) -> Vec<ResolvedRoot> {
    sample
        .roots
        .iter()
        .map(|path| ResolvedRoot {
            id: None,
            path: path.clone(),
            exists: true,
            watch_anchor: None,
            file: false,
        })
        .collect()
}

/// 读取一组虚构夹具，逐条比较请求与最终报告。
pub fn check_sample(
    manifest: &Manifest,
    case: &Path,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    use std::fs;

    let case = std::path::absolute(case)?;
    let file = |name: &str| plugin::safe_join(&case, Path::new(name));
    let config: toml::Table = fs::read_to_string(file("case.toml")?)?.parse()?;
    let strings = |key: &str| -> Result<BTreeMap<String, String>, Box<dyn std::error::Error>> {
        let Some(values) = config.get(key) else {
            return Ok(BTreeMap::new());
        };
        values
            .as_table()
            .ok_or_else(|| format!("{key} 必须是表"))?
            .iter()
            .map(|(name, value)| {
                Ok((
                    name.clone(),
                    value
                        .as_str()
                        .ok_or_else(|| format!("{key}.{name} 必须是字符串"))?
                        .to_owned(),
                ))
            })
            .collect()
    };
    let now = config.get("now").ok_or("缺少 now")?;
    let now = now
        .as_str()
        .map_or_else(|| now.to_string(), str::to_owned)
        .parse()?;
    let vars = case.join("vars");
    let variables = strings("env")?
        .into_keys()
        .map(|name| {
            if !matches!(
                Path::new(&name).components().collect::<Vec<_>>().as_slice(),
                [std::path::Component::Normal(_)]
            ) {
                return Err("无效的样本环境变量名");
            }
            let path = vars.join(&name);
            Ok((
                name,
                path.to_str().ok_or("样本路径必须是 UTF-8")?.to_owned(),
            ))
        })
        .collect::<Result<_, _>>()?;
    let env = Environment {
        home: vars.join("home"),
        config: Some(vars.join("config")),
        data: Some(vars.join("data")),
        local_data: Some(vars.join("local_data")),
        cache: Some(vars.join("cache")),
        persisted: None,
        variables,
        platform: if cfg!(windows) {
            plugin::OperatingSystem::Windows
        } else if cfg!(target_os = "macos") {
            plugin::OperatingSystem::Macos
        } else {
            plugin::OperatingSystem::Linux
        },
    };
    let mut responses = Vec::new();
    if let Some(entries) = config.get("response") {
        for entry in entries.as_array().ok_or("response 必须是数组")? {
            let request = entry
                .get("request")
                .and_then(toml::Value::as_str)
                .ok_or("response 缺少 request")?;
            let status = entry
                .get("status")
                .and_then(toml::Value::as_integer)
                .ok_or("response 缺少 status")?;
            let body = entry
                .get("file")
                .and_then(toml::Value::as_str)
                .ok_or("response 缺少 file")?;
            responses.push(SampleResponse {
                request: request.to_owned(),
                status: status.try_into()?,
                body: fs::read(file(body)?)?,
            });
        }
    }
    let mut roots = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for id in manifest
        .root
        .iter()
        .map(|root| root.id.as_deref())
        .chain([None])
    {
        if seen.insert(id) {
            let relative =
                id.map_or_else(|| PathBuf::from("root"), |id| Path::new("roots").join(id));
            if let Some(path) = existing_sample_path(&case, &relative)? {
                roots.push(path);
            }
        }
    }

    // 在调用凭据引擎前约束 path 类来源，避免读取夹具之外的文件。
    let mut manifest = manifest.clone();
    for credential in &mut manifest.credential {
        let mut sources = Vec::new();
        for source in credential.from.drain(..) {
            if let Some(template) = &source.path {
                let Some(path) = plugin::expand_template(template, &env)? else {
                    continue;
                };
                let relative = path
                    .strip_prefix(&case)
                    .map_err(|_| "样本凭据路径超出用例目录")?;
                if existing_sample_path(&case, relative)?.is_none() {
                    continue;
                }
            }
            sources.push(source);
        }
        credential.from = sources;
    }
    let sample = QuotaSample {
        inputs: strings("inputs")?,
        env,
        roots,
        now,
        responses,
    };
    let mut commands = BTreeMap::new();
    if let Some(entries) = config.get("command") {
        for entry in entries.as_array().ok_or("command 必须是数组")? {
            let id = entry
                .get("id")
                .and_then(toml::Value::as_str)
                .ok_or("command 缺少 id")?;
            let outcome = match (
                entry.get("file").and_then(toml::Value::as_str),
                entry.get("error").and_then(toml::Value::as_str),
            ) {
                (Some(name), None) => Ok(fs::read(file(name)?)?),
                (None, Some("program_missing")) => Err(model::QuotaErrorKind::ProgramMissing),
                (None, Some("program_failed")) => Err(model::QuotaErrorKind::ProgramFailed),
                _ => return Err("command 应指定 file 或程序错误之一".into()),
            };
            if commands.insert(id.to_owned(), outcome).is_some() {
                return Err("命令替身 id 重复".into());
            }
        }
    }
    let run = run_sample_commands(&manifest, &sample, commands)?;
    let expected_requests = fs::read_to_string(file("expected-requests.jsonl")?)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<serde_json::Value>, _>>()?;
    let mut values = BTreeMap::new();
    for input in &manifest.input {
        if matches!(input.r#type, InputType::Secret)
            && let Some(value) = sample.inputs.get(&input.id)
        {
            values.insert(format!("secret:{}", input.id), value.clone());
        }
    }
    if !run.requests.is_empty() {
        let roots = sample_roots(&sample);
        for credential in &manifest.credential {
            let fields =
                crate::read_credential(credential, &roots, &sample.env, &SampleFiles, now)?;
            for field in credential.fields.keys() {
                if let Some(value) = fields.get(field) {
                    values.insert(
                        format!("cred:{}.{}", credential.id, field),
                        value.to_owned(),
                    );
                }
            }
        }
    }
    let mut failures = Vec::new();
    if run.requests.len() != expected_requests.len() {
        failures.push(format!(
            "请求条数：期望 {}，实际 {}",
            expected_requests.len(),
            run.requests.len()
        ));
    }
    for (index, (request, expected)) in run.requests.iter().zip(&expected_requests).enumerate() {
        let body: Option<serde_json::Value> = request
            .body
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?;
        let actual = serde_json::json!({
            "method": request.method, "url": request.url, "headers": request.headers, "body": body,
        });
        for key in ["method", "url", "headers", "body"] {
            let mut expected = expected.get(key).cloned().unwrap_or_else(|| {
                if key == "headers" {
                    serde_json::json!({})
                } else {
                    serde_json::Value::Null
                }
            });
            expand_expected(&mut expected, &values, key == "url")?;
            if expected != actual[key] {
                failures.push(format!("请求 {} 的 {key} 不一致", index + 1));
            }
        }
    }
    let expected: serde_json::Value = serde_json::from_slice(&fs::read(file("expected.json")?)?)?;
    let actual = match run.result {
        Ok(report) => report_json(&report),
        Err(error) => serde_json::json!({"error": error_kind_name(error.kind)}),
    };
    if expected != actual {
        failures.push(format!("额度结果不一致：期望 {expected}，实际 {actual}"));
    }
    Ok(failures)
}

fn existing_sample_path(
    case: &Path,
    relative: &Path,
) -> Result<Option<PathBuf>, plugin::RootError> {
    match plugin::safe_join(case, relative) {
        Ok(path) => Ok(Some(path)),
        Err(plugin::RootError::Io { source, .. })
            if matches!(
                source.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn expand_expected(
    value: &mut serde_json::Value,
    values: &BTreeMap<String, String>,
    url: bool,
) -> Result<(), String> {
    match value {
        serde_json::Value::String(text) => {
            let mut output = String::new();
            let mut rest = text.as_str();
            while let Some(start) = rest.find('<') {
                let (prefix, token) = rest.split_at(start);
                output.push_str(prefix);
                rest = &token[1..];
                if !rest.starts_with("secret:") && !rest.starts_with("cred:") {
                    output.push('<');
                    continue;
                }
                let (name, tail) = rest.split_once('>').ok_or("未闭合的请求占位符")?;
                let replacement = values
                    .get(name)
                    .ok_or_else(|| format!("未知请求占位符 <{name}>"))?;
                if url {
                    for byte in replacement.bytes() {
                        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
                        {
                            output.push(char::from(byte));
                        } else {
                            use std::fmt::Write;
                            write!(output, "%{byte:02X}").expect("写入字符串");
                        }
                    }
                } else {
                    output.push_str(replacement);
                }
                rest = tail;
            }
            output.push_str(rest);
            *text = output;
        }
        serde_json::Value::Array(items) => {
            for item in items {
                expand_expected(item, values, false)?;
            }
        }
        serde_json::Value::Object(items) => {
            for item in items.values_mut() {
                expand_expected(item, values, false)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// 标准额度报告的 JSON 形式，单位与字段使用插件规范中的写法。
pub fn report_json(report: &QuotaReport) -> serde_json::Value {
    use serde_json::{Value, json};
    fn item(mut value: Value, unit: model::Unit) -> Value {
        use model::{Currency, Unit};
        let (unit, currency) = match unit {
            Unit::Percent => ("percent", None),
            Unit::Tokens => ("tokens", None),
            Unit::Requests => ("requests", None),
            Unit::Credits => ("credits", None),
            Unit::Money(Currency::Usd) => ("money", Some("USD")),
            Unit::Money(Currency::Cny) => ("money", Some("CNY")),
        };
        let fields = value.as_object_mut().expect("额度项是对象");
        fields.retain(|_, field| !field.is_null());
        fields.insert("unit".to_owned(), json!(unit));
        if let Some(currency) = currency {
            fields.insert("currency".to_owned(), json!(currency));
        }
        value
    }
    let windows: Vec<_> = report
        .windows
        .iter()
        .map(|window| item(json!(window), window.unit))
        .collect();
    let balances: Vec<_> = report
        .balances
        .iter()
        .map(|balance| item(json!(balance), balance.unit))
        .collect();
    let mut value =
        json!({"windows": windows, "balances": balances, "fetched_at": report.fetched_at});
    if let Some(plan) = &report.plan {
        value["plan"] = json!(plan);
    }
    value
}

pub fn error_kind_name(kind: model::QuotaErrorKind) -> &'static str {
    use model::QuotaErrorKind::*;
    match kind {
        CredentialMissing => "credential_missing",
        CredentialExpired => "credential_expired",
        CredentialRejected => "credential_rejected",
        RateLimited => "rate_limited",
        HostNotAllowed => "host_not_allowed",
        Network => "network",
        HttpStatus => "http_status",
        Rejected => "rejected",
        BadInput => "bad_input",
        BadResponse => "bad_response",
        ProgramMissing => "program_missing",
        ProgramFailed => "program_failed",
    }
}
