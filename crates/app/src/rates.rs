//! 实时汇率拉取、本地缓存与整数折算（dev-core.md R11、ui.md §4.6、architecture.md §6.2）。
//!
//! 全体金额以美元（USD）为基准；启动时先加载 `<数据目录>/rates.json` 缓存，随后在后台线程
//! 立即拉取一次并每 6 小时刷新一次。失败时保留旧缓存值；从未取得汇率时金额不折算。

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crossbeam_channel::{RecvTimeoutError, Sender, bounded};
use jiff::{Timestamp, tz::TimeZone};
use quota::{HttpClient, HttpRequest, UreqClient};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::settings::Currency;

/// 汇率接口主机；列入设置页出站主机列表（architecture.md §6.2）。
pub const API_HOST: &str = "api.frankfurter.dev";
/// 数据目录下的汇率缓存文件名。
pub const CACHE_FILE: &str = "rates.json";
/// 纳元定点比例（1.0 = 1_000_000_000）。
pub const NANO_SCALE: i128 = 1_000_000_000;
/// 单次汇率请求的超时时间。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// 汇率响应体的最大字节数（1 MiB）。
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// 运行中的定期刷新间隔（6 小时）。
pub const REFRESH_INTERVAL: Duration = Duration::from_secs(6 * 3600);

/// 需要从接口获取的 8 种非美元币种。
pub const QUOTES: [Currency; 8] = [
    Currency::Cny,
    Currency::Eur,
    Currency::Jpy,
    Currency::Gbp,
    Currency::Hkd,
    Currency::Twd,
    Currency::Krw,
    Currency::Sgd,
];

#[derive(Debug, thiserror::Error)]
pub enum RatesError {
    #[error("汇率请求失败: {0}")]
    Network(String),
    #[error("汇率接口返回 HTTP {0}")]
    HttpStatus(u16),
    #[error("汇率响应超过大小上限")]
    ResponseTooLarge,
    #[error("汇率响应无效: {0}")]
    InvalidResponse(String),
    #[error("读写汇率缓存失败 ({path}): {source}")]
    Io {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("序列化汇率缓存失败: {0}")]
    Serialize(#[source] serde_json::Error),
    #[error("无法启动汇率刷新线程: {0}")]
    Spawn(#[source] io::Error),
    #[error("汇率刷新线程发生 panic")]
    Panicked,
}

/// 以 USD 为基准的一组完整汇率（1 USD = per_usd[i] / 10^9 该币种）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExchangeRates {
    fetched_at: Timestamp,
    /// 按 [`Currency::index`] 排列，索引 0（USD）恒为 [`NANO_SCALE`]。
    per_usd: [i128; 9],
}

impl ExchangeRates {
    /// 从 8 种非美元币种的纳元汇率构造完整汇率表；缺少任意币种或存在非正值返回 `None`。
    pub fn from_usd_rates(fetched_at: Timestamp, pairs: &[(Currency, i128)]) -> Option<Self> {
        let mut per_usd = [0_i128; 9];
        per_usd[Currency::Usd.index()] = NANO_SCALE;
        for &(currency, rate) in pairs {
            if currency == Currency::Usd || rate <= 0 {
                return None;
            }
            per_usd[currency.index()] = rate;
        }
        if QUOTES.iter().any(|&c| per_usd[c.index()] <= 0) {
            return None;
        }
        Some(Self {
            fetched_at,
            per_usd,
        })
    }

    /// 取得时间（UTC）。
    pub const fn fetched_at(&self) -> Timestamp {
        self.fetched_at
    }

    /// 1 USD 折合目标币种的纳元数（1.0 = `1_000_000_000`）。
    pub const fn per_usd(&self, currency: Currency) -> i128 {
        self.per_usd[currency.index()]
    }

