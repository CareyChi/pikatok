//! 汇总与明细表的数据接入（ui.md §4.3、§4.8；dev-ui.md U23）。
//!
//! 页面可见时收到 `activate` 后在后台线程执行只读汇总查询并回填；
//! 点击汇总行展开该组逐条请求（同时只展开一组），明细使用键集分页按需加载。
//! 范围、软件、维度或状态变化时整表重读；数据变更时原地刷新，保留展开组、抽屉与滚动位置。

pub mod format;
pub mod query;

use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
};

use jiff::tz::TimeZone;
use model::{Granularity, PricingStatus};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use store::{
    ChangeSignal, LedgerCursor, LedgerPage, LedgerRow, LedgerStatusFilter as StoreStatusFilter,
    StoreError, UsageDimension, UsageRange,
};

use self::{
    format::{
        GroupExpandTarget, MergedUsageGroup, build_formula, format_date, format_detail_tier,
        format_group_cost, format_reported_cost, format_row_cost, format_tier_badge,
        format_u64_commas, merge_and_sort_groups, plugin_color_index, pricing_status_phrase,
        service_tier_label, sort_merged_groups,
    },
    query::{
        DETAIL_PAGE_SIZE, EffectivePricing, GroupsLoadResult, build_detail_filter,
        load_group_details, load_groups,
    },
};
use super::{
    money_conversion,
    plugin_meta::PluginMetas,
    range_model::RangeSelection,
    ui::{
        LedgerData, LedgerDetail, LedgerDimension as UiDimension, LedgerFormulaLine,
        LedgerRequestItem, LedgerStatusFilter as UiStatusFilter, MainWindow,
    },
    views::{Navigation, ViewContext, ViewModule},
};

/// 读取失败固定短语（ui.md §5）。
pub fn ledger_error_text() -> String {
    crate::tr!("读取失败")
}

struct ExpandedGroup {
    key: String,
    target: GroupExpandTarget,
    rows: Vec<LedgerRow>,
    next_cursor: Option<LedgerCursor>,
    loading: bool,
    load_failed: bool,
}

