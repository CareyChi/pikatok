//! 显式的本机扫描性能验收。仅取已声明的统计流；无监听、托盘、网络、登录或环境变量写入。
//! 全部数据库在临时目录中，退出自动清理；只打印聚合测量，不打印标识、路径、记录或原文。
use crossbeam_channel::Sender;
use ingest::{DiscoveredFile, UsageEngine, UsageSink};
use jiff::{Timestamp, tz::TimeZone};
use model::{DuplicatePolicy, FileState, QuotaWindow, UsageRecord, WriteRequest};
use plugin::{BuiltinPlugin, Environment, HostInfo, LoadedPlugin};
use std::{
    collections::BTreeMap,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use store::{LedgerStatusFilter, UsageDimension};
type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            eprintln!("基准临时库未成功清理");
        }
    }
}
struct Sink {
    tx: Sender<WriteRequest>,
    ranked: bool,
    blocked: Duration,
    batches: usize,
    closed: bool,
}
impl Sink {
    fn submit(
        &mut self,
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        file: FileState,
        ranked: bool,
    ) {
        if self.closed {
            return;
        }
        self.batches += 1;
        let queue_limit = if ranked { 64 } else { 8 };
        if self.tx.len() >= queue_limit {
            let t = Instant::now();
            while self.tx.len() >= queue_limit {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.blocked += t.elapsed();
        }
        self.closed = self
            .tx
            .send(if ranked {
                WriteRequest::UsageRanked { records, file }
            } else {
                WriteRequest::Usage { records, file }
            })
            .is_err();
    }
}
impl UsageSink for Sink {
    fn accepts_ranked(&self) -> bool {
        self.ranked
    }
    fn ranked_batch(&mut self, r: Vec<(UsageRecord, DuplicatePolicy)>, f: FileState) {
        self.submit(r, f, true);
    }
    fn batch(&mut self, r: Vec<(UsageRecord, DuplicatePolicy)>, f: FileState) {
        self.submit(r, f, false);
    }
    fn reset_file(&mut self, _: &str, _: &str, _: &Path) {}
    fn reread_done(&mut self, _: &str, _: &str, _: &str) {}
    fn passive_quota(&mut self, _: &str, _: Vec<(Vec<QuotaWindow>, Timestamp)>) {}
}

#[cfg(windows)]
fn key(path: &Path) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let f = fs::File::open(path)?;
    // SAFETY: 文件句柄在调用中有效，结构由系统填写。
    unsafe {
        let mut i: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
        if GetFileInformationByHandle(f.as_raw_handle(), &raw mut i) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(format!(
            "{:08x}-{:08x}{:08x}",
            i.dwVolumeSerialNumber, i.nFileIndexHigh, i.nFileIndexLow
        ))
    }
}
#[cfg(unix)]
fn key(path: &Path) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(path)?;
    Ok(format!("{}-{}", m.dev(), m.ino()))
}

#[cfg(windows)]
fn sample() -> (f64, u64) {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::{GetCurrentProcess, GetProcessTimes},
        },
    };
    // SAFETY: 当前进程的伪句柄有效，输出结构与其字节数相符。
    unsafe {
        let h = GetCurrentProcess();
        let mut a: FILETIME = std::mem::zeroed();
        let mut b = a;
        let mut c = a;
        let mut d = a;
        assert_ne!(
            GetProcessTimes(h, &raw mut a, &raw mut b, &raw mut c, &raw mut d),
            0
        );
        let time = |x: FILETIME| {
            ((u64::from(x.dwHighDateTime) << 32) | u64::from(x.dwLowDateTime)) as f64 / 1e7
        };
        let mut m: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        assert_ne!(
            K32GetProcessMemoryInfo(h, &raw mut m, std::mem::size_of_val(&m) as u32),
            0
        );
        (time(c) + time(d), m.WorkingSetSize as u64)
    }
}
#[cfg(not(windows))]
fn sample() -> (f64, u64) {
    (0., 0)
}

