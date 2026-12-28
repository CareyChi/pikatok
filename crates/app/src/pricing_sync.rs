//! 价格覆盖文件加载与换价重算编排，供启动比对与覆盖文件变更共用。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use crossbeam_channel::{Receiver, Sender};
use model::{RepriceGroup, RepricePlan, WriteRequest};
use pricing::{
    OVERRIDES_FILE, PriceError, PriceMatcher, PriceTable, PricingPolicy, billing_table_digests,
    make_pricer_with_matcher, merge_overrides, parse_price_table, sources::merge_price_layers,
};
use sha2::{Digest, Sha256};
use store::{
    ChangeSignal, PricingCombo, StoreError, open_read_only, query_pricing_combos,
    query_pricing_state, query_reprice_journal,
};

use crate::{
    resources::{builtin_plugins, builtin_prices},
    usage::{UsageError, load_plugin_registry},
};

const EFFECTIVE_DATES_KEY: &str = "\0effective-dates-v1";
const POLICY_KEY: &str = "\0schedule-policy";
const PLUGIN_PRICES_KEY: &str = "\0plugin-prices";

/// 每次 `WriteRequest::RepriceScoped` 携带的组合数上限。
pub const DEFAULT_REPRICE_BATCH_SIZE: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum PricingSyncError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Usage(#[from] UsageError),
    #[error("插件价格摘要无效：{0}")]
    PluginDigests(#[from] serde_json::Error),
    #[error(transparent)]
    Settings(#[from] crate::settings::SettingsError),
    #[error("写线程已关闭")]
    WriterClosed,
}

/// 一次价格同步（换价与按需重算）的完成结果。
#[derive(Debug)]
pub struct PricingSyncReport {
    /// 生效的价格表（合并后的结果；覆盖文件失效时回退为内置层）。
    pub table: Arc<PriceTable>,
    /// 覆盖文件读取、解析或与内置表合并失败时的错误；`None` 表示无覆盖文件或覆盖已生效。
    pub override_error: Option<PriceError>,
    /// 价格更新文件加载失败时的错误（该文件被忽略）；`None` 表示无更新文件或更新已生效。
    /// 由读取数据目录内置层的入口填写，指定内置表的入口恒为 `None`。
    pub update_error: Option<PriceError>,
    /// 无效的内嵌价格表及所属插件标识。
    pub plugin_price_errors: Vec<(String, PriceError)>,
    /// 本次经写线程重算的 `(plugin_id, provider, model)` 组合。
    pub repriced_groups: Vec<RepriceGroup>,
    /// 本次发出的重算批次数（含仅更新 `pricing_state` 的空组合批次）。
    pub batches: usize,
    /// 等待写线程确认期间收到的其他变更信号，按到达顺序保留。
    pub other_signals: Vec<ChangeSignal>,
}

/// 数据目录下用户价格覆盖文件的路径。
pub fn overrides_path(data_dir: &Path) -> PathBuf {
    data_dir.join(OVERRIDES_FILE)
}

/// 读取数据目录下的用户覆盖文件并与指定内置表合并。
///
/// 覆盖文件不存在时直接使用内置表；读取、解析、校验或合并失败时按文档规定整体不生效，
/// 回退为内置表并返回错误供调用方展示。
pub fn load_effective_table_with_builtin(
    data_dir: &Path,
    builtin: &PriceTable,
) -> (Arc<PriceTable>, Option<PriceError>) {
    let (table, _, error) = load_price_layers(data_dir, builtin);
    (table, error)
}

/// 生效的全局表、经校验的覆盖表及读取错误。
pub fn load_price_layers(
    data_dir: &Path,
    source: &PriceTable,
) -> (Arc<PriceTable>, Option<PriceTable>, Option<PriceError>) {
    let (table, data, error) = load_layers_with_links(data_dir, source);
    (table, data.map(|d| d.prices), error)
}

pub fn load_layers_with_links(
    data_dir: &Path,
    source: &PriceTable,
) -> (
    Arc<PriceTable>,
    Option<pricing::OverrideData>,
    Option<PriceError>,
) {
    resolve_overrides(
        source,
        pricing::OverrideData::load(overrides_path(data_dir)),
    )
}

/// 所有入口都在下层完整后调用；界面可同时保留原始文件快照做并发校验。
pub(crate) fn resolve_overrides(
    lower: &PriceTable,
    loaded: Result<Option<pricing::OverrideData>, PriceError>,
) -> (
    Arc<PriceTable>,
    Option<pricing::OverrideData>,
    Option<PriceError>,
) {
    let overrides = match loaded {
        Ok(Some(table)) => table,
        Ok(None) => return (Arc::new(lower.clone()), None, None),
        Err(error) => return (Arc::new(lower.clone()), None, Some(error)),
    };
    match merge_overrides(lower, &overrides.prices) {
        Ok(merged) => (Arc::new(merged), Some(overrides), None),
        Err(error) => (Arc::new(lower.clone()), None, Some(error)),
    }
}

/// 固定来源已在历史表中优先结算。其余报价按插件 ID 与内嵌表交错合并。
pub fn plugin_price_owners<'a>(
    manifests: impl IntoIterator<Item = &'a plugin::Manifest>,
) -> BTreeMap<String, String> {
    let mut owners = BTreeMap::new();
    for manifest in manifests {
        if let Some(pricing) = &manifest.pricing {
            for spec in &pricing.source {
                if !spec.first_party {
                    let id = &manifest.plugin.id;
                    owners
                        .entry(spec.url.clone())
                        .and_modify(|old: &mut String| {
                            if id < old {
                                old.clone_from(id);
                            }
                        })
                        .or_insert_with(|| id.clone());
                }
            }
        }
    }
    if !owners.is_empty() {
        for spec in crate::price_sources::supplemental().expect("内置定价来源") {
            owners.remove(&spec.url);
        }
    }
    owners
}

pub fn append_plugin_prices(
    source: &mut PriceTable,
    embedded: &PriceTable,
    id: &str,
    owners: &BTreeMap<String, String>,
) -> Result<(), PriceError> {
    // 已有内置/来源规则不允许后来内嵌插件改变其与用户规则的冲突语义。
    let protected: BTreeSet<_> = source
        .models
        .iter()
        .flat_map(|m| {
            m.matches
                .iter()
                .filter(|rule| {
                    !m.supplemental_matches
                        .iter()
                        .any(|r| r.eq_ignore_ascii_case(rule))
                })
                .map(|rule| rule.to_lowercase())
        })
        .collect();
    let (higher, lower) = source.models.iter().cloned().partition(|m| {
        owners
            .get(&m.source_url)
            .is_none_or(|owner| owner.as_str() <= id)
    });
    let mut embedded = embedded.clone();
    embedded.models.retain(pricing::sources::has_price);
    for model in &mut embedded.models {
        model.id = model.id.rsplit('/').next().unwrap().to_lowercase();
    }
    let mut lower = merge_price_layers(&[
        &PriceTable { models: higher },
        &embedded,
        &PriceTable { models: lower },
    ])?;
    for m in &mut lower.models {
        m.supplemental_matches = m
            .matches
            .iter()
            .filter(|rule| !protected.contains(&rule.to_lowercase()))
            .cloned()
            .collect();
    }
    *source = lower;
    Ok(())
}

/// 插件价格只补缺，用户覆盖最后整条替换。
pub fn effective_plugin_price_table(
    source: &PriceTable,
    overrides: Option<&PriceTable>,
    embedded: &PriceTable,
    _priority: bool,
) -> Result<PriceTable, PriceError> {
    let mut lower = source.clone();
    append_plugin_prices(&mut lower, embedded, "", &BTreeMap::new())?;
    match overrides {
        Some(overrides) => merge_overrides(&lower, overrides),
        None => Ok(lower),
    }
}

/// 只合并已授权插件；单份内嵌表错误不改变其余可用下层。
pub(crate) fn merge_plugin_layers(
    mut lower: PriceTable,
    plugins: &[plugin::LoadedPlugin],
) -> (PriceTable, Vec<(String, PriceError)>) {
    let mut ordered: Vec<_> = plugins.iter().filter(|p| p.authorized()).collect();
    ordered.sort_by_key(|p| &p.id);
    let owners = plugin_price_owners(ordered.iter().filter_map(|p| p.manifest.as_ref()));
    let mut errors = Vec::new();
    for plugin in ordered {
        let Some(json) = plugin
            .manifest
            .as_ref()
            .and_then(|m| m.plugin.prices_json.as_deref())
        else {
            continue;
        };
        if let Err(error) = parse_embedded_prices(&plugin.source, json)
            .and_then(|embedded| append_plugin_prices(&mut lower, &embedded, &plugin.id, &owners))
        {
            errors.push((plugin.id.clone(), error));
        }
    }
    (lower, errors)
}

/// 上次成功的来源价格与随包离线快照。旧 Release 下载文件不参与运行时定价。
pub struct SourceLayer {
    pub table: PriceTable,
    pub update_error: Option<PriceError>,
    pub checked: BTreeMap<String, (String, std::collections::BTreeSet<String>)>,
}

pub fn load_builtin(data_dir: &Path) -> SourceLayer {
    load_source_layer(data_dir, builtin_prices())
}

pub fn load_source_layer(data_dir: &Path, baseline: &PriceTable) -> SourceLayer {
    use pricing::sources::{CACHE_FILE, SourceCache, merge_price_layers};
    let path = data_dir.join(CACHE_FILE);
    let result = SourceCache::load_with_baseline(&path, baseline)
        .map_err(|error| PriceError::Io {
            path: path.display().to_string(),
            source: std::io::Error::other(error.to_string()),
        })
        .and_then(|cache| {
            let checked = cache
                .sources
                .into_iter()
                .map(|(key, cached)| {
                    let ids = cached
                        .table
                        .models
                        .into_iter()
                        .flat_map(|m| std::iter::once(m.id).chain(m.matches))
                        .collect();
                    (key, (cached.checked_at.to_string(), ids))
                })
                .collect();
            let table = if cache.history.models.is_empty() {
                baseline.clone()
            } else {
                merge_price_layers(&[&cache.history, baseline])?
            };
            Ok((table, checked))
        });
    match result {
        Ok((table, checked)) => SourceLayer {
            table,
            checked,
            update_error: None,
        },
        Err(error) => SourceLayer {
            table: baseline.clone(),
            checked: Default::default(),
            update_error: Some(error),
        },
    }
}

/// 数据目录下的生效价格表及两个价格文件各自的错误。
#[derive(Debug)]
pub struct EffectiveTable {
    pub table: Arc<PriceTable>,
    pub override_error: Option<PriceError>,
    pub update_error: Option<PriceError>,
}

/// 读取内置层并与数据目录下的用户覆盖文件合并。
pub fn load_effective_table(data_dir: &Path) -> EffectiveTable {
    let builtin = load_builtin(data_dir);
    let (table, override_error) = load_effective_table_with_builtin(data_dir, &builtin.table);
    EffectiveTable {
        table,
        override_error,
        update_error: builtin.update_error,
    }
}

/// 启动时比对与价格文件变更共用的价格同步入口（使用数据目录对应的内置层）。
pub fn sync_pricing(
    data_dir: &Path,
    db_path: &Path,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
) -> Result<PricingSyncReport, PricingSyncError> {
    sync_price_sources(data_dir, db_path, writer_tx, signals, true, None, |_, _| {})
}

/// 使用内置层同步，并在计划生成及各批确认后报告批次进度。
pub fn sync_pricing_with_progress(
    data_dir: &Path,
    db_path: &Path,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
    progress: impl FnMut(u64, u64),
) -> Result<PricingSyncReport, PricingSyncError> {
    sync_price_sources(data_dir, db_path, writer_tx, signals, false, None, progress)
}

pub(crate) fn sync_price_sources(
    data_dir: &Path,
    db_path: &Path,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
    initial: bool,
    peak_pricing: Option<bool>,
    mut progress: impl FnMut(u64, u64),
) -> Result<PricingSyncReport, PricingSyncError> {
    let builtin = load_builtin(data_dir);
    let valid = builtin.update_error.is_none();
    if !initial && !valid {
        // 运行中的计价器仍持有最后成功的价格，不用错误产生的回退表覆盖它。
        let (plugins, _) =
            load_plugin_registry(db_path, builtin_plugins(), &data_dir.join("plugins"))?;
        let (lower, plugin_price_errors) = merge_plugin_layers(builtin.table, &plugins);
        let (table, _, override_error) = load_layers_with_links(data_dir, &lower);
        progress(0, 0);
        return Ok(PricingSyncReport {
            table,
            override_error,
            update_error: builtin.update_error,
            plugin_price_errors,
            repriced_groups: Vec::new(),
            batches: 0,
            other_signals: Vec::new(),
        });
    }
    let empty = PriceTable { models: Vec::new() };
    let source = if valid { &builtin.table } else { &empty };
    let mut report = sync_pricing_with_manifests(
        data_dir,
        db_path,
        PricingSources {
            builtin: source,
            manifests: builtin_plugins(),
            reprice_history: valid,
            peak_pricing,
        },
        writer_tx,
        signals,
        DEFAULT_REPRICE_BATCH_SIZE,
        progress,
    )?;
    report.update_error = builtin.update_error;
    Ok(report)
}

/// 使用指定内置价格表与批大小执行完整的换价与按需重算流程（[pricing.md](../../../docs/pricing.md) §9）。
pub fn sync_pricing_with_builtin(
    data_dir: &Path,
    db_path: &Path,
    builtin: &PriceTable,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
    batch_size: usize,
) -> Result<PricingSyncReport, PricingSyncError> {
    sync_pricing_with_builtin_and_progress(
        data_dir,
        db_path,
        builtin,
        writer_tx,
        signals,
        batch_size,
        |_, _| {},
    )
}

/// 使用指定价格表同步，并在计划生成及各批确认后报告批次进度。
pub fn sync_pricing_with_builtin_and_progress(
    data_dir: &Path,
    db_path: &Path,
    builtin: &PriceTable,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
    batch_size: usize,
    progress: impl FnMut(u64, u64),
) -> Result<PricingSyncReport, PricingSyncError> {
    sync_pricing_with_manifests(
        data_dir,
        db_path,
        PricingSources {
            builtin,
            manifests: &[],
            reprice_history: true,
            peak_pricing: None,
        },
        writer_tx,
        signals,
        batch_size,
        progress,
    )
}

#[derive(Clone, Copy)]
struct PricingSources<'a> {
    builtin: &'a PriceTable,
    manifests: &'a [(&'a str, &'a str)],
    reprice_history: bool,
    peak_pricing: Option<bool>,
}

