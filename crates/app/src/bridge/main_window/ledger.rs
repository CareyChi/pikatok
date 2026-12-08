//! 账本视图的数据接入（ui.md §4.3、§4.8；dev-ui.md U06）。
//!
//! 页面可见时收到 `activate` 后在后台线程执行只读查询并回填；
//! 请求表与按会话表均使用键集分页按需加载，避免整表载入。

pub mod format;
pub mod query;

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, VecDeque},
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
};

use jiff::{Timestamp, tz::TimeZone};
use model::{Granularity, PricingStatus};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use store::{
    ChangeSignal, DateRange, LedgerCursor, LedgerFilter as StoreLedgerFilter, LedgerRow,
    LedgerStatusFilter as StoreStatusFilter, MultipliedLedgerPage, MultipliedLedgerRow,
    MultipliedSessionPage, MultipliedSessionSummary, SessionCursor, StoreError,
};

use self::{
    format::{
        build_formula, build_project_display_names, format_duration, format_reported_cost,
        format_row_cost, format_row_multiplied, format_session_cost, format_session_multiplied,
        format_tier_badge, format_timestamp, format_u64_commas, plugin_color_index,
        pricing_status_phrase, project_leaf_name, service_tier_label, total_tokens_for_display,
    },
    query::{
        EffectivePricing, FilterOptions, InitialLoadResult, InitialPageData, build_store_filter,
        load_initial, load_more_requests, load_more_sessions, load_session_children,
    },
};
use super::{
    money_conversion,
    plugin_meta::PluginMetas,
    ui::{
        LedgerData, LedgerDetail, LedgerFormulaLine, LedgerGroupMode as UiGroupMode,
        LedgerRequestItem, LedgerSessionItem, LedgerStatusFilter as UiStatusFilter, MainWindow,
    },
    views::{LedgerFilter as NavLedgerFilter, Navigation, ViewContext, ViewModule},
};

/// 读取失败固定短语（ui.md §5）。
pub fn ledger_error_text() -> String {
    crate::tr!("读取失败")
}

struct ExpandedSession {
    plugin_id: String,
    session: String,
    rows: Vec<MultipliedLedgerRow>,
    next_cursor: Option<LedgerCursor>,
    loading: bool,
}

enum BgResponse {
    Initial {
        generation: u64,
        result: Result<InitialLoadResult, StoreError>,
    },
    MoreRequests {
        generation: u64,
        result: Result<MultipliedLedgerPage, StoreError>,
    },
    MoreSessions {
        generation: u64,
        result: Result<MultipliedSessionPage, StoreError>,
    },
    SessionChildren {
        generation: u64,
        session_key: String,
        append: bool,
        result: Result<MultipliedLedgerPage, StoreError>,
    },
}

pub struct Ledger {
    pub context: ViewContext,
    active: bool,
    generation: u64,
    tz: TimeZone,

    // 当前筛选与分组
    filter_plugin: Option<String>,
    /// 所选模型的展示名称。
    filter_model: Option<String>,
    /// `filter_model` 对应的日志原名，随首屏查询一起得到。
    filter_model_names: Option<Vec<String>>,
    filter_project: Option<Option<i64>>,
    filter_status: StoreStatusFilter,
    group_mode: UiGroupMode,

    // 下拉选项映射
    plugin_option_ids: Vec<Option<String>>,
    model_option_values: Vec<Option<String>>,
    project_option_ids: Vec<Option<Option<i64>>>,
    project_names: BTreeMap<String, String>,

    // 已加载数据与分页游标
    requests: Vec<MultipliedLedgerRow>,
    requests_by_id: HashMap<i64, LedgerRow>,
    next_request_cursor: Option<LedgerCursor>,
    sessions: Vec<MultipliedSessionSummary>,
    next_session_cursor: Option<SessionCursor>,
    expanded_sessions: HashMap<String, ExpandedSession>,
    selected_request_id: Option<i64>,
    loading_more: bool,

