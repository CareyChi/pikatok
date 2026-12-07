//! 价格覆盖文件加载与换价重算编排，供启动比对与覆盖文件变更共用。

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crossbeam_channel::{Receiver, Sender};
use model::WriteRequest;
use pricing::{
    OVERRIDES_FILE, PriceError, PriceTable, RequestCombo, builtin_price_table, load_overrides,
    make_pricer, merge_overrides, plan_reprice,
};
use store::{ChangeSignal, StoreError, open_read_only, query_pricing_combos, query_pricing_state};

/// 每次 `WriteRequest::Reprice` 携带的默认 `(provider, model)` 组合数上限。
pub const DEFAULT_REPRICE_BATCH_SIZE: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum PricingSyncError {
    #[error("加载内置价格表失败: {0}")]
    Builtin(#[source] PriceError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("写线程已关闭")]
    WriterClosed,
}

/// 一次价格同步（换价与按需重算）的完成结果。
#[derive(Debug)]
pub struct PricingSyncReport {
    /// 生效的价格表（合并后的结果；覆盖文件失效时回退为内置表）。
    pub table: Arc<PriceTable>,
    /// 覆盖文件读取、解析或与内置表合并失败时的错误；`None` 表示无覆盖文件或覆盖已生效。
    pub override_error: Option<PriceError>,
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

/// 读取内置价格表并与数据目录下的用户覆盖文件合并。
pub fn load_effective_table(
    data_dir: &Path,
) -> Result<(Arc<PriceTable>, Option<PriceError>), PricingSyncError> {
    let builtin = builtin_price_table().map_err(PricingSyncError::Builtin)?;
    Ok(load_effective_table_with_builtin(data_dir, &builtin))
}

/// 启动时比对与覆盖文件变更共用的价格同步入口（使用编译进程序的内置价格表）。
pub fn sync_pricing(
    data_dir: &Path,
    db_path: &Path,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
) -> Result<PricingSyncReport, PricingSyncError> {
    sync_pricing_with_progress(data_dir, db_path, writer_tx, signals, |_, _| {})
}

/// 使用内置价格表同步，并在计划生成及各批确认后报告批次进度。
pub fn sync_pricing_with_progress(
    data_dir: &Path,
    db_path: &Path,
    writer_tx: &Sender<WriteRequest>,
    signals: &Receiver<ChangeSignal>,
    progress: impl FnMut(u64, u64),
) -> Result<PricingSyncReport, PricingSyncError> {
    let builtin = builtin_price_table().map_err(PricingSyncError::Builtin)?;
    sync_pricing_with_builtin_and_progress(
        data_dir,
        db_path,
        &builtin,
        writer_tx,
        signals,
        DEFAULT_REPRICE_BATCH_SIZE,
        progress,
    )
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
    mut progress: impl FnMut(u64, u64),
) -> Result<PricingSyncReport, PricingSyncError> {
    let (table, override_error) = load_effective_table_with_builtin(data_dir, builtin);
    let pricer = make_pricer(Arc::clone(&table));

    let mut other_signals = Vec::new();
    writer_tx
        .send(WriteRequest::SetPricer(pricer))
        .map_err(|_| PricingSyncError::WriterClosed)?;
    wait_for_signal(
        signals,
        |signal| matches!(signal, ChangeSignal::PricerApplied),
        &mut other_signals,
    )?;

    let (stored_digests, request_combos) = {
        let reader = open_read_only(db_path)?;
        let stored_digests = query_pricing_state(&reader)?;
        let combos = query_pricing_combos(&reader)?;
        let request_combos = combos
            .into_iter()
            .map(|combo| RequestCombo {
                provider: combo.provider,
                model: combo.model,
                price_model: combo.price_model,
            })
            .collect::<Vec<_>>();
        (stored_digests, request_combos)
    };

    let plan = plan_reprice(&table, &stored_digests, &request_combos);
    if plan.is_empty() {
        progress(0, 0);
        return Ok(PricingSyncReport {
            table,
            override_error,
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