/// 用户安装的价格声明仅做显式精确/前缀匹配，不获得内置别名。
pub(crate) fn parse_embedded_prices(
    source: &plugin::PluginSource,
    json: &str,
) -> Result<PriceTable, PriceError> {
    match source {
        plugin::PluginSource::Builtin => parse_price_table(json),
        plugin::PluginSource::User => pricing::parse_private_plugin_prices(json),
    }
}

/// 构建各计价入口共用的策略。调用方只传入已授权的清单。
pub fn pricing_policy<'a>(
    peak_pricing: bool,
    manifests: impl IntoIterator<Item = &'a plugin::Manifest>,
) -> PricingPolicy {
    PricingPolicy {
        peak_pricing,
        plugin_rules: manifests
            .into_iter()
            .filter_map(|manifest| {
                let rules = &manifest.pricing.as_ref()?.schedule;
                (!rules.is_empty()).then(|| (manifest.plugin.id.clone(), rules.clone()))
            })
            .collect(),
    }
}

type RepriceTargetModel<'a> = (&'a str, &'a str, &'a [String], &'a [String], [u8; 32]);

fn reprice_target_models(table: &PriceTable) -> Vec<RepriceTargetModel<'_>> {
    table
        .models
        .iter()
        .map(|m| {
            (
                m.id.as_str(),
                m.provider.as_str(),
                m.matches.as_slice(),
                m.normalized_matches.as_slice(),
                pricing::billing_model_digest(m),
            )
        })
        .collect()
}