#[derive(Default)]
struct Observation {
    first: f64,
    first_views: f64,
    recent: f64,
    max_mem: u64,
    cpu: f64,
    peak_cpu: f64,
    longest_query: [f64; 8],
    sessions: usize,
}
fn observe(
    path: PathBuf,
    start: Instant,
    finished: &AtomicBool,
    tz: &TimeZone,
    signals: &crossbeam_channel::Receiver<store::ChangeSignal>,
) -> Result<Observation> {
    let db = store::open_read_only(path)?;
    let today = jiff::Zoned::now().date();
    let week = today.checked_sub(jiff::Span::new().days(6))?;
    let all = store::DateRange {
        start: "1990-01-01".parse()?,
        end: today.tomorrow()?,
    };
    let mut result = Observation::default();
    let (cpu0, _) = sample();
    let mut prev = (Instant::now(), cpu0);
    let mut next = Instant::now() + Duration::from_secs(1);
    loop {
        let (cpu, mem) = sample();
        let dur = prev.0.elapsed().as_secs_f64();
        if dur > 0.02 {
            result.peak_cpu = result.peak_cpu.max((cpu - prev.1) / dur * 100.);
            prev = (Instant::now(), cpu);
        }
        result.max_mem = result.max_mem.max(mem);
        result.cpu = cpu - cpu0;
        let any: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM usage_events)", [], |row| {
            row.get(0)
        })?;
        if any && result.first == 0. {
            result.first = start.elapsed().as_secs_f64();
        }
        // 用已提交且确实改变记录的日期信号，不把请求数相同的替换、合并漏算成“早已齐全”。
        for event in signals.try_iter() {
            if let store::ChangeSignal::Usage { days, .. } = event
                && days.range(week..=today).next().is_some()
            {
                result.recent = start.elapsed().as_secs_f64();
            }
        }
        let ended = finished.load(Ordering::Acquire);
        if (Instant::now() >= next || ended) && any {
            let mut at = Instant::now();
            macro_rules! timed {
                ($i:expr,$call:expr) => {{
                    let val = $call?;
                    result.longest_query[$i] =
                        result.longest_query[$i].max(at.elapsed().as_secs_f64() * 1000.);
                    at = Instant::now();
                    val
                }};
            }
            result.sessions = timed!(
                0,
                store::query_usage_groups(
                    &db,
                    UsageDimension::Session,
                    all,
                    tz,
                    None,
                    LedgerStatusFilter::All
                )
            )
            .len();
            timed!(1, store::query_daily_series(&db, all, None));
            timed!(2, store::query_usage_plugin_ids(&db));
            timed!(
                3,
                store::query_overview_range_report(&db, all.into(), None, None)
            );
            timed!(
                4,
                store::query_usage_groups(
                    &db,
                    UsageDimension::Model,
                    all,
                    tz,
                    None,
                    LedgerStatusFilter::All
                )
            );
            timed!(
                5,
                store::query_usage_groups(
                    &db,
                    UsageDimension::Project,
                    all,
                    tz,
                    None,
                    LedgerStatusFilter::All
                )
            );
            timed!(
                6,
                store::query_ledger_page(&db, &store::LedgerFilter::default(), None, 200)
            );
            timed!(
                7,
                store::query_session_primary_models(&db, &store::LedgerFilter::default())
            );
            let _ = at;
            if result.first_views == 0. && result.sessions > 0 {
                result.first_views = start.elapsed().as_secs_f64();
            }
            next = Instant::now() + Duration::from_secs(1);
        }
        if ended {
            break;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Ok(result)
}
fn same(a: &Path, b: &Path) -> Result<(i64, i64)> {
    let db = store::open_read_only(a)?;
    db.execute(
        "ATTACH DATABASE ?1 AS refdb",
        [b.to_str().ok_or("非 UTF-8 基准目录")?],
    )?;
    let sel = |schema: &str| {
        format!(
            "SELECT u.plugin_id,f.stream_id,f.path,u.dedup,u.ts,u.model,u.effort,u.provider,u.service_tier,u.session,u.session_title,p.path,u.subagent,u.granularity,u.input,u.cache_read,u.cache_write_5m,u.cache_write_1h,u.output,u.reasoning,u.reported_cost,u.reported_currency,u.status,u.price_model,u.price_from,u.tier,u.currency,u.cost FROM {schema}.usage_events u JOIN {schema}.files f ON f.id=u.file_id LEFT JOIN {schema}.projects p ON p.id=u.project_id"
        )
    };
    let diff = |a: &str, b: &str| {
        db.query_row(
            &format!("SELECT COUNT(*) FROM ({} EXCEPT {})", sel(a), sel(b)),
            [],
            |r| r.get(0),
        )
    };
    Ok((diff("main", "refdb")?, diff("refdb", "main")?))
}

