//! 汇总与明细表的数据接入（ui.md §4.3、§4.8；dev-ui.md U23）。
//!
//! 页面可见时收到 `activate` 后在后台线程执行只读汇总查询并回填；
//! 点击汇总行展开该组逐条请求（同时只展开一组），明细使用键集分页按需加载。
//! “请求”维度不分组：每次请求一行，按时间从新到旧，键集分页按需加载。
//! 范围、软件、维度或状态变化时整表重读，表格回到顶部且延伸量保持；数据变更时原地刷新，保留展开组、抽屉与滚动位置。

pub mod format;
mod metadata_cache;
pub mod query;
mod session;

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use jiff::tz::TimeZone;
use model::{Granularity, PricingStatus};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use store::{
    ChangeSignal, LedgerCursor, LedgerPage, LedgerRow, LedgerStatusFilter as StoreStatusFilter,
    ModelEffort, StoreError, UsageDimension, UsageRange,
};

use self::{
    format::{
        GroupExpandTarget, LedgerDimension, MergedUsageGroup, NO_COST_TEXT, build_converted_line,
        build_formula_with_policy, format_date, format_detail_tier, format_first_token_ms,
        format_group_cost, format_reported_cost, format_row_cost, format_speed, format_tier_badge,
        format_token_count, format_u64_commas, merge_and_sort_groups, plugin_color_index,
        pricing_status_phrase, service_tier_label, sort_merged_groups, summarize_model_efforts,
    },
    query::{
        DETAIL_PAGE_SIZE, EffectivePricing, GroupsLoadResult, LedgerSource, RequestsLoadResult,
        build_detail_filter, build_request_filter, load_group_details, load_groups, load_requests,
    },
};
use super::{
    money_conversion,
    plugin_meta::PluginMetas,
    range_model::RangeSelection,
    ui::{
        LedgerData, LedgerDetail, LedgerDimension as UiDimension, LedgerFormulaLine,
        LedgerRequestItem, LedgerStatusFilter as UiStatusFilter, MainWindow, Theme,
    },
    views::{Navigation, ViewContext, ViewModule},
};
use crate::{rates::ExchangeRates, settings::Currency, usage::UsageError};

/// 读取失败固定短语（ui.md §5）。
pub fn ledger_error_text() -> String {
    crate::tr!("读取失败")
}

/// 把在屏幕上仍有透明度的图层作为下次过渡的起点。短时间连续换三个插件也不丢旧层。
pub fn bind_row_icon_motion(window: &MainWindow) {
    use super::ui::LedgerIconLayer;

    window
        .global::<LedgerData>()
        .on_retarget_icon(|old, phase, id, badge| {
            let mut next: Vec<_> = old
                .iter()
                .filter_map(|mut layer| {
                    layer.start += (layer.end - layer.start) * phase;
                    layer.end = 0.;
                    (layer.start > 0.).then_some(layer)
                })
                .collect();
            if !id.is_empty() {
                if let Some(layer) = next.iter_mut().find(|layer| layer.id == id) {
                    layer.badge = badge;
                    layer.end = 1.;
                } else {
                    next.push(LedgerIconLayer {
                        id,
                        badge,
                        start: 0.,
                        end: 1.,
                    });
                }
            }
            ModelRc::new(VecModel::from(next))
        });
}

struct ExpandedGroup {
    key: String,
    target: GroupExpandTarget,
    rows: Vec<LedgerRow>,
    next_cursor: Option<LedgerCursor>,
    loading: bool,
    load_failed: bool,
}

/// “请求”维度的键集分页列表（ui.md §4.3）。
#[derive(Default)]
struct RequestList {
    rows: Vec<LedgerRow>,
    next_cursor: Option<LedgerCursor>,
    loading: bool,
    load_failed: bool,
}

type EffortCacheKey = (UsageRange, Option<String>, StoreStatusFilter);

/// 只记录视口内尚未到期的替换；刷新可沿用同槽原目标的切换意图，不能转交给换序后的行。
type PendingIconSlots = HashMap<usize, (f32, IconRowKey)>;
#[derive(PartialEq)]
struct IconRowKey(UiDimension, i32, SharedString, i32);

fn icon_row_key(row: &LedgerRequestItem) -> IconRowKey {
    IconRowKey(
        row.layout_dimension,
        row.row_kind,
        row.group_key.clone(),
        row.row_id,
    )
}

fn displayed_icon(row: &LedgerRequestItem) -> Option<(&str, &str)> {
    (!row.suppress_model_icon && !row.model_plugin_id.is_empty()).then_some((
        row.model_plugin_id.as_str(),
        row.model_plugin_badge.as_str(),
    ))
}

fn same_row_icon_update(old: &LedgerRequestItem, row: &LedgerRequestItem) -> bool {
    row.row_kind < 2
        && icon_row_key(old) == icon_row_key(row)
        && (old.icon_replacement || displayed_icon(old) != displayed_icon(row))
}

enum BgResponse {
    SessionMetadata {
        serial: u64,
        result: Result<session::Metadata, StoreError>,
    },
    Groups {
        generation: u64,
        plugin_id: Option<String>,
        result: Result<(GroupsLoadResult, Option<Vec<ModelEffort>>), UsageError>,
    },
    GroupDetails {
        generation: u64,
        group_key: String,
        append: bool,
        scan_refresh: bool,
        result: Result<LedgerPage, StoreError>,
    },
    /// “请求”维度的范围、元信息与重读后的前若干条请求。
    Requests {
        generation: u64,
        result: Result<RequestsLoadResult, UsageError>,
    },
    /// “请求”维度的下一页。
    RequestsPage {
        generation: u64,
        result: Result<LedgerPage, StoreError>,
    },
}

pub struct Ledger {
    pub context: ViewContext,
    active: bool,
    generation: u64,
    tz: TimeZone,

    /// 当前汇总读取时解析出的范围。
    range: UsageRange,

    // 当前维度与状态筛选
    dimension: LedgerDimension,
    filter_status: StoreStatusFilter,

    // 汇总与当前展开组（同时只展开一组）
    groups: Vec<MergedUsageGroup>,
    // 与当前汇总行同批返回的筛选；重排或重绘旧快照时不读取新的选择。
    groups_plugin_id: Option<String>,
    // 模型维度思考等级汇总缓存；数据未变且筛选未变时不重复查询
    model_efforts: Option<(EffortCacheKey, format::EffortIndex)>,
    efforts_dirty: bool,
    session: session::Session,
    unpriced_total: u64,
    expanded_group: Option<ExpandedGroup>,
    // “请求”维度的分页列表
    request_list: RequestList,
    // 本次读取是否来自定期扫描（数据变更）：只有扫描更新才标记新增行
    scan_refresh: bool,
    requests_by_id: HashMap<i64, LedgerRow>,
    selected_request_id: Option<i64>,

    // 元信息与价格表
    plugin_metas: Arc<PluginMetas>,
    pricing: Option<Arc<EffectivePricing>>,
    metadata_cache: metadata_cache::MetadataCache<query::SharedMetadata>,
    peak_pricing: bool,

    // Slint 扁平化列表模型句柄
    request_model: Rc<VecModel<LedgerRequestItem>>,

    switching: bool,
    wave_timers: RefCell<Vec<slint::Timer>>,
    pending_icon_slots: Rc<RefCell<PendingIconSlots>>,
    tint_holds: Rc<RefCell<HashMap<usize, slint::Timer>>>,
    money: (Currency, Option<ExchangeRates>),

    // 后台结果队列与在途线程句柄
    bg_queue: Arc<Mutex<VecDeque<BgResponse>>>,
    bg_threads: Vec<thread::JoinHandle<()>>,
}