struct PreparedPricing {
    table: Arc<PriceTable>,
    data: Option<pricing::OverrideData>,
    override_error: Option<PriceError>,
    plugin_price_errors: Vec<(String, PriceError)>,
    policy: PricingPolicy,
    maps: BTreeMap<String, Vec<pricing::ModelMap>>,
    global: Arc<PriceMatcher>,
}

/// 写线程初始计价与后续切换使用同一套覆盖、插件和映射规则。
pub fn initial_pricer(data_dir: &Path, db_path: &Path) -> Result<model::Pricer, PricingSyncError> {
    let layer = load_builtin(data_dir);
    let empty = PriceTable { models: vec![] };
    let prepared = prepare_pricing(
        data_dir,
        db_path,
        &PricingSources {
            builtin: if layer.update_error.is_some() {
                &empty
            } else {
                &layer.table
            },
            manifests: builtin_plugins(),
            peak_pricing: None,
            reprice_history: false,
        },
    )?;
    Ok(make_pricer_with_matcher(prepared.global, prepared.policy))
}

fn prepare_pricing(
    data_dir: &Path,
    db_path: &Path,
    sources: &PricingSources<'_>,
) -> Result<PreparedPricing, PricingSyncError> {
    // 读不到完整注册表时不猜测哪些下层规则已消失：尚未确定的新默认覆盖
    // 不能参与计价；运行中也不能用这种不完整的表替换正在使用的计价器。
    let (plugins, _) = load_plugin_registry(db_path, sources.manifests, &data_dir.join("plugins"))?;
    let peak_pricing = match sources.peak_pricing {
        Some(value) => value,
        None => {
            crate::settings::Settings::load(&data_dir.join("settings.toml"))?
                .0
                .pricing
                .peak_pricing
        }
    };
    let policy = pricing_policy(
        peak_pricing,
        plugins
            .iter()
            .filter(|plugin| plugin.authorized())
            .filter_map(|plugin| plugin.manifest.as_ref()),
    );
    let (lower, plugin_price_errors) = merge_plugin_layers(sources.builtin.clone(), &plugins);
    let (table, data, override_error) = load_layers_with_links(data_dir, &lower);
    let mut global = PriceMatcher::new(Arc::clone(&table));
    if let Some(d) = &data {
        global = global.with_links(d).expect("validated links");
    }
    let maps = crate::price_sources::model_maps(&plugins);
    for (plugin, rules) in &maps {
        global.add_maps(plugin, rules).expect("validated model_map");
    }
    let global = Arc::new(global);
    Ok(PreparedPricing {
        table,
        data,
        override_error,
        plugin_price_errors,
        policy,
        maps,
        global,
    })
}