    // 元信息与价格表
    plugin_metas: PluginMetas,
    pricing: EffectivePricing,

    // Slint 模型句柄（增量追加，不整页重建）
    request_model: Rc<VecModel<LedgerRequestItem>>,
    session_model: Rc<VecModel<LedgerSessionItem>>,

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
    /// 创建账本视图模块并注册 `LedgerData` 与 `MainWindow` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let request_model = Rc::new(VecModel::<LedgerRequestItem>::default());
        let session_model = Rc::new(VecModel::<LedgerSessionItem>::default());
        let pricing = EffectivePricing::load(&context.env.data_dir);

        let data = window.global::<LedgerData>();
        data.set_requests(ModelRc::from(request_model.clone()));
        data.set_sessions(ModelRc::from(session_model.clone()));
        let settings = Rc::clone(&context.settings);

        let ledger = Rc::new(RefCell::new(Self {
            context,
            active: false,
            generation: 0,
            tz: TimeZone::system(),
            filter_plugin: None,
            filter_model: None,
            filter_model_names: None,
            filter_project: None,
            filter_status: StoreStatusFilter::All,
            group_mode: UiGroupMode::Requests,
            plugin_option_ids: vec![None],
            model_option_values: vec![None],
            project_option_ids: vec![None],
            project_names: BTreeMap::new(),
            requests: Vec::new(),
            requests_by_id: HashMap::new(),
            next_request_cursor: None,
            sessions: Vec::new(),
            next_session_cursor: None,
            expanded_sessions: HashMap::new(),
            selected_request_id: None,
            loading_more: false,
            plugin_metas: PluginMetas::default(),
            pricing,
            request_model,
            session_model,
            bg_queue: Arc::new(Mutex::new(VecDeque::new())),
            bg_threads: Vec::new(),
        }));

        Self::wire_callbacks(window, &ledger);

        // 币种或汇率变化时重算会话费用显示
        let weak = Rc::downgrade(&ledger);
        settings.on_change(move |_| {
            if let Some(ledger) = weak.upgrade() {
                let guard = ledger.borrow();
                if guard.active && guard.group_mode == UiGroupMode::Sessions {
                    guard.rebuild_session_model();
                }
            }
        });