impl Drop for Ledger {
    fn drop(&mut self) {
        for handle in self.bg_threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn hit_rate(tokens: &model::TokenCounts) -> String {
    let read = i128::from(tokens.cache_read);
    let total = i128::from(tokens.input)
        + read
        + i128::from(tokens.cache_write_5m)
        + i128::from(tokens.cache_write_1h);
    super::overview::share_text(read, total)
}

impl Ledger {
    /// 创建汇总与明细表模块并注册 `LedgerData` 与 `MainWindow` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        bind_row_icon_motion(window);
        let request_model = Rc::new(VecModel::<LedgerRequestItem>::default());

        let data = window.global::<LedgerData>();
        data.set_requests(ModelRc::from(request_model.clone()));
        let settings = Rc::clone(&context.settings);
        let current = settings.get();
        let money = money_conversion(&current.money);

        let ledger = Rc::new(RefCell::new(Self {
            context,
            active: false,
            generation: 0,
            tz: TimeZone::system(),
            range: UsageRange::default(),
            dimension: LedgerDimension::Model,
            filter_status: StoreStatusFilter::All,
            groups: Vec::new(),
            groups_plugin_id: None,
            model_efforts: None,
            efforts_dirty: true,
            session: session::Session::default(),
            unpriced_total: 0,
            expanded_group: None,
            request_list: RequestList::default(),
            scan_refresh: false,
            requests_by_id: HashMap::new(),
            selected_request_id: None,
            plugin_metas: Arc::default(),
            pricing: None,
            metadata_cache: Default::default(),
            peak_pricing: current.pricing.peak_pricing,
            request_model,
            switching: false,
            wave_timers: RefCell::new(Vec::new()),
            pending_icon_slots: Rc::default(),
            tint_holds: Rc::default(),
            money,
            bg_queue: Arc::new(Mutex::new(VecDeque::new())),
            bg_threads: Vec::new(),
        }));

        Self::wire_callbacks(window, &ledger);
        session::Session::attach(window, &ledger);

        // 设置广播也用于软件顺序、范围和主题；只有明细实际用到的值变化才重定目标。
        let weak = Rc::downgrade(&ledger);
        settings.on_change(move |settings| {
            if let Some(ledger) = weak.upgrade() {
                let mut ledger = ledger.borrow_mut();
                ledger.refresh_money(money_conversion(&settings.money));
                if ledger.peak_pricing != settings.pricing.peak_pricing {
                    ledger.peak_pricing = settings.pricing.peak_pricing;
                    ledger.metadata_cache.invalidation().mark();
                    if ledger.active {
                        ledger.refresh();
                    }
                }
            }
        });

        ledger
    }

    pub(super) fn metadata_marker(&self) -> impl Fn() + Send + use<> {
        let invalidation = self.metadata_cache.invalidation();
        move || invalidation.mark()
    }

    /// 在页面筛选/隐藏分流前接收写线程通知，只标脏，不读取数据库或插件文件。
    pub(super) fn metadata_invalidator(&self) -> impl FnMut(&ChangeSignal) + Send + use<> {
        let mark = self.metadata_marker();
        move |signal| {
            if matches!(
                signal,
                ChangeSignal::PluginChanged { .. }
                    | ChangeSignal::PricerApplied
                    | ChangeSignal::Repriced
            ) {
                mark();
            }
        }
    }

    fn wire_callbacks(window: &MainWindow, ledger: &Rc<RefCell<Self>>) {
        let data = window.global::<LedgerData>();

        let weak = Rc::downgrade(ledger);
        data.on_refresh_money(move || {
            if let Some(ledger) = weak.upgrade() {
                let mut ledger = ledger.borrow_mut();
                let money = money_conversion(&ledger.context.settings.get().money);
                ledger.refresh_money(money);
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_poll_results(move || {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().drain_bg_results();
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_dimension_changed(move |dim| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().on_dimension_changed(dim);
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_status_filter_changed(move |status| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().on_status_changed(status);
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_group_toggled(move |key| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().toggle_group(key.as_str());
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_load_more_requested(move || {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().spawn_load_more();
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_retry_requested(move || {
            if let Some(ledger) = weak.upgrade() {
                let mut ledger = ledger.borrow_mut();
                ledger.efforts_dirty = true;
                ledger.reload();
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_request_selected(move |row_id| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().request_selected(i64::from(row_id));
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_close_drawer(move || {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().selected_request_id = None;
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_add_price_for_selected(move || {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow().navigate_to_pricing_for_selected();
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_step_selected_row(move |delta| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().step_selected_row(delta);
            }
        });
    }

    fn refresh_money(&mut self, money: (Currency, Option<ExchangeRates>)) {
        let previous = std::mem::replace(&mut self.money, money);
        if previous == money || !self.active {
            return;
        }
        let (display, rates) = money;
        // 原始账单只有 USD/CNY；不因其他币种的报价或仅抓取时间变化而重排表格。
        let quotes = |r: ExchangeRates| (r.per_usd(Currency::Cny), r.per_usd(display));
        if (previous.0 != display || previous.1.map(quotes) != rates.map(quotes))
            && (!self.groups.is_empty() || !self.request_list.rows.is_empty())
        {
            sort_merged_groups(self.dimension, &mut self.groups, display, rates);
            self.rebuild_rows(true);
            if let Some(key) = self.session.key.as_ref()
                && let Some(index) = self.groups.iter().position(|g| &g.key == key)
            {
                self.select_session(index, true);
            }
        }
        // 抽屉的折合行还显示汇率取得时间。
        if let Some(id) = self.selected_request_id {
            self.open_detail(id);
        }
    }

    /// 丢弃旧查询状态，但保留当前屏幕快照直到新一代结果抵达。
    fn reload(&mut self) {
        self.groups.clear();
        self.unpriced_total = 0;
        self.expanded_group = None;
        self.request_list = RequestList::default();
        self.scan_refresh = false;
        self.requests_by_id.clear();
        self.close_detail_ui();
        self.cancel_wave();
        self.switching = true;

        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_loading(true);
            data.set_revealing(false);
            data.set_loading_more(false);
            data.set_has_more(false);
            data.set_load_more_failed(false);
            data.set_error_text(SharedString::new());
            data.set_unpriced_count(SharedString::new());
            data.set_dimension(to_ui_dimension(self.dimension));
            data.set_status_filter(to_ui_status(self.filter_status));
        }

        self.spawn_initial();
    }

    /// 按当前维度读取首屏：汇总维度读分组，“请求”维度读第一页请求。
    fn spawn_initial(&mut self) {
        match self.dimension {
            LedgerDimension::Model => self.spawn_groups(UsageDimension::Model),
            LedgerDimension::Project => self.spawn_groups(UsageDimension::Project),
            LedgerDimension::Session => self.spawn_groups(UsageDimension::Session),
            LedgerDimension::Request => self.spawn_requests(self.reload_limit()),
        }
    }

    /// “请求”维度重读的条数：不少于一页，且盖住保持中的滚动位置。
    fn reload_limit(&self) -> usize {
        let Some(win) = self.context.window.upgrade() else {
            return DETAIL_PAGE_SIZE;
        };
        let data = win.global::<LedgerData>();
        let row_height = Self::list_row_height(&win);
        let end = ((data.get_list_offset() + data.get_list_height()) / row_height).ceil() as usize;
        // 加载行进入可视区下方三行内即取下一页，多读几行使重读后不立刻触发。
        DETAIL_PAGE_SIZE.max(end + 4)
    }

    /// 数据变更后的重读：保留已加载的条数，并按新增行标记（ui.md §4.3）。
    fn refresh(&mut self) {
        self.scan_refresh = !self.switching;
        match self.dimension {
            LedgerDimension::Model => self.spawn_groups(UsageDimension::Model),
            LedgerDimension::Project => self.spawn_groups(UsageDimension::Project),
            LedgerDimension::Session => self.spawn_groups(UsageDimension::Session),
            LedgerDimension::Request => {
                let limit = self.request_list.rows.len().max(DETAIL_PAGE_SIZE);
                self.spawn_requests(limit);
            }
        }
    }

    /// 在后台读取汇总；此前发出的读取结果随代次作废。
    fn spawn_groups(&mut self, dimension: UsageDimension) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let peak_pricing = self.peak_pricing;
        let metadata_slot = self.metadata_cache.for_load();
        let selection = self.context.range_snapshot();
        let tz = self.tz.clone();
        let plugin_id = self.context.plugin();
        let status = self.filter_status;
        let cached_efforts_key = if self.efforts_dirty {
            None
        } else {
            self.model_efforts.as_ref().map(|(key, _)| key.clone())
        };
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();

        self.prune_finished_threads();
        let spawned = thread::Builder::new()
            .name("pikatok-ledger-groups".into())
            .spawn(move || {
                let result = (|| {
                    let loaded = load_groups(
                        LedgerSource {
                            db_path: &db_path,
                            data_dir: &data_dir,
                            peak_pricing,
                            metadata_slot: &metadata_slot,
                        },
                        dimension,
                        selection,
                        &tz,
                        plugin_id.as_deref(),
                        status,
                    )?;
                    let model_efforts = if dimension == UsageDimension::Model {
                        let key = (loaded.range, plugin_id.clone(), status);
                        if cached_efforts_key.as_ref() == Some(&key) {
                            None
                        } else {
                            let conn = store::open_read_only(&db_path)?;
                            let filter =
                                build_request_filter(loaded.range, &tz, plugin_id.clone(), status)?;
                            Some(store::query_model_efforts(&conn, &filter)?)
                        }
                    } else {
                        None
                    };
                    Ok((loaded, model_efforts))
                })();
                if let Ok(mut q) = queue.lock() {
                    q.push_back(BgResponse::Groups {
                        generation,
                        plugin_id,
                        result,
                    });
                }
                let _ = win_weak.upgrade_in_event_loop(|win| {
                    win.global::<LedgerData>().invoke_poll_results();
                });
            });
        match spawned {
            Ok(handle) => self.bg_threads.push(handle),
            Err(_) => self.fail_initial(),
        }
    }

    fn prune_finished_threads(&mut self) {
        self.bg_threads.retain(|h| !h.is_finished());
    }

    fn toggle_group(&mut self, key: &str) {
        if self.dimension == LedgerDimension::Session {
            if let Some(index) = self.groups.iter().position(|g| g.key == key) {
                self.select_session(index, false);
            }
            return;
        }
        if self
            .expanded_group
            .as_ref()
            .is_some_and(|exp| exp.key == key)
        {
            self.expanded_group = None;
            self.requests_by_id.clear();
            self.close_detail_ui();
            self.sync_paging_ui(false, false, false);
            self.rebuild_list_model();
            return;
        }

        let Some(group) = self.groups.iter().find(|g| g.key == key) else {
            return;
        };
        let target = group.target.clone();
        self.expanded_group = Some(ExpandedGroup {
            key: key.to_owned(),
            target: target.clone(),
            rows: Vec::new(),
            next_cursor: None,
            loading: true,
            load_failed: false,
        });
        self.requests_by_id.clear();
        self.close_detail_ui();
        self.sync_paging_ui(false, true, false);
        self.rebuild_list_model();
        self.spawn_group_details(key, &target, None, DETAIL_PAGE_SIZE, false);
    }

    fn spawn_load_more(&mut self) {
        if !self.active {
            return;
        }
        if self.dimension == LedgerDimension::Request {
            self.spawn_request_more();
            return;
        }
        let (group_key, target, cursor, limit) = {
            let Some(exp) = self.expanded_group.as_mut() else {
                return;
            };
            if exp.loading {
                return;
            }
            let (cursor, limit) = if let Some(cursor) = exp.next_cursor {
                (Some(cursor), DETAIL_PAGE_SIZE)
            } else if exp.load_failed {
                (None, exp.rows.len().max(DETAIL_PAGE_SIZE))
            } else {
                return;
            };
            exp.loading = true;
            exp.load_failed = false;
            (exp.key.clone(), exp.target.clone(), cursor, limit)
        };
        self.sync_paging_ui(cursor.is_some(), true, false);
        self.spawn_group_details(&group_key, &target, cursor, limit, false);
    }

    /// “请求”维度取下一页：有续页游标时取一页，失败后重试时按已加载条数重读。
    fn spawn_request_more(&mut self) {
        let (cursor, limit) = {
            let list = &mut self.request_list;
            if list.loading {
                return;
            }
            let (cursor, limit) = if let Some(cursor) = list.next_cursor {
                (Some(cursor), DETAIL_PAGE_SIZE)
            } else if list.load_failed {
                (None, list.rows.len().max(DETAIL_PAGE_SIZE))
            } else {
                return;
            };
            list.loading = true;
            list.load_failed = false;
            (cursor, limit)
        };
        self.sync_paging_ui(cursor.is_some(), true, false);
        self.spawn_request_page(cursor, limit);
    }

    fn spawn_group_details(
        &mut self,
        group_key: &str,
        target: &GroupExpandTarget,
        cursor: Option<LedgerCursor>,
        limit: usize,
        scan_refresh: bool,
    ) {
        let append = cursor.is_some();
        let Ok(filter) = build_detail_filter(
            self.range,
            &self.tz,
            self.context.plugin(),
            target,
            self.filter_status,
        ) else {
            self.mark_group_details_failed(group_key);
            return;
        };
        let generation = self.generation;
        let db_path = self.context.env.db_path.clone();
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();
        let response_key = group_key.to_string();

        self.prune_finished_threads();
        let spawned = thread::Builder::new()
            .name("pikatok-ledger-details".into())
            .spawn(move || {
                let result = load_group_details(&db_path, &filter, cursor, limit);
                if let Ok(mut q) = queue.lock() {
                    q.push_back(BgResponse::GroupDetails {
                        generation,
                        group_key: response_key,
                        append,
                        scan_refresh,
                        result,
                    });
                }
                let _ = win_weak.upgrade_in_event_loop(|win| {
                    win.global::<LedgerData>().invoke_poll_results();
                });
            });
        match spawned {
            Ok(handle) => self.bg_threads.push(handle),
            Err(_) => self.mark_group_details_failed(group_key),
        }
    }

    /// 在后台读取“请求”维度的范围、元信息与前 `limit` 条请求；此前发出的读取结果随代次作废。
    fn spawn_requests(&mut self, limit: usize) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.request_list.loading = true;
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let peak_pricing = self.peak_pricing;
        let metadata_slot = self.metadata_cache.for_load();
        let selection = self.context.range_snapshot();
        let tz = self.tz.clone();
        let plugin_id = self.context.plugin();
        let status = self.filter_status;
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();

        self.prune_finished_threads();
        let spawned = thread::Builder::new()
            .name("pikatok-ledger-requests".into())
            .spawn(move || {
                let result = load_requests(
                    LedgerSource {
                        db_path: &db_path,
                        data_dir: &data_dir,
                        peak_pricing,
                        metadata_slot: &metadata_slot,
                    },
                    selection,
                    &tz,
                    plugin_id.as_deref(),
                    status,
                    limit,
                );
                if let Ok(mut q) = queue.lock() {
                    q.push_back(BgResponse::Requests { generation, result });
                }
                let _ = win_weak.upgrade_in_event_loop(|win| {
                    win.global::<LedgerData>().invoke_poll_results();
                });
            });
        match spawned {
            Ok(handle) => self.bg_threads.push(handle),
            Err(_) => self.fail_initial(),
        }
    }

    /// 在后台读取“请求”维度的下一页（键集分页）。
    fn spawn_request_page(&mut self, cursor: Option<LedgerCursor>, limit: usize) {
        let Ok(filter) = build_request_filter(
            self.range,
            &self.tz,
            self.context.plugin(),
            self.filter_status,
        ) else {
            self.request_list.loading = false;
            self.request_list.load_failed = true;
            let has_more = self.request_list.next_cursor.is_some();
            self.rebuild_list_model();
            self.sync_paging_ui(has_more, false, true);
            return;
        };
        let generation = self.generation;
        let db_path = self.context.env.db_path.clone();
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();

        self.prune_finished_threads();
        let spawned = thread::Builder::new()
            .name("pikatok-ledger-request-page".into())
            .spawn(move || {
                let result = load_group_details(&db_path, &filter, cursor, limit);
                if let Ok(mut q) = queue.lock() {
                    q.push_back(BgResponse::RequestsPage { generation, result });
                }
                let _ = win_weak.upgrade_in_event_loop(|win| {
                    win.global::<LedgerData>().invoke_poll_results();
                });
            });
        match spawned {
            Ok(handle) => self.bg_threads.push(handle),
            Err(_) => {
                self.request_list.loading = false;
                self.request_list.load_failed = true;
                let has_more = self.request_list.next_cursor.is_some();
                self.rebuild_list_model();
                self.sync_paging_ui(has_more, false, true);
            }
        }
    }

    fn mark_group_details_failed(&mut self, group_key: &str) {
        let Some(exp) = self.expanded_group.as_mut() else {
            return;
        };
        if exp.key != group_key {
            return;
        }
        exp.loading = false;
        exp.load_failed = true;
        let has_more = exp.next_cursor.is_some();
        self.rebuild_list_model();
        self.sync_paging_ui(has_more, false, true);
    }

    fn sync_paging_ui(&self, has_more: bool, loading_more: bool, load_more_failed: bool) {
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_has_more(has_more);
            data.set_loading_more(loading_more);
            data.set_load_more_failed(load_more_failed);
        }
    }

    /// 首屏读取失败。
    fn fail_initial(&mut self) {
        self.switching = false;
        self.show_error();
    }

    fn show_error(&mut self) {
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_loading(false);
            data.set_loading_more(false);
            data.set_has_more(false);
            data.set_load_more_failed(false);
            data.set_error_text(ledger_error_text().into());
        }
    }

    fn drain_bg_results(&mut self) {
        let responses: Vec<BgResponse> = match self.bg_queue.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => return,
        };
        for response in responses {
            match response {
                BgResponse::SessionMetadata { serial, result } => {
                    self.apply_session_metadata(serial, result);
                }
                BgResponse::Groups {
                    generation,
                    plugin_id,
                    result,
                } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    match result {
                        Ok((loaded, model_efforts)) => {
                            self.apply_groups(loaded, plugin_id, model_efforts);
                        }
                        Err(_) => self.fail_initial(),
                    }
                }
                BgResponse::GroupDetails {
                    generation,
                    group_key,
                    append,
                    scan_refresh,
                    result,
                } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    self.apply_group_details(&group_key, append, scan_refresh, result);
                }
                BgResponse::Requests { generation, result } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    match result {
                        Ok(loaded) => self.apply_requests(loaded),
                        Err(_) => {
                            self.request_list.loading = false;
                            self.fail_initial();
                        }
                    }
                }
                BgResponse::RequestsPage { generation, result } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    self.apply_request_page(result);
                }
            }
        }
    }

    fn apply_groups(
        &mut self,
        loaded: GroupsLoadResult,
        plugin_id: Option<String>,
        model_efforts: Option<Vec<ModelEffort>>,
    ) {
        self.range = loaded.range;
        self.groups_plugin_id = plugin_id;
        self.plugin_metas = loaded.plugin_metas;
        self.unpriced_total = loaded.unpriced_total;
        if let Some(efforts) = model_efforts {
            let key = (
                loaded.range,
                self.groups_plugin_id.clone(),
                self.filter_status,
            );
            self.model_efforts = Some((key, format::index_model_efforts(efforts)));
            self.efforts_dirty = false;
        }

        let (display_currency, rates) = self.money;
        self.groups = merge_and_sort_groups(
            self.dimension,
            loaded.groups,
            loaded.pricing.as_ref(),
            display_currency,
            rates,
        );
        self.pricing = Some(loaded.pricing);
        let reload_details = self.keep_expanded_group();
        if let Some(key) = self.session.key.clone() {
            if self.groups.is_empty() || self.dimension != LedgerDimension::Session {
                self.close_session(false);
            } else {
                let index = self.groups.iter().position(|g| g.key == key).unwrap_or(0);
                self.select_session(index, true);
            }
        }
        let scan_refresh = self.scan_refresh;
        self.rebuild_list_model();
        self.switching = false;
        self.scan_refresh = false;

        if let Some(win) = self.context.window.upgrade() {
            win.global::<LedgerData>().set_has_more(false);
        }
        self.sync_loaded_ui(loaded.hidden_columns);

        if let Some((key, target, limit)) = reload_details {
            self.sync_paging_ui(false, true, false);
            self.spawn_group_details(&key, &target, None, limit, scan_refresh);
        }
    }

    /// 读取成功后的加载、错误状态与工具行的未计价提示。
    fn sync_loaded_ui(&self, (hide_input, hide_cache_write): (bool, bool)) {
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_hide_input(hide_input);
            data.set_hide_cache_write(hide_cache_write);
            data.set_loading(false);
            data.set_has_snapshot(true);
            data.set_loading_more(false);
            data.set_load_more_failed(false);
            data.set_error_text(SharedString::new());
            data.set_unpriced_count(if self.unpriced_total > 0 {
                format_u64_commas(self.unpriced_total).into()
            } else {
                SharedString::new()
            });
        }
    }

    /// 回填“请求”维度的范围、元信息与重读后的请求列表。
    fn apply_requests(&mut self, loaded: RequestsLoadResult) {
        self.range = loaded.range;
        self.plugin_metas = loaded.plugin_metas;
        self.pricing = Some(loaded.pricing);
        self.unpriced_total = loaded.unpriced_total;

        self.request_list.loading = false;
        self.request_list.load_failed = false;
        self.request_list.next_cursor = loaded.page.next_cursor;
        self.request_list.rows = loaded.page.rows;
        self.requests_by_id.clear();
        for row in &self.request_list.rows {
            self.requests_by_id.insert(row.id, row.clone());
        }
        let has_more = self.request_list.next_cursor.is_some();
        self.rebuild_list_model();
        self.switching = false;
        self.scan_refresh = false;
        self.sync_loaded_ui(loaded.hidden_columns);
        self.sync_paging_ui(has_more, false, false);
        // 打开中的抽屉随刷新后的记录更新；记录已不在时关闭。
        match self.selected_request_id {
            Some(id) if self.requests_by_id.contains_key(&id) => self.open_detail(id),
            Some(_) => self.close_detail_ui(),
            None => {}
        }
    }

    /// 回填“请求”维度的下一页。
    fn apply_request_page(&mut self, result: Result<LedgerPage, StoreError>) {
        self.request_list.loading = false;
        match result {
            Ok(page) => {
                self.request_list.load_failed = false;
                self.request_list.next_cursor = page.next_cursor;
                for row in &page.rows {
                    self.requests_by_id.insert(row.id, row.clone());
                }
                self.request_list.rows.extend(page.rows);
                let has_more = self.request_list.next_cursor.is_some();
                self.rebuild_list_model();
                self.sync_paging_ui(has_more, false, false);
            }
            Err(_) => {
                self.request_list.load_failed = true;
                let has_more = self.request_list.next_cursor.is_some();
                self.rebuild_list_model();
                self.sync_paging_ui(has_more, false, true);
            }
        }
    }

    /// 原地刷新后的展开组：仍存在时返回重读其明细的参数（条数同已加载量），否则收起。
    fn keep_expanded_group(&mut self) -> Option<(String, GroupExpandTarget, usize)> {
        let exp = self.expanded_group.as_mut()?;
        let Some(group) = self.groups.iter().find(|g| g.key == exp.key) else {
            self.expanded_group = None;
            self.requests_by_id.clear();
            self.close_detail_ui();
            return None;
        };
        exp.target = group.target.clone();
        exp.loading = true;
        exp.load_failed = false;
        Some((
            exp.key.clone(),
            exp.target.clone(),
            exp.rows.len().max(DETAIL_PAGE_SIZE),
        ))
    }

    fn apply_group_details(
        &mut self,
        group_key: &str,
        append: bool,
        scan_refresh: bool,
        result: Result<LedgerPage, StoreError>,
    ) {
        self.scan_refresh = false;
        let Some(exp) = self.expanded_group.as_mut() else {
            return;
        };
        if exp.key != group_key {
            return;
        }
        exp.loading = false;
        match result {
            Ok(page) => {
                exp.load_failed = false;
                exp.next_cursor = page.next_cursor;
                if !append {
                    self.requests_by_id.clear();
                }
                for row in &page.rows {
                    self.requests_by_id.insert(row.id, row.clone());
                }
                if append {
                    exp.rows.extend(page.rows);
                } else {
                    exp.rows = page.rows;
                }
                let has_more = exp.next_cursor.is_some();
                self.scan_refresh = scan_refresh;
                self.rebuild_list_model();
                self.scan_refresh = false;
                self.sync_paging_ui(has_more, false, false);
                // 打开中的抽屉随刷新后的记录更新；记录已不在时关闭。
                match self.selected_request_id {
                    Some(id) if self.requests_by_id.contains_key(&id) => self.open_detail(id),
                    Some(_) => self.close_detail_ui(),
                    None => {}
                }
            }
            Err(_) => {
                self.mark_group_details_failed(group_key);
            }
        }
    }

    fn build_group_item(
        &self,
        group: &MergedUsageGroup,
        display_currency: crate::settings::Currency,
        rates: Option<crate::rates::ExchangeRates>,
    ) -> LedgerRequestItem {
        let expanded = self
            .expanded_group
            .as_ref()
            .is_some_and(|exp| exp.key == group.key);
        let cache_write = group
            .totals
            .tokens
            .cache_write_5m
            .saturating_add(group.totals.tokens.cache_write_1h);
        let cost_text = format_group_cost(
            &group.totals,
            group.unpriced_requests,
            display_currency,
            rates,
        );
        let all_unpriced =
            group.totals.requests > 0 && group.unpriced_requests >= group.totals.requests;

        let (effort_text, effort_tip, effort_timed_tip) = match (&group.target, self.dimension) {
            (GroupExpandTarget::Models(models), LedgerDimension::Model) => {
                self.model_efforts.as_ref().map_or_else(
                    || (NO_COST_TEXT.to_owned(), String::new(), String::new()),
                    |(_, efforts)| {
                        summarize_model_efforts(models, efforts, |id| {
                            self.plugin_metas.first_token_estimated(id)
                        })
                    },
                )
            }
            _ => (String::new(), String::new(), String::new()),
        };

        let (speed_text, speed_unit) = format_speed(
            group.timed_output,
            (group.timed_duration_ms > 0).then_some(group.timed_duration_ms),
        );

        let (first_token_value, first_token_unit) = format::format_first_token(
            group.first_token.timed_first_token_ms,
            group.first_token.first_token_requests,
            group
                .first_token
                .plugin_ids
                .iter()
                .any(|id| self.plugin_metas.first_token_estimated(id)),
        );

        let (top_plugin, names) = match (&group.target, self.groups_plugin_id.as_deref()) {
            (GroupExpandTarget::Session(Some(plugin), _), _) => {
                (plugin.as_str(), self.plugin_metas.get(plugin).name)
            }
            (GroupExpandTarget::Models(_), Some(plugin)) => {
                (plugin, self.plugin_metas.get(plugin).name)
            }
            (GroupExpandTarget::Models(_), None) => {
                let mut plugins: Vec<_> = group.plugin_tokens.iter().collect();
                plugins.sort_unstable_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
                let top = plugins.first().map_or("", |&(id, _)| id.as_str());
                let names = plugins
                    .into_iter()
                    .map(|(id, _)| self.plugin_metas.get(id).name)
                    .collect::<Vec<_>>()
                    .join(" · ");
                (top, names)
            }
            (GroupExpandTarget::Session(None, _) | GroupExpandTarget::Project(_), _) => {
                ("", String::new())
            }
        };
        LedgerRequestItem {
            hit_rate_text: hit_rate(&group.totals.tokens).into(),
            layout_locked: false,
            icon_replacement: false,
            suppress_model_icon: false,
            layout_dimension: to_ui_dimension(self.dimension),
            model_plugin_badge: self.plugin_metas.get(top_plugin).badge.into(),
            model_plugin_id: top_plugin.into(),
            model_plugins: names.into(),
            row_kind: 0,
            group_key: group.key.clone().into(),
            row_id: -1,
            expanded,
            date_text: format_date(group.last_ts, &self.tz).into(),
            name_text: group.display_name.clone().into(),
            effort_text: effort_text.into(),
            effort_tip: effort_tip.into(),
            effort_timed_tip: effort_timed_tip.into(),
            cost_text: format::marked_cost(cost_text, group.estimated).into(),
            input_text: format_token_count(group.totals.tokens.input).into(),
            cache_read_text: format_token_count(group.totals.tokens.cache_read).into(),
            cache_write_text: format_token_count(cache_write).into(),
            output_text: format_token_count(group.totals.tokens.output).into(),
            speed_text: speed_text.into(),
            speed_unit: speed_unit.into(),
            first_token_value: first_token_value.into(),
            first_token_unit: first_token_unit.into(),
            unpriced: all_unpriced,
            new_row: false,
            shift_rows: 0,
            highlighted: false,
            retiring: false,
        }
    }

    fn build_detail_item(
        &self,
        group_key: &str,
        row: &LedgerRow,
        display_currency: crate::settings::Currency,
        rates: Option<crate::rates::ExchangeRates>,
    ) -> LedgerRequestItem {
        let cache_write = row
            .tokens
            .cache_write_5m
            .saturating_add(row.tokens.cache_write_1h);
        let (cost_text, unpriced) = format_row_cost(&row.priced, display_currency, rates);

        let effort_text = row
            .effort
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(NO_COST_TEXT);

        let (speed_text, speed_unit) = format_speed(row.tokens.output, row.duration_ms);

        let (first_token_value, first_token_unit) = format::first_token_parts(
            row.first_token_ms,
            self.plugin_metas.first_token_estimated(&row.plugin_id),
        );
        LedgerRequestItem {
            hit_rate_text: hit_rate(&row.tokens).into(),
            layout_locked: false,
            icon_replacement: false,
            suppress_model_icon: false,
            layout_dimension: to_ui_dimension(self.dimension),
            model_plugin_id: row.plugin_id.clone().into(),
            model_plugin_badge: self.plugin_metas.get(&row.plugin_id).badge.into(),
            model_plugins: self.plugin_metas.get(&row.plugin_id).name.into(),
            row_kind: 1,
            group_key: group_key.into(),
            row_id: row.id as i32,
            expanded: false,
            date_text: format_date(row.ts, &self.tz).into(),
            name_text: row.model.clone().into(),
            effort_text: effort_text.into(),
            effort_tip: SharedString::new(),
            effort_timed_tip: SharedString::new(),
            cost_text: format::marked_cost(
                cost_text,
                format::estimated_request(
                    row,
                    &self
                        .pricing
                        .as_ref()
                        .expect("明细行属于已载入的价格快照")
                        .for_row(row)
                        .matcher,
                ),
            )
            .into(),
            input_text: format_token_count(row.tokens.input).into(),
            cache_read_text: format_token_count(row.tokens.cache_read).into(),
            cache_write_text: format_token_count(cache_write).into(),
            output_text: format_token_count(row.tokens.output).into(),
            speed_text: speed_text.into(),
            speed_unit: speed_unit.into(),
            first_token_value: first_token_value.into(),
            first_token_unit: first_token_unit.into(),
            unpriced,
            new_row: false,
            shift_rows: 0,
            highlighted: false,
            retiring: false,
        }
    }

    fn rebuild_list_model(&self) {
        self.rebuild_rows(false);
    }

    fn rebuild_rows(&self, format_changed: bool) {
        let (display_currency, rates) = self.money;
        let mut flat = Vec::new();
        let mut load_more_row = -1;

        if self.dimension == LedgerDimension::Request {
            // “请求”维度：每次请求一行，末尾是加载行
            flat.reserve(self.request_list.rows.len() + 1);
            for row in &self.request_list.rows {
                flat.push(self.build_detail_item("", row, display_currency, rates));
            }
            if self.request_list.next_cursor.is_some() || self.request_list.load_failed {
                load_more_row = flat.len() as i32;
                flat.push(LedgerRequestItem {
                    row_kind: 2,
                    ..LedgerRequestItem::default()
                });
            }
        } else {
            let extra = self
                .expanded_group
                .as_ref()
                .map_or(0, |exp| exp.rows.len() + 1);
            flat.reserve(self.groups.len() + extra);
            for group in &self.groups {
                flat.push(self.build_group_item(group, display_currency, rates));
                if let Some(exp) = &self.expanded_group
                    && exp.key == group.key
                {
                    for row in &exp.rows {
                        flat.push(self.build_detail_item(&exp.key, row, display_currency, rates));
                    }
                    if exp.next_cursor.is_some()
                        || exp.load_failed
                        || (exp.loading && exp.rows.is_empty())
                    {
                        load_more_row = flat.len() as i32;
                        flat.push(LedgerRequestItem {
                            row_kind: 2,
                            group_key: exp.key.clone().into(),
                            row_id: -1,
                            ..LedgerRequestItem::default()
                        });
                    }
                }
            }
        }

        let importing = self
            .context
            .window
            .upgrade()
            .is_some_and(|win| win.global::<super::ui::OverviewData>().get_importing());
        let inserted = mark_inserted_rows(
            &self.request_model,
            &mut flat,
            self.scan_refresh,
            self.first_visible_row(),
        );
        let pending = self.cancel_wave();
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            // Stamp the entire presentation with the generation's display rules before scheduling any row.
            let single_plugin = !win
                .global::<super::ui::ClientBarData>()
                .get_selected_plugin_id()
                .is_empty();
            for row in &mut flat {
                // Keep the current row's real icon available while its slot fades out.
                row.suppress_model_icon = single_plugin;
                row.layout_locked = true;
                row.layout_dimension = to_ui_dimension(self.dimension);
            }
            let animate = (!importing || self.switching || !pending.is_empty())
                && (self.switching || format_changed || data.get_revealing())
                && data.get_has_snapshot();
            data.set_revealing(false);
            if animate {
                self.display_wave(&win, flat, &pending);
            } else {
                sync_rows(&self.request_model, flat, self.visible_slots(&win));
            }
        }
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_load_more_row(load_more_row);
            if inserted.new_rows > 0 || (importing && inserted.compensation_rows != 0) {
                data.set_insert_new_rows(if importing {
                    0
                } else {
                    inserted.new_rows as i32
                });
                data.set_insert_compensation_rows(inserted.compensation_rows);
                data.set_insert_seq(data.get_insert_seq().wrapping_add(1));
            }
        }
    }

    fn cancel_wave(&self) -> PendingIconSlots {
        self.wave_timers.borrow_mut().clear();
        self.pending_icon_slots.take()
    }

    // 切换结果或金额格式改变时从屏上现存行出发，视口外立刻到位；
    // 只撤销尚未显示的批次，不截断已显示行的提示保持期。
    fn display_wave(
        &self,
        win: &MainWindow,
        rows: Vec<LedgerRequestItem>,
        pending: &PendingIconSlots,
    ) {
        let data = win.global::<LedgerData>();
        let theme = win.global::<Theme>();
        let step = theme.get_row_update_step() as u64;
        let cap = theme.get_row_update_cap() as u64;
        let hold = (theme.get_motion_hover() + theme.get_hold_row_update()) as u64;
        let visible = self.visible_slots(win);
        let (first, end) = (visible.start, visible.end);
        let reduced = theme.get_reduce_motion();
        let viewport = data.get_list_offset();
        let model = &self.request_model;
        self.tint_holds
            .borrow_mut()
            .retain(|_, timer| timer.running());
        let final_len = rows.len();
        data.set_wave_final_rows(final_len as i32);
        let last_slot = model.row_count().max(final_len).min(end);
        let mut batches = std::collections::BTreeMap::<u64, Vec<(usize, LedgerRequestItem)>>::new();
        let placeholder = || LedgerRequestItem {
            row_kind: 3,
            ..Default::default()
        };
        while model.row_count() > final_len.max(last_slot) {
            model.remove(model.row_count() - 1);
        }
        let mut next = rows.into_iter();
        for index in 0..final_len.max(last_slot) {
            let mut row = next.next().unwrap_or_else(placeholder);
            let current = model.row_data(index);
            if current.as_ref() == Some(&row) {
                continue;
            }
            let Some(delay) = wave_delay(index, first, end, step, cap, reduced) else {
                set_or_push(model, index, row);
                continue;
            };
            if let Some(mut old) = current.clone() {
                let lit = old.highlighted;
                let marked = old.icon_replacement;
                old.icon_replacement = false;
                old.highlighted = false;
                old.new_row = false;
                old.shift_rows = 0;
                if old == row {
                    row.highlighted = lit;
                    row.icon_replacement = marked;
                    if current.as_ref() != Some(&row) {
                        model.set_row_data(index, row);
                    }
                    continue;
                }
            }
            if current.is_none() {
                model.push(placeholder());
            }
            if index >= final_len {
                // 保留旧文字和颜色到渐隐结束，不先用空行替换可见内容。
                if let Some(old) = current {
                    row = old;
                    row.retiring = true;
                    row.highlighted = false;
                }
            } else {
                row.highlighted = row.row_kind < 2;
                row.icon_replacement = !reduced
                    && row.row_kind < 2
                    && current.as_ref().is_some_and(|old| {
                        old.row_kind < 2
                            && (self.switching
                                || pending.get(&index).map_or_else(
                                    || same_row_icon_update(old, &row),
                                    |(offset, key)| {
                                        (viewport - offset).abs() < f32::EPSILON
                                            && *key == icon_row_key(&row)
                                    },
                                ))
                    });
                if row.icon_replacement && delay > 0 {
                    self.pending_icon_slots
                        .borrow_mut()
                        .insert(index, (viewport, icon_row_key(&row)));
                }
            }
            batches.entry(delay).or_default().push((index, row));
        }
        if batches.is_empty() {
            while model.row_count() > final_len {
                model.remove(model.row_count() - 1);
            }
            return;
        }
        let last_delay = *batches.last_key_value().unwrap().0;
        let mut timers = self.wave_timers.borrow_mut();
        let shrink = model.row_count() > final_len;
        let finish_at = last_delay
            + if shrink {
                theme.get_motion_hover() as u64
            } else {
                0
            };
        data.set_revealing(finish_at > 0);
        for (delay, batch) in batches {
            let target = Rc::clone(model);
            let pending_icons = Rc::clone(&self.pending_icon_slots);
            let holds = Rc::clone(&self.tint_holds);
            let weak = win.as_weak();
            let fire = move || {
                let mut holds = holds.borrow_mut();
                let same_viewport = weak.upgrade().is_some_and(|w| {
                    (w.global::<LedgerData>().get_list_offset() - viewport).abs() < f32::EPSILON
                });
                for (index, row) in &batch {
                    pending_icons.borrow_mut().remove(index);
                    // 同槽的新提示取代旧保持期；未改内容的行不触碰原定时器。
                    holds.remove(index);
                    let mut next = row.clone();
                    next.icon_replacement &= same_viewport;
                    target.set_row_data(*index, next);
                    if row.highlighted {
                        let index = *index;
                        let target = Rc::clone(&target);
                        let timer = slint::Timer::default();
                        timer.start(
                            slint::TimerMode::SingleShot,
                            Duration::from_millis(hold),
                            move || {
                                if let Some(mut row) = target.row_data(index)
                                    && row.highlighted
                                {
                                    row.highlighted = false;
                                    target.set_row_data(index, row);
                                }
                            },
                        );
                        holds.insert(index, timer);
                    }
                }
            };
            schedule_once(&mut timers, delay, fire);
        }
        let target = Rc::clone(model);
        let weak = win.as_weak();
        schedule_once(&mut timers, finish_at, move || {
            while target.row_count() > final_len {
                target.remove(target.row_count() - 1);
            }
            if let Some(win) = weak.upgrade() {
                win.global::<LedgerData>().set_revealing(false);
            }
        });
    }

    fn list_row_height(win: &MainWindow) -> f32 {
        let theme = win.global::<Theme>();
        let progress = win.global::<super::ui::SessionData>().get_progress();
        theme.get_row_height_table()
            + (theme.get_session_row() - theme.get_row_height_table()) * progress
    }

    fn visible_slots(&self, win: &MainWindow) -> std::ops::Range<usize> {
        let data = win.global::<LedgerData>();
        let end = ((data.get_list_offset().max(0.) + data.get_list_height())
            / Self::list_row_height(win))
        .ceil() as usize;
        self.first_visible_row()..end
    }

    /// 刷新前视口首行在列表中的序号（滚动位置不在顶部时用于补偿）。
    fn first_visible_row(&self) -> usize {
        let Some(win) = self.context.window.upgrade() else {
            return 0;
        };
        let offset = win.global::<LedgerData>().get_list_offset();
        (offset / Self::list_row_height(&win)).floor().max(0.0) as usize
    }

    fn request_selected(&mut self, row_id: i64) {
        let drawer_open = self
            .context
            .window
            .upgrade()
            .is_some_and(|win| win.global::<LedgerData>().get_drawer_open());
        if self.selected_request_id == Some(row_id) && drawer_open {
            self.close_detail_ui();
            return;
        }
        self.open_detail(row_id);
    }

    fn open_detail(&mut self, row_id: i64) {
        let Some(row) = self.requests_by_id.get(&row_id).cloned() else {
            return;
        };
        self.selected_request_id = Some(row_id);

        let date_text = format_date(row.ts, &self.tz);
        let meta = self.plugin_metas.get(&row.plugin_id);
        let color_idx = plugin_color_index(&row.plugin_id);
        let pricing = self.pricing.as_ref().expect("明细行属于已载入的价格快照");
        let prices = pricing.for_row(&row);
        let tier_badge = format_tier_badge(&row, Some(&prices.table));
        let tier_text = format_detail_tier(&row);
        let (display_currency, rates) = self.money;
        let (cost_text, _) = format_row_cost(&row.priced, display_currency, rates);
        let is_priced = row.priced.status == PricingStatus::Priced && row.priced.cost.is_some();
        let status_phrase = pricing_status_phrase(row.priced.status);
        let formula =
            build_formula_with_policy(&row, &prices.table, &prices.matcher, &pricing.policy);
        // 折合展示币种的金额与所用汇率；币种相同或没有汇率时为空串，不显示该行
        let converted_line = build_converted_line(&row.priced, display_currency, rates, &self.tz);
        let (has_reported_cost, reported_cost_text) = match row.reported_cost {
            Some(money) => (true, format_reported_cost(money)),
            None => (false, String::new()),
        };

        let can_add_price = !is_priced && row.priced.status != PricingStatus::TierUnknown;
        let add_price_label = match row.priced.status {
            PricingStatus::UnpricedModel => crate::tr!("为该模型添加价格"),
            _ => crate::tr!("在价格表中编辑该模型"),
        };

        let (speed_text, speed_unit) = format_speed(row.tokens.output, row.duration_ms);
        let first_token_text = format_first_token_ms(
            row.first_token_ms,
            self.plugin_metas.first_token_estimated(&row.plugin_id),
        );

        let detail = LedgerDetail {
            date_text: date_text.into(),
            plugin_id: row.plugin_id.clone().into(),
            plugin_name: meta.name.into(),
            plugin_badge: meta.badge.into(),
            plugin_color_idx: color_idx,
            session_text: format::session_name(
                row.session.as_deref(),
                row.session_title.as_deref(),
                row.session_is_child,
            )
            .into(),
            project_text: row
                .project_path
                .clone()
                .unwrap_or_else(|| "—".to_owned())
                .into(),
            model_text: row.model.clone().into(),
            price_model_text: format::price_model_text(&row, &prices.matcher).into(),
            provider_text: row
                .provider
                .clone()
                .unwrap_or_else(|| "—".to_owned())
                .into(),
            service_tier_text: service_tier_label(row.service_tier).into(),
            granularity_text: match row.granularity {
                Granularity::Aggregate => crate::tr!("汇总粒度").into(),
                Granularity::Request => SharedString::new(),
            },
            tier_text: tier_text.into(),
            tier_badge: tier_badge.into(),
            speed_text: speed_text.into(),
            speed_unit: speed_unit.into(),
            first_token_text: first_token_text.into(),
            is_priced,
            status_phrase: status_phrase.into(),
            cost_text: cost_text.into(),
            has_reported_cost,
            reported_cost_text: reported_cost_text.into(),
            tier_line: formula.tier_line.into(),
            total_text: formula.total_text.into(),
            converted_line: converted_line.into(),
            unpriced_reason: formula.unpriced_reason.into(),
            can_add_price,
            add_price_label: add_price_label.into(),
            input_text: format_u64_commas(row.tokens.input).into(),
            cache_read_text: format_u64_commas(row.tokens.cache_read).into(),
            cache_write_5m_text: format_u64_commas(row.tokens.cache_write_5m).into(),
            cache_write_1h_text: format_u64_commas(row.tokens.cache_write_1h).into(),
            output_text: format_u64_commas(row.tokens.output).into(),
            reasoning_text: format_u64_commas(row.tokens.reasoning).into(),
        };

        let formula_lines: Vec<LedgerFormulaLine> = formula
            .lines
            .into_iter()
            .map(|line| LedgerFormulaLine {
                label: line.label.into(),
                tokens_text: line.tokens.into(),
                unit_price_text: line.unit_price.into(),
                amount_text: line.amount.into(),
            })
            .collect();

        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_selected_request_id(row_id as i32);
            data.set_detail(detail);
            data.set_formula_lines(ModelRc::new(VecModel::from(formula_lines)));
            data.set_drawer_open(true);
        }
    }

    fn close_detail_ui(&mut self) {
        self.selected_request_id = None;
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_drawer_open(false);
            data.set_selected_request_id(-1);
        }
    }

    fn step_selected_row(&mut self, delta: i32) {
        if self.session.key.is_some() {
            self.step_session(delta);
            return;
        }
        let rows: &[LedgerRow] = match self.dimension {
            LedgerDimension::Request => &self.request_list.rows,
            _ => match &self.expanded_group {
                Some(exp) => &exp.rows,
                None => return,
            },
        };
        if rows.is_empty() {
            return;
        }
        let len = rows.len();
        let next_idx = match self
            .selected_request_id
            .and_then(|id| rows.iter().position(|r| r.id == id))
        {
            Some(curr) => {
                if delta >= 0 {
                    (curr + 1).min(len - 1)
                } else {
                    curr.saturating_sub(1)
                }
            }
            None => 0,
        };
        let target_id = rows[next_idx].id;
        self.open_detail(target_id);
    }

    fn navigate_to_pricing_for_selected(&self) {
        let Some(row_id) = self.selected_request_id else {
            return;
        };
        let Some(row) = self.requests_by_id.get(&row_id) else {
            return;
        };
        self.context.navigate(Navigation::Pricing {
            plugin_id: row.plugin_id.clone(),
            at: row.ts,
            price_model: if row.priced.status == PricingStatus::Priced {
                row.priced.price_model.clone()
            } else {
                None
            },
            model: row.model.clone(),
        });
    }

    fn request_scroll_top(&self) {
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_reset_scroll_seq(data.get_reset_scroll_seq().wrapping_add(1));
        }
    }

    fn on_dimension_changed(&mut self, dim: UiDimension) {
        let next = from_ui_dimension(dim);
        if next != self.dimension {
            self.close_session(false);
            self.dimension = next;
            if let Some(win) = self.context.window.upgrade() {
                win.global::<LedgerData>().set_dimension(dim);
            }
            if self.active {
                self.reload();
                self.request_scroll_top();
            }
        }
    }

    fn on_status_changed(&mut self, status: UiStatusFilter) {
        let next = from_ui_status(status);
        if next != self.filter_status {
            self.filter_status = next;
            if let Some(win) = self.context.window.upgrade() {
                win.global::<LedgerData>().set_status_filter(status);
            }
            if self.active {
                self.reload();
                self.request_scroll_top();
            }
        }
    }

    fn signal_affects_range(&self, signal: &ChangeSignal) -> bool {
        match signal {
            ChangeSignal::SessionNamesChanged { plugin_id }
            | ChangeSignal::FileReset { plugin_id, .. } => {
                // 模型/项目下展开的请求同样可能打开名称抽屉；先更新其缓存行。
                name_change_visible(
                    self.dimension,
                    self.expanded_group.is_some(),
                    self.context.plugin().as_deref(),
                    plugin_id,
                )
            }
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => {
                self.context.range_snapshot().watches(days)
            }
            ChangeSignal::PricerApplied | ChangeSignal::Repriced | ChangeSignal::RollupRebuilt => {
                true
            }
            _ => false,
        }
    }
}

impl ViewModule for Ledger {
    fn language_changed(&mut self) {
        // 插件清单的显示名在构建 PluginMeta 时翻译；即使页面隐藏也须使旧快照失效。
        self.metadata_cache.invalidation().mark();
    }