fn sync_pricing_with_manifests(
    data_dir: &Path,
    db_path: &Path,
    sources: PricingSources<'_>,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
    batch_size: usize,
    mut progress: impl FnMut(u64, u64),
) -> Result<PricingSyncReport, PricingSyncError> {
    let PreparedPricing {
        table,
        data,
        override_error,
        plugin_price_errors,
        policy,
        maps,
        global,
    } = prepare_pricing(data_dir, db_path, &sources)?;
    let mut digests = PriceDigests::new(&table);
    let mut other_signals = Vec::new();
    let managed = sources.reprice_history;
    // 指纹源于配置而不是当前账本：期间新发现的日志组合不改变目标。
    let target = if managed {
        let mut digest = Sha256::new();
        digest.update(serde_json::to_vec(&(
            reprice_target_models(&table),
            policy.peak_pricing,
            &policy.plugin_rules,
            &maps,
            data.as_ref().map(|d| &d.links),
        ))?);
        // 没有默认覆盖的旧目标指纹不变；模式切换会改变同等级匹配的优先级。
        for m in table.models.iter().filter(|m| m.user_override) {
            digest.update(if m.default_match {
                b"default-match-v1".as_slice()
            } else {
                b"explicit-match-v1".as_slice()
            });
            digest.update((m.id.len() as u64).to_be_bytes());
            digest.update(m.id.as_bytes());
        }
        format!("{:x}", digest.finalize())
    } else {
        String::new()
    };
    let pricer = make_pricer_with_matcher(Arc::clone(&global), policy.clone());
    let request = if managed {
        WriteRequest::SetSyncPricer {
            pricer,
            target: target.clone(),
        }
    } else {
        WriteRequest::SetPricer(pricer)
    };
    writer_tx
        .send(request)
        .map_err(|_| PricingSyncError::WriterClosed)?;
    wait_for_signal(
        signals,
        |signal| matches!(signal, ChangeSignal::PricerApplied),
        &mut other_signals,
    )?;
    if !sources.reprice_history {
        // 无法知道离线价是否低于丢失的现行价。新记录只接受用户覆盖或优先内置价；
        // 缓存恢复后再重算旧记录和这段时间的未计价记录。
        progress(0, 0);
        return Ok(PricingSyncReport {
            table,
            override_error,
            update_error: None,
            plugin_price_errors,
            repriced_groups: Vec::new(),
            batches: 0,
            other_signals,
        });
    }
    let (stored, combos, legacy_minima, journal) = {
        // 三者必须来自同一快照，不能把未完成目标与别次提交的账目合并。
        let mut conn = open_read_only(db_path)?;
        let reader = conn.transaction().map_err(StoreError::from)?;
        let stored = query_pricing_state(&reader)?;
        let minima = if stored.contains_key(EFFECTIVE_DATES_KEY) {
            Vec::new()
        } else {
            store::legacy_variant_minima(&reader)?
        };
        (
            stored,
            query_pricing_combos(&reader)?,
            minima,
            query_reprice_journal(&reader, &target)?,
        )
    };
    let before = PriceDigests::load(stored)?;
    let normal = plan_scoped_reprice(&global, &before, &mut digests, &combos, &policy);
    let finish = before != digests || journal.target.is_some() || journal.stale_ingest;
    let next = if finish || !normal.is_empty() {
        Some(digests.store()?)
    } else {
        None
    };
    let batch_size = batch_size.max(1);
    let mut normal: BTreeSet<_> = normal.into_iter().collect();
    for (group, applied) in journal.applied {
        if applied.as_deref() == Some(target.as_str()) {
            normal.remove(&group);
        } else if applied.is_some() || journal.target.as_deref() == Some(target.as_str()) {
            normal.insert(group);
        }
    }
    let normal: Vec<_> = normal.into_iter().collect();
    let mut legacy_before = Vec::new();
    for (plugin_id, provider, model, timestamp) in legacy_minima {
        let at = jiff::Timestamp::from_millisecond(timestamp).map_err(StoreError::Time)?;
        let earliest = global
            .resolve(&plugin_id, &model, at)
            .and_then(|hit| hit.model.groups.iter().map(|g| g.from).min());
        if let Some(first) = earliest.filter(|first| at < first.timestamp()) {
            let group = RepriceGroup {
                plugin_id,
                provider,
                model,
            };
            // 正常价格变化已经覆盖同一组；旧状态迁移绝不自行触发正常重算。
            if normal.binary_search(&group).is_err() {
                legacy_before.push((group, first));
            }
        }
    }
    let mut repriced_groups = normal.clone();
    repriced_groups.extend(legacy_before.iter().map(|(group, _)| group.clone()));
    repriced_groups.sort_unstable();
    let mut batches: Vec<_> = normal
        .chunks(batch_size)
        .map(|chunk| (chunk.to_vec(), Vec::new()))
        .chain(
            legacy_before
                .chunks(batch_size)
                .map(|chunk| (Vec::new(), chunk.to_vec())),
        )
        .collect();
    if batches.is_empty() && finish {
        batches.push((Vec::new(), Vec::new()));
    }
    let total = batches.len();
    progress(0, total as u64);
    let mut next = next;
    let mut plan = (total > 1).then_some(RepricePlan {
        target,
        pending: normal,
    });
    if total == 0 {
        let (done, confirmed) = std::sync::mpsc::channel();
        writer_tx
            .send(WriteRequest::FinishIdlePricingSync(done))
            .map_err(|_| PricingSyncError::WriterClosed)?;
        confirmed
            .recv()
            .map_err(|_| PricingSyncError::WriterClosed)?;
    }
    for (index, (groups, legacy_before)) in batches.into_iter().enumerate() {
        writer_tx
            .send(WriteRequest::RepriceScoped {
                plan: plan.take(),
                groups,
                legacy_before,
                digests: if index + 1 == total {
                    next.take()
                } else {
                    None
                },
            })
            .map_err(|_| PricingSyncError::WriterClosed)?;
        wait_for_signal(
            signals,
            |signal| matches!(signal, ChangeSignal::Repriced),
            &mut other_signals,
        )?;
        progress((index + 1) as u64, total as u64);
    }
    Ok(PricingSyncReport {
        table,
        override_error,
        update_error: None,
        plugin_price_errors,
        repriced_groups,
        batches: total,
        other_signals,
    })
}

