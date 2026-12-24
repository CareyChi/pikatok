//! 账本视图的后台只读查询与元数据加载（ui.md §4.3；dev-ui.md U23）。
//!
//! 所有数据库打开、只读查询、插件清单与价格表读取都在后台线程完成，不阻塞界面线程。

use std::{collections::BTreeMap, path::Path, sync::Arc};

use jiff::tz::TimeZone;
use pricing::{PriceMatcher, PriceTable, PricingPolicy};
use store::{
    LedgerCursor, LedgerFilter, LedgerPage, LedgerStatusFilter, StoreError, UsageDimension,
    UsageGroup, UsageRange, open_read_only, query_first_usage_day, query_ledger_page,
    query_overview, query_usage_groups,
};

use super::{format::GroupExpandTarget, metadata_cache::MetadataSlot};
use crate::bridge::main_window::{plugin_meta::PluginMetas, range_model::RangeSnapshot};
use crate::{
    pricing_sync::{
        append_plugin_prices, load_builtin, load_layers_with_links, parse_embedded_prices,
        pricing_policy,
    },
    resources::builtin_plugins,
    usage::{UsageError, load_plugin_registry},
};

/// 展开组的明细每页条数：键集分页按需加载，避免整表载入。
pub const DETAIL_PAGE_SIZE: usize = 200;

/// 表与索引共用同一份定价数据，每份快照中各构建一次。
pub struct IndexedPrices {
    pub table: Arc<PriceTable>,
    pub matcher: PriceMatcher,
}

impl IndexedPrices {
    fn new(table: Arc<PriceTable>) -> Self {
        Self {
            matcher: PriceMatcher::new(Arc::clone(&table)),
            table,
        }
    }
}

pub struct EffectivePricing {
    pub global: IndexedPrices,
    scoped: BTreeMap<String, IndexedPrices>,
    pub policy: PricingPolicy,
}

impl EffectivePricing {
    /// 与写账计价器相同：先查请求所属插件的表，未命中时再查全局表。
    pub fn for_row(&self, row: &store::LedgerRow) -> &IndexedPrices {
        self.for_identity(&row.plugin_id, row.provider.as_deref(), &row.model)
    }

    fn for_identity(&self, plugin: &str, provider: Option<&str>, model: &str) -> &IndexedPrices {
        self.scoped
            .get(plugin)
            .filter(|prices| prices.matcher.find(provider, model).is_some())
            .unwrap_or(&self.global)
    }
}

impl super::format::GroupPricing for EffectivePricing {
    fn matcher_for(&self, id: &store::ModelIdentity) -> &PriceMatcher {
        &self
            .for_identity(&id.plugin_id, id.provider.as_deref(), &id.model)
            .matcher
    }
}

pub(super) type SharedMetadata = (Arc<EffectivePricing>, Arc<PluginMetas>);

#[derive(Clone, Copy)]
pub struct LedgerSource<'a> {
    pub db_path: &'a Path,
    pub data_dir: &'a Path,
    pub peak_pricing: bool,
    pub(super) metadata_slot: &'a MetadataSlot<SharedMetadata>,
}

impl LedgerSource<'_> {
    fn metadata(&self) -> Result<SharedMetadata, UsageError> {
        self.metadata_slot.get_or_load(|| {
            let (prices, plugins) = self.read_metadata()?;
            Ok((Arc::new(prices), Arc::new(plugins)))
        })
    }

    fn read_metadata(&self) -> Result<(EffectivePricing, PluginMetas), UsageError> {
        let source = load_builtin(self.data_dir);
        let (plugins, _) = load_plugin_registry(
            self.db_path,
            builtin_plugins(),
            &self.data_dir.join("plugins"),
        )?;
        let (table, overrides, _) = load_layers_with_links(self.data_dir, &source.table);
        let (mut prices, metas) = EffectivePricing::with_plugins(
            &source.table,
            table,
            overrides.as_ref().map(|d| &d.prices),
            &plugins,
            self.peak_pricing,
        );
        if let Some(data) = overrides {
            prices.global.matcher = prices
                .global
                .matcher
                .with_links(&data)
                .expect("validated links");
        }
        Ok((prices, metas))
    }
}

