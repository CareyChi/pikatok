//! Public-source scheduler and accounting contract. No actual network or user data.
mod common;

use app::price_sources::{FetchReport, PublicHttp, Reply, Transport, run_cycle};
use jiff::Timestamp;
use pricing::{
    PriceTable,
    sources::{CACHE_FILE, SourceCache, SourceSpec, SourceValidators},
};
use std::{
    cell::RefCell,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "pikatok-source-refresh-{}-{}-{}",
            std::process::id(),
            Timestamp::now().as_nanosecond(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn spec(id: &str) -> SourceSpec {
    serde_json::from_value(serde_json::json!({
        "id":id,"url":format!("https://{id}.example.com/prices"),"provider":id,
        "first_party":true,"format":"json","rows":"/items","required_models":["demo"],
        "fields":{"model":"/model","input":"/input","output":"/output"}
    }))
    .unwrap()
}
#[derive(Default)]
struct Fake {
    calls: RefCell<Vec<String>>,
    round: u8,
}
impl Transport for Fake {
    fn fetch(&self, spec: &SourceSpec, old: Option<&SourceValidators>) -> Result<Reply, String> {
        self.calls.borrow_mut().push(spec.id.clone());
        if spec.id == "failed" {
            return Err("HTTP 503".into());
        }
        if self.round > 0 {
            assert_eq!(old.and_then(|v| v.etag.as_deref()), Some("public-etag"));
        }
        let v = SourceValidators {
            etag: Some("public-etag".into()),
            ..Default::default()
        };
        match self.round {
            1 => Ok(Reply::NotModified(v)),
            2 => Ok(Reply::Body(br#"{"broken":true}"#.to_vec(), v)),
            _ => Ok(Reply::Body(
                br#"{"items":[{"model":"demo","input":1.2,"output":4}]}"#.to_vec(),
                v,
            )),
        }
    }
}
fn get(dir: &Path, round: u8) -> FetchReport {
    let empty = PriceTable { models: vec![] };
    let fake = Fake {
        round,
        ..Default::default()
    };
    let mut report = FetchReport::default();
    run_cycle(
        dir,
        &[spec("origin"), spec("failed"), spec("origin")],
        &[],
        &empty,
        &fake,
        format!("2026-12-{:02}T00:00:00Z", 20 + round)
            .parse()
            .unwrap(),
        || false,
        &mut report,
    )
    .unwrap();
    assert_eq!(&*fake.calls.borrow(), &["origin", "failed"]);
    assert_eq!(report.rows.len(), 2);
    report
}
#[test]
fn repeated_checks_are_conditional_isolated_and_do_not_reprice() {
    let dir = Scratch::new();
    let first = get(&dir.0, 0);
    assert!(first.changed);
    assert!(first.rows[1].2.contains("503"));
    let again = get(&dir.0, 1);
    assert!(!again.changed);
    let invalid = get(&dir.0, 2);
    assert!(!invalid.changed);
    assert!(invalid.rows[0].2.contains("保留上次结果"));
    assert_eq!(
        SourceCache::load(dir.0.join(CACHE_FILE))
            .unwrap()
            .history
            .models
            .len(),
        1
    );
}
struct FixtureBody(Vec<u8>);
impl Transport for FixtureBody {
    fn fetch(&self, _: &SourceSpec, _: Option<&SourceValidators>) -> Result<Reply, String> {
        Ok(Reply::Body(self.0.clone(), SourceValidators::default()))
    }
}

fn refresh_fixture(
    dir: &Path,
    spec: &SourceSpec,
    at: &str,
    items: &serde_json::Value,
) -> FetchReport {
    let mut report = FetchReport::default();
    run_cycle(
        dir,
        std::slice::from_ref(spec),
        &[],
        &PriceTable { models: vec![] },
        &FixtureBody(serde_json::json!({"items":items}).to_string().into_bytes()),
        at.parse().unwrap(),
        || false,
        &mut report,
    )
    .unwrap();
    report
}

fn segments(dir: &Path) -> Vec<(String, i64)> {
    SourceCache::load(dir.join(CACHE_FILE))
        .unwrap()
        .history
        .models[0]
        .groups
        .iter()
        .map(|g| (g.from.to_string(), g.tiers[0].input.unwrap()))
        .collect()
}

#[test]
fn changes_use_fetch_start_seconds_even_on_the_same_day_and_survive_reload() {
    let dir = Scratch::new();
    let source = spec("origin");
    for (at, rate, changed) in [
        ("2026-12-22T00:00:00Z", 1, true),
        ("2026-12-22T12:34:56.987Z", 2, true),
        ("2026-12-22T12:34:57.023Z", 3, true),
        ("2026-12-22T23:00:00Z", 3, false),
    ] {
        assert_eq!(
            refresh_fixture(
                &dir.0,
                &source,
                at,
                &serde_json::json!([{"model":"demo","input":rate,"output":4}])
            )
            .changed,
            changed
        );
    }
    assert_eq!(
        segments(&dir.0),
        [
            ("2025-01-01".into(), 1_000_000),
            ("2026-12-22T12:34:56Z".into(), 2_000_000),
            ("2026-12-22T12:34:57Z".into(), 3_000_000),
        ]
    );
}

#[test]
fn declared_dates_and_future_instants_survive_fetch_and_invalid_retry() {
    let dir = Scratch::new();
    let mut source = spec("origin");
    source.effective_from = Some("/start".into());
    let sample = serde_json::json!([
        {"model":"demo","input":3,"output":4,"start":"2027-01-02T03:00:00+08:00"},
        {"model":"demo","input":1,"output":4,"start":"2026-12-01"},
        {"model":"demo","input":2,"output":4,"start":"2026-12-22T18:00:00+08:00"}
    ]);
    assert!(refresh_fixture(&dir.0, &source, "2026-12-22T12:00:00Z", &sample).changed);
    assert!(!refresh_fixture(&dir.0, &source, "2026-12-23T00:00:00Z", &sample).changed);
    let invalid = refresh_fixture(
        &dir.0,
        &source,
        "2026-12-23T01:00:00Z",
        &serde_json::json!([{"model":"demo","input":9,"output":9,"start":"2026-12-21T03:33:00"}]),
    );
    assert!(!invalid.changed);
    assert!(invalid.rows[0].2.contains("保留上次结果"));
    assert_eq!(
        segments(&dir.0),
        [
            ("2026-12-01".into(), 1_000_000),
            ("2026-12-22T10:00:00Z".into(), 2_000_000),
            ("2027-01-01T19:00:00Z".into(), 3_000_000),
        ]
    );
}

#[test]
fn legacy_release_price_file_is_never_consumed() {
    common::init_resources();
    let dir = Scratch::new();
    fs::write(dir.0.join("pricing-update.json"), "invalid").unwrap();
    let layer = app::pricing_sync::load_builtin(&dir.0);
    assert!(layer.update_error.is_none());
    assert!(!layer.table.models.is_empty());
}

#[test]
fn unknown_cache_preserves_bytes_and_performs_no_network() {
    let dir = Scratch::new();
    let unknown = br#"{"version":99,"sources":{},"history":{"models":[]}}"#;
    fs::write(dir.0.join(CACHE_FILE), unknown).unwrap();
    let transport = Fake::default();
    let result = run_cycle(
        &dir.0,
        &[spec("origin")],
        &[],
        &PriceTable { models: vec![] },
        &transport,
        Timestamp::now(),
        || false,
        &mut Default::default(),
    );
    assert!(result.is_err());
    assert!(transport.calls.borrow().is_empty());
    assert_eq!(fs::read(dir.0.join(CACHE_FILE)).unwrap(), unknown);
}

/// 逐项计时；设置 `PIKATOK_PRICE_PAGES` 时把响应正文留在该目录，已有正文的来源不再联网，
/// 供调试提取规则。
struct Recorder {
    pages: Option<PathBuf>,
    replies: RefCell<Vec<String>>,
}
impl Transport for Recorder {
    fn fetch(&self, spec: &SourceSpec, old: Option<&SourceValidators>) -> Result<Reply, String> {
        let page = self.pages.as_ref().map(|dir| dir.join(&spec.id));
        if let Some(body) = page.as_ref().and_then(|page| fs::read(page).ok()) {
            self.replies.borrow_mut().push("本地副本".into());
            return Ok(Reply::Body(body, SourceValidators::default()));
        }
        let start = Instant::now();
        let reply = PublicHttp.fetch(spec, old);
        let kind = match &reply {
            Ok(Reply::Body(body, v)) => {
                if let Some(page) = &page {
                    fs::write(page, body).unwrap();
                }
                format!(
                    "200 {} 字节 etag={} last-modified={}",
                    body.len(),
                    v.etag.is_some(),
                    v.last_modified.is_some()
                )
            }
            Ok(Reply::NotModified(_)) => "304".into(),
            Err(e) => e.clone(),
        };
        self.replies
            .borrow_mut()
            .push(format!("{} ms\t{kind}", start.elapsed().as_millis()));
        reply
    }
}

/// 真网验收入口，默认 CI 不依赖厂商站点；不读取账户、用户插件或用户数据库。
/// `PIKATOK_PRICE_DIR` 指定数据目录，隔开至少 30 秒再次运行即检验条件请求。
#[test]
#[ignore = "真实公共网站；单列网络验收"]
fn live_public_sources() {
    common::init_resources();
    let scratch = Scratch::new();
    let dir = std::env::var_os("PIKATOK_PRICE_DIR").map_or(scratch.0.clone(), PathBuf::from);
    let repeated = dir.join(CACHE_FILE).exists();
    let db = scratch.0.join("public-test.sqlite");
    drop(store::open(&db).unwrap());
    let (plugins, _) = app::usage::load_plugin_registry(
        &db,
        app::resources::builtin_plugins(),
        &scratch.0.join("plugins"),
    )
    .unwrap();
    let (official, third) = app::price_sources::declared_sources(&plugins).unwrap();
    let http = Recorder {
        pages: std::env::var_os("PIKATOK_PRICE_PAGES").map(PathBuf::from),
        replies: RefCell::default(),
    };
    let mut report = FetchReport::default();
    let start = Instant::now();
    run_cycle(
        &dir,
        &official,
        &third,
        app::resources::builtin_prices(),
        &http,
        Timestamp::now(),
        || false,
        &mut report,
    )
    .unwrap();
    println!(
        "total\t{} ms\tchanged={}",
        start.elapsed().as_millis(),
        report.changed
    );
    for ((id, _, status), reply) in report.rows.iter().zip(&*http.replies.borrow()) {
        println!("source\t{id}\t{status}\t{reply}");
    }
    let cache = SourceCache::load(dir.join(CACHE_FILE)).unwrap();
    for spec in official.iter().chain(&third) {
        if let Some(entry) = cache.sources.get(&spec.key()) {
            for model in &entry.table.models {
                for group in &model.groups {
                    println!("price\t{}\t{}\t{group:?}", spec.id, model.id);
                }
            }
        }
    }
    assert!(!report.rows.is_empty());
    assert!(
        report.rows.iter().all(|(_, _, s)| !s.starts_with("失败")),
        "部分公网站点或规则未通过；详见逐项状态"
    );
    assert!(!repeated || !report.changed, "重复获取不应触发重算");
}