type ComboId = (String, Option<String>, String);

#[derive(PartialEq, Eq)]
struct PriceDigests {
    checked_effective_dates: bool,
    policy: BTreeMap<ComboId, String>,
    global: BTreeMap<String, String>,
    /// 只在读取旧摘要时使用，供首次全局计价比对。
    scoped: BTreeMap<String, BTreeMap<String, String>>,
}

impl PriceDigests {
    fn new(global: &PriceTable) -> Self {
        Self {
            global: billing_table_digests(global),
            scoped: BTreeMap::new(),
            policy: BTreeMap::new(),
            checked_effective_dates: true,
        }
    }

    fn load(mut stored: BTreeMap<String, String>) -> Result<Self, serde_json::Error> {
        let scoped = stored
            .remove(PLUGIN_PRICES_KEY)
            .map(|encoded| serde_json::from_str(&encoded))
            .transpose()?
            .unwrap_or_default();
        let entries: Vec<(ComboId, String)> = stored
            .remove(POLICY_KEY)
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?
            .unwrap_or_default();
        Ok(Self {
            checked_effective_dates: stored.remove(EFFECTIVE_DATES_KEY).is_some(),
            policy: entries.into_iter().collect(),
            global: stored,
            scoped,
        })
    }

    fn store(mut self) -> Result<BTreeMap<String, String>, serde_json::Error> {
        if self.checked_effective_dates {
            self.global.insert(EFFECTIVE_DATES_KEY.into(), "1".into());
        }
        if !self.policy.is_empty() {
            self.global.insert(
                POLICY_KEY.into(),
                serde_json::to_string(&self.policy.into_iter().collect::<Vec<_>>())?,
            );
        }
        if !self.scoped.is_empty() {
            self.global.insert(
                PLUGIN_PRICES_KEY.to_owned(),
                serde_json::to_string(&self.scoped)?,
            );
        }
        Ok(self.global)
    }