    /// 将金额从原币种折算到目标币种（原币种 → USD → 目标币种），纯整数四舍六入五成双。
    pub fn convert_nano(&self, nano: i128, from: Currency, to: Currency) -> i128 {
        if from == to || nano == 0 {
            return nano;
        }
        let rate_from = self.per_usd(from);
        let rate_to = self.per_usd(to);
        match (from, to) {
            (Currency::Usd, _) => div_round_half_to_even(nano.saturating_mul(rate_to), NANO_SCALE),
            (_, Currency::Usd) => {
                div_round_half_to_even(nano.saturating_mul(NANO_SCALE), rate_from)
            }
            _ => {
                let usd = div_round_half_to_even(nano.saturating_mul(NANO_SCALE), rate_from);
                div_round_half_to_even(usd.saturating_mul(rate_to), NANO_SCALE)
            }
        }
    }
}

/// 进程当前持有的汇率快照。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RatesSnapshot {
    pub rates: Option<ExchangeRates>,
    pub last_failed: bool,
}

static CURRENT: RwLock<RatesSnapshot> = RwLock::new(RatesSnapshot {
    rates: None,
    last_failed: false,
});

/// 读取当前汇率快照。
pub fn current_snapshot() -> RatesSnapshot {
    CURRENT
        .read()
        .map(|guard| *guard)
        .unwrap_or_else(|poisoned| *poisoned.into_inner())
}

/// 更新当前汇率快照。
pub fn set_current_snapshot(snapshot: RatesSnapshot) {
    match CURRENT.write() {
        Ok(mut guard) => *guard = snapshot,
        Err(poisoned) => *poisoned.into_inner() = snapshot,
    }
}

/// 将正十进制汇率字符串解析为纳元定点值（1.0 = 1_000_000_000），纯整数运算。
pub fn parse_rate_nano(text: &str) -> Option<i128> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return None;
    }
    let (whole, frac) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || (trimmed.contains('.') && frac.is_empty())
        || frac.len() > 9
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mut value = 0_i128;
    for byte in whole
        .bytes()
        .chain(frac.bytes())
        .chain(std::iter::repeat_n(b'0', 9 - frac.len()))
    {
        value = value
            .checked_mul(10)?
            .checked_add(i128::from(byte - b'0'))?;
    }
    (value > 0).then_some(value)
}

/// 整数除法，四舍六入五成双；`divisor` 须为正数。
pub fn div_round_half_to_even(dividend: i128, divisor: i128) -> i128 {
    debug_assert!(divisor > 0);
    let neg = dividend < 0;
    let num = dividend.unsigned_abs();
    let den = divisor as u128;
    let quotient = num / den;
    let remainder = num % den;
    // remainder < den <= i128::MAX，左移 1 位不会溢出 u128。
    let twice = remainder << 1;
    let rounded = if twice > den || (twice == den && !quotient.is_multiple_of(2)) {
        quotient + 1
    } else {
        quotient
    };
    if neg {
        -(rounded as i128)
    } else {
        rounded as i128
    }
}

/// 在给定汇率快照下折算单币种金额；未取得汇率且币种不同（非零）时返回 `None`。
pub fn convert_nano_with(
    nano: i128,
    from: Currency,
    to: Currency,
    rates: Option<ExchangeRates>,
) -> Option<i128> {
    if from == to || nano == 0 {
        return Some(nano);
    }
    rates.map(|rates| rates.convert_nano(nano, from, to))
}

/// 构造汇率接口请求地址。
pub fn request_url() -> String {
    let quotes = QUOTES
        .iter()
        .map(|currency| currency.code())
        .collect::<Vec<_>>()
        .join(",");
    format!("https://{API_HOST}/v2/rates?base=USD&quotes={quotes}")
}

