//! 开发工具 `pikatok-report`（[dev-core.md](../../../docs/dev-core.md) K10，[plugin-spec.md](../../../docs/plugin-spec.md) §9.4）。
//!
//! 控制台程序，不进发行包。
//! - 汇总：把本机日志导入临时库（或 `--data-dir` 指定的目录），按日、插件、模型、档位、计价状态输出。导入走
//!   [`app::usage`] 与写线程，计价经 [`pricing::make_pricer_with_policy`]。
//! - `plugin check`、`plugin test`、`plugin run --usage`、`plugin run --quota`：只读地校验、运行一个插件目录；不写用户数据库。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use app::platform::file_key;
use app::pricing_sync::{
    effective_plugin_price_table, load_layers_with_links, load_source_layer, pricing_policy,
};
use app::resources;
use app::usage::{UsageConfig, WriterSink, read_file_states, read_plugin_rows, spawn_report_usage};
use ingest::{ScanReport, UsageEngine, UsageSink};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use model::{
    Account, Currency, Decimal, DuplicatePolicy, FileState, Money, Pricer, PricingStatus,
    QuotaWindow, ServiceTier, Unit, UsageRecord, WriteRequest, dedup_key,
};
use plugin::{
    BuiltinPlugin, Environment, HostInfo, InputType, Manifest, PluginKind, PluginSource,
    PluginStatus, UserRoot, compare_digests, load_plugins, parse_manifest, validate,
};
use pricing::{PriceTable, PricingPolicy, make_pricer_with_matcher, parse_private_plugin_prices};
use quota::{FetchCtx, QuotaEngine, SecretError, SecretStore, SystemCredentialReader, UreqClient};
use serde_json::{Map, Value, json};
use store::spawn_writer;

/// 与 [`app::usage`] 内部使用的插件接口版本一致（[plugin-spec.md](../../../docs/plugin-spec.md) §11）。
const PLUGIN_API_VERSION: i64 = 1;
/// 输出的标准记录条数上限。
const PREVIEW_ROWS: usize = 50;
/// 每个比对项最多列出的不一致条数。
const DIFF_LIMIT: usize = 5;
const MANIFEST_FILE: &str = "plugin.toml";
const DB_FILE: &str = "pikatok.db";

const USAGE: &str = "用法：
  pikatok-report [--from 日期] [--to 日期] [--data-dir 目录] [--plugin 插件目录]...
      导入日志并按日、插件、模型、档位、计价状态输出汇总。未指定 --data-dir 时导入临时库，结束后删除。
  pikatok-report plugin check <插件目录>
      校验 plugin.toml。
  pikatok-report plugin test <插件目录>
      运行 fixtures/usage 与 fixtures/quota 下的样本并比对期望。
  pikatok-report plugin run <插件目录> --usage [--root 目录] [文件...]
      不指定文件时扫描根目录（缺省为本机真实目录，--root 覆盖）。输出前 50 条标准记录、计价结果与解析失败数。只读，不写数据库。
  pikatok-report plugin run <插件目录> --quota [--input 名=值 ...]
      查询一次额度。密钥从与输入 id 同名的环境变量读取。";

fn main() -> ExitCode {
    let Ok(args) = std::env::args_os()
        .skip(1)
        .map(OsString::into_string)
        .collect::<Result<Vec<String>, OsString>>()
    else {
        eprintln!("参数不是有效的 UTF-8。");
        return ExitCode::from(2);
    };
    let (stdout, stderr) = (io::stdout(), io::stderr());
    let (mut out, mut err) = (stdout.lock(), stderr.lock());
    ExitCode::from(dispatch(&args, Context::current, &mut out, &mut err))
}

/// 解析参数并执行，返回退出码：0 成功，1 校验或运行失败，2 参数错误。
fn dispatch(
    args: &[String],
    context: impl FnOnce() -> Result<Context, Box<dyn Error>>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> u8 {
    let command = match parse(args) {
        Ok(command) => command,
        Err(error) => return report_arg_error(error, out, err),
    };
    let result = context().and_then(|context| execute(command, &context, out, err));
    match result {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(error) => {
            let _ = writeln!(err, "错误：{error}");
            1
        }
    }
}

fn report_arg_error(error: ArgError, out: &mut dyn Write, err: &mut dyn Write) -> u8 {
    match error {
        ArgError::Help => {
            let _ = writeln!(out, "{USAGE}");
            0
        }
        ArgError::Usage(message) => {
            let _ = writeln!(err, "{message}\n\n{USAGE}");
            2
        }
    }
}

fn execute(
    command: Command,
    context: &Context,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, Box<dyn Error>> {
    match command {
        Command::Summary(args) => summary(&args, context, out, err),
        Command::Check(dir) => plugin_check(&dir, out),
        Command::Test(dir) => plugin_test(&dir, context, out),
        Command::Run(args) => plugin_run(&args, context, out, err),
        Command::RunQuota { plugin, inputs } => {
            plugin_run_quota(&plugin, inputs, context, out, err)
        }
    }
}

/// 运行所需的内置价格表、汇总用时区与真实环境变量。
struct Context {
    prices: Arc<PriceTable>,
    tz: TimeZone,
    env: Environment,
}

impl Context {
    fn current() -> Result<Self, Box<dyn Error>> {
        let exe = std::env::current_exe()?;
        let builtin_dir = exe
            .parent()
            .expect("可执行文件路径含父目录")
            .join(resources::BUILTIN_DIR);
        resources::init(
            &builtin_dir.join("plugins"),
            &builtin_dir.join("prices.json"),
        )?;
        Ok(Self {
            prices: Arc::new(resources::builtin_prices().clone()),
            tz: TimeZone::system(),
            env: app::platform::root_environment()?,
        })
    }
}

enum Command {
    Summary(SummaryArgs),
    Check(PathBuf),
    Test(PathBuf),
    Run(RunArgs),
    RunQuota {
        plugin: PathBuf,
        inputs: BTreeMap<String, String>,
    },
}

struct SummaryArgs {
    from: Option<Date>,
    to: Option<Date>,
    data_dir: Option<PathBuf>,
    plugins: Vec<PathBuf>,
}

struct RunArgs {
    plugin: PathBuf,
    root: Option<PathBuf>,
    files: Vec<PathBuf>,
}

enum ArgError {
    Help,
    Usage(String),
}

fn parse(args: &[String]) -> Result<Command, ArgError> {
    match args.split_first() {
        Some((first, rest)) if first.as_str() == "plugin" => parse_plugin(rest),
        _ => parse_summary(args),
    }
}

fn parse_summary(args: &[String]) -> Result<Command, ArgError> {
    let mut summary = SummaryArgs {
        from: None,
        to: None,
        data_dir: None,
        plugins: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--from" => summary.from = Some(parse_date(next_value(&mut iter, arg)?)?),
            "--to" => summary.to = Some(parse_date(next_value(&mut iter, arg)?)?),
            "--data-dir" => summary.data_dir = Some(PathBuf::from(next_value(&mut iter, arg)?)),
            "--plugin" => summary
                .plugins
                .push(PathBuf::from(next_value(&mut iter, arg)?)),
            "-h" | "--help" => return Err(ArgError::Help),
            other => return Err(usage_error(format!("未知参数 {other}"))),
        }
    }
    if let (Some(from), Some(to)) = (summary.from, summary.to)
        && from > to
    {
        return Err(usage_error("--from 不能晚于 --to"));
    }
    Ok(Command::Summary(summary))
}

fn parse_plugin(args: &[String]) -> Result<Command, ArgError> {
    let Some((action, rest)) = args.split_first() else {
        return Err(usage_error("缺少 plugin 子命令"));
    };
    match action.as_str() {
        "check" => Ok(Command::Check(single_dir(action, rest)?)),
        "test" => Ok(Command::Test(single_dir(action, rest)?)),
        "run" => parse_run(rest),
        other => Err(usage_error(format!("未知子命令 plugin {other}"))),
    }
}

fn single_dir(action: &str, rest: &[String]) -> Result<PathBuf, ArgError> {
    match rest {
        [dir] => Ok(PathBuf::from(dir)),
        _ => Err(usage_error(format!(
            "plugin {action} 需要且只需要一个插件目录"
        ))),
    }
}

fn parse_run(args: &[String]) -> Result<Command, ArgError> {
    let mut usage = false;
    let mut quota = false;
    let mut inputs = BTreeMap::new();
    let mut root = None;
    let mut positional = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--usage" => usage = true,
            "--quota" => quota = true,
            "--input" => {
                let value = next_value(&mut iter, arg)?;
                let (name, value) = value
                    .split_once('=')
                    .filter(|(name, _)| !name.is_empty())
                    .ok_or_else(|| usage_error("--input 需要 名=值"))?;
                if inputs.insert(name.to_owned(), value.to_owned()).is_some() {
                    return Err(usage_error("重复的 --input"));
                }
            }
            "--root" => root = Some(PathBuf::from(next_value(&mut iter, arg)?)),
            other if other.starts_with("--") => {
                return Err(usage_error(format!("未知参数 {other}")));
            }
            other => positional.push(PathBuf::from(other)),
        }
    }
    if usage == quota {
        return Err(usage_error(
            "plugin run 需要指定一种模式：--usage 或 --quota",
        ));
    }
    let mut positional = positional.into_iter();
    let plugin = positional
        .next()
        .ok_or_else(|| usage_error("plugin run 需要插件目录"))?;
    let files: Vec<PathBuf> = positional.collect();
    if quota {
        if root.is_some() || !files.is_empty() {
            return Err(usage_error("--quota 只接受插件目录与 --input"));
        }
        return Ok(Command::RunQuota { plugin, inputs });
    }
    if !inputs.is_empty() {
        return Err(usage_error("--input 只适用于 --quota"));
    }
    Ok(Command::Run(RunArgs {
        plugin,
        root,
        files,
    }))
}

fn usage_error(message: impl Into<String>) -> ArgError {
    ArgError::Usage(message.into())
}

fn next_value<'a>(
    iter: &mut std::slice::Iter<'a, String>,
    flag: &str,
) -> Result<&'a str, ArgError> {
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| usage_error(format!("{flag} 缺少参数")))
}

fn parse_date(text: &str) -> Result<Date, ArgError> {
    text.parse::<Date>()
        .map_err(|error| usage_error(format!("日期 {text} 无效（应为 YYYY-MM-DD）：{error}")))
}

fn host_info() -> HostInfo {
    HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: env!("CARGO_PKG_VERSION")
            .parse()
            .expect("包版本号是合法的语义化版本"),
        other_ids: Vec::new(),
    }
}

fn read_manifest_text(dir: &Path) -> Result<String, Box<dyn Error>> {
    let path = dir.join(MANIFEST_FILE);
    fs::read_to_string(&path)
        .map_err(|error| format!("无法读取 {}：{error}", path.display()).into())
}

fn plugin_price_table(manifest: &Manifest) -> Result<Option<Arc<PriceTable>>, String> {
    manifest
        .plugin
        .prices_json
        .as_deref()
        .map(|text| {
            parse_private_plugin_prices(text)
                .map(Arc::new)
                .map_err(|error| format!("plugin.prices_json：{error}"))
        })
        .transpose()
}

/// 解析清单，同时收集清单字段与内嵌价格表的校验问题。
fn checked_manifest(text: &str) -> Result<(Manifest, Option<Arc<PriceTable>>), Vec<String>> {
    let manifest = parse_manifest(text).map_err(|error| vec![error.to_string()])?;
    let mut problems: Vec<String> = validate(&manifest, &host_info())
        .iter()
        .map(ToString::to_string)
        .collect();
    match plugin_price_table(&manifest) {
        Ok(prices) if problems.is_empty() => Ok((manifest, prices)),
        Ok(_) => Err(problems),
        Err(problem) => {
            problems.push(problem);
            Err(problems)
        }
    }
}

fn single_plugin_pricer(
    context: &Context,
    manifest: &Manifest,
    plugin_prices: Option<Arc<PriceTable>>,
) -> Result<Pricer, pricing::PriceError> {
    let table = if let Some(embedded) = plugin_prices {
        Arc::new(effective_plugin_price_table(
            &context.prices,
            None,
            &embedded,
            manifest.plugin.prices_priority,
        )?)
    } else {
        context.prices.clone()
    };
    let mut matcher = pricing::PriceMatcher::new(table);
    if let Some(rules) = &manifest.pricing {
        matcher
            .add_maps(&manifest.plugin.id, &rules.model_map)
            .expect("validated model_map");
    }
    Ok(make_pricer_with_matcher(
        Arc::new(matcher),
        pricing_policy(true, std::iter::once(manifest)),
    ))
}

fn report_problems(out: &mut dyn Write, dir: &Path, problems: &[String]) -> io::Result<()> {
    writeln!(
        out,
        "{}：{} 个问题",
        dir.join(MANIFEST_FILE).display(),
        problems.len()
    )?;
    for problem in problems {
        writeln!(out, "  {problem}")?;
    }
    Ok(())
}

fn plugin_check(dir: &Path, out: &mut dyn Write) -> Result<bool, Box<dyn Error>> {
    let text = read_manifest_text(dir)?;
    match checked_manifest(&text) {
        Ok(_) => {
            writeln!(out, "{}：通过", dir.join(MANIFEST_FILE).display())?;
            Ok(true)
        }
        Err(problems) => {
            report_problems(out, dir, &problems)?;
            Ok(false)
        }
    }
}