impl EffectivePricing {
    fn with_plugins(
        _source: &PriceTable,
        table: Arc<PriceTable>,
        overrides: Option<&PriceTable>,
        plugins: &[plugin::LoadedPlugin],
        peak_pricing: bool,
    ) -> (Self, PluginMetas) {
        let mut metas = PluginMetas::default();
        let scoped = BTreeMap::new();
        let mut table = table;
        let mut ordered: Vec<_> = plugins.iter().collect();
        ordered.sort_by_key(|p| &p.id);
        let owners = crate::pricing_sync::plugin_price_owners(
            ordered
                .iter()
                .filter(|p| p.authorized())
                .filter_map(|p| p.manifest.as_ref()),
        );
        for plugin in ordered {
            let Some(manifest) = &plugin.manifest else {
                continue;
            };
            metas.insert_manifest(&plugin.id, manifest);
            if plugin.authorized()
                && let Some(raw) = &manifest.plugin.prices_json
                && let Ok(merged) =
                    parse_embedded_prices(&plugin.source, raw).and_then(|embedded| {
                        append_plugin_prices(&table, overrides, &embedded, &plugin.id, &owners)
                    })
            {
                table = Arc::new(merged);
            }
        }
        let policy = pricing_policy(
            peak_pricing,
            plugins
                .iter()
                .filter(|p| p.authorized())
                .filter_map(|p| p.manifest.as_ref()),
        );
        let mut global = IndexedPrices::new(table);
        for (id, rules) in crate::price_sources::model_maps(plugins) {
            global
                .matcher
                .add_maps(&id, &rules)
                .expect("validated model_map");
        }
        (
            Self {
                global,
                scoped,
                policy,
            },
            metas,
        )
    }
}

/// 汇总查询结果包。
pub struct GroupsLoadResult {
    /// 本次汇总按它读取；展开组的明细沿用同一范围。
    pub range: UsageRange,
    pub groups: Vec<UsageGroup>,
    pub unpriced_total: u64,
    pub hidden_columns: (bool, bool),
    pub plugin_metas: Arc<PluginMetas>,
    pub pricing: Arc<EffectivePricing>,
}

/// 单个客户端才收窄列；整型比较保留恰好 5% 的列。
fn hidden_columns(plugin: Option<&str>, input: u64, write_5m: u64, write_1h: u64) -> (bool, bool) {
    if plugin.is_none() {
        return (false, false);
    }
    let input = u128::from(input);
    let write = u128::from(write_5m) + u128::from(write_1h);
    let total = input + write;
    (20 * input < total, 20 * write < total)
}

fn load_hidden_columns(
    conn: &store::Connection,
    range: UsageRange,
    plugin: Option<&str>,
) -> Result<(bool, bool), StoreError> {
    let Some(id) = plugin else {
        return Ok((false, false));
    };
    let t = query_overview(conn, range, Some(id))?.totals.tokens;
    Ok(hidden_columns(
        plugin,
        t.input,
        t.cache_write_5m,
        t.cache_write_1h,
    ))
}

/// 构造展开组明细所用的 `store::LedgerFilter`。
pub fn build_detail_filter(
    range: UsageRange,
    tz: &TimeZone,
    context_plugin: Option<String>,
    target: &GroupExpandTarget,
    status: LedgerStatusFilter,
) -> Result<LedgerFilter, StoreError> {
    let (start, end) = range.bounds(tz)?;
    let mut filter = LedgerFilter {
        start: Some(start),
        end: Some(end),
        plugin_id: context_plugin,
        status,
        ..LedgerFilter::default()
    };
    match target {
        GroupExpandTarget::Models(models) => {
            filter.model_identities = Some(models.clone());
        }
        GroupExpandTarget::Project(project_id) => {
            filter.project_id = Some(*project_id);
        }
        GroupExpandTarget::Session(plugin, session) => {
            if let Some(plugin) = plugin {
                filter.plugin_id = Some(plugin.clone());
            }
            filter.session_value = Some(session.clone());
        }
    }
    Ok(filter)
}