/// 从接口拉取一次汇率并校验响应。
pub fn fetch_rates(http: &dyn HttpClient, now: Timestamp) -> Result<ExchangeRates, RatesError> {
    let request = HttpRequest {
        method: "GET".into(),
        url: request_url(),
        headers: BTreeMap::from([("User-Agent".into(), "pikatok".into())]),
        body: None,
        allow_http: false,
    };
    let response = http
        .send(&request, REQUEST_TIMEOUT)
        .map_err(|error| RatesError::Network(error.message))?;
    if response.body.len() > MAX_RESPONSE_BYTES {
        return Err(RatesError::ResponseTooLarge);
    }
    if response.status != 200 {
        return Err(RatesError::HttpStatus(response.status));
    }
    parse_api_response(&response.body, now)
}

#[derive(Deserialize)]
struct RawApiRate {
    base: String,
    quote: String,
    rate: String,
}

/// 解析并校验 Frankfurter v2 `/v2/rates` 响应，全程不用浮点。
pub fn parse_api_response(body: &[u8], now: Timestamp) -> Result<ExchangeRates, RatesError> {
    if body.len() > MAX_RESPONSE_BYTES {
        return Err(RatesError::ResponseTooLarge);
    }
    let text = std::str::from_utf8(body)
        .map_err(|_| RatesError::InvalidResponse("响应不是有效 UTF-8".into()))?;
    let value: Value = serde_json::from_str(text)
        .map_err(|error| RatesError::InvalidResponse(format!("JSON 解析失败: {error}")))?;
    let items = value
        .as_array()
        .ok_or_else(|| RatesError::InvalidResponse("顶层不是数组".into()))?;
    for item in items {
        let obj = item
            .as_object()
            .ok_or_else(|| RatesError::InvalidResponse("数组元素不是对象".into()))?;
        if !obj.get("base").is_some_and(Value::is_string) {
            return Err(RatesError::InvalidResponse("缺少有效的 base 字段".into()));
        }
        if !obj.get("quote").is_some_and(Value::is_string) {
            return Err(RatesError::InvalidResponse("缺少有效的 quote 字段".into()));
        }
        if !obj.get("rate").is_some_and(Value::is_number) {
            return Err(RatesError::InvalidResponse(
                "rate 字段缺失或不是数字".into(),
            ));
        }
    }

    // 在已校验合法的 JSON 文本中将裸数字包裹为字符串，避免经由 f64 解析。
    let quoted = quote_json_numbers(text);
    let rows: Vec<RawApiRate> = serde_json::from_str(&quoted)
        .map_err(|error| RatesError::InvalidResponse(format!("字段结构无效: {error}")))?;

    let mut per_usd = [0_i128; 9];
    per_usd[Currency::Usd.index()] = NANO_SCALE;
    let mut seen = [false; 9];

    for row in rows {
        if row.base != "USD" {
            return Err(RatesError::InvalidResponse(format!(
                "基准币种应为 USD，实际为 {}",
                row.base
            )));
        }
        let currency = Currency::from_code(&row.quote)
            .filter(|&c| c != Currency::Usd)
            .ok_or_else(|| RatesError::InvalidResponse(format!("不支持的币种 {}", row.quote)))?;
        if seen[currency.index()] {
            return Err(RatesError::InvalidResponse(format!(
                "币种 {} 重复出现",
                row.quote
            )));
        }
        let rate_nano = parse_rate_nano(&row.rate).ok_or_else(|| {
            RatesError::InvalidResponse(format!("币种 {} 的汇率无效: {}", row.quote, row.rate))
        })?;
        per_usd[currency.index()] = rate_nano;
        seen[currency.index()] = true;
    }

    for currency in QUOTES {
        if !seen[currency.index()] {
            return Err(RatesError::InvalidResponse(format!(
                "缺少币种 {} 的汇率",
                currency.code()
            )));
        }
    }

    Ok(ExchangeRates {
        fetched_at: now,
        per_usd,
    })
}