        ledger
    }

    fn wire_callbacks(window: &MainWindow, ledger: &Rc<RefCell<Self>>) {
        let data = window.global::<LedgerData>();

        // Ctrl+F 聚焦筛选（ui.md §4.8）
        let win_weak = window.as_weak();
        window.on_focus_ledger_filter(move || {
            if let Some(win) = win_weak.upgrade() {
                let ld = win.global::<LedgerData>();
                ld.set_focus_filter_seq(ld.get_focus_filter_seq().wrapping_add(1));
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_poll_results(move || {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().drain_bg_results();
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_plugin_filter_changed(move |idx| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().on_plugin_changed(idx);
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_model_filter_changed(move |idx| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().on_model_changed(idx);
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_project_filter_changed(move |idx| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().on_project_changed(idx);
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_status_filter_changed(move |status| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().on_status_changed(status);
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_group_mode_changed(move |mode| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().on_group_mode_changed(mode);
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
        data.on_session_toggled(move |key| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().toggle_session(key.as_str());
            }
        });

        let weak = Rc::downgrade(ledger);
        data.on_session_load_more(move |key| {
            if let Some(ledger) = weak.upgrade() {
                ledger.borrow_mut().load_more_session_children(key.as_str());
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

    fn current_store_filter(&self) -> Result<StoreLedgerFilter, StoreError> {
        build_store_filter(
            self.context.range(),
            &self.tz,
            self.filter_plugin.clone(),
            self.filter_model_names.clone(),
            self.filter_project,
            None,
            self.filter_status,
        )
    }

    fn reload(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.loading_more = false;
        self.next_request_cursor = None;
        self.next_session_cursor = None;
        self.expanded_sessions.clear();
        self.requests.clear();
        self.sessions.clear();
        self.requests_by_id.clear();
        self.request_model.set_vec(Vec::new());
        self.session_model.set_vec(Vec::new());

        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_loading(true);
            data.set_loading_more(false);
            data.set_has_more(false);
            data.set_error_text(SharedString::new());
            data.set_status_filter(to_ui_status(self.filter_status));
            data.set_group_mode(self.group_mode);
        }

        let Ok(filter) = self.current_store_filter() else {
            self.show_error();
            return;
        };
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let range = self.context.range();
        let tz = self.tz.clone();
        let by_sessions = self.group_mode == UiGroupMode::Sessions;
        let selected_model = self.filter_model.clone();
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();

        self.prune_finished_threads();
        let spawned = thread::Builder::new()
            .name("pikatok-ledger-query".into())
            .spawn(move || {
                let result = load_initial(
                    &db_path,
                    &data_dir,
                    range,
                    &tz,
                    &filter,
                    selected_model.as_deref(),
                    by_sessions,
                );
                if let Ok(mut q) = queue.lock() {
                    q.push_back(BgResponse::Initial { generation, result });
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

    fn spawn_load_more(&mut self) {
        if !self.active || self.loading_more {
            return;
        }
        let generation = self.generation;
        let Ok(filter) = self.current_store_filter() else {
            return;
        };
        let db_path = self.context.env.db_path.clone();
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();

        match self.group_mode {
            UiGroupMode::Requests => {
                let Some(cursor) = self.next_request_cursor else {
                    return;
                };
                self.loading_more = true;
                self.set_loading_more_ui(true);
                self.prune_finished_threads();
                if let Ok(handle) = thread::Builder::new()
                    .name("pikatok-ledger-more".into())
                    .spawn(move || {
                        let result = load_more_requests(&db_path, &filter, cursor);
                        if let Ok(mut q) = queue.lock() {
                            q.push_back(BgResponse::MoreRequests { generation, result });
                        }
                        let _ = win_weak.upgrade_in_event_loop(|win| {
                            win.global::<LedgerData>().invoke_poll_results();
                        });
                    })
                {
                    self.bg_threads.push(handle);
                }
            }
            UiGroupMode::Sessions => {
                let Some(cursor) = self.next_session_cursor.clone() else {
                    return;
                };
                self.loading_more = true;
                self.set_loading_more_ui(true);
                self.prune_finished_threads();
                if let Ok(handle) = thread::Builder::new()
                    .name("pikatok-ledger-sessions-more".into())
                    .spawn(move || {
                        let result = load_more_sessions(&db_path, &filter, &cursor);
                        if let Ok(mut q) = queue.lock() {
                            q.push_back(BgResponse::MoreSessions { generation, result });
                        }
                        let _ = win_weak.upgrade_in_event_loop(|win| {
                            win.global::<LedgerData>().invoke_poll_results();
                        });
                    })
                {
                    self.bg_threads.push(handle);
                }
            }
        }
    }

    fn set_loading_more_ui(&self, loading: bool) {
        if let Some(win) = self.context.window.upgrade() {
            win.global::<LedgerData>().set_loading_more(loading);
        }
    }

    fn show_error(&mut self) {
        self.loading_more = false;
        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_loading(false);
            data.set_loading_more(false);
            data.set_has_more(false);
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
                BgResponse::Initial { generation, result } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    match result {
                        Ok(loaded) => self.apply_initial(loaded),
                        Err(_) => self.show_error(),
                    }
                }
                BgResponse::MoreRequests { generation, result } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    self.loading_more = false;
                    self.set_loading_more_ui(false);
                    match result {
                        Ok(page) => self.append_requests(page),
                        Err(_) => self.show_error(),
                    }
                }
                BgResponse::MoreSessions { generation, result } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    self.loading_more = false;
                    self.set_loading_more_ui(false);
                    match result {
                        Ok(page) => self.append_sessions(page),
                        Err(_) => self.show_error(),
                    }
                }
                BgResponse::SessionChildren {
                    generation,
                    session_key,
                    append,
                    result,
                } => {
                    if generation != self.generation || !self.active {
                        continue;
                    }
                    self.apply_session_children(&session_key, append, result);
                }
            }
        }
    }

    fn apply_initial(&mut self, loaded: InitialLoadResult) {
        self.plugin_metas = loaded.plugin_metas;
        self.pricing = loaded.pricing;
        self.filter_model_names = loaded.models;
        self.apply_filter_options(loaded.options);

        let now = Timestamp::now();
        match loaded.data {
            InitialPageData::Requests(page) => {
                self.next_request_cursor = page.next_cursor;
                self.requests = page.rows;
                self.requests_by_id.clear();
                for row in &self.requests {
                    self.requests_by_id.insert(row.row.id, row.row.clone());
                }
                let items: Vec<LedgerRequestItem> = self
                    .requests
                    .iter()
                    .map(|row| self.build_request_item(row, now))
                    .collect();
                self.request_model.set_vec(items);
                if let Some(win) = self.context.window.upgrade() {
                    let data = win.global::<LedgerData>();
                    data.set_loading(false);
                    data.set_has_more(self.next_request_cursor.is_some());
                    data.set_error_text(SharedString::new());
                }
            }
            InitialPageData::Sessions(page) => {
                self.next_session_cursor = page.next_cursor;
                self.sessions = page.rows;
                self.rebuild_session_model();
                if let Some(win) = self.context.window.upgrade() {
                    let data = win.global::<LedgerData>();
                    data.set_loading(false);
                    data.set_has_more(self.next_session_cursor.is_some());
                    data.set_error_text(SharedString::new());
                }
            }
        }

        // 若详情抽屉已打开且当前选中行仍在结果中，刷新抽屉内容
        if let Some(id) = self.selected_request_id {
            if self.requests_by_id.contains_key(&id) {
                self.open_detail(id);
            } else {
                self.close_detail_ui();
            }
        }
    }

    fn apply_filter_options(&mut self, options: FilterOptions) {
        // 项目短名映射（同名附上级目录）
        let project_paths: Vec<&str> = options
            .projects
            .iter()
            .filter_map(|p| p.path.as_deref())
            .collect();
        self.project_names = build_project_display_names(project_paths);

        // 客户端选项
        let mut plugin_ids: Vec<Option<String>> = vec![None];
        let mut plugin_labels: Vec<SharedString> = vec![crate::tr!("全部客户端").into()];
        for id in options.plugins {
            let label = self.plugin_metas.get(&id).name;
            plugin_ids.push(Some(id));
            plugin_labels.push(label.into());
        }
        if let Some(selected) = &self.filter_plugin
            && !plugin_ids
                .iter()
                .any(|item| item.as_deref() == Some(selected.as_str()))
        {
            let label = self.plugin_metas.get(selected).name;
            plugin_ids.push(Some(selected.clone()));
            plugin_labels.push(label.into());
        }
        let selected_plugin_idx = plugin_ids
            .iter()
            .position(|item| item == &self.filter_plugin)
            .unwrap_or(0) as i32;
        self.plugin_option_ids = plugin_ids;

        // 模型选项
        let mut model_values: Vec<Option<String>> = vec![None];
        let mut model_labels: Vec<SharedString> = vec![crate::tr!("全部模型").into()];
        for model in options.models {
            model_labels.push(model.clone().into());
            model_values.push(Some(model));
        }
        if let Some(selected) = &self.filter_model
            && !model_values
                .iter()
                .any(|item| item.as_deref() == Some(selected.as_str()))
        {
            model_labels.push(selected.clone().into());
            model_values.push(Some(selected.clone()));
        }
        let selected_model_idx = model_values
            .iter()
            .position(|item| item == &self.filter_model)
            .unwrap_or(0) as i32;
        self.model_option_values = model_values;

        // 项目选项
        let mut project_ids: Vec<Option<Option<i64>>> = vec![None];
        let mut project_labels: Vec<SharedString> = vec![crate::tr!("全部项目").into()];
        for opt in options.projects {
            let label = match (&opt.project_id, &opt.path) {
                (Some(_), Some(path)) => self
                    .project_names
                    .get(path)
                    .cloned()
                    .unwrap_or_else(|| project_leaf_name(path)),
                (Some(id), None) => crate::tr!("项目 #{}", id),
                (None, _) => crate::tr!("无项目"),
            };
            project_ids.push(Some(opt.project_id));
            project_labels.push(label.into());
        }
        let selected_project_idx = project_ids
            .iter()
            .position(|item| item == &self.filter_project)
            .unwrap_or(0) as i32;
        self.project_option_ids = project_ids;

        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_plugin_options(ModelRc::new(VecModel::from(plugin_labels)));
            data.set_selected_plugin_idx(selected_plugin_idx);
            data.set_model_options(ModelRc::new(VecModel::from(model_labels)));
            data.set_selected_model_idx(selected_model_idx);
            data.set_project_options(ModelRc::new(VecModel::from(project_labels)));
            data.set_selected_project_idx(selected_project_idx);
        }
    }

    fn append_requests(&mut self, page: MultipliedLedgerPage) {
        self.next_request_cursor = page.next_cursor;
        let now = Timestamp::now();
        for row in page.rows {
            let item = self.build_request_item(&row, now);
            self.request_model.push(item);
            self.requests_by_id.insert(row.row.id, row.row.clone());
            self.requests.push(row);
        }
        if let Some(win) = self.context.window.upgrade() {
            win.global::<LedgerData>()
                .set_has_more(self.next_request_cursor.is_some());
        }
    }

    fn append_sessions(&mut self, page: MultipliedSessionPage) {
        self.next_session_cursor = page.next_cursor;
        let now = Timestamp::now();
        let (display_currency, usd_cny_nano) = money_conversion(&self.context.settings.get().money);
        for session in page.rows {
            let item = self.build_session_item(&session, now, display_currency, usd_cny_nano);
            self.session_model.push(item);
            self.sessions.push(session);
        }
        if let Some(win) = self.context.window.upgrade() {
            win.global::<LedgerData>()
                .set_has_more(self.next_session_cursor.is_some());
        }
    }

    fn project_display(&self, path: Option<&str>) -> String {
        match path {
            Some(p) => self
                .project_names
                .get(p)
                .cloned()
                .unwrap_or_else(|| project_leaf_name(p)),
            None => "—".to_owned(),
        }
    }

    fn build_request_item(&self, item: &MultipliedLedgerRow, now: Timestamp) -> LedgerRequestItem {
        let row = &item.row;
        let (time_text, _) = format_timestamp(row.ts, now, &self.tz);
        let cache_write = row
            .tokens
            .cache_write_5m
            .saturating_add(row.tokens.cache_write_1h);
        let tier_badge = format_tier_badge(row, Some(&self.pricing.table));
        let (cost_text, unpriced) = format_row_cost(&row.priced);

        LedgerRequestItem {
            row_id: row.id as i32,
            time_text: time_text.into(),
            project_text: self.project_display(row.project_path.as_deref()).into(),
            model_text: self
                .pricing
                .matcher
                .display_name(row.provider.as_deref(), &row.model)
                .into(),
            input_text: format_u64_commas(row.tokens.input).into(),
            cache_read_text: format_u64_commas(row.tokens.cache_read).into(),
            cache_write_text: format_u64_commas(cache_write).into(),
            output_text: format_u64_commas(row.tokens.output).into(),
            tier_badge: tier_badge.into(),
            cost_text: cost_text.into(),
            multiplied_text: format_row_multiplied(item.multiplied).into(),
            unpriced,
        }
    }

    fn build_session_item(
        &self,
        item: &MultipliedSessionSummary,
        now: Timestamp,
        display_currency: model::Currency,
        usd_cny_nano: i128,
    ) -> LedgerSessionItem {
        let session = &item.summary;
        let key = make_session_key(&session.plugin_id, &session.session);
        let expanded = self.expanded_sessions.contains_key(&key);
        let (time_text, _) = format_timestamp(session.started_at, now, &self.tz);
        let duration_text = format_duration(session.started_at, session.ended_at);
        let total_tokens = total_tokens_for_display(&session.totals.tokens);
        let (cost_text, unpriced) = format_session_cost(
            &session.totals,
            session.unpriced_requests,
            display_currency,
            usd_cny_nano,
        );
        let multiplied_text = format_session_multiplied(
            item.multiplied,
            item.without_multiplier,
            session.totals.requests,
            display_currency,
            usd_cny_nano,
        );

        LedgerSessionItem {
            row_kind: 0,
            session_key: key.into(),
            request_id: -1,
            expanded,
            time_text: time_text.into(),
            project_text: self.project_display(session.project_path.as_deref()).into(),
            duration_text: duration_text.into(),
            requests_text: format_u64_commas(session.totals.requests).into(),
            tokens_text: format_u64_commas(total_tokens).into(),
            cost_text: cost_text.into(),
            multiplied_text: multiplied_text.into(),
            tier_badge: SharedString::new(),
            unpriced,
            loading_children: false,
        }
    }

    fn build_session_child_item(
        &self,
        session_key: &str,
        item: &MultipliedLedgerRow,
        now: Timestamp,
    ) -> LedgerSessionItem {
        let row = &item.row;
        let (time_text, _) = format_timestamp(row.ts, now, &self.tz);
        let total_tokens = total_tokens_for_display(&row.tokens);
        let tier_badge = format_tier_badge(row, Some(&self.pricing.table));
        let (cost_text, unpriced) = format_row_cost(&row.priced);

        LedgerSessionItem {
            row_kind: 1,
            session_key: session_key.into(),
            request_id: row.id as i32,
            expanded: false,
            time_text: time_text.into(),
            project_text: self
                .pricing
                .matcher
                .display_name(row.provider.as_deref(), &row.model)
                .into(),
            duration_text: SharedString::new(),
            requests_text: SharedString::new(),
            tokens_text: format!("{} tok", format_u64_commas(total_tokens)).into(),
            cost_text: cost_text.into(),
            multiplied_text: format_row_multiplied(item.multiplied).into(),
            tier_badge: tier_badge.into(),
            unpriced,
            loading_children: false,
        }
    }

    fn rebuild_session_model(&self) {
        let now = Timestamp::now();
        let (display_currency, usd_cny_nano) = money_conversion(&self.context.settings.get().money);
        let mut flat = Vec::with_capacity(self.sessions.len());
        for session in &self.sessions {
            let key = make_session_key(&session.summary.plugin_id, &session.summary.session);
            flat.push(self.build_session_item(session, now, display_currency, usd_cny_nano));
            if let Some(exp) = self.expanded_sessions.get(&key) {
                for child in &exp.rows {
                    flat.push(self.build_session_child_item(&key, child, now));
                }
                if exp.loading || exp.next_cursor.is_some() {
                    flat.push(LedgerSessionItem {
                        row_kind: 2,
                        session_key: key.into(),
                        request_id: -1,
                        expanded: false,
                        time_text: SharedString::new(),
                        project_text: SharedString::new(),
                        duration_text: SharedString::new(),
                        requests_text: SharedString::new(),
                        tokens_text: SharedString::new(),
                        cost_text: SharedString::new(),
                        multiplied_text: SharedString::new(),
                        tier_badge: SharedString::new(),
                        unpriced: false,
                        loading_children: exp.loading,
                    });
                }
            }
        }
        self.session_model.set_vec(flat);
    }

    fn toggle_session(&mut self, key: &str) {
        if self.expanded_sessions.remove(key).is_some() {
            self.rebuild_session_model();
            return;
        }
        let Some(summary) = self
            .sessions
            .iter()
            .map(|s| &s.summary)
            .find(|s| make_session_key(&s.plugin_id, &s.session) == key)
            .cloned()
        else {
            return;
        };
        self.expanded_sessions.insert(
            key.to_owned(),
            ExpandedSession {
                plugin_id: summary.plugin_id.clone(),
                session: summary.session.clone(),
                rows: Vec::new(),
                next_cursor: None,
                loading: true,
            },
        );
        self.rebuild_session_model();
        self.spawn_session_children(
            key.to_owned(),
            summary.plugin_id,
            summary.session,
            None,
            false,
        );
    }

    fn load_more_session_children(&mut self, key: &str) {
        let Some(exp) = self.expanded_sessions.get_mut(key) else {
            return;
        };
        if exp.loading {
            return;
        }
        let Some(cursor) = exp.next_cursor else {
            return;
        };
        exp.loading = true;
        let plugin_id = exp.plugin_id.clone();
        let session = exp.session.clone();
        self.rebuild_session_model();
        self.spawn_session_children(key.to_owned(), plugin_id, session, Some(cursor), true);
    }

    fn spawn_session_children(
        &mut self,
        session_key: String,
        plugin_id: String,
        session: String,
        cursor: Option<LedgerCursor>,
        append: bool,
    ) {
        let Ok(filter) = build_store_filter(
            self.context.range(),
            &self.tz,
            Some(plugin_id),
            self.filter_model_names.clone(),
            self.filter_project,
            Some(session),
            self.filter_status,
        ) else {
            return;
        };
        let generation = self.generation;
        let db_path = self.context.env.db_path.clone();
        let queue = Arc::clone(&self.bg_queue);
        let win_weak = self.context.window.clone();

        self.prune_finished_threads();
        if let Ok(handle) = thread::Builder::new()
            .name("pikatok-ledger-session-children".into())
            .spawn(move || {
                let result = load_session_children(&db_path, &filter, cursor);
                if let Ok(mut q) = queue.lock() {
                    q.push_back(BgResponse::SessionChildren {
                        generation,
                        session_key,
                        append,
                        result,
                    });
                }
                let _ = win_weak.upgrade_in_event_loop(|win| {
                    win.global::<LedgerData>().invoke_poll_results();
                });
            })
        {
            self.bg_threads.push(handle);
        }
    }

    fn apply_session_children(
        &mut self,
        session_key: &str,
        append: bool,
        result: Result<MultipliedLedgerPage, StoreError>,
    ) {
        let Some(exp) = self.expanded_sessions.get_mut(session_key) else {
            return;
        };
        exp.loading = false;
        match result {
            Ok(page) => {
                exp.next_cursor = page.next_cursor;
                for row in &page.rows {
                    self.requests_by_id.insert(row.row.id, row.row.clone());
                }
                if append {
                    exp.rows.extend(page.rows);
                } else {
                    exp.rows = page.rows;
                }
            }
            Err(_) => {
                exp.next_cursor = None;
            }
        }
        self.rebuild_session_model();
    }

    fn open_detail(&mut self, row_id: i64) {
        let Some(row) = self.requests_by_id.get(&row_id).cloned() else {
            return;
        };
        self.selected_request_id = Some(row_id);

        let now = Timestamp::now();
        let (_, absolute_time) = format_timestamp(row.ts, now, &self.tz);
        let meta = self.plugin_metas.get(&row.plugin_id);
        let color_idx = plugin_color_index(&row.plugin_id);
        let tier_badge = format_tier_badge(&row, Some(&self.pricing.table));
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
            time_text: absolute_time.into(),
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
        if self.group_mode != UiGroupMode::Requests || self.requests.is_empty() {
            return;
        }
        let len = self.requests.len();
        let next_idx = match self
            .selected_request_id
            .and_then(|id| self.requests.iter().position(|r| r.row.id == id))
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
        let target_id = self.requests[next_idx].row.id;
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

    fn on_plugin_changed(&mut self, idx: i32) {
        let next = self
            .plugin_option_ids
            .get(idx.max(0) as usize)
            .cloned()
            .flatten();
        if next != self.filter_plugin {
            self.filter_plugin = next;
            if self.active {
                self.reload();
            }
        }
    }

    fn on_model_changed(&mut self, idx: i32) {
        let next = self
            .model_option_values
            .get(idx.max(0) as usize)
            .cloned()
            .flatten();
        if next != self.filter_model {
            self.filter_model = next;
            if self.active {
                self.reload();
            }
        }
    }

    fn on_project_changed(&mut self, idx: i32) {
        let next = self
            .project_option_ids
            .get(idx.max(0) as usize)
            .copied()
            .flatten();
        if next != self.filter_project {
            self.filter_project = next;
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

    fn on_group_mode_changed(&mut self, mode: UiGroupMode) {
        if mode != self.group_mode {
            self.group_mode = mode;
            if let Some(win) = self.context.window.upgrade() {
                win.global::<LedgerData>().set_group_mode(mode);
            }
            if self.active {
                self.reload();
            }
        }
    }

    fn signal_affects_range(&self, signal: &ChangeSignal) -> bool {
        let range = self.context.range();
        match signal {
            ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => days
                .iter()
                .any(|&day| day >= range.start && day <= range.end),
            // 配置倍率与切换记录决定“按配置倍率”列，与范围内有无新用量无关
            ChangeSignal::PricerApplied
            | ChangeSignal::Repriced
            | ChangeSignal::RollupRebuilt
            | ChangeSignal::ProfileChanged { .. }
            | ChangeSignal::SwitchLogged { .. } => true,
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
        if let Some(win) = self.context.window.upgrade() {
            win.global::<LedgerData>().set_open_dropdown(0);
        }
    }

    fn range_changed(&mut self, _range: DateRange) {
        if self.active {
            self.reload();
        }
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if self.active && self.signal_affects_range(signal) {
            self.reload();
        }
    }

    fn navigate(&mut self, target: &Navigation) {
        let Navigation::Ledger(filter) = target else {
            return;
        };
        self.filter_plugin = None;
        self.filter_model = None;
        self.filter_project = None;
        self.filter_status = StoreStatusFilter::All;
        self.group_mode = UiGroupMode::Requests;

        match filter {
            NavLedgerFilter::Plugin(id) => self.filter_plugin = Some(id.clone()),
            NavLedgerFilter::Model(model) => self.filter_model = Some(model.clone()),
            NavLedgerFilter::HighTier => self.filter_status = StoreStatusFilter::HighTier,
            NavLedgerFilter::Unpriced => self.filter_status = StoreStatusFilter::Unpriced,
        }

        if let Some(win) = self.context.window.upgrade() {
            let data = win.global::<LedgerData>();
            data.set_status_filter(to_ui_status(self.filter_status));
            data.set_group_mode(self.group_mode);
            data.set_open_dropdown(0);
        }

        if self.active {
            self.reload();
        }
    }
}

fn make_session_key(plugin_id: &str, session: &str) -> String {
    format!("{plugin_id}\u{001f}{session}")
}

fn to_ui_status(status: StoreStatusFilter) -> UiStatusFilter {
    match status {
        StoreStatusFilter::All => UiStatusFilter::All,
        StoreStatusFilter::HighTier => UiStatusFilter::HighTier,
        StoreStatusFilter::Unpriced => UiStatusFilter::Unpriced,
    }
}

fn from_ui_status(status: UiStatusFilter) -> StoreStatusFilter {
    match status {
        UiStatusFilter::All => StoreStatusFilter::All,
        UiStatusFilter::HighTier => StoreStatusFilter::HighTier,
        UiStatusFilter::Unpriced => StoreStatusFilter::Unpriced,
    }
}