    fn get(&self, plugin: &str, model: &str) -> Option<&str> {
        self.scoped
            .get(plugin)
            .and_then(|scope| scope.get(model))
            .or_else(|| self.global.get(model))
            .map(String::as_str)
    }
}

fn plan_scoped_reprice(
    global: &PriceMatcher,
    before: &PriceDigests,
    after: &mut PriceDigests,
    combos: &[PricingCombo],
    policy: &PricingPolicy,
) -> Vec<RepriceGroup> {
    let mut affected = BTreeSet::new();
    for combo in combos {
        let provider = combo.provider.as_deref();
        let times = global.boundaries(&combo.plugin_id, &combo.model);
        if times.len() > 1 {
            let key = (
                combo.plugin_id.clone(),
                combo.provider.clone(),
                combo.model.clone(),
            );
            let mut digest = Sha256::new();
            for time in times {
                digest.update(time.to_string());
                if let Some(hit) = global.resolve(&combo.plugin_id, &combo.model, time) {
                    digest.update(hit.model.id.as_bytes());
                    digest.update(pricing::billing_model_digest(hit.model));
                    if let Some(context) =
                        policy.context_digest(&combo.plugin_id, provider, &combo.model, hit.model)
                    {
                        digest.update(context);
                    }
                }
            }
            let value = format!("{:x}", digest.finalize());
            if before.policy.get(&key) != Some(&value) {
                affected.insert(RepriceGroup {
                    plugin_id: combo.plugin_id.clone(),
                    provider: combo.provider.clone(),
                    model: combo.model.clone(),
                });
            }
            after.policy.insert(key, value);
            continue;
        }
        let matched = global
            .resolve(&combo.plugin_id, &combo.model, jiff::Timestamp::MIN)
            .map(|hit| (hit.model, ()));
        let old = combo.price_model.as_deref();
        let changed = match matched {
            Some((model, _)) => {
                let id = model.id.as_str();
                let key = (
                    combo.plugin_id.clone(),
                    combo.provider.clone(),
                    combo.model.clone(),
                );
                let contextual =
                    policy.context_digest(&combo.plugin_id, provider, &combo.model, model);
                let context_changed = before.policy.get(&key) != contextual.as_ref();
                if let Some(value) = contextual {
                    after.policy.insert(key, value);
                }
                context_changed
                    || old != Some(id)
                    || before.get(&combo.plugin_id, id) != after.get(&combo.plugin_id, id)
            }
            // 无现行模型时旧金额是快照，不把已消失的模型排进每轮重算。
            None => false,
        };
        if changed {
            affected.insert(RepriceGroup {
                plugin_id: combo.plugin_id.clone(),
                provider: combo.provider.clone(),
                model: combo.model.clone(),
            });
        }
    }
    affected.into_iter().collect()
}