/// 将合法 JSON 文本中字符串字面量之外的数字 token 包裹为 JSON 字符串，保持十进制原文。
fn quote_json_numbers(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len() + 32);
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.push_str(&text[start..i]);
            }
            b'-' | b'0'..=b'9' => {
                let start = i;
                i += 1;
                while i < bytes.len()
                    && matches!(bytes[i], b'0'..=b'9' | b'.' | b'+' | b'-' | b'e' | b'E')
                {
                    i += 1;
                }
                out.push('"');
                out.push_str(&text[start..i]);
                out.push('"');
            }
            _ => {
                let ch = text[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

#[derive(Debug, Deserialize, Serialize)]
struct CacheFile {
    base: String,
    fetched_at_ms: i64,
    rates: BTreeMap<String, String>,
}

/// 将纳元定点值格式化为可无损往返 [`parse_rate_nano`] 的十进制字符串。
fn format_nano_decimal(nano: i128) -> String {
    let whole = nano / NANO_SCALE;
    let frac = (nano % NANO_SCALE).unsigned_abs();
    if frac == 0 {
        return whole.to_string();
    }
    let frac_str = format!("{frac:09}");
    let trimmed = frac_str.trim_end_matches('0');
    format!("{whole}.{trimmed}")
}

/// 读取 `<数据目录>/rates.json` 缓存；文件不存在返回 `Ok(None)`。
pub fn load_cache(path: &Path) -> Result<Option<ExchangeRates>, RatesError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(RatesError::Io {
                path: path.display().to_string(),
                source,
            });
        }
    };
    let cache: CacheFile = serde_json::from_slice(&bytes)
        .map_err(|error| RatesError::InvalidResponse(format!("缓存 JSON 无效: {error}")))?;
    if cache.base != "USD" {
        return Err(RatesError::InvalidResponse(format!(
            "缓存基准币种应为 USD，实际为 {}",
            cache.base
        )));
    }
    let fetched_at = Timestamp::from_millisecond(cache.fetched_at_ms)
        .map_err(|_| RatesError::InvalidResponse("缓存时间戳无效".into()))?;
    let mut per_usd = [0_i128; 9];
    per_usd[Currency::Usd.index()] = NANO_SCALE;
    for currency in QUOTES {
        let raw = cache.rates.get(currency.code()).ok_or_else(|| {
            RatesError::InvalidResponse(format!("缓存缺少币种 {}", currency.code()))
        })?;
        let nano = parse_rate_nano(raw).ok_or_else(|| {
            RatesError::InvalidResponse(format!("缓存中 {} 汇率无效: {raw}", currency.code()))
        })?;
        per_usd[currency.index()] = nano;
    }
    Ok(Some(ExchangeRates {
        fetched_at,
        per_usd,
    }))
}

/// 将汇率缓存原子写入目标路径（临时文件 + `sync_all` + `rename`）。
pub fn save_cache(path: &Path, rates: &ExchangeRates) -> Result<(), RatesError> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

    let mut map = BTreeMap::new();
    for currency in QUOTES {
        map.insert(
            currency.code().to_owned(),
            format_nano_decimal(rates.per_usd(currency)),
        );
    }
    let payload = CacheFile {
        base: "USD".into(),
        fetched_at_ms: rates.fetched_at().as_millisecond(),
        rates: map,
    };
    let mut text = serde_json::to_string_pretty(&payload).map_err(RatesError::Serialize)?;
    text.push('\n');

    let io_err = |source| RatesError::Io {
        path: path.display().to_string(),
        source,
    };
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(CACHE_FILE);
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    let write_result = (|| -> io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if let Err(source) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(io_err(source));
    }
    Ok(())
}

/// 执行一次拉取并更新缓存：成功时原子写缓存并返回新快照；失败时保留旧快照中的汇率并标记失败。
pub fn refresh_once(
    http: &dyn HttpClient,
    cache_path: &Path,
    previous: RatesSnapshot,
    now: Timestamp,
) -> (RatesSnapshot, Option<RatesError>) {
    match fetch_rates(http, now) {
        Ok(rates) => {
            if let Err(error) = save_cache(cache_path, &rates) {
                eprintln!("写入汇率缓存失败：{error}");
            }
            (
                RatesSnapshot {
                    rates: Some(rates),
                    last_failed: false,
                },
                None,
            )
        }
        Err(error) => (
            RatesSnapshot {
                rates: previous.rates,
                last_failed: true,
            },
            Some(error),
        ),
    }
}