// ---------------------------------------------------------------------------
// 汇总
// ---------------------------------------------------------------------------

/// 数据目录：未指定时为临时目录，随句柄删除。
struct DataDir {
    path: PathBuf,
    _temporary: Option<TempDir>,
}

impl DataDir {
    fn open(data_dir: Option<&Path>) -> Result<Self, Box<dyn Error>> {
        match data_dir {
            Some(dir) => {
                fs::create_dir_all(dir)?;
                Ok(Self {
                    path: dir.to_path_buf(),
                    _temporary: None,
                })
            }
            None => {
                let temporary = TempDir::new("pikatok-report")?;
                Ok(Self {
                    path: temporary.path().to_path_buf(),
                    _temporary: Some(temporary),
                })
            }
        }
    }
}

fn summary(
    args: &SummaryArgs,
    context: &Context,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, Box<dyn Error>> {
    let mut builtin = Vec::new();
    let mut maps = BTreeMap::new();
    let mut plugin_prices = BTreeMap::new();
    let mut owners = BTreeMap::new();
    let mut policy = PricingPolicy::default();
    let mut valid = true;
    for dir in &args.plugins {
        let text = read_manifest_text(dir)?;
        match checked_manifest(&text) {
            Ok((manifest, prices)) => {
                let rules = pricing_policy(true, std::iter::once(&manifest));
                policy.plugin_rules.extend(rules.plugin_rules);
                for (url, owner) in app::pricing_sync::plugin_price_owners([&manifest]) {
                    owners
                        .entry(url)
                        .and_modify(|old: &mut String| {
                            if owner < *old {
                                old.clone_from(&owner);
                            }
                        })
                        .or_insert(owner);
                }
                let id = manifest.plugin.id;
                if let Some(pricing) = manifest.pricing {
                    maps.insert(id.clone(), pricing.model_map);
                }
                match prices {
                    Some(table) => {
                        plugin_prices.insert(id.clone(), table);
                    }
                    None => {
                        plugin_prices.remove(&id);
                    }
                }
                builtin.push((id, text));
            }
            Err(problems) => {
                valid = false;
                for problem in &problems {
                    writeln!(err, "{}：{problem}", dir.join(MANIFEST_FILE).display())?;
                }
            }
        }
    }
    if !valid {
        return Ok(false);
    }

    let data = DataDir::open(args.data_dir.as_deref())?;
    let db = data.path.join(DB_FILE);
    let layer = load_source_layer(&data.path, &context.prices);
    let trusted = layer.update_error.is_none();
    if let Some(error) = layer.update_error {
        writeln!(err, "定价来源缓存无效：{error}")?;
    }
    let empty = PriceTable { models: Vec::new() };
    let source = if trusted { &layer.table } else { &empty };
    let user_plugin_dir = data.path.join("plugins");
    let connection = store::open(&db)?;
    if args.data_dir.is_some() {
        let rows = read_plugin_rows(&db)?;
        let entries: Vec<_> = builtin
            .iter()
            .map(|(directory, manifest)| BuiltinPlugin {
                directory,
                manifest,
            })
            .collect();
        let plugins = load_plugins(&entries, &user_plugin_dir, &host_info(), &rows)?;
        let (settings, issue) = app::settings::Settings::load(&data.path.join("settings.toml"))?;
        if let Some(issue) = issue {
            writeln!(err, "设置无效，使用默认计价设置：{issue}")?;
        }
        policy = pricing_policy(
            settings.pricing.peak_pricing,
            plugins
                .iter()
                .filter(|p| p.authorized())
                .filter_map(|p| p.manifest.as_ref()),
        );
        owners = app::pricing_sync::plugin_price_owners(
            plugins
                .iter()
                .filter(|p| p.authorized())
                .filter_map(|p| p.manifest.as_ref()),
        );
        maps = app::price_sources::model_maps(&plugins);
        for plugin in plugins {
            if plugin.source == PluginSource::User {
                plugin_prices.remove(&plugin.id);
                if plugin.authorized() {
                    let manifest = plugin.manifest.as_ref().expect("已授权插件有清单");
                    match plugin_price_table(manifest) {
                        Ok(Some(table)) => {
                            plugin_prices.insert(plugin.id, table);
                        }
                        Ok(None) => {}
                        Err(problem) => {
                            valid = false;
                            writeln!(err, "{}：{problem}", plugin.manifest_path.display())?;
                        }
                    }
                }
            }
        }
        if !valid {
            return Ok(false);
        }
    }
    let mut lower = source.clone();
    for (id, plugin_prices) in plugin_prices {
        app::pricing_sync::append_plugin_prices(&mut lower, &plugin_prices, &id, &owners)?;
    }
    let (prices, overrides, override_error) = load_layers_with_links(&data.path, &lower);
    if let Some(error) = override_error {
        writeln!(err, "用户覆盖价格无效：{error}")?;
    }
    let mut matcher = pricing::PriceMatcher::new(prices);
    if let Some(data) = overrides {
        matcher = matcher.with_links(&data)?;
    }
    for (id, rules) in maps {
        matcher.add_maps(&id, &rules)?;
    }
    let pricer = make_pricer_with_matcher(Arc::new(matcher), policy);
    let writer = spawn_writer(connection, pricer, context.tz.clone())?;
    let usage = spawn_report_usage(UsageConfig {
        db_path: db.clone(),
        builtin,
        user_plugin_dir,
        env: context.env.clone(),
        sender: writer.sender.clone(),
        passive: None,
    })?;
    let startup = usage.ready.recv();
    usage.stop()?;
    writer.join()?;
    let startup = startup?;

    for failure in &startup.scan.failures {
        writeln!(
            err,
            "读取失败 {}：{}",
            failure.path.display(),
            failure.error
        )?;
    }
    for (plugin, error) in &startup.reread_failures {
        writeln!(err, "重读失败 {plugin}：{error}")?;
    }

    let rows = rollup_rows(&db, args.from, args.to)?;
    let source = args.data_dir.as_ref().map_or_else(
        || "临时库（结束后删除）".to_owned(),
        |dir| dir.display().to_string(),
    );
    let start = args
        .from
        .map_or_else(|| "最早".to_owned(), |date| date.to_string());
    let end = args
        .to
        .map_or_else(|| "最晚".to_owned(), |date| date.to_string());
    writeln!(out, "数据：{source}")?;
    writeln!(out, "范围：{start} 至 {end}")?;
    writeln!(out, "文件：{} 个（本次读取）", startup.scan.files_read)?;
    write_summary(out, &rows)?;
    Ok(startup.scan.failures.is_empty() && startup.reread_failures.is_empty())
}

/// `daily_rollup` 按日、插件、模型、档位、计价状态、币种汇总后的一行。
struct RollupRow {
    day: String,
    plugin: String,
    model: String,
    tier: i64,
    status: i64,
    currency: String,
    requests: i64,
    input: i64,
    cache_read: i64,
    cache_write_5m: i64,
    cache_write_1h: i64,
    output: i64,
    reasoning: i64,
    cost: i64,
}

fn rollup_rows(
    db: &Path,
    from: Option<Date>,
    to: Option<Date>,
) -> Result<Vec<RollupRow>, Box<dyn Error>> {
    let connection = store::open_read_only(db)?;
    let mut statement = connection.prepare(
        "SELECT day, plugin_id, model, tier, status, currency,
                SUM(requests), SUM(input), SUM(cache_read), SUM(cache_write_5m),
                SUM(cache_write_1h), SUM(output), SUM(reasoning), SUM(cost)
         FROM daily_rollup
         GROUP BY day, plugin_id, model, tier, status, currency
         ORDER BY day, plugin_id, model, tier, status, currency",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(RollupRow {
                day: row.get(0)?,
                plugin: row.get(1)?,
                model: row.get(2)?,
                tier: row.get(3)?,
                status: row.get(4)?,
                currency: row.get(5)?,
                requests: row.get(6)?,
                input: row.get(7)?,
                cache_read: row.get(8)?,
                cache_write_5m: row.get(9)?,
                cache_write_1h: row.get(10)?,
                output: row.get(11)?,
                reasoning: row.get(12)?,
                cost: row.get(13)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let from = from.map(|date| date.to_string());
    let to = to.map(|date| date.to_string());
    Ok(rows
        .into_iter()
        .filter(|row| {
            from.as_deref().is_none_or(|from| row.day.as_str() >= from)
                && to.as_deref().is_none_or(|to| row.day.as_str() <= to)
        })
        .collect())
}

fn write_summary(out: &mut dyn Write, rows: &[RollupRow]) -> Result<(), Box<dyn Error>> {
    let mut table = Table::new(
        &[
            "day",
            "plugin",
            "model",
            "tier",
            "status",
            "requests",
            "input",
            "cache_read",
            "cache_write_5m",
            "cache_write_1h",
            "output",
            "reasoning",
            "cost",
        ],
        &[
            false, false, false, true, false, true, true, true, true, true, true, true, true,
        ],
    );
    let mut requests = 0_i64;
    let mut priced = 0_i64;
    let mut amounts = BTreeMap::new();
    for row in rows {
        let status = PricingStatus::try_from(row.status)?;
        requests += row.requests;
        if status == PricingStatus::Priced {
            priced += row.requests;
            add_amount(&mut amounts, &row.currency, row.cost)?;
        }
        let cost = if status == PricingStatus::Priced {
            format!("{} {}", row.currency, format_nano(row.cost))
        } else {
            "-".to_owned()
        };
        table.rows.push(vec![
            row.day.clone(),
            row.plugin.clone(),
            row.model.clone(),
            tier_text(row.tier),
            status_name(status).to_owned(),
            row.requests.to_string(),
            row.input.to_string(),
            row.cache_read.to_string(),
            row.cache_write_5m.to_string(),
            row.cache_write_1h.to_string(),
            row.output.to_string(),
            row.reasoning.to_string(),
            cost,
        ]);
    }
    table.render(out)?;
    if rows.is_empty() {
        writeln!(out, "没有符合条件的请求。")?;
    }
    writeln!(
        out,
        "合计：请求 {requests} 条，已计价 {priced} 条，未计价 {} 条",
        requests - priced
    )?;
    writeln!(out, "金额：{}", format_amounts(&amounts))?;
    Ok(())
}

fn add_amount(
    amounts: &mut BTreeMap<String, i64>,
    currency: &str,
    nano: i64,
) -> Result<(), Box<dyn Error>> {
    let total = amounts.entry(currency.to_owned()).or_insert(0);
    *total = total.checked_add(nano).ok_or("金额溢出")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 插件运行共用
// ---------------------------------------------------------------------------

/// 插件根目录候选的标识；候选都没有 `id` 时为单个 `None`。
fn root_ids(manifest: &Manifest) -> BTreeSet<Option<String>> {
    let mut ids: BTreeSet<Option<String>> =
        manifest.root.iter().map(|root| root.id.clone()).collect();
    if ids.is_empty() {
        ids.insert(None);
    }
    ids
}

type UserRootMap = HashMap<String, Vec<UserRoot>>;

/// 把输出的原始记录与插件运行的汇总写到 `out`。
struct Collect<'a> {
    pricer: &'a Pricer,
    total: u64,
    /// 每个（数据流、文件）的解析失败累计数，文件状态中的数字是累计值。
    bad: BTreeMap<(String, PathBuf), u64>,
    quota: u64,
    statuses: BTreeMap<&'static str, u64>,
    amounts: BTreeMap<String, i64>,
    overflow: bool,
    preview: Table,
}

impl<'a> Collect<'a> {
    fn new(pricer: &'a Pricer) -> Self {
        Self {
            pricer,
            total: 0,
            bad: BTreeMap::new(),
            quota: 0,
            statuses: BTreeMap::new(),
            amounts: BTreeMap::new(),
            overflow: false,
            preview: Table::new(
                &[
                    "stream",
                    "timestamp",
                    "model",
                    "input",
                    "cache_read",
                    "cache_write_5m",
                    "cache_write_1h",
                    "output",
                    "reasoning",
                    "status",
                    "amount",
                ],
                &[
                    false, false, false, true, true, true, true, true, true, false, true,
                ],
            ),
        }
    }

    fn count(&mut self, record: &UsageRecord) {
        let priced = (self.pricer)(record);
        self.total += 1;
        *self.statuses.entry(status_name(priced.status)).or_insert(0) += 1;
        let amount = match priced.cost {
            Some(cost) => {
                self.add(cost);
                format_money(cost)
            }
            None => "-".to_owned(),
        };
        if self.preview.rows.len() < PREVIEW_ROWS {
            self.preview.rows.push(vec![
                record.stream_id.clone(),
                record.ts.to_string(),
                record.model.clone(),
                record.tokens.input.to_string(),
                record.tokens.cache_read.to_string(),
                record.tokens.cache_write_5m.to_string(),
                record.tokens.cache_write_1h.to_string(),
                record.tokens.output.to_string(),
                record.tokens.reasoning.to_string(),
                status_name(priced.status).to_owned(),
                amount,
            ]);
        }
    }

    fn add(&mut self, cost: Money) {
        let total = self
            .amounts
            .entry(currency_code(cost.currency).to_owned())
            .or_insert(0);
        match total.checked_add(cost.nano) {
            Some(sum) => *total = sum,
            None => self.overflow = true,
        }
    }

    fn report(
        &self,
        out: &mut dyn Write,
        label: &str,
        streams: &str,
    ) -> Result<(), Box<dyn Error>> {
        if self.overflow {
            return Err("金额溢出".into());
        }
        writeln!(out, "{label}：数据流 {streams}")?;
        writeln!(
            out,
            "标准记录 {} 条，解析失败 {} 条，被动额度 {} 组（原始记录，未去重）",
            self.total,
            self.bad.values().sum::<u64>(),
            self.quota
        )?;
        self.preview.render(out)?;
        if self.total > PREVIEW_ROWS as u64 {
            writeln!(out, "（仅显示前 {PREVIEW_ROWS} 条）")?;
        }
        writeln!(out, "计价状态：{}", counts_text(&self.statuses))?;
        writeln!(out, "金额：{}", format_amounts(&self.amounts))?;
        Ok(())
    }
}

impl UsageSink for Collect<'_> {
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        // 文件状态中的失败数是累计值，同一文件以最后一批为准。
        self.bad.insert(
            (file.stream_id.clone(), file.path.clone()),
            file.bad_records,
        );
        for (record, _) in &records {
            self.count(record);
        }
    }

    fn reset_file(&mut self, _plugin_id: &str, _stream_id: &str, _path: &Path) {
        // 仅插件重读时产生；`on_fs_events` 不会发出。
    }

    fn reread_done(&mut self, _plugin_id: &str, _usage_digest: &str, _dedup_digest: &str) {
        // 同上。
    }

    fn passive_quota(&mut self, _plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>) {
        self.quota += reports.len() as u64;
    }
}