/// 后台执行汇总查询：读取当前维度汇总、插件元信息与生效价格表。
pub fn load_groups(
    source: LedgerSource<'_>,
    dimension: UsageDimension,
    selection: RangeSnapshot,
    tz: &TimeZone,
    plugin_id: Option<&str>,
    status: LedgerStatusFilter,
) -> Result<GroupsLoadResult, UsageError> {
    let conn = open_read_only(source.db_path)?;
    let tx = conn.unchecked_transaction().map_err(StoreError::from)?;
    let range = selection.resolve(|| query_first_usage_day(&tx))?.range;
    let groups = query_usage_groups(&tx, dimension, range, tz, plugin_id, status)?;
    let hidden_columns = load_hidden_columns(&tx, range, plugin_id)?;
    tx.commit().map_err(StoreError::from)?;
    let unpriced_total = groups.iter().map(|group| group.unpriced_requests).sum();
    let (pricing, plugin_metas) = source.metadata()?;
    Ok(GroupsLoadResult {
        range,
        groups,
        unpriced_total,
        hidden_columns,
        plugin_metas,
        pricing,
    })
}

/// 后台加载明细页（键集分页，走 `usage_events` 对应索引）：展开组与“请求”维度共用。
/// `limit` 为一页 [`DETAIL_PAGE_SIZE`]；原地刷新时为已加载的条数。
pub fn load_group_details(
    db_path: &Path,
    filter: &LedgerFilter,
    cursor: Option<LedgerCursor>,
    limit: usize,
) -> Result<LedgerPage, StoreError> {
    let conn = open_read_only(db_path)?;
    query_ledger_page(&conn, filter, cursor, limit)
}

/// “请求”维度的范围、元信息与一页请求（ui.md §4.3）。
pub struct RequestsLoadResult {
    pub range: UsageRange,
    pub page: LedgerPage,
    pub unpriced_total: u64,
    pub hidden_columns: (bool, bool),
    pub plugin_metas: Arc<PluginMetas>,
    pub pricing: Arc<EffectivePricing>,
}

/// 构造“请求”维度的 `store::LedgerFilter`：只按范围、客户端与状态筛选，不限模型与项目。
pub fn build_request_filter(
    range: UsageRange,
    tz: &TimeZone,
    context_plugin: Option<String>,
    status: LedgerStatusFilter,
) -> Result<LedgerFilter, StoreError> {
    let (start, end) = range.bounds(tz)?;
    Ok(LedgerFilter {
        start: Some(start),
        end: Some(end),
        plugin_id: context_plugin,
        status,
        ..LedgerFilter::default()
    })
}

/// 后台读取“请求”维度的范围、元信息与前 `limit` 条请求（按时间从新到旧）。
pub fn load_requests(
    source: LedgerSource<'_>,
    selection: RangeSnapshot,
    tz: &TimeZone,
    plugin_id: Option<&str>,
    status: LedgerStatusFilter,
    limit: usize,
) -> Result<RequestsLoadResult, UsageError> {
    let conn = open_read_only(source.db_path)?;
    let tx = conn.unchecked_transaction().map_err(StoreError::from)?;
    let range = selection.resolve(|| query_first_usage_day(&tx))?.range;
    let filter = build_request_filter(range, tz, plugin_id.map(str::to_owned), status)?;
    let page = query_ledger_page(&tx, &filter, None, limit)?;
    // 工具行的未计价提示按范围内的未计价请求数计；状态筛选为“未计价”时提示不显示
    let summary = query_overview(&tx, range, plugin_id)?;
    let t = summary.totals.tokens;
    let hidden_columns = hidden_columns(plugin_id, t.input, t.cache_write_5m, t.cache_write_1h);
    let unpriced_total = summary.unpriced_requests;
    tx.commit().map_err(StoreError::from)?;
    let (pricing, plugin_metas) = source.metadata()?;
    Ok(RequestsLoadResult {
        range,
        page,
        unpriced_total,
        hidden_columns,
        plugin_metas,
        pricing,
    })
}

#[cfg(test)]
mod column_tests {
    use super::hidden_columns;
    #[test]
    fn single_plugin_hides_only_strictly_under_five_percent() {
        let id = Some("fictional");
        for (input, short, long, expected) in [
            (4, 95, 1, (true, false)),
            (5, 94, 1, (false, false)),
            (96, 3, 1, (false, true)),
            (95, 3, 2, (false, false)),
            (0, 0, 0, (false, false)),
            (u64::MAX, u64::MAX, u64::MAX, (false, false)),
        ] {
            assert_eq!(hidden_columns(id, input, short, long), expected);
            assert_eq!(hidden_columns(None, input, short, long), (false, false));
        }
    }
}

#[cfg(test)]
#[path = "query_price_tests.rs"]
mod price_tests;

#[cfg(test)]
#[path = "query_scoped_groups_tests.rs"]
mod scoped_group_tests;