enum BgResponse {
    Groups {
        generation: u64,
        result: Result<GroupsLoadResult, StoreError>,
    },
    GroupDetails {
        generation: u64,
        group_key: String,
        append: bool,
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
    dimension: UsageDimension,
    filter_status: StoreStatusFilter,

    // 汇总与当前展开组（同时只展开一组）
    groups: Vec<MergedUsageGroup>,
    unpriced_total: u64,
    expanded_group: Option<ExpandedGroup>,
    requests_by_id: HashMap<i64, LedgerRow>,
    selected_request_id: Option<i64>,

    // 元信息与价格表
    plugin_metas: PluginMetas,
    pricing: EffectivePricing,

    // Slint 扁平化列表模型句柄
    request_model: Rc<VecModel<LedgerRequestItem>>,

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

impl Ledger {
    /// 创建汇总与明细表模块并注册 `LedgerData` 与 `MainWindow` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let request_model = Rc::new(VecModel::<LedgerRequestItem>::default());
        let pricing = EffectivePricing::load(&context.env.data_dir);

        let data = window.global::<LedgerData>();
        data.set_requests(ModelRc::from(request_model.clone()));
        let settings = Rc::clone(&context.settings);

        let ledger = Rc::new(RefCell::new(Self {
            context,
            active: false,
            generation: 0,
            tz: TimeZone::system(),
            range: UsageRange::default(),
            dimension: UsageDimension::Model,
            filter_status: StoreStatusFilter::All,
            groups: Vec::new(),
            unpriced_total: 0,
            expanded_group: None,
            requests_by_id: HashMap::new(),
            selected_request_id: None,
            plugin_metas: PluginMetas::default(),
            pricing,
            request_model,
            bg_queue: Arc::new(Mutex::new(VecDeque::new())),
            bg_threads: Vec::new(),
        }));

        Self::wire_callbacks(window, &ledger);

        // 币种或汇率变化时重排汇总行并刷新金额显示
        let weak = Rc::downgrade(&ledger);
        settings.on_change(move |_| {
            if let Some(ledger) = weak.upgrade() {
                let mut guard = ledger.borrow_mut();
                if guard.active && !guard.groups.is_empty() {
                    let (display_currency, usd_cny_nano) =
                        money_conversion(&guard.context.settings.get().money);
                    sort_merged_groups(&mut guard.groups, display_currency, usd_cny_nano);
                    guard.rebuild_list_model();
                }
            }
        });

        ledger
    }

    fn wire_callbacks(window: &MainWindow, ledger: &Rc<RefCell<Self>>) {
        let data = window.global::<LedgerData>();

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
                ledger.borrow_mut().reload();
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_request_selected(move |row_id| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().open_detail(i64::from(row_id));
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

    /// 筛选条件变化：清空当前显示后重读。
    fn reload(&mut self) {
        self.groups.clear();
        self.unpriced_total = 0;
        self.expanded_group = None;
        self.requests_by_id.clear();
        self.close_detail_ui();
        self.rebuild_list_model();

        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_view_reset_seq(data.get_view_reset_seq().wrapping_add(1));
            data.set_loading(true);
            data.set_loading_more(false);
            data.set_has_more(false);
            data.set_load_more_failed(false);
            data.set_error_text(SharedString::new());
            data.set_unpriced_count(SharedString::new());
            data.set_dimension(to_ui_dimension(self.dimension));
            data.set_status_filter(to_ui_status(self.filter_status));
        }

        self.spawn_groups();
    }

    /// 在后台读取汇总；此前发出的读取结果随代次作废。
    fn spawn_groups(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let dimension = self.dimension;
        let selection = self.context.range();
        let tz = self.tz.clone();
        let plugin_id = self.context.plugin();
        let status = self.filter_status;
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();

        self.prune_finished_threads();
        let spawned = thread::Builder::new()
            .name("pikatok-ledger-groups".into())
            .spawn(move || {
                let result = load_groups(
                    &db_path,
                    &data_dir,
                    dimension,
                    selection,
                    &tz,
                    plugin_id.as_deref(),
                    status,
                );
                if let Ok(mut q) = queue.lock() {
                    q.push_back(BgResponse::Groups { generation, result });
                }
                let _ = win_weak.upgrade_in_event_loop(|win| {
                    win.global::<LedgerData>().invoke_poll_results();
                });
            });
        match spawned {
            Ok(handle) => self.bg_threads.push(handle),
            Err(_) => self.show_error(),
        }
    }

    fn prune_finished_threads(&mut self) {
        self.bg_threads.retain(|h| !h.is_finished());
    }

    fn toggle_group(&mut self, key: &str) {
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
        self.spawn_group_details(key, &target, None, DETAIL_PAGE_SIZE);
    }

    fn spawn_load_more(&mut self) {
        if !self.active {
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
        self.spawn_group_details(&group_key, &target, cursor, limit);
    }

    fn spawn_group_details(
        &mut self,
        group_key: &str,
        target: &GroupExpandTarget,
        cursor: Option<LedgerCursor>,
        limit: usize,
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
                BgResponse::Groups { generation, result } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    match result {
                        Ok(loaded) => self.apply_groups(loaded),
                        Err(_) => self.show_error(),
                    }
                }
                BgResponse::GroupDetails {
                    generation,
                    group_key,
                    append,
                    result,
                } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    self.apply_group_details(&group_key, append, result);
                }
            }
        }
    }

    fn apply_groups(&mut self, loaded: GroupsLoadResult) {
        self.range = loaded.range;
        self.plugin_metas = loaded.plugin_metas;
        self.pricing = loaded.pricing;
        self.unpriced_total = loaded.unpriced_total;

        let (display_currency, usd_cny_nano) = money_conversion(&self.context.settings.get().money);
        self.groups = merge_and_sort_groups(
            self.dimension,
            loaded.groups,
            &self.pricing.matcher,
            &self.plugin_metas,
            display_currency,
            usd_cny_nano,
        );
        let reload_details = self.keep_expanded_group();
        self.rebuild_list_model();

        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_loading(false);
            data.set_loading_more(false);
            data.set_has_more(false);
            data.set_load_more_failed(false);
            data.set_error_text(SharedString::new());
            data.set_unpriced_count(if self.unpriced_total > 0 {
                format_u64_commas(self.unpriced_total).into()
            } else {
                SharedString::new()
            });
        }

        if let Some((key, target, limit)) = reload_details {
            self.sync_paging_ui(false, true, false);
            self.spawn_group_details(&key, &target, None, limit);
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
        result: Result<LedgerPage, StoreError>,
    ) {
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
                self.rebuild_list_model();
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
        display_currency: model::Currency,
        usd_cny_nano: i128,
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
            usd_cny_nano,
        );
        let all_unpriced =
            group.totals.requests > 0 && group.unpriced_requests >= group.totals.requests;

        LedgerRequestItem {
            row_kind: 0,
            group_key: group.key.clone().into(),
            row_id: -1,
            expanded,
            date_text: format_date(group.last_ts, &self.tz).into(),
            name_text: group.display_name.clone().into(),
            cost_text: cost_text.into(),
            requests_text: format_u64_commas(group.totals.requests).into(),
            input_text: format_u64_commas(group.totals.tokens.input).into(),
            cache_read_text: format_u64_commas(group.totals.tokens.cache_read).into(),
            cache_write_text: format_u64_commas(cache_write).into(),
            output_text: format_u64_commas(group.totals.tokens.output).into(),
            unpriced: all_unpriced,
        }
    }

    fn build_detail_item(&self, group_key: &str, row: &LedgerRow) -> LedgerRequestItem {
        let cache_write = row
            .tokens
            .cache_write_5m
            .saturating_add(row.tokens.cache_write_1h);
        let (cost_text, unpriced) = format_row_cost(&row.priced);

        LedgerRequestItem {
            row_kind: 1,
            group_key: group_key.into(),
            row_id: row.id as i32,
            expanded: false,
            date_text: format_date(row.ts, &self.tz).into(),
            name_text: self
                .pricing
                .matcher
                .display_name(row.provider.as_deref(), &row.model)
                .into(),
            cost_text: cost_text.into(),
            requests_text: SharedString::new(),
            input_text: format_u64_commas(row.tokens.input).into(),
            cache_read_text: format_u64_commas(row.tokens.cache_read).into(),
            cache_write_text: format_u64_commas(cache_write).into(),
            output_text: format_u64_commas(row.tokens.output).into(),
            unpriced,
        }
    }

    fn rebuild_list_model(&self) {
        let (display_currency, usd_cny_nano) = money_conversion(&self.context.settings.get().money);
        let extra = self
            .expanded_group
            .as_ref()
            .map_or(0, |exp| exp.rows.len() + 1);
        let mut flat = Vec::with_capacity(self.groups.len() + extra);
        let mut load_more_row = -1;

        for group in &self.groups {
            flat.push(self.build_group_item(group, display_currency, usd_cny_nano));
            if let Some(exp) = &self.expanded_group
                && exp.key == group.key
            {
                for row in &exp.rows {
                    flat.push(self.build_detail_item(&exp.key, row));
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
        sync_rows(&self.request_model, flat);
        if let Some(win) = self.context.window.upgrade() {
            win.global::<LedgerData>().set_load_more_row(load_more_row);
        }
    }

    fn open_detail(&mut self, row_id: i64) {
        let Some(row) = self.requests_by_id.get(&row_id).cloned() else {
            return;
        };
        self.selected_request_id = Some(row_id);

        let date_text = format_date(row.ts, &self.tz);
        let meta = self.plugin_metas.get(&row.plugin_id);
        let color_idx = plugin_color_index(&row.plugin_id);
        let tier_badge = format_tier_badge(&row, Some(&self.pricing.table));
        let tier_text = format_detail_tier(&row);
        let (cost_text, _) = format_row_cost(&row.priced);
        let is_priced = row.priced.status == PricingStatus::Priced && row.priced.cost.is_some();
        let status_phrase = pricing_status_phrase(row.priced.status);
        let formula = build_formula(&row, &self.pricing.table, &self.pricing.matcher);
        let price_model_name = row.priced.price_model.as_deref().map(|id| {
            self.pricing
                .table
                .models
                .iter()
                .find(|model| model.id == id)
                .map_or(id, |model| model.name.as_str())
        });

        let (has_reported_cost, reported_cost_text) = match row.reported_cost {
            Some(money) => (true, format_reported_cost(money)),
            None => (false, String::new()),
        };

        let can_add_price = !is_priced && row.priced.status != PricingStatus::TierUnknown;
        let add_price_label = match row.priced.status {
            PricingStatus::UnpricedModel => crate::tr!("为该模型添加价格"),
            _ => crate::tr!("在价格表中编辑该模型"),
        };

        let detail = LedgerDetail {
            date_text: date_text.into(),
            plugin_id: row.plugin_id.clone().into(),
            plugin_name: meta.name.into(),
            plugin_badge: meta.badge.into(),
            plugin_color_idx: color_idx,
            session_text: row.session.clone().unwrap_or_else(|| "—".to_owned()).into(),
            project_text: row
                .project_path
                .clone()
                .unwrap_or_else(|| "—".to_owned())
                .into(),
            model_text: row.model.clone().into(),
            price_model_text: price_model_name.unwrap_or_default().into(),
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
            is_priced,
            status_phrase: status_phrase.into(),
            cost_text: cost_text.into(),
            has_reported_cost,
            reported_cost_text: reported_cost_text.into(),
            basis_line: formula.basis_line.into(),
            tier_line: formula.tier_line.into(),
            total_text: formula.total_text.into(),
            source_text: formula.source_text.into(),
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
        let Some(exp) = &self.expanded_group else {
            return;
        };
        if exp.rows.is_empty() {
            return;
        }
        let len = exp.rows.len();
        let next_idx = match self
            .selected_request_id
            .and_then(|id| exp.rows.iter().position(|r| r.id == id))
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
        let target_id = exp.rows[next_idx].id;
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
            provider: row.provider.clone(),
            model: row.model.clone(),
        });
    }

    fn on_dimension_changed(&mut self, dim: UiDimension) {
        let next = from_ui_dimension(dim);
        if next != self.dimension {
            self.dimension = next;
            if let Some(win) = self.context.window.upgrade() {
                win.global::<LedgerData>().set_dimension(dim);
            }
            if self.active {
                self.reload();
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
            }
        }
    }

    fn signal_affects_range(&self, signal: &ChangeSignal) -> bool {
        match signal {
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => {
                self.context.range().watches(days)
            }
            ChangeSignal::PricerApplied | ChangeSignal::Repriced | ChangeSignal::RollupRebuilt => {
                true
            }
            _ => false,
        }
    }
}

impl ViewModule for Ledger {
    fn activate(&mut self) {
        self.active = true;
        self.reload();
    }

    fn deactivate(&mut self) {
        self.active = false;
        self.generation = self.generation.wrapping_add(1);
    }

    fn range_changed(&mut self, _range: RangeSelection) {
        if self.active {
            self.reload();
        }
    }

    fn plugin_changed(&mut self, _plugin: Option<&str>) {
        if self.active {
            self.reload();
        }
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if self.active && self.signal_affects_range(signal) {
            self.spawn_groups();
        }
    }
}

/// 就地更新列表模型：不整体重置，保持表格滚动位置。
fn sync_rows(model: &VecModel<LedgerRequestItem>, rows: Vec<LedgerRequestItem>) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, row) in rows.into_iter().enumerate() {
        match model.row_data(index) {
            Some(current) if current == row => {}
            Some(_) => model.set_row_data(index, row),
            None => model.push(row),
        }
    }
}

fn to_ui_dimension(dim: UsageDimension) -> UiDimension {
    match dim {
        UsageDimension::Model => UiDimension::Model,
        UsageDimension::Plugin => UiDimension::Client,
        UsageDimension::Project => UiDimension::Project,
    }
}

fn from_ui_dimension(dim: UiDimension) -> UsageDimension {
    match dim {
        UiDimension::Model => UsageDimension::Model,
        UiDimension::Client => UsageDimension::Plugin,
        UiDimension::Project => UsageDimension::Project,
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