struct EnvironmentSecrets<'a>(&'a BTreeMap<String, String>);

impl SecretStore for EnvironmentSecrets<'_> {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
        Ok(self.0.get(name).cloned())
    }
}

fn plugin_run_quota(
    dir: &Path,
    inputs: BTreeMap<String, String>,
    context: &Context,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, Box<dyn Error>> {
    let text = read_manifest_text(dir)?;
    let (manifest, _) = match checked_manifest(&text) {
        Ok(checked) => checked,
        Err(problems) => {
            report_problems(out, dir, &problems)?;
            return Ok(false);
        }
    };
    let Some(quota) = &manifest.quota else {
        return Err("插件未声明主动额度查询".into());
    };
    for name in inputs.keys() {
        match manifest.input.iter().find(|input| input.id == *name) {
            Some(input) if matches!(input.r#type, InputType::Secret) => {
                return Err("密钥类输入只能从环境变量读取".into());
            }
            None => return Err("存在未声明的 --input".into()),
            _ => {}
        }
    }

    let account = Account {
        id: 0,
        plugin_id: manifest.plugin.id.clone(),
        auto: matches!(quota.account, plugin::AccountMode::Auto),
        label: manifest.plugin.name.clone(),
        inputs,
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
    let scratch = TempDir::new("pikatok-report-quota")?;
    let plugins = quota_run_plugins(&manifest, &text, dir, scratch.path())?;
    let engine = QuotaEngine::new(&plugins, context.env.clone())
        .with_commands(Arc::new(quota::SystemCommand));
    match engine.fetch(
        &account,
        &FetchCtx {
            http: &UreqClient,
            secrets: &EnvironmentSecrets(&context.env.variables),
            fs: &SystemCredentialReader,
            now: Timestamp::now(),
        },
    ) {
        Ok(report) => {
            serde_json::to_writer_pretty(&mut *out, &quota::report_json(&report))?;
            writeln!(out)?;
            Ok(true)
        }
        Err(error) => {
            writeln!(err, "{}：{}", quota::error_kind_name(error.kind), error)?;
            Ok(false)
        }
    }
}

/// 旧 HTTP 报表仍可检查任意目录。运行本机程序必须与发行包清单一致，
/// 或者是用户在应用中已批准且仍启用、声明未改变的已安装插件。
fn quota_run_plugins(
    manifest: &Manifest,
    text: &str,
    dir: &Path,
    scratch: &Path,
) -> Result<Vec<plugin::LoadedPlugin>, Box<dyn Error>> {
    let id = manifest.plugin.id.as_str();
    let builtin = [BuiltinPlugin {
        directory: id,
        manifest: text,
    }];
    let commands = manifest
        .quota
        .as_ref()
        .is_some_and(|q| !q.command.is_empty());
    let empty_dir = scratch.join("plugins");
    if !commands {
        let mut plugins = load_plugins(&builtin, &empty_dir, &host_info(), &[])?;
        plugin::enable_explicit_builtins(&mut plugins, &[]);
        return Ok(plugins);
    }
    let exe = std::env::current_exe()?;
    let platform = if cfg!(windows) {
        app::data_dir::Platform::Windows
    } else if cfg!(target_os = "macos") {
        app::data_dir::Platform::MacOs
    } else {
        app::data_dir::Platform::Linux
    };
    let data = app::data_dir::resolve_data_dir(
        &std::env::vars_os().collect(),
        exe.parent().ok_or("无法确定程序目录")?,
        platform,
    )?;
    let db = data.join(DB_FILE);
    let rows = if db.try_exists()? {
        read_plugin_rows(&db)?
    } else {
        Vec::new()
    };
    let shipped = resources::builtin_plugins()
        .iter()
        .any(|&(name, original)| name == id && original == text);
    command_plugins(
        (id, text),
        dir,
        &data.join("plugins"),
        &empty_dir,
        shipped,
        &rows,
    )
}

/// 只在此处为实跑接入注册表，绝不将任意传入目录当成受信任的内置插件。
fn command_plugins(
    (id, text): (&str, &str),
    dir: &Path,
    installed: &Path,
    empty_dir: &Path,
    shipped: bool,
    rows: &[plugin::PluginStateRow],
) -> Result<Vec<plugin::LoadedPlugin>, Box<dyn Error>> {
    let approved_dir = installed.join(id);
    let from_user_dir =
        approved_dir.try_exists()? && fs::canonicalize(dir)? == fs::canonicalize(&approved_dir)?;
    let mut plugins = if shipped && !from_user_dir {
        let builtin = [BuiltinPlugin {
            directory: id,
            manifest: text,
        }];
        let mut plugins = load_plugins(&builtin, empty_dir, &host_info(), rows)?;
        plugin::enable_explicit_builtins(&mut plugins, rows);
        plugins
    } else {
        if !from_user_dir {
            return Err("本机程序仅可从内置清单或已安装并批准的插件运行".into());
        }
        load_plugins(&[], installed, &host_info(), rows)?
    };
    plugins.retain(|p| p.id == id && p.status == PluginStatus::Enabled);
    if plugins.is_empty() {
        return Err("插件未启用、未经批准或访问声明已变化".into());
    }
    Ok(plugins)
}

fn plugin_run(
    args: &RunArgs,
    context: &Context,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<bool, Box<dyn Error>> {
    let text = read_manifest_text(&args.plugin)?;
    let (manifest, plugin_prices) = match checked_manifest(&text) {
        Ok(checked) => checked,
        Err(problems) => {
            report_problems(out, &args.plugin, &problems)?;
            return Ok(false);
        }
    };
    let scratch = TempDir::new("pikatok-report-run")?;
    let builtin = [BuiltinPlugin {
        directory: &manifest.plugin.id,
        manifest: &text,
    }];
    let mut plugins = load_plugins(&builtin, &scratch.path().join("plugins"), &host_info(), &[])?;
    plugin::enable_explicit_builtins(&mut plugins, &[]);
    let load_errors: Vec<String> = plugins
        .iter()
        .flat_map(|plugin| {
            plugin
                .errors
                .iter()
                .map(move |error| format!("插件 {}：{error}", plugin.id))
        })
        .collect();
    if !load_errors.is_empty() {
        for error in &load_errors {
            writeln!(out, "{error}")?;
        }
        return Ok(false);
    }

    let mut user_roots = UserRootMap::new();
    if let Some(root) = &args.root {
        let root = std::path::absolute(root)?;
        let roots = root_ids(&manifest)
            .into_iter()
            .map(|id| UserRoot {
                id,
                path: root.clone(),
            })
            .collect();
        user_roots.insert(manifest.plugin.id.clone(), roots);
    }

    let mut engine = UsageEngine::new(&plugins, &context.env, &user_roots, Vec::new(), file_key)?;
    let pricer = single_plugin_pricer(context, &manifest, plugin_prices)?;
    if args.files.is_empty() {
        let streams = manifest
            .stream
            .iter()
            .map(|stream| stream.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let mut collect = Collect::new(&pricer);
        let report = engine.scan_all(&mut collect)?;
        collect.report(out, "根目录扫描", &streams)?;
        writeln!(out, "读取 {} 个文件", report.files_read)?;
        for failure in &report.failures {
            writeln!(
                err,
                "读取失败 {}：{}",
                failure.path.display(),
                failure.error
            )?;
        }
        return Ok(report.failures.is_empty());
    }
    let mut matched = true;
    for file in &args.files {
        let file = std::path::absolute(file)?;
        let matches = engine.discovery().match_path(&file);
        if matches.is_empty() {
            writeln!(
                out,
                "文件 {}：未匹配任何数据流（检查 --root 与插件的根目录）",
                file.display()
            )?;
            matched = false;
            continue;
        }
        let streams: BTreeSet<&str> = matches
            .iter()
            .map(|(_, stream, _)| stream.as_str())
            .collect();
        let streams = streams.into_iter().collect::<Vec<_>>().join(", ");
        let mut collect = Collect::new(&pricer);
        let result = engine.on_fs_events(std::slice::from_ref(&file), &mut collect);
        collect.report(out, &format!("文件 {}", file.display()), &streams)?;
        if let Err(error) = result {
            writeln!(err, "读取失败：{error}")?;
            matched = false;
        }
    }
    Ok(matched)
}

// ---------------------------------------------------------------------------
// plugin test
// ---------------------------------------------------------------------------

/// 一条用量记录的可比对形式，字段与 [plugin-spec.md](../../../docs/plugin-spec.md) §5 对应。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Canon {
    ts: Timestamp,
    dedup: [u8; 32],
    model: String,
    provider: Option<String>,
    service_tier: ServiceTier,
    session: Option<String>,
    session_title: Option<String>,
    effort: Option<String>,
    duration_ms: Option<u64>,
    first_token_ms: Option<u64>,
    cwd: Option<String>,
    subagent: bool,
    /// 依次为 input、cache_read、cache_write_5m、cache_write_1h、output、reasoning。
    tokens: [u64; 6],
    /// 客户端自报费用的纳元与币种。
    reported: Option<(i64, String)>,
    /// 去重策略，只用于原始输出的比对。
    policy: Option<DuplicatePolicy>,
}

impl Canon {
    fn from_record(record: &UsageRecord, policy: DuplicatePolicy) -> Self {
        let tokens = &record.tokens;
        Self {
            ts: record.ts,
            dedup: record.dedup,
            model: record.model.clone(),
            provider: record.provider.clone(),
            service_tier: record.service_tier,
            session: record.session.clone(),
            session_title: record.session_title.clone(),
            effort: record.effort.clone(),
            duration_ms: record.duration_ms,
            first_token_ms: record.first_token_ms,
            cwd: record.cwd.clone(),
            subagent: record.subagent,
            tokens: [
                tokens.input,
                tokens.cache_read,
                tokens.cache_write_5m,
                tokens.cache_write_1h,
                tokens.output,
                tokens.reasoning,
            ],
            reported: record
                .reported_cost
                .map(|money| (money.nano, currency_code(money.currency).to_owned())),
            policy: Some(policy),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "timestamp": self.ts.to_string(),
            "model": self.model,
            "dedup": hex(&self.dedup),
            "provider": self.provider,
            "service_tier": self.service_tier.as_str(),
            "session": self.session,
            "session_title": self.session_title,
            "effort": self.effort,
            "duration_ms": self.duration_ms,
            "first_token_ms": self.first_token_ms,
            "cwd": self.cwd,
            "subagent": self.subagent,
            "tokens": {
                "input": self.tokens[0],
                "cache_read": self.tokens[1],
                "cache_write_5m": self.tokens[2],
                "cache_write_1h": self.tokens[3],
                "output": self.tokens[4],
                "reasoning": self.tokens[5],
            },
            "reported": self.reported,
            "on_duplicate": self.policy.map(policy_name),
        })
    }
}

/// 数据库 `usage_events` 与 `projects` 的一行，列与 [`Canon`] 对应。
struct DbRow {
    plugin: String,
    dedup: Vec<u8>,
    ts: i64,
    model: String,
    provider: Option<String>,
    service_tier: String,
    session: Option<String>,
    cwd: Option<String>,
    subagent: i64,
    tokens: [i64; 6],
    reported_cost: Option<i64>,
    reported_currency: Option<String>,
    session_title: Option<String>,
    effort: Option<String>,
    duration_ms: Option<u64>,
    first_token_ms: Option<u64>,
}

impl DbRow {
    fn into_canon(self) -> Result<Canon, Box<dyn Error>> {
        let dedup = <[u8; 32]>::try_from(self.dedup.as_slice()).map_err(|_| "去重键长度无效")?;
        let mut tokens = [0_u64; 6];
        for (slot, value) in tokens.iter_mut().zip(self.tokens) {
            *slot = u64::try_from(value)?;
        }
        let reported = match (self.reported_cost, self.reported_currency) {
            (Some(nano), Some(currency)) if currency == "USD" || currency == "CNY" => {
                Some((nano, currency))
            }
            _ => None,
        };
        Ok(Canon {
            ts: Timestamp::from_millisecond(self.ts)?,
            dedup,
            model: self.model,
            provider: self.provider,
            service_tier: self.service_tier.parse()?,
            session: self.session,
            session_title: self.session_title,
            effort: self.effort,
            duration_ms: self.duration_ms,
            first_token_ms: self.first_token_ms,
            cwd: self.cwd,
            subagent: self.subagent != 0,
            tokens,
            reported,
            policy: None,
        })
    }
}

/// 样本目录：用量明细及最终账本必需；额度与会话信息有对应期望文件时才比对。
struct Expected {
    raw: Vec<Canon>,
    finals: Vec<Canon>,
    quota: Option<Vec<QuotaGroup>>,
    session_info: Option<Vec<GoldenSessionInfo>>,
}

#[derive(PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldenSessionInfo {
    session: String,
    title: Option<String>,
    prompt: Option<String>,
    parent: Option<String>,
}

/// 一次导入的产出：原始记录、被动额度、插件与读取问题。
struct Round {
    raw: Vec<(UsageRecord, DuplicatePolicy)>,
    quota: Vec<QuotaGroup>,
    issues: Vec<String>,
}

/// 把引擎的原始输出留给比对，并转给写线程入库。
struct Recording {
    inner: WriterSink,
    raw: Vec<(UsageRecord, DuplicatePolicy)>,
    quota: Vec<QuotaGroup>,
}

impl UsageSink for Recording {
    fn timing_batch(&mut self, timings: Vec<model::RequestTiming>, file: FileState) {
        self.inner.timing_batch(timings, file);
    }
    fn batch_with_session_info(
        &mut self,
        records: Vec<(UsageRecord, DuplicatePolicy)>,
        session_info: Vec<model::SessionInfo>,
        file: FileState,
        ranked: bool,
    ) {
        self.raw.extend(records.iter().cloned());
        self.inner
            .batch_with_session_info(records, session_info, file, ranked);
    }
    fn batch(&mut self, records: Vec<(UsageRecord, DuplicatePolicy)>, file: FileState) {
        self.raw.extend(records.iter().cloned());
        self.inner.batch(records, file);
    }

    fn reset_file(&mut self, plugin_id: &str, stream_id: &str, path: &Path) {
        self.inner.reset_file(plugin_id, stream_id, path);
    }

    fn reread_done(&mut self, plugin_id: &str, usage_digest: &str, dedup_digest: &str) {
        self.inner
            .reread_done(plugin_id, usage_digest, dedup_digest);
    }

    fn passive_quota(&mut self, _plugin_id: &str, reports: Vec<(Vec<QuotaWindow>, Timestamp)>) {
        self.quota.extend(
            reports
                .into_iter()
                .map(|(windows, at)| QuotaGroup { at, windows }),
        );
    }
}

fn plugin_test(dir: &Path, context: &Context, out: &mut dyn Write) -> Result<bool, Box<dyn Error>> {
    let text = read_manifest_text(dir)?;
    let (manifest, plugin_prices) = match checked_manifest(&text) {
        Ok(checked) => checked,
        Err(problems) => {
            report_problems(out, dir, &problems)?;
            return Ok(false);
        }
    };
    if matches!(manifest.plugin.kind, PluginKind::Language) {
        writeln!(out, "{}：语言插件没有测试样本，清单校验通过", dir.display())?;
        return Ok(true);
    }
    let cases = case_dirs(&dir.join("fixtures").join("usage"))?;
    let quota_cases = case_dirs(&dir.join("fixtures/quota"))?;
    if cases.is_empty() && quota_cases.is_empty() {
        writeln!(
            out,
            "{}：未找到用量样本（fixtures/usage）或额度样本（fixtures/quota）",
            dir.display()
        )?;
        return Ok(false);
    }
    let pricer = single_plugin_pricer(context, &manifest, plugin_prices)?;
    let mut passed = 0;
    for case in &cases {
        let name = case
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        match run_case(&manifest, &text, case, &pricer) {
            Ok(failures) if failures.is_empty() => {
                writeln!(out, "用例 {name}：通过")?;
                passed += 1;
            }
            Ok(failures) => {
                writeln!(out, "用例 {name}：失败")?;
                for failure in &failures {
                    writeln!(out, "  {failure}")?;
                }
            }
            Err(error) => {
                writeln!(out, "用例 {name}：错误")?;
                writeln!(out, "  {error}")?;
            }
        }
    }
    if !cases.is_empty() {
        writeln!(
            out,
            "用量样本：{} 个用例，通过 {passed}，未通过 {}",
            cases.len(),
            cases.len() - passed
        )?;
    }
    let mut quota_passed = 0;
    for case in &quota_cases {
        let name = case.file_name().expect("用例目录名").to_string_lossy();
        match quota::check_sample(&manifest, case) {
            Ok(failures) if failures.is_empty() => {
                writeln!(out, "额度用例 {name}：通过")?;
                quota_passed += 1;
            }
            Ok(failures) => {
                writeln!(out, "额度用例 {name}：失败")?;
                for failure in failures {
                    writeln!(out, "  {failure}")?;
                }
            }
            Err(error) => writeln!(out, "额度用例 {name}：错误\n  {error}")?,
        }
    }
    if !quota_cases.is_empty() {
        writeln!(
            out,
            "额度样本：{} 个用例，通过 {quota_passed}，未通过 {}",
            quota_cases.len(),
            quota_cases.len() - quota_passed
        )?;
    }
    Ok(passed == cases.len() && quota_passed == quota_cases.len())
}

fn case_dirs(samples: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    if !samples.exists() {
        return Ok(Vec::new());
    }
    let mut cases = Vec::new();
    for entry in fs::read_dir(samples)? {
        let path = entry?.path();
        if path.is_dir() {
            cases.push(path);
        }
    }
    cases.sort();
    Ok(cases)
}

/// 用例的步骤：存在 `step-<n>` 目录时按 n 排序逐步运行，否则整个用例目录为一步。
fn steps_of(case: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut steps: Vec<(u64, PathBuf)> = Vec::new();
    for entry in fs::read_dir(case)? {
        let path = entry?.path();
        let number = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix("step-"));
        if let Some(number) = number
            && path.is_dir()
        {
            steps.push((number.parse()?, path));
        }
    }
    if steps.is_empty() {
        return Ok(vec![case.to_path_buf()]);
    }
    steps.sort_by_key(|(number, _)| *number);
    Ok(steps.into_iter().map(|(_, path)| path).collect())
}

