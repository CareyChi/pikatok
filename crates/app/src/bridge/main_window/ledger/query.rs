//! 账本视图的后台只读查询与元数据加载（dev-ui.md U06）。
//!
//! 所有数据库打开、只读查询、插件清单与价格表读取都在后台线程完成，不阻塞界面线程。

use std::{path::Path, sync::Arc};

use jiff::tz::TimeZone;
use pricing::{
    OVERRIDES_FILE, PriceMatcher, PriceTable, builtin_price_table, load_overrides, merge_overrides,
};
use store::{
    DateRange, LedgerCursor, LedgerFilter, MultipliedLedgerPage, MultipliedSessionPage,
    SessionCursor, StoreError, local_date_range_bounds, open_read_only,
    query_ledger_page_with_multiplier, query_overview, query_profile_attribution,
    query_sessions_page_with_multiplier,
};
use switch::Target;

use crate::bridge::main_window::plugin_meta::{PluginMetas, read_plugin_metas};

/// 请求表每页条数：键集分页按需加载，避免整表载入。
pub const REQUEST_PAGE_SIZE: usize = 200;

/// 会话列表每页条数。
pub const SESSION_PAGE_SIZE: usize = 100;

/// 会话展开后每页加载的子请求条数。
pub const SESSION_CHILDREN_PAGE_SIZE: usize = 100;

/// 账本筛选下拉所需的项目选项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectOption {
    /// `None` 表示“无项目”记录。
    pub project_id: Option<i64>,
    pub path: Option<String>,
}

/// 账本筛选下拉选项（来自当前时间范围的 `daily_rollup`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterOptions {
    pub plugins: Vec<String>,
    pub models: Vec<String>,
    pub projects: Vec<ProjectOption>,
}

/// 生效价格表及其匹配器（内置价格表与用户覆盖合并）。
#[derive(Clone)]
pub struct EffectivePricing {
    pub table: Arc<PriceTable>,
    pub matcher: Arc<PriceMatcher>,
}

impl EffectivePricing {
    /// 读取内置价格表并合并 `data_dir/pricing-overrides.toml`（若存在且有效）。
    pub fn load(data_dir: &Path) -> Self {
        let builtin = builtin_price_table().unwrap_or(PriceTable { models: Vec::new() });
        let overrides_path = data_dir.join(OVERRIDES_FILE);
        let table = match load_overrides(&overrides_path) {
            Ok(Some(overrides)) => merge_overrides(&builtin, &overrides).unwrap_or(builtin),
            Ok(None) | Err(_) => builtin,
        };
        let table = Arc::new(table);
        let matcher = Arc::new(PriceMatcher::new(Arc::clone(&table)));
        Self { table, matcher }
    }
}

/// 首屏或筛选变更时的一次性查询包。
pub struct InitialLoadResult {
    pub options: FilterOptions,
    pub plugin_metas: PluginMetas,
    pub pricing: EffectivePricing,
    pub data: InitialPageData,
}

pub enum InitialPageData {
    Requests(MultipliedLedgerPage),
    Sessions(MultipliedSessionPage),
}

/// 配置归属所需的（切换目标, 插件 id）对应（pricing.md §7）。
fn attribution_targets() -> [(&'static str, &'static str); Target::ALL.len()] {
    Target::ALL.map(|target| (target.as_str(), target.plugin_id()))
}

/// 将 `DateRange` 与筛选维度组装为 `store::LedgerFilter`。
pub fn build_store_filter(
    range: DateRange,
    tz: &TimeZone,
    plugin_id: Option<String>,
    model: Option<String>,
    project_id: Option<Option<i64>>,
    session: Option<String>,
    status: store::LedgerStatusFilter,
) -> Result<LedgerFilter, StoreError> {
    let (start, end) = local_date_range_bounds(range, tz)?;
    Ok(LedgerFilter {
        start: Some(start),
        end: Some(end),
        plugin_id,
        model,
        project_id,
        session,
        status,
    })
}

/// 后台执行初始加载：同时读取筛选选项（走 `daily_rollup` 主键范围扫描）、插件元信息、生效价格表与首页数据。
pub fn load_initial(
    db_path: &Path,
    data_dir: &Path,
    range: DateRange,
    tz: &TimeZone,
    filter: &LedgerFilter,
    by_sessions: bool,
) -> Result<InitialLoadResult, StoreError> {
    let conn = open_read_only(db_path)?;
    let overview = query_overview(&conn, range)?;
    let options = FilterOptions {
        plugins: overview
            .by_plugin
            .into_iter()
            .map(|item| item.plugin_id)
            .collect(),
        models: overview
            .by_model
            .into_iter()
            .map(|item| item.model)
            .collect(),
        projects: overview
            .by_project
            .into_iter()
            .map(|item| ProjectOption {
                project_id: item.project_id,
                path: item.path,
            })
            .collect(),
    };
    let attribution = query_profile_attribution(&conn, &attribution_targets())?;
    let data = if by_sessions {
        InitialPageData::Sessions(query_sessions_page_with_multiplier(
            &conn,
            filter,
            None,
            SESSION_PAGE_SIZE,
            &attribution,
        )?)
    } else {
        InitialPageData::Requests(query_ledger_page_with_multiplier(
            &conn,
            filter,
            None,
            REQUEST_PAGE_SIZE,
            &attribution,
        )?)
    };
    let plugin_metas = read_plugin_metas(data_dir).unwrap_or_default();
    let pricing = EffectivePricing::load(data_dir);
    let _ = tz;
    Ok(InitialLoadResult {
        options,
        plugin_metas,
        pricing,
        data,
    })
}

/// 后台加载下一页请求（键集分页，走 `usage_events` 对应索引）。
pub fn load_more_requests(
    db_path: &Path,
    filter: &LedgerFilter,
    cursor: LedgerCursor,
) -> Result<MultipliedLedgerPage, StoreError> {
    let conn = open_read_only(db_path)?;
    let attribution = query_profile_attribution(&conn, &attribution_targets())?;
    query_ledger_page_with_multiplier(&conn, filter, Some(cursor), REQUEST_PAGE_SIZE, &attribution)
}

/// 后台加载下一页会话（键集分页）。
pub fn load_more_sessions(
    db_path: &Path,
    filter: &LedgerFilter,
    cursor: &SessionCursor,
) -> Result<MultipliedSessionPage, StoreError> {
    let conn = open_read_only(db_path)?;
    let attribution = query_profile_attribution(&conn, &attribution_targets())?;
    query_sessions_page_with_multiplier(
        &conn,
        filter,
        Some(cursor),
        SESSION_PAGE_SIZE,
        &attribution,
    )
}

/// 后台加载指定会话下的请求页（走 `usage_events_session_ts` 索引）。
pub fn load_session_children(
    db_path: &Path,
    filter: &LedgerFilter,
    cursor: Option<LedgerCursor>,
) -> Result<MultipliedLedgerPage, StoreError> {
    let conn = open_read_only(db_path)?;
    let attribution = query_profile_attribution(&conn, &attribution_targets())?;
    query_ledger_page_with_multiplier(
        &conn,
        filter,
        cursor,
        SESSION_CHILDREN_PAGE_SIZE,
        &attribution,
    )
}
