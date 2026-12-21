//! 公开定价获取。与账号额度连接完全独立：不读取凭据，不上传请求/会话数据。
use std::{
    collections::BTreeSet,
    path::Path,
    time::{Duration, Instant},
};

use jiff::{Timestamp, tz::TimeZone};
use plugin::{LoadedPlugin, PluginSource, PluginStatus};
use pricing::{
    PriceTable,
    sources::{
        CACHE_FILE, SourceCache, SourceSpec, SourceValidators, public_https_host, read_bounded,
        reconcile_history,
    },
    table_digests,
};

pub const INTERVAL: Duration = Duration::from_secs(300);
const SOURCE_TIMEOUT: Duration = Duration::from_secs(12);

pub fn supplemental() -> Result<Vec<SourceSpec>, String> {
    serde_json::from_str(include_str!("../../pricing/data/supplemental-sources.json"))
        .map_err(|_| "内置定价来源配置无效".into())
}

pub fn declared_sources(
    plugins: &[LoadedPlugin],
) -> Result<(Vec<SourceSpec>, Vec<SourceSpec>), String> {
    let mut official = Vec::new();
    let mut third = Vec::new();
    let mut seen = BTreeSet::new();
    for p in plugins {
        if !p.authorized()
            || (p.source != PluginSource::Builtin && p.status != PluginStatus::Enabled)
        {
            continue;
        }
        if let Some(pricing) = p.manifest.as_ref().and_then(|m| m.pricing.as_ref()) {
            for source in &pricing.source {
                if seen.insert(source.key()) {
                    official.push(source.clone());
                }
            }
        }
    }
    for source in supplemental()? {
        if seen.insert(source.key()) {
            if source.first_party {
                official.push(source);
            } else {
                third.push(source);
            }
        }
    }
    Ok((official, third))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchReport {
    pub checked_at: String,
    pub rows: Vec<(String, String, String)>,
    pub changed: bool,
    pub error: Option<String>,
}

pub enum Reply {
    Body(Vec<u8>, SourceValidators),
    NotModified(SourceValidators),
}

pub trait Transport {
    fn fetch(&self, spec: &SourceSpec, old: Option<&SourceValidators>) -> Result<Reply, String>;
}

pub struct PublicHttp;

impl Transport for PublicHttp {
    fn fetch(&self, spec: &SourceSpec, old: Option<&SourceValidators>) -> Result<Reply, String> {
        let hosts = spec.hosts().ok_or("来源地址无效")?;
        let mut url = url::Url::parse(&spec.url).map_err(|_| "来源地址无效")?;
        let deadline = Instant::now() + SOURCE_TIMEOUT;
        for _ in 0..=3 {
            let host = public_https_host(url.as_str()).ok_or("来源地址不受允许")?;
            if !hosts.iter().any(|h| h.eq_ignore_ascii_case(host)) {
                return Err("跳转主机不在声明中".into());
            }
            let timeout = deadline
                .checked_duration_since(Instant::now())
                .ok_or("请求超时")?;
            let agent = ureq::Agent::config_builder()
                .https_only(true)
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_global(Some(timeout))
                .build()
                .new_agent();
            let mut req = agent
                .get(url.as_str())
                .header("User-Agent", "PriceReader/1.0");
            if let Some(old) = old {
                if let Some(etag) = &old.etag {
                    req = req.header("If-None-Match", etag);
                }
                if let Some(date) = &old.last_modified {
                    req = req.header("If-Modified-Since", date);
                }
            }
            let mut res = req.call().map_err(|e| format!("网络请求失败：{e}"))?;
            let header = |key: &str| {
                res.headers()
                    .get(key)
                    .and_then(|s| s.to_str().ok())
                    .map(str::to_owned)
            };
            let validators = SourceValidators {
                etag: header("etag"),
                last_modified: header("last-modified"),
            };
            match res.status().as_u16() {
                304 => return Ok(Reply::NotModified(validators)),
                200 => {
                    let bytes = read_bounded(res.body_mut().as_reader(), spec.byte_limit())
                        .map_err(|e| e.to_string())?;
                    return Ok(Reply::Body(bytes, validators));
                }
                301 | 302 | 303 | 307 | 308 => {
                    let target = header("location").ok_or("重定向缺少目标")?;
                    url = url.join(&target).map_err(|_| "重定向地址无效")?;
                }
                status => return Err(format!("HTTP {status}")),
            }
        }
        Err("重定向次数超限".into())
    }
}

/// 单次获取独立于 UI。返回结果不含响应原文；单个来源失败不妨碍其它来源。
pub fn refresh(data_dir: &Path, db_path: &Path, stop: impl Fn() -> bool) -> FetchReport {
    let now = Timestamp::now();
    let mut report = FetchReport {
        checked_at: now.to_string(),
        ..Default::default()
    };
    let result = (|| {
        let (plugins, _) = crate::usage::load_plugin_registry(
            db_path,
            crate::resources::builtin_plugins(),
            &data_dir.join("plugins"),
        )
        .map_err(|_| "读取已授权来源失败")?;
        let (official, third) = declared_sources(&plugins)?;
        run_cycle(
            data_dir,
            &official,
            &third,
            crate::resources::builtin_prices(),
            &PublicHttp,
            now,
            stop,
            &mut report,
        )
    })();
    if let Err(e) = result {
        report.error = Some(e);
    }
    report
}

#[allow(clippy::too_many_arguments)]
pub fn run_cycle(
    dir: &Path,
    official: &[SourceSpec],
    third: &[SourceSpec],
    baseline: &PriceTable,
    http: &dyn Transport,
    now: Timestamp,
    stop: impl Fn() -> bool,
    report: &mut FetchReport,
) -> Result<(), String> {
    let path = dir.join(CACHE_FILE);
    // 未知版本或损坏的账价历史必须保持原样；仅缺失文件视为首次使用。
    let mut cache = SourceCache::load(&path).map_err(|e| e.to_string())?;
    let mut active = BTreeSet::new();
    for spec in official.iter().chain(third) {
        if stop() {
            return Err("获取已中止".into());
        }
        let key = spec.key();
        if !active.insert(key.clone()) {
            continue;
        }
        let result = spec.validate().map_err(|e| e.to_string()).and_then(|()| {
            let validators = cache.sources.get(&key).map(|e| &e.validators);
            match http.fetch(spec, validators)? {
                Reply::Body(body, v) => cache.observe(spec, &body, &v, now),
                Reply::NotModified(v) => cache.not_modified(spec, &v, now),
            }
            .map_err(|e| e.to_string())
        });
        let status = match result {
            Ok(pricing::sources::Observe::Unchanged) => crate::tr!("未变化"),
            Ok(pricing::sources::Observe::Parsed) => {
                crate::tr!("已获取 · {} 个模型", cache.sources[&key].table.models.len())
            }
            Err(e) => format!(
                "{} · {e}",
                if cache.sources.contains_key(&key) {
                    crate::tr!("失败，保留上次结果")
                } else {
                    crate::tr!("失败，暂无缓存")
                }
            ),
        };
        report
            .rows
            .push((spec.id.clone(), spec.url.clone(), status));
    }
    if stop() {
        return Err("获取已中止".into());
    }
    let previous = if cache.history.models.is_empty() {
        baseline
    } else {
        &cache.history
    };
    let layers: Vec<_> = official
        .iter()
        .filter_map(|s| cache.sources.get(&s.key()).map(|c| &c.table))
        .chain(std::iter::once(baseline))
        .chain(
            third
                .iter()
                .filter_map(|s| cache.sources.get(&s.key()).map(|c| &c.table)),
        )
        .collect();
    let next = reconcile_history(
        previous,
        baseline,
        &layers,
        now.to_zoned(TimeZone::UTC).date(),
    )
    .map_err(|e| e.to_string())?;
    let changed = table_digests(previous) != table_digests(&next);
    cache.history = next;
    cache.save(path).map_err(|e| e.to_string())?;
    report.changed = changed;
    Ok(())
}

/// 独立工作线程；窗口隐藏不会停表。多次按钮请求只排队一次。
#[derive(Clone)]
pub struct RefreshControl {
    requests: crossbeam_channel::Sender<()>,
}
impl RefreshControl {
    pub fn fetch_now(&self) {
        let _ = self.requests.try_send(());
    }
}
pub struct SourceService {
    pub control: RefreshControl,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl SourceService {
    pub fn spawn(
        dir: std::path::PathBuf,
        db: std::path::PathBuf,
        announce: impl Fn() + Send + 'static,
        notify: impl Fn(FetchReport) + Send + 'static,
    ) -> std::io::Result<Self> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (requests, rx) = crossbeam_channel::bounded(1);
        let thread = std::thread::Builder::new()
            .name("pikatok-public-prices".into())
            .spawn(move || {
                let mut due = Instant::now() + INTERVAL;
                while !worker_stop.load(Ordering::Acquire) {
                    let start = Instant::now();
                    if start >= due {
                        due = start + INTERVAL;
                    }
                    announce();
                    let result = refresh(&dir, &db, || worker_stop.load(Ordering::Acquire));
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    notify(result);
                    let now = Instant::now();
                    // Fixed monotonic cadence, with no backlog after a long cycle/suspend.
                    if now >= due {
                        due = now + INTERVAL;
                    }
                    if rx.recv_timeout(due.saturating_duration_since(now))
                        == Err(crossbeam_channel::RecvTimeoutError::Disconnected)
                    {
                        break;
                    }
                }
            })?;
        Ok(Self {
            control: RefreshControl { requests },
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for SourceService {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.control.fetch_now();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