/// 运行一个用例的全部步骤；返回未通过的项，为空表示通过。
fn run_case(
    manifest: &Manifest,
    text: &str,
    case: &Path,
    pricer: &Pricer,
) -> Result<Vec<String>, Box<dyn Error>> {
    let work = TempDir::new("pikatok-report-case")?;
    let home = work.path().join("home");
    fs::create_dir_all(&home)?;
    // 环境只保留 home，使候选路径不会指向本机真实目录。
    let mut env = Environment::current()?;
    env.home = home;
    env.config = None;
    env.data = None;
    env.local_data = None;
    env.cache = None;
    env.variables.clear();

    let builtin = [(manifest.plugin.id.clone(), text.to_owned())];
    let user_roots = test_roots(manifest, work.path());
    let user_dir = work.path().join("plugins");
    let db = work.path().join(DB_FILE);
    let mut failures = Vec::new();
    for (index, step) in steps_of(case)?.iter().enumerate() {
        let number = index + 1;
        sync_roots(manifest, step, work.path())?;
        let expected = read_expected(&manifest.plugin.id, step)?;
        let round = import_round(&db, &builtin, &user_dir, &env, &user_roots, pricer)?;
        failures.extend(
            round
                .issues
                .iter()
                .map(|issue| format!("步骤 {number}：{issue}")),
        );

        let actual: Vec<Canon> = round
            .raw
            .iter()
            .map(|(record, policy)| Canon::from_record(record, *policy))
            .collect();
        compare(
            &format!("步骤 {number} 原始输出"),
            "条",
            &expected.raw,
            &actual,
            Canon::to_json,
            &mut failures,
        );

        let mut actual_final = final_rows(&db, &manifest.plugin.id)?;
        let mut expected_final = expected.finals;
        actual_final.sort_by_key(|record| (record.ts, record.dedup));
        expected_final.sort_by_key(|record| (record.ts, record.dedup));
        compare(
            &format!("步骤 {number} 最终记录"),
            "条",
            &expected_final,
            &actual_final,
            Canon::to_json,
            &mut failures,
        );

        if let Some(expected_info) = expected.session_info {
            let actual = final_session_info(&db, &manifest.plugin.id)?;
            if actual != expected_info {
                // 不回显提示词或标题，即使开发者误用真实数据作样本。
                failures.push(format!(
                    "步骤 {number} 会话信息不符：期望 {} 项，实际 {} 项；字段内容不回显",
                    expected_info.len(),
                    actual.len()
                ));
            }
        }
        match &expected.quota {
            Some(quota) => compare(
                &format!("步骤 {number} 被动额度"),
                "组",
                quota,
                &round.quota,
                QuotaGroup::to_json,
                &mut failures,
            ),
            None if !round.quota.is_empty() => failures.push(format!(
                "步骤 {number}：有 {} 组被动额度输出，缺少 expected-quota.jsonl",
                round.quota.len()
            )),
            None => {}
        }
    }
    Ok(failures)
}

/// 测试用的根目录：候选有 `id` 时用 `roots/<id>/`，否则用 `root/`。
fn test_roots(manifest: &Manifest, base: &Path) -> UserRootMap {
    let roots = root_ids(manifest)
        .into_iter()
        .map(|id| {
            let path = match &id {
                Some(id) => base.join("roots").join(id),
                None => base.join("root"),
            };
            UserRoot { id, path }
        })
        .collect();
    HashMap::from([(manifest.plugin.id.clone(), roots)])
}

/// 让工作目录中的根目录与步骤样本一致。文件原地改写，使文件标识不变，续读才会生效。
fn sync_roots(manifest: &Manifest, step: &Path, base: &Path) -> Result<(), Box<dyn Error>> {
    for id in root_ids(manifest) {
        let (source, target) = match &id {
            Some(id) => (step.join("roots").join(id), base.join("roots").join(id)),
            None => (step.join("root"), base.join("root")),
        };
        sync_tree(&source, &target)?;
    }
    Ok(())
}

fn sync_tree(source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    fs::create_dir_all(target)?;
    let wanted = files_under(source)?;
    for relative in &wanted {
        let destination = target.join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&destination, fs::read(source.join(relative))?)?;
    }
    for relative in files_under(target)? {
        if !wanted.contains(&relative) {
            fs::remove_file(target.join(&relative))?;
        }
    }
    Ok(())
}

/// 目录下全部文件的相对路径，按字典序；目录不存在时为空。
fn files_under(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if root.exists() {
        collect_files(root, Path::new(""), &mut files)?;
    }
    files.sort();
    Ok(files)
}