fn wait_for_signal(
    signals: &Receiver<ChangeSignal>,
    expected: impl Fn(&ChangeSignal) -> bool,
    other_signals: &mut Vec<ChangeSignal>,
) -> Result<(), PricingSyncError> {
    loop {
        let Ok(signal) = signals.recv() else {
            return Err(PricingSyncError::WriterClosed);
        };
        if expected(&signal) {
            return Ok(());
        }
        other_signals.push(signal);
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn later_plugin_supplies_the_real_lower_rules_for_a_default_override() {
        let raw = r#"{"models":[{"id":"acorn","name":"Acorn","provider":"fiction","currency":"USD",
          "basis":"prompt_total","source_url":"https://example.com/prices","checked":"2026-01-01",
          "prices":[{"from":"2026-01-01","input":"2","output":"3"}]}]}"#;
        let overrides = pricing::parse_overrides(raw).unwrap();
        let plugin = parse_price_table(&raw.replace(
            r#""name":"Acorn""#,
            r#""name":"Acorn","match":["acorn-beta"]"#,
        ))
        .unwrap();
        let mut lower = PriceTable { models: vec![] };
        let empty = lower.clone();
        append_plugin_prices(&mut lower, &empty, "first", &BTreeMap::new()).unwrap();
        assert!(lower.models.is_empty());
        append_plugin_prices(&mut lower, &plugin, "next", &BTreeMap::new()).unwrap();
        let next = merge_overrides(&lower, &overrides).unwrap();
        assert!(!lower.models[0].default_match);
        assert_eq!(next.models[0].matches, ["acorn-beta"]);
        assert_eq!(next.models[0].normalized_matches, ["acorn-beta"]);
        let matcher = PriceMatcher::new(Arc::new(next));
        assert_eq!(
            matcher.find(None, "gateway/ACORN_BETA").unwrap().0.id,
            "acorn"
        );
    }

    #[test]
    fn startup_and_refresh_resolve_complete_plugin_layer_before_overrides_and_links() {
        let dir = crate::logging::tests::TempDir::new();
        let db = dir.path().join("usage.db");
        let conn = store::open(&db).unwrap();
        let empty = PriceTable { models: vec![] };
        let row = |id: &str, aliases: &[&str], input: &str| serde_json::json!({"id":id,"name":id,"match":aliases,"provider":"fictional","currency":"USD","basis":"input_only","source_url":"https://example.com/prices","checked":"2026-01-01","prices":[{"from":"2026-01-01","input":input,"output":"2"}]});
        let quoted = serde_json::json!({"models":[row("cedar", &["cedar-alias"],"1"), row("fir", &["shared","fir-only"],"1")]});
        let manifest = format!(
            "[plugin]\napi_version=1\nid='fixture'\nname='Fixture'\nversion='1.0.0'\nkind='agent'\nprices_json='''{quoted}'''\n"
        );
        let manifests = [("fixture", manifest.as_str())];
        let mut cedar = row("cedar", &[], "9");
        cedar.as_object_mut().unwrap().remove("match");
        let data = pricing::OverrideData::parse(&serde_json::json!({"models":[cedar,row("custom",&["shared","cedar"],"4")],"links":[{"model":"follow-cedar","target":"cedar"}]}).to_string()).unwrap();
        data.save_checked(&overrides_path(dir.path()), None)
            .unwrap();
        for initial in [true, false] {
            let prepared = prepare_pricing(
                dir.path(),
                &db,
                &PricingSources {
                    builtin: &empty,
                    manifests: &manifests,
                    reprice_history: !initial,
                    peak_pricing: Some(true),
                },
            )
            .unwrap();
            assert!(prepared.plugin_price_errors.is_empty());
            assert!(prepared.override_error.is_none());
            assert_eq!(prepared.data.as_ref(), Some(&data));
            for (name, id, input) in [
                ("cedar", "custom", 4_000_000),
                ("cedar-alias", "cedar", 9_000_000),
                ("follow-cedar", "cedar", 9_000_000),
                ("shared", "custom", 4_000_000),
                ("fir-only", "fir", 1_000_000),
            ] {
                let hit = prepared
                    .global
                    .resolve("fixture", name, jiff::Timestamp::MIN)
                    .unwrap();
                assert_eq!(hit.model.id, id);
                assert_eq!(hit.model.groups[0].tiers[0].input, Some(input));
            }
        }

        // 真实的注册表读取错误发生在成功快照之后。初始构造与后续刷新都不得
        // 依据残缺下层推断默认覆盖，尤其不能向已有写线程发送任何换价请求。
        conn.execute_batch("DROP TABLE plugins").unwrap();
        for reprice_history in [false, true] {
            let sources = PricingSources {
                builtin: &empty,
                manifests: &manifests,
                reprice_history,
                peak_pricing: Some(true),
            };
            assert!(matches!(
                prepare_pricing(dir.path(), &db, &sources),
                Err(PricingSyncError::Usage(_))
            ));
            let (writer, requests) = crossbeam_channel::unbounded();
            let (changes, signals) = crossbeam_channel::unbounded();
            drop(changes); // 错误路径绝不等待写线程确认；旧实现也能及时返回以暴露误发送。
            let result = sync_pricing_with_manifests(
                dir.path(),
                &db,
                sources,
                &writer,
                &signals,
                32,
                |_, _| panic!("读取注册表失败不能开始换价"),
            );
            assert!(matches!(result, Err(PricingSyncError::Usage(_))));
            assert!(requests.is_empty(), "读取失败不能替换当前计价器");
        }
    }

    #[test]
    fn pricing_sync_policy_only_reprices_affected_combos_and_survives_restart() {
        let table = pricing::parse_price_table(
            r#"{ "models":[{
            "id":"m","name":"M","provider":"vendor","match":["m"],"currency":"USD",
            "basis":"prompt_total","source_url":"https://example.com/prices","checked":"2026-11-01",
            "prices":[{"from":"2026-11-01","input":"3","output":"9"}]
        }]}"#,
        )
        .unwrap();
        let matcher = PriceMatcher::new(Arc::new(table.clone()));
        let combos: Vec<_> = [("p", "vendor"), ("other", "vendor"), ("p", "other")]
            .into_iter()
            .map(|(p, v)| PricingCombo {
                plugin_id: p.into(),
                provider: Some(v.into()),
                model: "m".into(),
                price_model: Some("m".into()),
                requests: 1,
            })
            .collect();
        let mut policy = PricingPolicy::default();
        let rule = pricing::PluginSchedule {
            models: vec!["m".into()],
            provider: Some("vendor".into()),
            flat: None,
            utc_offset_minutes: Some(480),
            peak: Some(vec![pricing::PeakWindow {
                days: vec![1],
                start: "09:00".into(),
                end: "14:00".into(),
            }]),
            holidays: None,
            off_peak_percent: Some(50),
        };
        let base = || PriceDigests::new(&table);
        let mut before = base();
        policy.plugin_rules.insert("p".into(), vec![rule]);
        let fixture = |p: &PricingPolicy, before: &mut PriceDigests| {
            let mut after = base();
            let changes = plan_scoped_reprice(&matcher, before, &mut after, &combos, p);
            *before = PriceDigests::load(after.store().unwrap()).unwrap();
            changes
        };
        let expected = vec![RepriceGroup {
            plugin_id: "p".into(),
            provider: Some("vendor".into()),
            model: "m".into(),
        }];
        assert_eq!(fixture(&policy, &mut before), expected);
        assert!(fixture(&policy, &mut before).is_empty());
        policy.peak_pricing = false;
        assert_eq!(fixture(&policy, &mut before), expected);
        assert!(fixture(&policy, &mut before).is_empty());
        policy.peak_pricing = true;
        assert_eq!(fixture(&policy, &mut before), expected);
        assert!(fixture(&policy, &mut before).is_empty());
    }
}