    fn pause_overview(&mut self) {
        // 概览的 Slint 子树会卸载；总位移要与新组件 init 回写的实时偏移分开保存。
        if let Some(window) = self.context.window.upgrade() {
            let data = window.global::<LedgerData>();
            if data.get_back_topping() {
                // 回顶动画中途离开，返回时应在顶部。
                data.invoke_clear_resume();
                data.set_back_topping(false);
            } else if !data.get_returning_to_page() {
                let session = window.global::<super::ui::SessionData>();
                let reading = session.get_opened() || session.get_progress() > 0.;
                let table_offset = if reading {
                    session.get_saved_table_offset()
                } else {
                    data.get_list_offset()
                };
                data.set_resume_scroll(data.get_list_collapsed() + table_offset);
                data.set_resume_side_offset(if reading { data.get_list_offset() } else { -1. });
            }
        }
        self.active = false;
        self.cancel_wave();
        self.generation = self.generation.wrapping_add(1);
    }

    fn resume_overview(&mut self) {
        if self.generation == 0 {
            self.activate();
        } else {
            self.active = true;
            self.refresh_snapshot(None);
        }
    }

    fn refresh_snapshot(&mut self, _signal: Option<&ChangeSignal>) {
        self.efforts_dirty = true;
        self.refresh();
    }