fn collect_files(root: &Path, relative: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            collect_files(root, &path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// 与 `usage::run` 相同的启动顺序（写启用行、重读、扫描），但原始输出同时留给比对。
fn import_round(
    db: &Path,
    builtin: &[(String, String)],
    user_dir: &Path,
    env: &Environment,
    user_roots: &UserRootMap,
    pricer: &Pricer,
) -> Result<Round, Box<dyn Error>> {
    let connection = store::open(db)?;
    let writer = spawn_writer(connection, Arc::clone(pricer), TimeZone::UTC)?;
    let mut sink = Recording {
        inner: WriterSink::new(writer.sender.clone()),
        raw: Vec::new(),
        quota: Vec::new(),
    };
    let pass = import_pass(&mut sink, db, builtin, user_dir, env, user_roots);
    let raw = std::mem::take(&mut sink.raw);
    let quota = std::mem::take(&mut sink.quota);
    // 丢弃引擎持有的发送端后，写线程才会处理完队列并退出。
    drop(sink);
    writer.join()?;
    Ok(Round {
        raw,
        quota,
        issues: pass?,
    })
}

fn import_pass(
    sink: &mut Recording,
    db: &Path,
    builtin: &[(String, String)],
    user_dir: &Path,
    env: &Environment,
    user_roots: &UserRootMap,
) -> Result<Vec<String>, Box<dyn Error>> {
    let rows = read_plugin_rows(db)?;
    let entries: Vec<BuiltinPlugin<'_>> = builtin
        .iter()
        .map(|(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect();
    let mut plugins = load_plugins(&entries, user_dir, &host_info(), &rows)?;
    plugin::enable_explicit_builtins(&mut plugins, &rows);
    let mut issues = Vec::new();
    for plugin in &plugins {
        issues.extend(
            plugin
                .errors
                .iter()
                .map(|error| format!("插件 {}：{error}", plugin.id)),
        );
        // 内置插件首次出现时写入启用的行，须先于重读写入摘要的请求。
        if plugin.source == PluginSource::Builtin
            && plugin.status == PluginStatus::Enabled
            && !rows.iter().any(|row| row.id == plugin.id)
        {
            sink.inner.request(WriteRequest::PluginRegistered {
                id: plugin.id.clone(),
                installed: None,
            });
        }
    }
    let rereads = compare_digests(&plugins, &rows);
    let mut engine = UsageEngine::new(&plugins, env, user_roots, read_file_states(db)?, file_key)?;
    for action in &rereads {
        // 读取数只用于启动报告，比对不使用。
        engine.reread_plugin(
            &action.id,
            action.drop_vanished,
            sink,
            &mut ScanReport::default(),
        )?;
    }
    let report = engine.scan_all(sink)?;
    issues.extend(
        report
            .failures
            .iter()
            .map(|failure| format!("读取失败 {}：{}", failure.path.display(), failure.error)),
    );
    Ok(issues)
}

fn final_rows(db: &Path, plugin_id: &str) -> Result<Vec<Canon>, Box<dyn Error>> {
    let connection = store::open_read_only(db)?;
    let mut statement = connection.prepare(
        "SELECT u.plugin_id, u.dedup, u.ts, u.model, u.provider, u.service_tier, u.session,
                p.path, u.subagent, u.input, u.cache_read, u.cache_write_5m, u.cache_write_1h,
                u.output, u.reasoning, u.reported_cost, u.reported_currency, u.session_title, u.effort,
                u.duration_ms, u.first_token_ms
         FROM usage_events AS u LEFT JOIN projects AS p ON p.id = u.project_id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(DbRow {
                plugin: row.get(0)?,
                dedup: row.get(1)?,
                ts: row.get(2)?,
                model: row.get(3)?,
                provider: row.get(4)?,
                service_tier: row.get(5)?,
                session: row.get(6)?,
                cwd: row.get(7)?,
                subagent: row.get(8)?,
                tokens: [
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                    row.get(13)?,
                    row.get(14)?,
                ],
                reported_cost: row.get(15)?,
                reported_currency: row.get(16)?,
                session_title: row.get(17)?,
                effort: row.get(18)?,
                duration_ms: row.get(19)?,
                first_token_ms: row.get(20)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .filter(|row| row.plugin == plugin_id)
        .map(DbRow::into_canon)
        .collect()
}

fn final_session_info(
    db: &Path,
    plugin_id: &str,
) -> Result<Vec<GoldenSessionInfo>, Box<dyn Error>> {
    let connection = store::open_read_only(db)?;
    let mut statement = connection.prepare(
        "SELECT session,title,prompt,parent FROM session_info WHERE plugin_id=?1 ORDER BY session",
    )?;
    let rows = statement.query_map([plugin_id], |r| {
        Ok(GoldenSessionInfo {
            session: r.get(0)?,
            title: r.get(1)?,
            prompt: r.get(2)?,
            parent: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn read_expected(plugin_id: &str, step: &Path) -> Result<Expected, Box<dyn Error>> {
    let raw = read_lines(&step.join("expected.jsonl"))?
        .iter()
        .map(|value| expected_canon(plugin_id, value, true))
        .collect::<Result<Vec<_>, _>>()?;
    let finals = read_lines(&step.join("expected-final.jsonl"))?
        .iter()
        .map(|value| expected_canon(plugin_id, value, false))
        .collect::<Result<Vec<_>, _>>()?;
    let quota_path = step.join("expected-quota.jsonl");
    let quota = if quota_path.exists() {
        Some(
            read_lines(&quota_path)?
                .iter()
                .map(parse_quota_group)
                .collect::<Result<Vec<_>, _>>()?,
        )
    } else {
        None
    };
    let info_path = step.join("expected-session-info.jsonl");
    let session_info = if info_path.try_exists()? {
        let mut entries = read_lines(&info_path)?
            .into_iter()
            .map(|v| {
                serde_json::from_value::<GoldenSessionInfo>(v)
                    .map_err(|_| "expected-session-info.jsonl：无效的会话信息结构")
            })
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort_by(|a, b| a.session.cmp(&b.session));
        Some(entries)
    } else {
        None
    };
    Ok(Expected {
        raw,
        finals,
        quota,
        session_info,
    })
}

/// 读取 JSON Lines；空行跳过，每行必须是 JSON 值。
fn read_lines(path: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("无法读取 {}：{error}", path.display()))?;
    let mut values = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|error| {
            format!(
                "{} 第 {} 行不是有效 JSON：{error}",
                path.display(),
                index + 1
            )
        })?;
        values.push(value);
    }
    Ok(values)
}

const EXPECTED_KEYS: [&str; 21] = [
    "timestamp",
    "model",
    "dedup",
    "provider",
    "service_tier",
    "session",
    "session_title",
    "effort",
    "duration_ms",
    "first_token_ms",
    "cwd",
    "subagent",
    "input",
    "output",
    "cache_read",
    "cache_write_5m",
    "cache_write_1h",
    "reasoning",
    "reported_cost",
    "reported_currency",
    "on_duplicate",
];

/// 期望行转为可比对形式；未写的可选字段取 §5 的缺省值。
fn expected_canon(plugin_id: &str, value: &Value, raw: bool) -> Result<Canon, String> {
    let object = value.as_object().ok_or("每行必须是 JSON 对象")?;
    if let Some(key) = object
        .keys()
        .find(|key| !EXPECTED_KEYS.contains(&key.as_str()))
    {
        return Err(format!("未知字段 {key}"));
    }
    let timestamp = text_field(object, "timestamp")?.ok_or("缺少 timestamp")?;
    let timestamp: Timestamp = timestamp
        .parse()
        .map_err(|error| format!("timestamp 无效：{error}"))?;
    let model = text_field(object, "model")?.ok_or("缺少 model")?;
    let parts = match object.get("dedup") {
        Some(Value::Array(parts)) if !parts.is_empty() => parts,
        _ => return Err("dedup 必须是非空数组".to_owned()),
    };
    let parts: Vec<Option<Value>> = parts
        .iter()
        .map(|part| (!part.is_null()).then(|| part.clone()))
        .collect();
    let dedup = dedup_key(plugin_id, &parts).map_err(|error| error.to_string())?;
    let service_tier = match text_field(object, "service_tier")? {
        Some(text) => text
            .parse::<ServiceTier>()
            .map_err(|error| error.to_string())?,
        None => ServiceTier::Standard,
    };
    let subagent = match object.get("subagent") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("subagent 必须是布尔值".to_owned()),
    };
    let input = count_field(object, "input")?.ok_or("缺少 input")?;
    let output = count_field(object, "output")?.ok_or("缺少 output")?;
    let cost = match object.get("reported_cost") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(parse_nano(text)?),
        Some(Value::Number(number)) => Some(parse_nano(&number.to_string())?),
        Some(_) => return Err("reported_cost 必须是十进制数字或字符串".to_owned()),
    };
    let currency = text_field(object, "reported_currency")?.unwrap_or_else(|| "USD".to_owned());
    let reported = cost
        .filter(|_| currency == "USD" || currency == "CNY")
        .map(|nano| (nano, currency));
    let policy = if raw {
        let name = text_field(object, "on_duplicate")?.ok_or("缺少 on_duplicate")?;
        Some(match name.as_str() {
            "ignore" => DuplicatePolicy::Ignore,
            "replace" => DuplicatePolicy::Replace,
            "max" => DuplicatePolicy::Max,
            other => return Err(format!("未知的 on_duplicate {other}")),
        })
    } else {
        None
    };
    // 最终记录与库内一致：store 写入时时间截断为毫秒；原始输出保持全精度。
    let ts = if raw {
        timestamp
    } else {
        Timestamp::from_millisecond(timestamp.as_millisecond())
            .map_err(|error| error.to_string())?
    };
    Ok(Canon {
        ts,
        dedup,
        model,
        provider: text_field(object, "provider")?,
        service_tier,
        session: text_field(object, "session")?,
        session_title: text_field(object, "session_title")?,
        effort: text_field(object, "effort")?,
        duration_ms: count_field(object, "duration_ms")?,
        first_token_ms: count_field(object, "first_token_ms")?,
        cwd: text_field(object, "cwd")?,
        subagent,
        tokens: [
            input,
            count_field(object, "cache_read")?.unwrap_or(0),
            count_field(object, "cache_write_5m")?.unwrap_or(0),
            count_field(object, "cache_write_1h")?.unwrap_or(0),
            output,
            count_field(object, "reasoning")?.unwrap_or(0),
        ],
        reported,
        policy,
    })
}

fn text_field(object: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("字段 {key} 必须是字符串")),
    }
}

fn count_field(object: &Map<String, Value>, key: &str) -> Result<Option<u64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("字段 {key} 必须是非负整数")),
    }
}

/// 十进制字符串（最多 9 位小数）换算为纳元，全部用整数运算。
fn parse_nano(text: &str) -> Result<i64, String> {
    let invalid = || format!("金额 {text} 无效（最多 9 位小数）");
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let all_digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    if (whole.is_empty() && fraction.is_empty())
        || fraction.len() > 9
        || !all_digits(whole)
        || !all_digits(fraction)
    {
        return Err(invalid());
    }
    let whole: i64 = if whole.is_empty() {
        0
    } else {
        whole.parse().map_err(|_| invalid())?
    };
    let fraction: i64 = format!("{fraction:0<9}").parse().map_err(|_| invalid())?;
    let nano = whole
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_add(fraction))
        .ok_or_else(invalid)?;
    Ok(if negative { -nano } else { nano })
}

/// 按顺序逐条比对；条数不同记录一条失败，每处不一致记录一条（最多 [`DIFF_LIMIT`] 处）。
/// `noun` 为计量单位（条、组），`show` 给出差异中显示的 JSON 形式。
fn compare<T: PartialEq>(
    label: &str,
    noun: &str,
    expected: &[T],
    actual: &[T],
    show: fn(&T) -> Value,
    failures: &mut Vec<String>,
) {
    if expected.len() != actual.len() {
        failures.push(format!(
            "{label}：期望 {} {noun}，实际 {} {noun}",
            expected.len(),
            actual.len()
        ));
    }
    let differences: Vec<usize> = (0..expected.len().min(actual.len()))
        .filter(|&index| expected[index] != actual[index])
        .collect();
    for &index in differences.iter().take(DIFF_LIMIT) {
        failures.push(format!(
            "{label} 第 {} {noun}不一致\n      期望 {}\n      实际 {}",
            index + 1,
            show(&expected[index]),
            show(&actual[index])
        ));
    }
    if differences.len() > DIFF_LIMIT {
        failures.push(format!(
            "{label}：另有 {} 处不一致",
            differences.len() - DIFF_LIMIT
        ));
    }
}

// ---------------------------------------------------------------------------
// 被动额度（expected-quota.jsonl）
// ---------------------------------------------------------------------------

/// 一组被动额度：`expected-quota.jsonl` 的一行，或引擎 `passive_quota` 输出中的一项。
#[derive(Debug, PartialEq, Eq)]
struct QuotaGroup {
    at: Timestamp,
    windows: Vec<QuotaWindow>,
}

impl QuotaGroup {
    fn to_json(&self) -> Value {
        json!({
            "at": self.at.to_string(),
            "windows": self.windows.iter().map(window_json).collect::<Vec<_>>(),
        })
    }
}

/// 额度窗口的 JSON 形式，键与 [plugin-spec.md](../../../docs/plugin-spec.md) §9.1 一致，只写有值的字段。
fn window_json(window: &QuotaWindow) -> Value {
    let (unit, currency) = unit_parts(window.unit);
    let mut object = Map::new();
    object.insert("id".to_owned(), json!(window.id));
    object.insert("used_ppm".to_owned(), json!(window.used_ppm));
    object.insert("unit".to_owned(), json!(unit));
    let optional = [
        ("label", window.label.as_ref().map(|label| json!(label))),
        ("group", window.group.as_ref().map(|group| json!(group))),
        ("used", window.used.map(|used| json!(used.to_string()))),
        ("limit", window.limit.map(|limit| json!(limit.to_string()))),
        ("currency", currency.map(|code| json!(currency_code(code)))),
        (
            "window_minutes",
            window.window_minutes.map(|minutes| json!(minutes)),
        ),
        (
            "resets_at",
            window.resets_at.map(|at| json!(at.to_string())),
        ),
    ];
    for (key, value) in optional {
        if let Some(value) = value {
            object.insert(key.to_owned(), value);
        }
    }
    Value::Object(object)
}

/// `unit` 的 §7.2 写法；`money` 另由 `currency` 给出币种。
fn unit_parts(unit: Unit) -> (&'static str, Option<Currency>) {
    match unit {
        Unit::Percent => ("percent", None),
        Unit::Tokens => ("tokens", None),
        Unit::Requests => ("requests", None),
        Unit::Credits => ("credits", None),
        Unit::Money(currency) => ("money", Some(currency)),
    }
}

const WINDOW_KEYS: [&str; 10] = [
    "id",
    "group",
    "label",
    "used_ppm",
    "used",
    "limit",
    "unit",
    "currency",
    "window_minutes",
    "resets_at",
];

/// 解析 `expected-quota.jsonl` 的一行。
fn parse_quota_group(value: &Value) -> Result<QuotaGroup, String> {
    let object = value.as_object().ok_or("每行必须是 JSON 对象")?;
    if let Some(key) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "at" | "windows"))
    {
        return Err(format!("未知字段 {key}"));
    }
    let at = time_field(object, "at")?.ok_or("缺少 at")?;
    let Some(Value::Array(items)) = object.get("windows") else {
        return Err("windows 必须是数组".to_owned());
    };
    let windows = items
        .iter()
        .map(parse_window)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(QuotaGroup { at, windows })
}

