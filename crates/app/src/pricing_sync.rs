//! 价格覆盖文件加载与换价重算编排，供启动比对与覆盖文件变更共用。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use crossbeam_channel::{Receiver, Sender};
use model::WriteRequest;
use pricing::{
    BuiltinLayer, OVERRIDES_FILE, PriceError, PriceMatcher, PriceTable, RequestCombo, UPDATE_FILE,
    load_builtin_layer, load_overrides, make_pricer_with_plugin_prices, merge_overrides,
    parse_price_table, plan_reprice, table_digests,
};
use store::{ChangeSignal, StoreError, open_read_only, query_pricing_combos, query_pricing_state};

use crate::{
    resources::{builtin_plugins, builtin_prices},
    usage::{UsageError, load_plugin_registry},
};

const PLUGIN_PRICES_KEY: &str = "\0plugin-prices";

/// 每次 `WriteRequest::Reprice` 携带的默认 `(provider, model)` 组合数上限。
pub const DEFAULT_REPRICE_BATCH_SIZE: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum PricingSyncError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Usage(#[from] UsageError),
    #[error("插件价格摘要无效：{0}")]
    PluginDigests(#[from] serde_json::Error),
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
    /// 本次经写线程重算的 `(provider, model)` 组合。
    pub repriced_groups: Vec<(Option<String>, String)>,
    /// 本次发出的 `WriteRequest::Reprice` 批次数（含仅更新 `pricing_state` 的空组合批次）。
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
    let path = overrides_path(data_dir);
    let overrides = match load_overrides(&path) {
        Ok(Some(table)) => table,
        Ok(None) => return (Arc::new(builtin.clone()), None),
        Err(error) => return (Arc::new(builtin.clone()), Some(error)),
    };
    match merge_overrides(builtin, &overrides) {
        Ok(merged) => (Arc::new(merged), None),
        Err(error) => (Arc::new(builtin.clone()), Some(error)),
    }
}

/// 读取数据目录对应的内置层：内置价格表叠加价格更新文件（pricing.md §8.1）。
pub fn load_builtin(data_dir: &Path) -> BuiltinLayer {
    load_builtin_layer(builtin_prices(), data_dir.join(UPDATE_FILE))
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
    sync_pricing_with_progress(data_dir, db_path, writer_tx, signals, |_, _| {})
}

/// 使用内置层同步，并在计划生成及各批确认后报告批次进度。
pub fn sync_pricing_with_progress(
    data_dir: &Path,
    db_path: &Path,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
    progress: impl FnMut(u64, u64),
) -> Result<PricingSyncReport, PricingSyncError> {
    let builtin = load_builtin(data_dir);
    let mut report = sync_pricing_with_manifests(
        data_dir,
        db_path,
        PricingSources {
            builtin: &builtin.table,
            manifests: builtin_plugins(),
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
    let (table, override_error) = load_effective_table_with_builtin(data_dir, sources.builtin);
    let registry = load_plugin_registry(db_path, sources.manifests, &data_dir.join("plugins"));
    let mut plugin_prices = BTreeMap::new();
    let mut plugin_price_errors = Vec::new();
    if let Ok((plugins, _)) = &registry {
        for plugin in plugins {
            if !plugin.authorized() {
                continue;
            }
            if let Some(json) = plugin
                .manifest
                .as_ref()
                .and_then(|manifest| manifest.plugin.prices_json.as_deref())
            {
                match parse_price_table(json) {
                    Ok(prices) => {
                        plugin_prices.insert(plugin.id.clone(), Arc::new(prices));
                    }
                    Err(error) => plugin_price_errors.push((plugin.id.clone(), error)),
                }
            }
        }
    }
    let plugin_digests: BTreeMap<_, _> = plugin_prices
        .iter()
        .map(|(id, prices)| (id.clone(), table_digests(prices)))
        .collect();
    let matchers: BTreeMap<_, _> = plugin_prices
        .iter()
        .map(|(id, prices)| (id.clone(), PriceMatcher::new(Arc::clone(prices))))
        .collect();
    let pricer = make_pricer_with_plugin_prices(Arc::clone(&table), plugin_prices);

    let mut other_signals = Vec::new();
    writer_tx
        .send(WriteRequest::SetPricer(pricer))
        .map_err(|_| PricingSyncError::WriterClosed)?;
    wait_for_signal(
        signals,
        |signal| matches!(signal, ChangeSignal::PricerApplied),
        &mut other_signals,
    )?;
    // 无法核验当前清单时，新写入只用全局价；不对已有金额执行重算。
    registry?;
    let (mut stored_digests, combos) = {
        let reader = open_read_only(db_path)?;
        (
            query_pricing_state(&reader)?,
            query_pricing_combos(&reader)?,
        )
    };
    let stored_plugin_digests: BTreeMap<String, BTreeMap<String, String>> = stored_digests
        .remove(PLUGIN_PRICES_KEY)
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default();
    let request_combos: Vec<_> = combos
        .iter()
        .filter(|combo| {
            !matchers.get(&combo.plugin_id).is_some_and(|matcher| {
                matcher
                    .find(combo.provider.as_deref(), &combo.model)
                    .is_some()
            })
        })
        .map(|combo| RequestCombo {
            provider: combo.provider.clone(),
            model: combo.model.clone(),
            price_model: combo.price_model.clone(),
        })
        .collect();

    let mut plan = plan_reprice(&table, &stored_digests, &request_combos);
    if !plan.state_changed && !plan.groups.is_empty() {
        // 历史快照可能保留已消失的模型，同一份表不应在每次启动时强制重算这些记录。
        let matcher = PriceMatcher::new(Arc::clone(&table));
        plan.groups
            .retain(|(provider, model)| matcher.find(provider.as_deref(), model).is_some());
    }

    if stored_plugin_digests != plugin_digests {
        let mut groups: BTreeSet<_> = plan.groups.into_iter().collect();
        for combo in &combos {
            if stored_plugin_digests.get(&combo.plugin_id) != plugin_digests.get(&combo.plugin_id) {
                groups.insert((combo.provider.clone(), combo.model.clone()));
            }
        }
        plan.groups = groups.into_iter().collect();
        plan.state_changed = true;
    }
    if !plugin_digests.is_empty() {
        plan.digests.insert(
            PLUGIN_PRICES_KEY.to_owned(),
            serde_json::to_string(&plugin_digests)?,
        );
    }
    if plan.is_empty() {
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

    let requests = plan.to_requests(batch_size);
    let batches = requests.len();
    progress(0, batches as u64);
    for (index, request) in requests.into_iter().enumerate() {
        writer_tx
            .send(request)
            .map_err(|_| PricingSyncError::WriterClosed)?;
        wait_for_signal(
            signals,
            |signal| matches!(signal, ChangeSignal::Repriced),
            &mut other_signals,
        )?;
        progress((index + 1) as u64, batches as u64);
    }

    Ok(PricingSyncReport {
        table,
        override_error,
        update_error: None,
        plugin_price_errors,
        repriced_groups: plan.groups,
        batches,
        other_signals,
    })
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