    fn activate(&mut self) {
        self.active = true;
        self.reload();
    }

    fn deactivate(&mut self) {
        self.close_session(true);
        self.active = false;
        self.cancel_wave();
        for (index, _) in self.tint_holds.borrow_mut().drain() {
            if let Some(mut row) = self.request_model.row_data(index)
                && row.highlighted
            {
                row.highlighted = false;
                self.request_model.set_row_data(index, row);
            }
        }
        self.generation = self.generation.wrapping_add(1);
        self.model_efforts = None;
        self.efforts_dirty = true;
    }

    fn range_changed(&mut self, _range: RangeSelection) {
        if self.active {
            self.reload();
            self.request_scroll_top();
        }
    }

    fn plugin_changed(&mut self, _plugin: Option<&str>) {
        if self.active {
            self.reload();
            self.request_scroll_top();
        }
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if self.active && self.signal_affects_range(signal) {
            self.efforts_dirty = true;
            self.refresh();
        }
    }
}

/// 扫描刷新插入新行的标记结果（ui.md §4.3）。
struct InsertedRows {
    /// 本次新增的行数。
    new_rows: usize,
    /// 当前首项的新旧位置差；导入时同一组改序也可能为负。
    compensation_rows: i32,
}

/// 行的身份：汇总行按分组键，请求行按请求 id；加载行不参与。
fn row_identity(item: &LedgerRequestItem) -> Option<String> {
    match item.row_kind {
        0 => Some(format!("group:{}", item.group_key.as_str())),
        1 => Some(format!("request:{}", item.row_id)),
        _ => None,
    }
}

/// 为扫描刷新后的列表标记新增行与已有行的下移行数（ui.md §4.3）。
///
/// `first_visible` 是刷新前视口首行在旧列表中的序号；`scan_refresh` 为假时（首次载入、
/// 切换维度或范围）不做标记。新行不位移，已有行按新旧序号之差下移，上移的行不标记。
fn mark_inserted_rows(
    model: &VecModel<LedgerRequestItem>,
    flat: &mut [LedgerRequestItem],
    scan_refresh: bool,
    first_visible: usize,
) -> InsertedRows {
    if !scan_refresh {
        return InsertedRows {
            new_rows: 0,
            compensation_rows: 0,
        };
    }

    let previous: Vec<Option<String>> = model.iter().map(|item| row_identity(&item)).collect();
    let mut old_index: HashMap<&str, usize> = HashMap::new();
    for (index, key) in previous.iter().enumerate() {
        if let Some(key) = key {
            old_index.entry(key.as_str()).or_insert(index);
        }
    }
    let keys: Vec<Option<String>> = flat.iter().map(row_identity).collect();
    let mut new_index: HashMap<&str, usize> = HashMap::new();
    for (index, key) in keys.iter().enumerate() {
        if let Some(key) = key {
            new_index.entry(key.as_str()).or_insert(index);
        }
    }

    let mut new_rows = 0;
    for (index, item) in flat.iter_mut().enumerate() {
        let Some(key) = keys[index].as_deref() else {
            continue;
        };
        match old_index.get(key) {
            Some(&old) => item.shift_rows = index.saturating_sub(old) as i32,
            None => {
                item.new_row = true;
                new_rows += 1;
            }
        }
    }

    // 视口首行若仍在列表中，它的新旧序号之差就是插在它上方的行数
    let compensation_rows = previous
        .get(first_visible)
        .and_then(|key| key.as_deref())
        .and_then(|key| new_index.get(key))
        .map_or(0, |&new| (new as i32).saturating_sub(first_visible as i32));

    InsertedRows {
        new_rows,
        compensation_rows,
    }
}

fn wave_delay(
    index: usize,
    first: usize,
    end: usize,
    step: u64,
    cap: u64,
    reduced: bool,
) -> Option<u64> {
    (first..end).contains(&index).then(|| {
        if reduced {
            0
        } else {
            ((index - first) as u64).saturating_mul(step).min(cap)
        }
    })
}

fn schedule_once(timers: &mut Vec<slint::Timer>, ms: u64, callback: impl Fn() + 'static) {
    if ms == 0 {
        callback();
    } else {
        let timer = slint::Timer::default();
        timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(ms),
            callback,
        );
        timers.push(timer);
    }
}