/// 解析 `windows` 的一项；未写的可选字段为 `None`。
fn parse_window(value: &Value) -> Result<QuotaWindow, String> {
    let object = value.as_object().ok_or("窗口必须是 JSON 对象")?;
    if let Some(key) = object
        .keys()
        .find(|key| !WINDOW_KEYS.contains(&key.as_str()))
    {
        return Err(format!("未知字段 {key}"));
    }
    let unit = text_field(object, "unit")?.ok_or("缺少 unit")?;
    let currency = text_field(object, "currency")?;
    let unit = match (unit.as_str(), currency) {
        ("money", Some(code)) => Unit::Money(parse_currency(&code)?),
        ("money", None) => return Err("unit 为 money 时必须写 currency".to_owned()),
        (_, Some(_)) => return Err("只有 unit 为 money 时才能写 currency".to_owned()),
        ("percent", None) => Unit::Percent,
        ("tokens", None) => Unit::Tokens,
        ("requests", None) => Unit::Requests,
        ("credits", None) => Unit::Credits,
        (other, None) => return Err(format!("未知的 unit {other}")),
    };
    let used_ppm = count_field(object, "used_ppm")?.ok_or("缺少 used_ppm")?;
    Ok(QuotaWindow {
        id: text_field(object, "id")?.ok_or("缺少 id")?,
        label: text_field(object, "label")?,
        group: text_field(object, "group")?,
        used_ppm: u32::try_from(used_ppm).map_err(|_| "used_ppm 超出范围".to_owned())?,
        used: decimal_field(object, "used")?,
        limit: decimal_field(object, "limit")?,
        unit,
        window_minutes: count_field(object, "window_minutes")?
            .map(u32::try_from)
            .transpose()
            .map_err(|_| "window_minutes 超出范围".to_owned())?,
        resets_at: time_field(object, "resets_at")?,
    })
}

/// 十进制字符串字段（§9.1 写作十进制字符串）。
fn decimal_field(object: &Map<String, Value>, key: &str) -> Result<Option<Decimal>, String> {
    text_field(object, key)?
        .map(|text| {
            text.parse::<Decimal>()
                .map_err(|error| format!("字段 {key} 不是有效的十进制数：{error}"))
        })
        .transpose()
}

/// RFC 3339 时间字段。
fn time_field(object: &Map<String, Value>, key: &str) -> Result<Option<Timestamp>, String> {
    text_field(object, key)?
        .map(|text| {
            text.parse::<Timestamp>()
                .map_err(|error| format!("字段 {key} 不是有效的时间：{error}"))
        })
        .transpose()
}

fn parse_currency(code: &str) -> Result<Currency, String> {
    match code {
        "USD" => Ok(Currency::Usd),
        "CNY" => Ok(Currency::Cny),
        other => Err(format!("不支持的币种 {other}")),
    }
}

// ---------------------------------------------------------------------------
// 输出与格式
// ---------------------------------------------------------------------------

/// 等宽文本表格：数字列右对齐，其余左对齐。
struct Table {
    header: Vec<&'static str>,
    numeric: Vec<bool>,
    rows: Vec<Vec<String>>,
}

impl Table {
    fn new(header: &[&'static str], numeric: &[bool]) -> Self {
        Self {
            header: header.to_vec(),
            numeric: numeric.to_vec(),
            rows: Vec::new(),
        }
    }

    fn render(&self, out: &mut dyn Write) -> io::Result<()> {
        let mut widths: Vec<usize> = self
            .header
            .iter()
            .map(|cell| cell.chars().count())
            .collect();
        for row in &self.rows {
            for (width, cell) in widths.iter_mut().zip(row) {
                *width = (*width).max(cell.chars().count());
            }
        }
        write_line(out, &self.header, &widths, &self.numeric)?;
        for row in &self.rows {
            let cells: Vec<&str> = row.iter().map(String::as_str).collect();
            write_line(out, &cells, &widths, &self.numeric)?;
        }
        Ok(())
    }
}

fn write_line(
    out: &mut dyn Write,
    cells: &[&str],
    widths: &[usize],
    numeric: &[bool],
) -> io::Result<()> {
    let mut line = String::new();
    for (index, cell) in cells.iter().enumerate() {
        if index > 0 {
            line.push_str("  ");
        }
        let padding = " ".repeat(widths[index].saturating_sub(cell.chars().count()));
        if numeric[index] {
            line.push_str(&padding);
            line.push_str(cell);
        } else {
            line.push_str(cell);
            line.push_str(&padding);
        }
    }
    writeln!(out, "{}", line.trim_end())
}

/// 纳元（10⁻⁹）格式化为十进制，全部用整数运算，固定 9 位小数。
fn format_nano(nano: i64) -> String {
    let sign = if nano < 0 { "-" } else { "" };
    let magnitude = nano.unsigned_abs();
    format!(
        "{sign}{}.{:09}",
        magnitude / 1_000_000_000,
        magnitude % 1_000_000_000
    )
}

fn format_money(cost: Money) -> String {
    format!(
        "{} {}",
        currency_code(cost.currency),
        format_nano(cost.nano)
    )
}

fn format_amounts(amounts: &BTreeMap<String, i64>) -> String {
    if amounts.is_empty() {
        return "无".to_owned();
    }
    amounts
        .iter()
        .map(|(currency, nano)| format!("{currency} {}", format_nano(*nano)))
        .collect::<Vec<_>>()
        .join("；")
}

fn counts_text(counts: &BTreeMap<&'static str, u64>) -> String {
    if counts.is_empty() {
        return "无".to_owned();
    }
    counts
        .iter()
        .map(|(name, count)| format!("{name} {count}"))
        .collect::<Vec<_>>()
        .join("、")
}

fn status_name(status: PricingStatus) -> &'static str {
    match status {
        PricingStatus::Priced => "priced",
        PricingStatus::UnpricedModel => "unpriced_model",
        PricingStatus::UnpricedVariant => "unpriced_variant",
        PricingStatus::UnpricedComponent => "unpriced_component",
        PricingStatus::TierUnmatched => "tier_unmatched",
        PricingStatus::TierUnknown => "tier_unknown",
        PricingStatus::NoEffectivePrice => "no_effective_price",
    }
}

fn tier_text(tier: i64) -> String {
    if tier < 0 {
        "-".to_owned()
    } else {
        tier.to_string()
    }
}

fn currency_code(currency: Currency) -> &'static str {
    match currency {
        Currency::Usd => "USD",
        Currency::Cny => "CNY",
    }
}

fn policy_name(policy: DuplicatePolicy) -> &'static str {
    match policy {
        DuplicatePolicy::Ignore => "ignore",
        DuplicatePolicy::Replace => "replace",
        DuplicatePolicy::Max => "max",
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

// ---------------------------------------------------------------------------
// 临时目录
// ---------------------------------------------------------------------------

/// 临时目录，离开作用域时删除。
struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.0) {
            eprintln!("无法删除临时目录 {}：{error}", self.0.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_digest_replays_present_logs_once_without_rebilling_or_dropping_vanished() {
        let sandbox = TempDir::new("pikatok-fixture-effort").unwrap();
        let mut env = Environment::current().unwrap();
        env.home = sandbox.path().join("home");
        env.variables.clear();
        let root = env.home.join("fictional-history");
        fs::create_dir_all(&root).unwrap();
        let db = sandbox.path().join("sample.db");
        let roots = UserRootMap::new();
        let user_dir = sandbox.path().join("plugins");
        let old = r#"
[plugin]
api_version=1
id="fictional"
name="Fictional"
version="1.0.0"
kind="agent"
[[root]]
path="{home}/fictional-history"
[[stream]]
id="log"
format="jsonl"
globs=["*.jsonl"]
[[stream.rule]]
when=[{path="/kind",eq="usage"}]
[stream.rule.emit]
dedup=[{path="/id"}]
timestamp={const=1700000000,time="unix_s"}
model={const="synthetic-model"}
input={const=7}
output={const=2}
"#;
        let current = old.replace(
            "[[stream.rule]]",
            "[[stream.rule]]\nwhen=[{path='/kind',eq='settings'}]\nset={level={path='/level'}}\n\n[[stream.rule]]"
        ) + "effort={ctx='level'}\nsession={path='/session_id'}\n";
        for id in ["kept", "vanished"] {
            let config = json!({"kind":"settings","level":"high"});
            let entry = json!({"kind":"usage","id":id,"session_id":"synthetic-session"});
            fs::write(
                root.join(format!("{id}.jsonl")),
                if id == "kept" {
                    format!("{config}\n{entry}\n{entry}\n")
                } else {
                    format!("{config}\n{entry}\n")
                },
            )
            .unwrap();
        }
        let pricer: Pricer = Arc::new(|_| model::Priced {
            status: PricingStatus::Priced,
            price_model: Some("synthetic-model".into()),
            price_from: None,
            tier: None,
            cost: Some(Money {
                currency: Currency::Usd,
                nano: 12345,
            }),
        });
        let run = |m: &str| {
            let batch = import_round(
                &db,
                &[("fictional".into(), m.into())],
                &user_dir,
                &env,
                &roots,
                &pricer,
            )
            .unwrap();
            assert!(batch.issues.is_empty(), "{:?}", batch.issues);
            batch.raw.len()
        };
        let ledger = || {
            let c = store::open_read_only(&db).unwrap();
            type SavedUsage = (String, i64, i64, String, i64);
            let mut query = c.prepare(
                "SELECT hex(dedup), input, output, currency, cost FROM usage_events ORDER BY dedup"
            ).unwrap();
            let rows = query
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .unwrap()
                .collect::<Result<Vec<SavedUsage>, _>>()
                .unwrap();
            let rollup: (i64, i64) = c
                .query_row(
                    "SELECT SUM(requests),SUM(cost) FROM daily_rollup",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            (rows, rollup)
        };
        assert_eq!(run(old), 3);
        let history = ledger();
        assert_eq!(history.1, (2, 24690));
        assert_eq!(history.0.len(), 2);
        fs::remove_file(root.join("vanished.jsonl")).unwrap();
        assert_eq!(run(&current), 2);
        assert_eq!(ledger(), history);
        let c = store::open_read_only(&db).unwrap();
        let enriched:i64 = c.query_row("SELECT COUNT(*) FROM usage_events WHERE effort='high' AND session='synthetic-session'",[],|r|r.get(0)).unwrap();
        assert_eq!(enriched, 1);
        assert_eq!(run(&current), 0);
        assert_eq!(ledger(), history);
    }

    #[test]
    fn expected_session_title_matches_record() {
        let mut expected = json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "model": "paper-kite",
            "dedup": ["r1"],
            "input": 10,
            "output": 5,
            "session_title": "测试会话",
            "on_duplicate": "ignore",
        });
        let parts = vec![json!("r1")];
        let mut record = UsageRecord {
            plugin_id: "example".to_owned(),
            stream_id: "usage".to_owned(),
            dedup: dedup_key("example", &[Some(parts[0].clone())]).unwrap(),
            dedup_parts: parts,
            ts: "2026-01-01T00:00:00Z".parse().unwrap(),
            model: "paper-kite".to_owned(),
            provider: None,
            service_tier: ServiceTier::Standard,
            session: None,
            session_title: Some("测试会话".to_owned()),
            effort: None,
            cwd: None,
            subagent: false,
            granularity: model::Granularity::Request,
            tokens: model::TokenCounts {
                input: 10,
                cache_read: 0,
                cache_write_5m: 0,
                cache_write_1h: 0,
                output: 5,
                reasoning: 0,
            },
            reported_cost: None,
            duration_ms: None,
            first_token_ms: None,
        };
        assert_eq!(
            expected_canon("example", &expected, true).unwrap(),
            Canon::from_record(&record, DuplicatePolicy::Ignore),
        );
        expected.as_object_mut().unwrap().remove("session_title");
        record.session_title = None;
        assert_eq!(
            expected_canon("example", &expected, true).unwrap(),
            Canon::from_record(&record, DuplicatePolicy::Ignore),
        );
        expected["session_title"] = json!(42);
        assert!(expected_canon("example", &expected, true).is_err());
    }

    /// 不走本体的 Environment::current 取值，只把测试需要的变量放进去。
    const SYNTHETIC: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ingest/tests/fixtures/synthetic"
    );

    /// 虚构价格：paper-kite 有价格（每百万 token 输入 3.00、输出 15.00 美元），paper-moon 没有。
    const PRICES: &str = r#"{"models": [{
  "id": "paper-kite",
  "name": "Paper Kite",
  "match": ["paper-kite"],
  "provider": "example",
  "currency": "USD",
  "basis": "input_only",
  "source_url": "https://example.com/pricing",
  "checked": "2026-01-01",
  "prices": [
    {"from": "2026-01-01", "service_tier": "standard", "input": "3.00", "output": "15.00",
     "cache_read": "0.30", "cache_write_5m": "3.75", "cache_write_1h": "6.00"}
  ]
}]}"#;

    /// 虚构日志：r2 重复一次；`kind` 不是 sample 的行被跳过。累计输出依次为 300、500、40、500。
    const LOG: [&str; 5] = [
        r#"{"kind":"sample","request":"r1","finished":1767225600,"engine":"paper-kite","project":"/synthetic/project-01","incoming":1000,"outgoing_total":300}"#,
        r#"{"kind":"sample","request":"r2","finished":1767225660,"engine":"paper-kite","project":"/synthetic/project-01","incoming":2000,"outgoing_total":500}"#,
        r#"{"kind":"sample","request":"r3","finished":1767225720,"engine":"paper-moon","project":"/synthetic/project-02","incoming":10,"outgoing_total":40}"#,
        r#"{"kind":"sample","request":"r2","finished":1767225660,"engine":"paper-kite","project":"/synthetic/project-01","incoming":2000,"outgoing_total":500}"#,
        r#"{"kind":"other","request":"r9","finished":1767225780,"engine":"paper-kite","project":"/synthetic/project-01","incoming":1,"outgoing_total":1}"#,
    ];

    /// 手算的原始输出：输出分别为 300、200、40、460（r2 重复时累计值变为 500，相对 40 的差）。
    const RAW: [&str; 4] = [
        r#"{"timestamp":"2026-01-01T00:00:00Z","model":"paper-kite","dedup":["r1"],"input":1000,"output":300,"cwd":"/synthetic/project-01","on_duplicate":"ignore"}"#,
        r#"{"timestamp":"2026-01-01T00:01:00Z","model":"paper-kite","dedup":["r2"],"input":2000,"output":200,"cwd":"/synthetic/project-01","on_duplicate":"ignore"}"#,
        r#"{"timestamp":"2026-01-01T00:02:00Z","model":"paper-moon","dedup":["r3"],"input":10,"output":40,"cwd":"/synthetic/project-02","on_duplicate":"ignore"}"#,
        r#"{"timestamp":"2026-01-01T00:01:00Z","model":"paper-kite","dedup":["r2"],"input":2000,"output":460,"cwd":"/synthetic/project-01","on_duplicate":"ignore"}"#,
    ];

    /// 按（时间、去重键）排序的最终记录：ignore 保留首次出现的 r2。
    const FINAL: [&str; 3] = [
        r#"{"timestamp":"2026-01-01T00:00:00Z","model":"paper-kite","dedup":["r1"],"input":1000,"output":300,"cwd":"/synthetic/project-01"}"#,
        r#"{"timestamp":"2026-01-01T00:01:00Z","model":"paper-kite","dedup":["r2"],"input":2000,"output":200,"cwd":"/synthetic/project-01"}"#,
        r#"{"timestamp":"2026-01-01T00:02:00Z","model":"paper-moon","dedup":["r3"],"input":10,"output":40,"cwd":"/synthetic/project-02"}"#,
    ];

    fn prices() -> Arc<PriceTable> {
        Arc::new(pricing::parse_price_table(PRICES).expect("虚构价格表有效"))
    }

    fn context(logs: Option<&Path>) -> Context {
        let mut env = Environment::current().expect("测试环境有主目录");
        env.variables.clear();
        if let Some(logs) = logs {
            env.variables.insert(
                "PIKATOK_SYNTHETIC_LOG_DIR".to_owned(),
                logs.to_str().expect("路径为 UTF-8").to_owned(),
            );
        }
        Context {
            prices: prices(),
            tz: TimeZone::UTC,
            env,
        }
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn cli(list: &[&str], context: Context) -> (u8, String, String) {
        let args = args(list);
        let mut out: Vec<u8> = Vec::new();
        let mut err: Vec<u8> = Vec::new();
        let code = dispatch(&args, || Ok(context), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).expect("输出为 UTF-8"),
            String::from_utf8(err).expect("错误输出为 UTF-8"),
        )
    }

    fn write_lines(path: &Path, lines: &[&str]) {
        fs::create_dir_all(path.parent().expect("有父目录")).expect("创建目录");
        fs::write(path, lines.join("\n") + "\n").expect("写入样本");
    }

    /// 在 `dir` 下放一个与合成插件相同的清单。
    fn copy_manifest(dir: &Path) {
        fs::create_dir_all(dir).expect("创建插件目录");
        fs::copy(
            Path::new(SYNTHETIC).join(MANIFEST_FILE),
            dir.join(MANIFEST_FILE),
        )
        .expect("复制合成插件清单");
    }

    /// 追加到合成插件清单末尾的被动额度规则：`used` 取 `outgoing_total`，`limit` 为 2000，窗口 300 分钟。
    const QUOTA_RULE: &str = r#"