/// 将纳元汇率格式化为两位小数字符串（四舍六入五成双），供设置页展示。
pub fn format_rate_value(rate_nano: i128) -> String {
    let scaled = div_round_half_to_even(rate_nano, 10_000_000).unsigned_abs();
    let whole = scaled / 100;
    let frac = scaled % 100;
    format!("{whole}.{frac:02}")
}

/// 格式化设置页币种分段的汇率状态行（ui.md §4.6 币种）。
pub fn format_rate_status(display: Currency, snapshot: &RatesSnapshot, tz: &TimeZone) -> String {
    let format_time = |ts: Timestamp| {
        let zoned = ts.to_zoned(tz.clone());
        format!(
            "{:02}-{:02} {:02}:{:02}",
            zoned.month(),
            zoned.day(),
            zoned.hour(),
            zoned.minute()
        )
    };
    match (snapshot.rates, snapshot.last_failed) {
        (Some(rates), false) => {
            let rate = format_rate_value(rates.per_usd(display));
            crate::tr!(
                "1 USD = {} {} · 更新于 {}",
                rate,
                display.code(),
                format_time(rates.fetched_at())
            )
        }
        (Some(rates), true) => {
            crate::tr!(
                "汇率更新失败 · 上次更新于 {}",
                format_time(rates.fetched_at())
            )
        }
        (None, true) => crate::tr!("汇率更新失败"),
        (None, false) => String::new(),
    }
}

pub struct RatesServiceConfig {
    pub data_dir: PathBuf,
    /// 在后台线程调用；界面更新须转发到界面线程。
    pub on_updated: Box<dyn FnMut() + Send>,
}

type ChangeListener = Box<dyn Fn() + Send>;

pub struct RatesService {
    stop_tx: Sender<()>,
    listeners: Arc<Mutex<Vec<ChangeListener>>>,
    thread: JoinHandle<()>,
}

impl RatesService {
    /// 注册汇率更新回调（在后台线程触发，界面线程须自行转发到事件循环）。
    pub fn on_change(&self, listener: Box<dyn Fn() + Send>) {
        match self.listeners.lock() {
            Ok(mut guard) => guard.push(listener),
            Err(poisoned) => poisoned.into_inner().push(listener),
        }
    }

    /// 通知汇率刷新线程退出并等待其结束。
    pub fn stop(self) -> Result<(), RatesError> {
        let _ = self.stop_tx.send(());
        self.thread.join().map_err(|_| RatesError::Panicked)
    }
}