fn set_or_push(model: &VecModel<LedgerRequestItem>, index: usize, row: LedgerRequestItem) {
    if index < model.row_count() {
        model.set_row_data(index, row);
    } else {
        model.push(row);
    }
}

/// 就地更新列表模型：不整体重置，保持表格滚动位置。
fn sync_rows(
    model: &VecModel<LedgerRequestItem>,
    rows: Vec<LedgerRequestItem>,
    visible: std::ops::Range<usize>,
) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, mut row) in rows.into_iter().enumerate() {
        match model.row_data(index) {
            Some(current) => {
                // 同一可见行换贡献来源也渐变；滚动复用、排序换行和新增行直接到位。
                row.icon_replacement =
                    visible.contains(&index) && same_row_icon_update(&current, &row);
                if current != row {
                    model.set_row_data(index, row);
                }
            }
            None => model.push(row),
        }
    }
}

fn name_change_visible(
    dimension: LedgerDimension,
    expanded: bool,
    selected_plugin: Option<&str>,
    changed: &str,
) -> bool {
    selected_plugin.is_none_or(|plugin| plugin == changed)
        && (matches!(
            dimension,
            LedgerDimension::Session | LedgerDimension::Request
        ) || expanded)
}

fn to_ui_dimension(dim: LedgerDimension) -> UiDimension {
    match dim {
        LedgerDimension::Model => UiDimension::Model,
        LedgerDimension::Project => UiDimension::Project,
        LedgerDimension::Session => UiDimension::Session,
        LedgerDimension::Request => UiDimension::Request,
    }
}