[[stream.rule]]
when = [{ path = "/kind", eq = "sample" }]
quota_time = { path = "/finished", time = "unix_s" }
quota = [
  { id = "window", unit = "tokens", used = { path = "/outgoing_total" }, limit = { const = "2000" }, window_minutes = { const = 300 }, resets_at = { const = 1767243600, time = "unix_s" } },
]
"#;

    /// 与 `QUOTA_RULE` 对应的期望：`used` 300、`limit` 2000，即 150000 百万分之一；未写 `label` 时由窗口长度生成 `5h`。
    const QUOTA_LINE: &str = r#"{"at":"2026-01-01T00:00:00Z","windows":[{"id":"window","label":"5h","used_ppm":150000,"used":"300","limit":"2000","unit":"tokens","window_minutes":300,"resets_at":"2026-01-01T05:00:00Z"}]}"#;

    /// 在 `dir` 下放一个带被动额度规则的合成插件；用例 `basic` 只含第一条记录（r1）。
    fn quota_plugin(dir: &Path) -> PathBuf {
        let plugin = dir.join("plugin");
        fs::create_dir_all(&plugin).expect("创建插件目录");
        let manifest =
            fs::read_to_string(Path::new(SYNTHETIC).join(MANIFEST_FILE)).expect("读取合成插件清单");
        fs::write(plugin.join(MANIFEST_FILE), manifest + QUOTA_RULE).expect("写入清单");
        let case = plugin.join("fixtures/usage/basic");
        write_lines(&case.join("root/synthetic.jsonl"), &LOG[..1]);
        write_lines(&case.join("expected.jsonl"), &RAW[..1]);
        write_lines(&case.join("expected-final.jsonl"), &FINAL[..1]);
        plugin
    }

    #[test]
    fn parses_arguments() {
        assert!(matches!(
            parse(&args(&[
                "--from",
                "2026-01-01",
                "--to",
                "2026-01-31",
                "--plugin",
                "p"
            ])),
            Ok(Command::Summary(_))
        ));
        assert!(matches!(
            parse(&args(&["plugin", "run", "dir", "--usage", "a.jsonl", "b.jsonl"])),
            Ok(Command::Run(run)) if run.files.len() == 2
        ));
        assert!(matches!(
            parse(&args(&["plugin", "test", "dir"])),
            Ok(Command::Test(_))
        ));
        assert!(matches!(
            parse(&args(&["plugin", "run", "dir", "--quota"])),
            Ok(Command::RunQuota { inputs, .. }) if inputs.is_empty()
        ));
        assert!(matches!(
            parse(&args(&["plugin", "run", "dir", "--usage"])),
            Ok(Command::Run(run)) if run.files.is_empty()
        ));
        assert!(matches!(
            parse(&args(&["plugin", "run", "dir"])),
            Err(ArgError::Usage(_))
        ));
        assert!(matches!(
            parse(&args(&["--from", "2026-02-01", "--to", "2026-01-01"])),
            Err(ArgError::Usage(_))
        ));
        assert!(matches!(
            parse(&args(&["--from", "2026-13-01"])),
            Err(ArgError::Usage(_))
        ));
    }

    #[test]
    fn check_accepts_synthetic_manifest_and_rejects_wrong_api_version() {
        let (code, out, err) = cli(&["plugin", "check", SYNTHETIC], context(None));
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("通过"), "{out}");

        let dir = TempDir::new("pikatok-report-test-check").expect("临时目录");
        let text = fs::read_to_string(Path::new(SYNTHETIC).join(MANIFEST_FILE))
            .expect("读取合成插件清单")
            .replace("api_version = 1", "api_version = 2");
        fs::write(dir.path().join(MANIFEST_FILE), text).expect("写入清单");
        let (code, out, _) = cli(
            &["plugin", "check", dir.path().to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 1);
        assert!(out.contains("插件接口版本不匹配"), "{out}");
    }

    #[test]
    fn summary_totals_priced_and_unpriced_requests() {
        let logs = TempDir::new("pikatok-report-test-logs").expect("临时目录");
        write_lines(&logs.path().join("synthetic.jsonl"), &LOG);
        let (code, out, err) = cli(&["--plugin", SYNTHETIC], context(Some(logs.path())));
        assert_eq!(code, 0, "{out}{err}");
        // 三条请求：r1、r2 有价格（重复的 r2 被去重），r3 模型无价格。
        assert!(
            out.contains("合计：请求 3 条，已计价 2 条，未计价 1 条"),
            "{out}"
        );
        // 16 500 000 纳元 = 0.0165 美元：r1 7 500 000 + r2 9 000 000。
        assert!(out.contains("金额：USD 0.016500000"), "{out}");
        assert!(out.contains("unpriced_model"), "{out}");
    }

    #[test]
    fn report_applies_default_override_after_all_embedded_prices() {
        let work = TempDir::new("pikatok-report-test-inherited").unwrap();
        let plugin = work.path().join("fixture-plugin");
        copy_manifest(&plugin);
        let path = plugin.join(MANIFEST_FILE);
        let manifest = fs::read_to_string(&path).unwrap();
        let embedded = PRICES
            .replace("paper-kite", "paper-owl")
            .replace(r#""match": ["paper-owl"]"#, r#""match": ["paper-moon"]"#);
        fs::write(
            &path,
            manifest.replacen(
                "[plugin]",
                &format!("[plugin]\nprices_json='''{embedded}'''"),
                1,
            ),
        )
        .unwrap();
        let mut model: serde_json::Value = serde_json::from_str(&embedded).unwrap();
        model["models"][0].as_object_mut().unwrap().remove("match");
        model["models"][0]["prices"][0]["input"] = serde_json::json!("4.00");
        let data = work.path().join("data");
        pricing::OverrideData::parse(&model.to_string())
            .unwrap()
            .save_checked(&data.join(pricing::OVERRIDES_FILE), None)
            .unwrap();
        let logs = work.path().join("logs");
        write_lines(&logs.join("synthetic.jsonl"), &LOG);
        let (code, out, err) = cli(
            &[
                "--plugin",
                plugin.to_str().unwrap(),
                "--data-dir",
                data.to_str().unwrap(),
            ],
            context(Some(&logs)),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(
            out.contains("合计：请求 3 条，已计价 3 条，未计价 0 条"),
            "{out}{err}"
        );
        assert!(out.contains("金额：USD 0.017140000"), "{out}{err}");
    }

    #[test]
    fn explicit_offline_report_can_verify_a_sample_of_an_uninstalled_client() {
        let work = TempDir::new("pikatok-report-test-explicit").unwrap();
        copy_manifest(work.path());
        let manifest_path = work.path().join(MANIFEST_FILE);
        let manifest = fs::read_to_string(&manifest_path).unwrap();
        fs::write(
            &manifest_path,
            format!("{manifest}\n[detect]\npaths=['{{home}}/fictional-missing-payload']\n"),
        )
        .unwrap();
        let logs = work.path().join("logs");
        write_lines(&logs.join("synthetic.jsonl"), &LOG);
        let plugin = work.path().to_str().unwrap();
        let (code, out, err) = cli(&["--plugin", plugin], context(Some(&logs)));
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("请求 3 条"), "{out}");
        let (code, out, err) = cli(
            &[
                "plugin",
                "run",
                plugin,
                "--usage",
                "--root",
                logs.to_str().unwrap(),
                logs.join("synthetic.jsonl").to_str().unwrap(),
            ],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("标准记录 4 条"), "{out}");
    }

    #[test]
    fn run_usage_outputs_raw_records_and_pricing() {
        let logs = TempDir::new("pikatok-report-test-run").expect("临时目录");
        write_lines(&logs.path().join("synthetic.jsonl"), &LOG);
        let file = logs.path().join("synthetic.jsonl");
        let (code, out, err) = cli(
            &[
                "plugin",
                "run",
                SYNTHETIC,
                "--usage",
                "--root",
                logs.path().to_str().expect("UTF-8 路径"),
                file.to_str().expect("UTF-8 路径"),
            ],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        // 原始输出包含重复的 r2，共 4 条；r3 无价格。
        assert!(out.contains("标准记录 4 条，解析失败 0 条"), "{out}");
        assert!(
            out.contains("计价状态：priced 3、unpriced_model 1"),
            "{out}"
        );
        // 7 500 000 + 9 000 000 + 12 900 000 纳元。
        assert!(out.contains("金额：USD 0.029400000"), "{out}");
    }

    #[test]
    fn run_usage_keeps_global_prices_even_when_flagged() {
        let work = TempDir::new("pikatok-report-test-plugin-prices").expect("临时目录");
        let manifest_path = work.path().join(MANIFEST_FILE);
        copy_manifest(work.path());
        let manifest = fs::read_to_string(&manifest_path).expect("读取合成插件清单");
        let plugin_prices = PRICES.replace(r#""input": "3.00""#, r#""input": "4.00""#);
        let manifest = manifest.replacen(
            "[plugin]",
            &format!("[plugin]\nprices_priority = true\nprices_json = '''\n{plugin_prices}\n'''"),
            1,
        );
        fs::write(&manifest_path, manifest).expect("写入内嵌价格表");
        let logs = work.path().join("logs");
        write_lines(&logs.join("synthetic.jsonl"), &LOG);

        let (code, out, err) = cli(
            &[
                "plugin",
                "run",
                work.path().to_str().expect("路径为 UTF-8"),
                "--usage",
                "--root",
                logs.to_str().expect("路径为 UTF-8"),
            ],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("金额：USD 0.029400000"), "{out}");
    }

    #[test]
    fn run_usage_reports_file_outside_roots() {
        let logs = TempDir::new("pikatok-report-test-outside").expect("临时目录");
        write_lines(&logs.path().join("synthetic.jsonl"), &LOG);
        let other = TempDir::new("pikatok-report-test-other").expect("临时目录");
        write_lines(&other.path().join("synthetic.jsonl"), &LOG);
        let file = other.path().join("synthetic.jsonl");
        let (code, out, _) = cli(
            &[
                "plugin",
                "run",
                SYNTHETIC,
                "--usage",
                "--root",
                logs.path().to_str().expect("UTF-8 路径"),
                file.to_str().expect("UTF-8 路径"),
            ],
            context(None),
        );
        assert_eq!(code, 1);
        assert!(out.contains("未匹配任何数据流"), "{out}");
    }

    #[test]
    fn plugin_test_passes_handwritten_single_step_sample() {
        let dir = TempDir::new("pikatok-report-test-plugin").expect("临时目录");
        let plugin = dir.path().join("plugin");
        copy_manifest(&plugin);
        let case = plugin.join("fixtures/usage/basic");
        write_lines(&case.join("root/synthetic.jsonl"), &LOG);
        write_lines(&case.join("expected.jsonl"), &RAW);
        write_lines(&case.join("expected-final.jsonl"), &FINAL);
        let (code, out, err) = cli(
            &["plugin", "test", plugin.to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("用例 basic：通过"), "{out}");
    }

    #[test]
    fn plugin_test_reports_output_that_differs_from_expectation() {
        let dir = TempDir::new("pikatok-report-test-mismatch").expect("临时目录");
        let plugin = dir.path().join("plugin");
        copy_manifest(&plugin);
        let case = plugin.join("fixtures/usage/basic");
        write_lines(&case.join("root/synthetic.jsonl"), &LOG);
        let wrong: Vec<String> = RAW
            .iter()
            .map(|line| line.replace("\"output\":460", "\"output\":461"))
            .collect();
        let wrong: Vec<&str> = wrong.iter().map(String::as_str).collect();
        write_lines(&case.join("expected.jsonl"), &wrong);
        write_lines(&case.join("expected-final.jsonl"), &FINAL);
        let (code, out, _) = cli(
            &["plugin", "test", plugin.to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 1);
        assert!(out.contains("用例 basic：失败"), "{out}");
        assert!(out.contains("原始输出 第 4 条不一致"), "{out}");
    }

    #[test]
    fn plugin_test_continues_incremental_reads_across_steps() {
        let dir = TempDir::new("pikatok-report-test-steps").expect("临时目录");
        let plugin = dir.path().join("plugin");
        copy_manifest(&plugin);
        let case = plugin.join("fixtures/usage/continuity");
        // 第一步：r1、r2。
        write_lines(&case.join("step-1/root/synthetic.jsonl"), &LOG[..2]);
        write_lines(&case.join("step-1/expected.jsonl"), &RAW[..2]);
        write_lines(&case.join("step-1/expected-final.jsonl"), &FINAL[..2]);
        // 第二步：追加 r4，累计输出 540，相对上次的 500 为 40。
        let appended = [
            LOG[0],
            LOG[1],
            r#"{"kind":"sample","request":"r4","finished":1767225780,"engine":"paper-kite","project":"/synthetic/project-01","incoming":5,"outgoing_total":540}"#,
        ];
        write_lines(&case.join("step-2/root/synthetic.jsonl"), &appended);
        write_lines(
            &case.join("step-2/expected.jsonl"),
            &[
                r#"{"timestamp":"2026-01-01T00:03:00Z","model":"paper-kite","dedup":["r4"],"input":5,"output":40,"cwd":"/synthetic/project-01","on_duplicate":"ignore"}"#,
            ],
        );
        write_lines(
            &case.join("step-2/expected-final.jsonl"),
            &[
                FINAL[0],
                FINAL[1],
                r#"{"timestamp":"2026-01-01T00:03:00Z","model":"paper-kite","dedup":["r4"],"input":5,"output":40,"cwd":"/synthetic/project-01"}"#,
            ],
        );
        let (code, out, err) = cli(
            &["plugin", "test", plugin.to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("用例 continuity：通过"), "{out}");
    }

    #[test]
    fn plugin_test_fails_without_usage_samples() {
        let dir = TempDir::new("pikatok-report-test-no-samples").expect("临时目录");
        let plugin = dir.path().join("plugin");
        copy_manifest(&plugin);
        let (code, out, err) = cli(
            &["plugin", "test", plugin.to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 1, "{out}{err}");
        assert!(out.contains("未找到用量样本"), "{out}");
    }

    #[test]
    fn plugin_test_passes_the_synthetic_samples() {
        let (code, out, err) = cli(&["plugin", "test", SYNTHETIC], context(None));
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("用例 basic：通过"), "{out}");
    }

    #[test]
    fn plugin_test_compares_passive_quota_with_expected_quota() {
        let dir = TempDir::new("pikatok-report-test-quota").expect("临时目录");
        let plugin = quota_plugin(dir.path());
        write_lines(
            &plugin.join("fixtures/usage/basic/expected-quota.jsonl"),
            &[QUOTA_LINE],
        );
        let (code, out, err) = cli(
            &["plugin", "test", plugin.to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("用例 basic：通过"), "{out}");
    }

    #[test]
    fn plugin_test_reports_passive_quota_that_differs_from_expectation() {
        let dir = TempDir::new("pikatok-report-test-quota-diff").expect("临时目录");
        let plugin = quota_plugin(dir.path());
        let wrong = QUOTA_LINE.replace("\"used_ppm\":150000", "\"used_ppm\":150001");
        write_lines(
            &plugin.join("fixtures/usage/basic/expected-quota.jsonl"),
            &[wrong.as_str()],
        );
        let (code, out, _) = cli(
            &["plugin", "test", plugin.to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 1, "{out}");
        assert!(out.contains("用例 basic：失败"), "{out}");
        assert!(out.contains("步骤 1 被动额度 第 1 组不一致"), "{out}");
    }

    #[test]
    fn plugin_test_requires_expected_quota_when_passive_quota_is_emitted() {
        let dir = TempDir::new("pikatok-report-test-quota-missing").expect("临时目录");
        let plugin = quota_plugin(dir.path());
        let (code, out, _) = cli(
            &["plugin", "test", plugin.to_str().expect("UTF-8 路径")],
            context(None),
        );
        assert_eq!(code, 1, "{out}");
        assert!(
            out.contains("步骤 1：有 1 组被动额度输出，缺少 expected-quota.jsonl"),
            "{out}"
        );
    }

    #[test]
    fn summary_filters_days_outside_the_range() {
        let logs = TempDir::new("pikatok-report-test-range").expect("临时目录");
        write_lines(&logs.path().join("synthetic.jsonl"), &LOG);
        let (code, out, err) = cli(
            &["--from", "2026-01-02", "--plugin", SYNTHETIC],
            context(Some(logs.path())),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("没有符合条件的请求。"), "{out}");
        assert!(
            out.contains("合计：请求 0 条，已计价 0 条，未计价 0 条"),
            "{out}"
        );
    }

    #[test]
    fn summary_keeps_the_given_data_dir() {
        let logs = TempDir::new("pikatok-report-test-keep").expect("临时目录");
        write_lines(&logs.path().join("synthetic.jsonl"), &LOG);
        let data = TempDir::new("pikatok-report-test-data").expect("临时目录");
        let (code, out, err) = cli(
            &[
                "--data-dir",
                data.path().to_str().expect("UTF-8 路径"),
                "--plugin",
                SYNTHETIC,
            ],
            context(Some(logs.path())),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(data.path().join(DB_FILE).exists());
        assert!(
            out.contains("合计：请求 3 条，已计价 2 条，未计价 1 条"),
            "{out}"
        );
    }

    #[test]
    fn run_usage_scans_root_when_no_file_is_given() {
        let logs = TempDir::new("pikatok-report-test-scan").expect("临时目录");
        write_lines(&logs.path().join("synthetic.jsonl"), &LOG);
        let (code, out, err) = cli(
            &[
                "plugin",
                "run",
                SYNTHETIC,
                "--usage",
                "--root",
                logs.path().to_str().expect("UTF-8 路径"),
            ],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("读取 1 个文件"), "{out}");
        assert!(out.contains("标准记录 4 条，解析失败 0 条"), "{out}");
        assert!(out.contains("金额：USD 0.029400000"), "{out}");
    }

    #[test]
    fn run_usage_counts_unparseable_records() {
        let logs = TempDir::new("pikatok-report-test-bad").expect("临时目录");
        let mut lines = LOG.to_vec();
        // incoming 为字符串，不满足 input 的整数类型，该记录计为解析失败且不入输出。
        lines.push(
            r#"{"kind":"sample","request":"r5","finished":1767225840,"engine":"paper-kite","project":"/synthetic/project-01","incoming":"many","outgoing_total":600}"#,
        );
        write_lines(&logs.path().join("synthetic.jsonl"), &lines);
        let (code, out, err) = cli(
            &[
                "plugin",
                "run",
                SYNTHETIC,
                "--usage",
                "--root",
                logs.path().to_str().expect("UTF-8 路径"),
            ],
            context(None),
        );
        assert_eq!(code, 0, "{out}{err}");
        assert!(out.contains("标准记录 4 条，解析失败 1 条"), "{out}");
    }

    #[test]
    fn command_report_requires_approved_installed_manifest() {
        let sandbox = TempDir::new("report-command-approval").unwrap();
        let installed = sandbox.path().join("plugins");
        let dir = installed.join("example-quota-tool");
        fs::create_dir_all(&dir).unwrap();
        let source = "[plugin]\napi_version=1\nid='example-quota-tool'\nname='Demo'\nversion='1.0.0'\nkind='service'\n[quota]\nhosts=['example.invalid']\naccount='manual'\n[[quota.request]]\nid='quota'\nmethod='GET'\nurl='https://example.invalid/usage'\n[[quota.report.window]]\nid='sample'\nused_percent={response='quota',path='/value'}";
        fs::write(dir.join(MANIFEST_FILE), source).unwrap();
        let empty = sandbox.path().join("empty");
        let select = |path: &Path, rows: &[plugin::PluginStateRow]| {
            command_plugins(
                ("example-quota-tool", source),
                path,
                &installed,
                &empty,
                false,
                rows,
            )
        };
        assert!(select(&dir, &[]).is_err());
        let candidates = load_plugins(&[], &installed, &host_info(), &[]).unwrap();
        let state = plugin::PluginStateRow {
            id: "example-quota-tool".into(),
            enabled: true,
            last_detected: None,
            approved_digest: Some(candidates[0].digests.as_ref().unwrap().access.clone()),
            approved_access: None,
            extra_roots: vec![],
            usage_digest: None,
            dedup_digest: None,
        };
        assert!(select(&dir, std::slice::from_ref(&state)).is_ok());
        assert!(select(sandbox.path(), std::slice::from_ref(&state)).is_err());
        fs::write(
            dir.join(MANIFEST_FILE),
            source.replace("example.invalid", "other.invalid"),
        )
        .unwrap();
        assert!(select(&dir, &[state]).is_err());
    }

    #[test]
    fn quota_run_requires_active_quota() {
        let (code, _, err) = cli(&["plugin", "run", SYNTHETIC, "--quota"], context(None));
        assert_eq!(code, 1);
        assert!(err.contains("未声明主动额度查询"), "{err}");
    }

    #[test]
    fn nano_amounts_are_formatted_with_integer_arithmetic() {
        assert_eq!(format_nano(0), "0.000000000");
        assert_eq!(format_nano(16_500_000), "0.016500000");
        assert_eq!(format_nano(-5), "-0.000000005");
        assert_eq!(parse_nano("0.25"), Ok(250_000_000));
        assert_eq!(parse_nano("-1.000000001"), Ok(-1_000_000_001));
        assert!(parse_nano("0.0000000001").is_err());
    }
}