/// 重现旧版的目录遍历部分（仅元数据，不打开匹配文件、不读个人内容）。
/// 这里不计旧版逐个匹配的检查、canonicalize、文件解析，故是旧版重复发现成本的保守样本。
fn old_tree_sample(plugins: &[LoadedPlugin], env: &Environment) -> Result<()> {
    let start = Instant::now();
    let (mut roots, mut dirs, mut entries, mut errors) = (0usize, 0usize, 0usize, 0usize);
    for p in plugins
        .iter()
        .filter(|p| p.status == plugin::PluginStatus::Enabled)
    {
        let Some(manifest) = p.manifest.as_ref() else {
            continue;
        };
        if manifest.stream.is_empty() {
            continue;
        }
        for root in plugin::resolve_roots(&manifest.root, &[], env)?.roots {
            if root.path == env.home
                || root.path.parent().is_none()
                || !manifest.stream.iter().any(|stream| {
                    stream
                        .roots
                        .as_ref()
                        .is_none_or(|ids| root.id.as_ref().is_some_and(|id| ids.contains(id)))
                })
            {
                continue;
            }
            roots += 1;
            if root.file {
                entries += 1;
                continue;
            }
            for e in walkdir::WalkDir::new(&root.path)
                .follow_links(false)
                .sort_by_file_name()
            {
                match e {
                    Ok(e) => {
                        dirs += usize::from(e.file_type().is_dir());
                        entries += 1;
                    }
                    Err(_) => errors += 1,
                }
            }
        }
    }
    println!(
        "old_unpruned_metadata_only roots={roots} entries={entries} dirs={dirs} errors={errors} one_walk_s={:.3}",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

fn run() -> Result<()> {
    if std::env::args().nth(1).as_deref() != Some("--real-read-only") {
        return Err("需显式指定 --real-read-only".into());
    }
    let scratch = std::env::temp_dir().join(format!(
        "pikatok-scan-audit-{}-{}",
        std::process::id(),
        Timestamp::now().as_millisecond()
    ));
    fs::create_dir(&scratch)?;
    let scratch = Scratch(scratch);
    let setup = Instant::now();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut manifests = Vec::new();
    for entry in fs::read_dir(root.join("plugins"))? {
        let e = entry?;
        let path = e.path().join("plugin.toml");
        if path.is_file() {
            manifests.push((
                e.file_name().to_string_lossy().into_owned(),
                fs::read_to_string(path)?,
            ));
        }
    }
    manifests.sort_by(|a, b| a.0.cmp(&b.0));
    let builtin: Vec<_> = manifests
        .iter()
        .map(|(id, m)| BuiltinPlugin {
            directory: id,
            manifest: m,
        })
        .collect();
    let mut plugins = plugin::load_plugins(
        &builtin,
        &scratch.0.join("absent"),
        &HostInfo {
            api_version: 1,
            version: env!("CARGO_PKG_VERSION").parse()?,
            other_ids: vec![],
        },
        &[],
    )?;
    plugin::enable_explicit_builtins(&mut plugins, &[]);
    for plugin in &plugins {
        if !plugin.errors.is_empty() {
            eprintln!(
                "用量清单未通过：{}（{} 项）",
                plugin.id,
                plugin.errors.len()
            );
            return Err("清单未能全部加载".into());
        }
    }
    let load_ms = setup.elapsed().as_secs_f64() * 1e3;
    let price_start = Instant::now();
    let env = Environment::current()?;
    let table = Arc::new(pricing::builtin_price_table(
        &root.join("crates/pricing/data/prices.json"),
    )?);
    let mut private = BTreeMap::new();
    for p in &plugins {
        if let Some(price) = p
            .manifest
            .as_ref()
            .and_then(|m| m.plugin.prices_json.as_deref())
        {
            private.insert(p.id.clone(), Arc::new(pricing::parse_price_table(price)?));
        }
    }
    let mut layers = vec![table.as_ref()];
    layers.extend(private.values().map(Arc::as_ref));
    let mut matcher =
        pricing::PriceMatcher::new(Arc::new(pricing::sources::merge_price_layers(&layers)?));
    for p in &plugins {
        if p.status == plugin::PluginStatus::Enabled
            && let Some(rules) = p.manifest.as_ref().and_then(|m| m.pricing.as_ref())
        {
            matcher.add_maps(&p.id, &rules.model_map)?;
        }
    }
    let price = pricing::make_pricer_with_matcher(Arc::new(matcher), Default::default());
    println!(
        "fixture_setup manifests={} manifest_ms={load_ms:.2} env_and_pricing_ms={:.2} enabled_rereads_on_empty_db={}",
        plugins.len(),
        price_start.elapsed().as_secs_f64() * 1e3,
        plugin::compare_digests(&plugins, &[]).len()
    );
    let engine = |p: &[LoadedPlugin]| UsageEngine::new(p, &env, &Default::default(), vec![], key);
    let mut files: Option<Vec<DiscoveredFile>> = None;
    let mut paths = Vec::new();
    for mode in ["parallel-1", "parallel-2", "serial"] {
        let tz = TimeZone::system();
        let db_path = scratch.0.join(format!("{mode}.db"));
        let opening = Instant::now();
        let db = store::open(&db_path)?;
        let migration_ms = opening.elapsed().as_secs_f64() * 1e3;
        let writer = store::spawn_writer(db, Arc::clone(&price), tz.clone())?;
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&finished);
        let path = db_path.clone();
        let start = Instant::now();
        let signals = writer.signals.clone();
        let watch = std::thread::spawn(move || observe(path, start, &done, &tz, &signals));
        let imported = (|| -> Result<_> {
            let mut e = engine(&plugins)?;
            let now = e.discover_files()?;
            let discovery = start.elapsed();
            let snapshot = files.get_or_insert(now);
            if mode == "serial" {
                e.set_workers(1);
                e.disable_prefilter();
            }
            let mut sink = Sink {
                tx: writer.sender.clone(),
                ranked: mode != "serial",
                blocked: Duration::ZERO,
                batches: 0,
                closed: false,
            };
            let scan = e.scan_snapshot(snapshot, &mut sink)?;
            if sink.closed {
                return Err("基准写线程关闭".into());
            }
            Ok((e, scan, discovery, sink.blocked.as_secs_f64(), sink.batches))
        })();
        // 不在 join 前返回：发现、解析、写入任何一端出错也先收齐只读观察连接与写线程，
        // 让 Scratch 能在 Windows 上删除三组临时数据库及其 WAL 文件。
        let drain = Instant::now();
        let committed = writer.join();
        let elapsed = start.elapsed();
        let drain = drain.elapsed().as_secs_f64();
        finished.store(true, Ordering::Release);
        let observed = watch.join().map_err(|_| "查询观察线程失败")?;
        committed?;
        let (mut e, scan, discovery, blocked, batches) = imported?;
        let obs = observed?;
        let snapshot = files.as_ref().ok_or("缺少文件快照")?;
        let db = store::open_read_only(&db_path)?;
        let rows: i64 = db.query_row("SELECT COUNT(*) FROM usage_events", [], |r| r.get(0))?;
        println!(
            "{mode} files={} bytes={} scan_errors={} rows={rows} sessions={} empty_db_open_ms={migration_ms:.2} discovery_s={:.3} total_s={:.3} first_s={:.3} first_views_s={:.3} seven_days_s={:.3} cpu_s={:.3} cpu_peak_core_pct={:.1} peak_mib={:.1} writer_queue_wait_s={blocked:.3} batches={batches} drain_s={drain:.3} max_query_ms={:.1?}",
            snapshot.len(),
            snapshot.iter().map(|f| f.size).sum::<u64>(),
            scan.failures.len(),
            obs.sessions,
            discovery.as_secs_f64(),
            elapsed.as_secs_f64(),
            obs.first,
            obs.first_views,
            obs.recent,
            obs.cpu,
            obs.peak_cpu,
            obs.max_mem as f64 / 1048576.,
            obs.longest_query
        );
        if !scan.failures.is_empty() {
            return Err("扫描有文件未完成".into());
        }
        // 使用固定输入检查已提交的读取状态；变化中的文件另以新发现清单扫描，不与静止输入混算。
        let mut sink = NoChange::default();
        let tick = Instant::now();
        let cpu0 = sample().0;
        let new = e.discover_files()?;
        let discovery_s = tick.elapsed().as_secs_f64();
        // 活动日志的大小与 mtime 可变化，固定输入与真实新发现输入分开标明。
        let identity =
            |f: &DiscoveredFile| (f.plugin_id.clone(), f.stream_id.clone(), f.path.clone());
        let before: BTreeMap<_, _> = snapshot
            .iter()
            .map(|f| (identity(f), (f.size, f.mtime)))
            .collect();
        let after: BTreeMap<_, _> = new
            .iter()
            .map(|f| (identity(f), (f.size, f.mtime)))
            .collect();
        let changed = after
            .iter()
            .filter(|(k, v)| before.get(k) != Some(*v))
            .count()
            + before.keys().filter(|k| !after.contains_key(*k)).count();
        let r = e.scan_snapshot(snapshot, &mut sink)?;
        println!(
            "stable_increment_s={:.3} discovery_s={discovery_s:.3} cpu_s={:.3} read_including_sqlite={} submitted_batches={} errors={} changed_since_cutoff={changed}",
            tick.elapsed().as_secs_f64(),
            sample().0 - cpu0,
            r.files_read,
            sink.0,
            r.failures.len()
        );
        if changed != 0 {
            let mut live = CountRows::default();
            let t = Instant::now();
            let report = e.scan_snapshot(&new, &mut live)?;
            println!(
                "live_increment_since_cutoff changed_files={changed} read={} records={} errors={} scan_s={:.3}",
                report.files_read,
                live.0,
                report.failures.len(),
                t.elapsed().as_secs_f64()
            );
        }
        paths.push(db_path);
    }
    let first = same(&paths[0], &paths[2])?;
    let second = same(&paths[1], &paths[2])?;
    println!("parallel-1 vs serial two-way EXCEPT: {first:?}; parallel-2 vs serial: {second:?}");
    if first != (0, 0) || second != (0, 0) {
        return Err("逐条结果不一致".into());
    }
    old_tree_sample(&plugins, &env)?;
    // 点名的两个源：同一截止、单读线程、无 SQLite 写入，隔离枚举与写端，核验预筛前后输出数量。
    for id in ["antigravity", "workbuddy"] {
        let snapshot: Vec<_> = files
            .as_ref()
            .unwrap()
            .iter()
            .filter(|f| f.plugin_id == id)
            .cloned()
            .collect();
        let bytes = snapshot.iter().map(|f| f.size).sum::<u64>();
        let count = snapshot.len();
        let mut results = Vec::new();
        for use_filter in [false, true] {
            let mut e = engine(&plugins)?;
            e.set_workers(1);
            if !use_filter {
                e.disable_prefilter();
            }
            let mut sink = CountRows::default();
            let t = Instant::now();
            let r = e.scan_snapshot(&snapshot, &mut sink)?;
            results.push((t.elapsed().as_secs_f64(), sink.0, r.failures.len()));
        }
        println!(
            "reader_profile source={id} files={count} bytes={bytes} unfiltered_s={:.3} filtered_s={:.3} normalized_records={}/{} errors={}/{}",
            results[0].0, results[1].0, results[0].1, results[1].1, results[0].2, results[1].2
        );
        if results[0].1 != results[1].1 || results.iter().any(|r| r.2 != 0) {
            return Err("读取器分段核对未通过".into());
        }
    }
    Ok(())
}
#[derive(Default)]
struct CountRows(usize);
impl UsageSink for CountRows {
    fn batch(&mut self, rows: Vec<(UsageRecord, DuplicatePolicy)>, _: FileState) {
        self.0 += rows.len();
    }
    fn reset_file(&mut self, _: &str, _: &str, _: &Path) {}
    fn reread_done(&mut self, _: &str, _: &str, _: &str) {}
    fn passive_quota(&mut self, _: &str, _: Vec<(Vec<QuotaWindow>, Timestamp)>) {}
}
#[derive(Default)]
struct NoChange(usize);
impl UsageSink for NoChange {
    fn batch(&mut self, _: Vec<(UsageRecord, DuplicatePolicy)>, _: FileState) {
        self.0 += 1;
    }
    fn reset_file(&mut self, _: &str, _: &str, _: &Path) {}
    fn reread_done(&mut self, _: &str, _: &str, _: &str) {}
    fn passive_quota(&mut self, _: &str, _: Vec<(Vec<QuotaWindow>, Timestamp)>) {}
}
fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("基准未完成（不输出可能含本机标识的错误）");
            std::process::ExitCode::FAILURE
        }
    }
}