fn from_ui_dimension(dim: UiDimension) -> LedgerDimension {
    match dim {
        UiDimension::Model => LedgerDimension::Model,
        UiDimension::Project => LedgerDimension::Project,
        UiDimension::Session => LedgerDimension::Session,
        UiDimension::Request => LedgerDimension::Request,
    }
}

fn to_ui_status(status: StoreStatusFilter) -> UiStatusFilter {
    match status {
        StoreStatusFilter::Unpriced => UiStatusFilter::Unpriced,
        StoreStatusFilter::All => UiStatusFilter::All,
    }
}

fn from_ui_status(status: UiStatusFilter) -> StoreStatusFilter {
    match status {
        UiStatusFilter::All => StoreStatusFilter::All,
        UiStatusFilter::Unpriced => StoreStatusFilter::Unpriced,
    }
}

#[cfg(test)]
mod wave_tests {
    #[test]
    fn hit_rate_uses_all_input_tokens_and_handles_zero() {
        let mut tokens = model::TokenCounts {
            input: 40,
            cache_read: 30,
            cache_write_5m: 20,
            cache_write_1h: 10,
            output: 50,
            reasoning: 0,
        };
        assert_eq!(super::hit_rate(&tokens), "30.0%");
        tokens.input = 0;
        tokens.cache_read = 0;
        tokens.cache_write_5m = 0;
        tokens.cache_write_1h = 0;
        assert_eq!(super::hit_rate(&tokens), "—");
    }
    use super::{LedgerRequestItem, VecModel, mark_inserted_rows, wave_delay};
    #[test]
    fn names_are_not_date_scoped_and_expanded_drawers_refresh_only_within_plugin() {
        use super::{LedgerDimension::*, name_change_visible};
        assert!(name_change_visible(Session, false, None, "a"));
        assert!(name_change_visible(Request, false, Some("a"), "a"));
        for dim in [Model, Project] {
            assert!(!name_change_visible(dim, false, None, "a"));
            assert!(name_change_visible(dim, true, Some("a"), "a"));
            assert!(!name_change_visible(dim, true, Some("b"), "a"));
        }
    }
    #[test]
    fn import_keeps_the_viewport_anchor_when_existing_groups_reorder() {
        let group = |key: &'static str| LedgerRequestItem {
            group_key: key.into(),
            ..Default::default()
        };
        let model = VecModel::from(["a", "b", "c", "d"].map(group).to_vec());
        for (keys, old_slot, expected) in
            [(["a", "d", "b", "c"], 2, 1), (["a", "c", "b", "d"], 2, -1)]
        {
            let marks = mark_inserted_rows(&model, &mut keys.map(group), true, old_slot);
            assert_eq!((marks.new_rows, marks.compensation_rows), (0, expected));
        }
    }
    #[test]
    fn stagger_only_visible_slots_caps_and_respects_reduced_motion() {
        let delay = |index, reduced| wave_delay(index, 4, 80, 18, 400, reduced);
        assert_eq!(
            (delay(3, false), delay(4, false), delay(5, false)),
            (None, Some(0), Some(18))
        );
        assert_eq!(
            (delay(79, false), delay(80, false), delay(5, true)),
            (Some(400), None, Some(0))
        );
    }
}