/// 启动汇率后台刷新服务：先同步加载本地缓存，随后后台立即拉取一次并每 6 小时刷新。
pub fn spawn_rates_service(mut config: RatesServiceConfig) -> Result<RatesService, RatesError> {
    let cache_path = config.data_dir.join(CACHE_FILE);
    let initial = match load_cache(&cache_path) {
        Ok(rates) => RatesSnapshot {
            rates,
            last_failed: false,
        },
        Err(error) => {
            eprintln!("读取汇率缓存失败，将重新获取：{error}");
            RatesSnapshot::default()
        }
    };
    set_current_snapshot(initial);

    let (stop_tx, stop_rx) = bounded(1);
    let listeners: Arc<Mutex<Vec<ChangeListener>>> = Arc::new(Mutex::new(Vec::new()));
    let thread_listeners = Arc::clone(&listeners);
    let thread = thread::Builder::new()
        .name("pikatok-rates-service".into())
        .spawn(move || {
            let http = UreqClient;
            let mut snapshot = initial;
            loop {
                let (next, error) = refresh_once(&http, &cache_path, snapshot, Timestamp::now());
                if let Some(error) = error {
                    eprintln!("刷新汇率失败：{error}");
                }
                snapshot = next;
                set_current_snapshot(snapshot);
                {
                    let listeners = match thread_listeners.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    for listener in listeners.iter() {
                        listener();
                    }
                }
                (config.on_updated)();

                match stop_rx.recv_timeout(REFRESH_INTERVAL) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        })
        .map_err(RatesError::Spawn)?;

    Ok(RatesService {
        stop_tx,
        listeners,
        thread,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use quota::{HttpResponse, QuotaError};

    use super::*;
    use crate::logging::tests::TempDir;

    fn sample_rates(ts: Timestamp) -> ExchangeRates {
        ExchangeRates::from_usd_rates(
            ts,
            &[
                (Currency::Cny, 7_200_000_000),
                (Currency::Eur, 950_000_000),
                (Currency::Jpy, 150_000_000_000),
                (Currency::Gbp, 780_000_000),
                (Currency::Hkd, 7_800_000_000),
                (Currency::Twd, 32_000_000_000),
                (Currency::Krw, 1_400_000_000_000),
                (Currency::Sgd, 1_340_000_000),
            ],
        )
        .unwrap()
    }

    fn valid_api_json() -> String {
        r#"[
            {"date":"2026-12-09","base":"USD","quote":"CNY","rate":7.1234},
            {"date":"2026-12-09","base":"USD","quote":"EUR","rate":0.9512},
            {"date":"2026-12-09","base":"USD","quote":"JPY","rate":152.45},
            {"date":"2026-12-09","base":"USD","quote":"GBP","rate":0.7891},
            {"date":"2026-12-09","base":"USD","quote":"HKD","rate":7.7812},
            {"date":"2026-12-09","base":"USD","quote":"TWD","rate":32.485},
            {"date":"2026-12-09","base":"USD","quote":"KRW","rate":1432.5},
            {"date":"2026-12-09","base":"USD","quote":"SGD","rate":1.3421}
        ]"#
        .into()
    }

    struct FakeHttp {
        reply: Mutex<Option<Result<HttpResponse, QuotaError>>>,
    }

    impl FakeHttp {
        fn ok(status: u16, body: Vec<u8>) -> Self {
            Self {
                reply: Mutex::new(Some(Ok(HttpResponse {
                    status,
                    location: None,
                    body,
                }))),
            }
        }

        fn err(message: &str) -> Self {
            Self {
                reply: Mutex::new(Some(Err(QuotaError {
                    kind: model::QuotaErrorKind::Network,
                    message: message.into(),
                }))),
            }
        }
    }

    impl HttpClient for FakeHttp {
        fn send(
            &self,
            request: &HttpRequest,
            timeout: Duration,
        ) -> Result<HttpResponse, QuotaError> {
            assert_eq!(request.method, "GET");
            assert_eq!(request.url, request_url());
            assert!(!request.allow_http);
            assert_eq!(timeout, REQUEST_TIMEOUT);
            self.reply.lock().unwrap().take().unwrap()
        }
    }

    #[test]
    fn div_round_half_to_even_handles_ties_and_odd_divisors() {
        // 偶数除数半值：向偶数舍入
        assert_eq!(div_round_half_to_even(5, 2), 2);
        assert_eq!(div_round_half_to_even(7, 2), 4);
        assert_eq!(div_round_half_to_even(-5, 2), -2);
        assert_eq!(div_round_half_to_even(-7, 2), -4);
        // 奇数除数：1/3 < 0.5 -> 0, 2/3 > 0.5 -> 1
        assert_eq!(div_round_half_to_even(1, 3), 0);
        assert_eq!(div_round_half_to_even(2, 3), 1);
        assert_eq!(div_round_half_to_even(-2, 3), -1);
        // 精确边界
        assert_eq!(div_round_half_to_even(0, 7), 0);
        assert_eq!(div_round_half_to_even(15, 10), 2);
        assert_eq!(div_round_half_to_even(25, 10), 2);
        assert_eq!(div_round_half_to_even(35, 10), 4);
    }

    #[test]
    fn integer_conversion_via_usd_uses_half_to_even() {
        let ts = Timestamp::from_millisecond(1_765_326_600_000).unwrap();
        let rates = sample_rates(ts);

        // USD -> CNY: 10 USD * 7.20 = 72 CNY
        assert_eq!(
            rates.convert_nano(10_000_000_000, Currency::Usd, Currency::Cny),
            72_000_000_000
        );
        // CNY -> USD: 7.20 CNY / 7.20 = 1 USD
        assert_eq!(
            rates.convert_nano(7_200_000_000, Currency::Cny, Currency::Usd),
            1_000_000_000
        );
        // CNY -> JPY via USD: 7.20 CNY -> 1 USD -> 150 JPY
        assert_eq!(
            rates.convert_nano(7_200_000_000, Currency::Cny, Currency::Jpy),
            150_000_000_000
        );
        // 同币种不变，0 恒为 0
        assert_eq!(
            rates.convert_nano(123_456_789, Currency::Eur, Currency::Eur),
            123_456_789
        );
        assert_eq!(rates.convert_nano(0, Currency::Usd, Currency::Krw), 0);
        // 无汇率时：同币种或 0 返回 Some，异币种非零返回 None
        assert_eq!(
            convert_nano_with(500, Currency::Usd, Currency::Usd, None),
            Some(500)
        );
        assert_eq!(
            convert_nano_with(0, Currency::Usd, Currency::Cny, None),
            Some(0)
        );
        assert_eq!(
            convert_nano_with(500, Currency::Usd, Currency::Cny, None),
            None
        );

        // 四舍六入五成双边界：1 nano USD * 0.5 = 0.5 -> 0；3 nano USD * 0.5 = 1.5 -> 2
        let half_rates = ExchangeRates::from_usd_rates(
            ts,
            &[
                (Currency::Cny, 500_000_000),
                (Currency::Eur, 1_000_000_000),
                (Currency::Jpy, 1_000_000_000),
                (Currency::Gbp, 1_000_000_000),
                (Currency::Hkd, 1_000_000_000),
                (Currency::Twd, 1_000_000_000),
                (Currency::Krw, 1_000_000_000),
                (Currency::Sgd, 1_000_000_000),
            ],
        )
        .unwrap();
        assert_eq!(half_rates.convert_nano(1, Currency::Usd, Currency::Cny), 0);
        assert_eq!(half_rates.convert_nano(3, Currency::Usd, Currency::Cny), 2);
    }

    #[test]
    fn api_response_parsing_validates_fields_and_values() {
        let ts = Timestamp::from_millisecond(1_765_326_600_000).unwrap();
        let parsed = parse_api_response(valid_api_json().as_bytes(), ts).unwrap();
        assert_eq!(parsed.fetched_at(), ts);
        assert_eq!(parsed.per_usd(Currency::Usd), NANO_SCALE);
        assert_eq!(parsed.per_usd(Currency::Cny), 7_123_400_000);
        assert_eq!(parsed.per_usd(Currency::Eur), 951_200_000);
        assert_eq!(parsed.per_usd(Currency::Jpy), 152_450_000_000);
        assert_eq!(parsed.per_usd(Currency::Krw), 1_432_500_000_000);

        // 缺少币种
        let missing = r#"[{"base":"USD","quote":"CNY","rate":7.12}]"#;
        assert!(parse_api_response(missing.as_bytes(), ts).is_err());

        // 非正数（0 与负数）
        let zero = valid_api_json().replace("7.1234", "0");
        assert!(parse_api_response(zero.as_bytes(), ts).is_err());
        let negative = valid_api_json().replace("7.1234", "-7.1234");
        assert!(parse_api_response(negative.as_bytes(), ts).is_err());

        // 非数字（字符串或 null）
        let as_string = valid_api_json().replace("7.1234", "\"7.1234\"");
        assert!(parse_api_response(as_string.as_bytes(), ts).is_err());
        let as_null = valid_api_json().replace("7.1234", "null");
        assert!(parse_api_response(as_null.as_bytes(), ts).is_err());

        // 缺少字段
        let no_rate = valid_api_json().replace(r#","rate":7.1234"#, "");
        assert!(parse_api_response(no_rate.as_bytes(), ts).is_err());

        // 错误基准币种
        let wrong_base = valid_api_json().replacen("USD", "EUR", 1);
        assert!(parse_api_response(wrong_base.as_bytes(), ts).is_err());

        // 响应过大
        let oversized = vec![b' '; MAX_RESPONSE_BYTES + 1];
        assert!(matches!(
            parse_api_response(&oversized, ts),
            Err(RatesError::ResponseTooLarge)
        ));
    }

    #[test]
    fn cache_round_trips_and_refresh_failure_preserves_previous_rates() {
        let dir = TempDir::new();
        let path = dir.path().join(CACHE_FILE);
        assert_eq!(load_cache(&path).unwrap(), None);

        let ts1 = Timestamp::from_millisecond(1_765_326_600_000).unwrap();
        let http_ok = FakeHttp::ok(200, valid_api_json().into_bytes());
        let (snap1, err1) = refresh_once(&http_ok, &path, RatesSnapshot::default(), ts1);
        assert!(err1.is_none());
        assert!(!snap1.last_failed);
        let saved = snap1.rates.unwrap();
        assert_eq!(load_cache(&path).unwrap(), Some(saved));

        // 后续请求失败：保留旧缓存值与文件内容，并标记 last_failed
        let ts2 = Timestamp::from_millisecond(1_765_348_200_000).unwrap();
        let http_fail = FakeHttp::err("网络断开");
        let (snap2, err2) = refresh_once(&http_fail, &path, snap1, ts2);
        assert!(err2.is_some());
        assert!(snap2.last_failed);
        assert_eq!(snap2.rates, Some(saved));
        assert_eq!(load_cache(&path).unwrap(), Some(saved));

        // 非 200 状态同样保留旧值
        let http_500 = FakeHttp::ok(500, Vec::new());
        let (snap3, err3) = refresh_once(&http_500, &path, snap1, ts2);
        assert!(matches!(err3, Some(RatesError::HttpStatus(500))));
        assert!(snap3.last_failed);
        assert_eq!(snap3.rates, Some(saved));
    }

    #[test]
    fn rate_status_line_formats_success_failure_and_never_fetched() {
        let ts = Timestamp::from_millisecond(1_765_355_400_000).unwrap(); // 2025-12-10 08:30 UTC
        let rates = sample_rates(ts);
        let tz = TimeZone::UTC;

        let ok = RatesSnapshot {
            rates: Some(rates),
            last_failed: false,
        };
        assert_eq!(
            format_rate_status(Currency::Cny, &ok, &tz),
            "1 USD = 7.20 CNY · 更新于 12-10 08:30"
        );
        assert_eq!(
            format_rate_status(Currency::Usd, &ok, &tz),
            "1 USD = 1.00 USD · 更新于 12-10 08:30"
        );

        let stale = RatesSnapshot {
            rates: Some(rates),
            last_failed: true,
        };
        assert_eq!(
            format_rate_status(Currency::Cny, &stale, &tz),
            "汇率更新失败 · 上次更新于 12-10 08:30"
        );

        let failed_empty = RatesSnapshot {
            rates: None,
            last_failed: true,
        };
        assert_eq!(
            format_rate_status(Currency::Usd, &failed_empty, &tz),
            "汇率更新失败"
        );
        assert_eq!(
            format_rate_status(Currency::Usd, &RatesSnapshot::default(), &tz),
            ""
        );
    }
}
