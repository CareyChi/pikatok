//! 价格视图与重算进度的数据接入（ui.md §4.5；dev-ui.md U07）。

pub mod model;

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    sync::Arc,
    thread,
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::Zoned;
use pricing::{
    ModelChange, PriceError, PriceTable, load_overrides, merge_overrides, save_overrides,
};
use quota::{HttpClient, UreqClient};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use store::{ChangeSignal, open_read_only, query_unpriced_models};

use self::model::{
    ALL_SERVICE_TIERS, ERR_LOAD_FAILED, ERR_OVERRIDE_CORRUPT, ERR_SAVE_FAILED, EditGroupDraft,
    EditTierDraft, LoadState, LoadedPricingData, ModelOrigin, PendingNavigation, PricingState,
    RepriceStatus, STEP_CHART_HEIGHT, STEP_CHART_WIDTH, Selection, UpdateStatus, basis_label,
    build_step_chart, currency_code, format_micro_price, format_thousands, service_tier_from_index,
    service_tier_index, service_tier_label,
};
use super::{
    ui::{
        MainWindow, PricingAxisLabel, PricingChangeItem, PricingData, PricingEditGroup,
        PricingEditTier, PricingGroupCard, PricingLoadState, PricingModelDetail, PricingModelItem,
        PricingModelSource, PricingRepriceState, PricingTierRow, PricingUnpricedItem,
        PricingUpdateFailure, PricingUpdateState,
    },
    views::{Navigation, ViewContext, ViewModule},
};
use crate::{
    price_update::{PriceApply, PriceCheck, apply_price_update, check_price_update},
    pricing_sync::{load_builtin, overrides_path},
    update_check::CheckFailure,
};

/// 价格覆盖保存后通知外部执行重算的窄接口（装配时注入实现）。
pub trait RepriceTrigger {
    fn trigger_reprice(&self);
}

impl<F: Fn()> RepriceTrigger for F {
    fn trigger_reprice(&self) {
        self();
    }
}

enum BackgroundEvent {
    Loaded {
        seq: u64,
        result: Result<LoadedPricingData, String>,
    },
    Saved {
        result: Result<(PriceTable, PriceTable, Option<String>), String>,
    },
    UpdateChecked(PriceCheck),
    UpdateApplied(Result<PriceApply, PriceError>),
}

pub struct Pricing {
    pub context: ViewContext,
    state: PricingState,
    reprice_trigger: Option<Box<dyn RepriceTrigger>>,
    http: Arc<dyn HttpClient>,
    bg_tx: Sender<BackgroundEvent>,
    bg_rx: Receiver<BackgroundEvent>,
    load_seq: u64,
    workers: Vec<thread::JoinHandle<()>>,
}

impl Drop for Pricing {
    fn drop(&mut self) {
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

impl Pricing {
    /// 创建价格视图模块并注册 `PricingData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let (bg_tx, bg_rx) = unbounded();
        let module = Rc::new(RefCell::new(Self {
            context,
            state: PricingState::default(),
            reprice_trigger: None,
            http: Arc::new(UreqClient),
            bg_tx,
            bg_rx,
            load_seq: 0,
            workers: Vec::new(),
        }));

        bind_callbacks(window, Rc::downgrade(&module));
        sync_options(window);
        sync_ui(window, &module.borrow().state, true);
        sync_update(window, &module.borrow().state.update);
        module
    }

    /// 注入“价格已保存，请重算”的触发器。
    pub fn set_reprice_trigger(&mut self, trigger: Box<dyn RepriceTrigger>) {
        self.reprice_trigger = Some(trigger);
    }

    /// 替换价格表下载使用的 HTTP 客户端（测试注入假实现）。
    pub fn set_http_client(&mut self, http: Arc<dyn HttpClient>) {
        self.http = http;
    }

    /// 接收外部重算进度（已完成数、总数）并刷新标题栏指示器。
    pub fn report_reprice_progress(&mut self, done: u64, total: u64) {
        self.state.set_reprice_progress(done, total);
        self.sync_reprice_only();
    }

    /// 接收外部重算结束结果（`Ok(())` 为成功，`Err(message)` 为失败）。
    pub fn report_reprice_finished(&mut self, result: Result<(), String>) {
        self.state.set_reprice_finished(result);
        self.sync_reprice_only();
    }

    /// 消费后台线程送回的加载、保存与价格更新结果。
    pub fn poll_background(&mut self) {
        self.reap_finished_workers();
        let mut changed = false;
        let mut rebuild_editor = false;
        let mut trigger_reprice = false;
        let mut reload = false;
        let mut recheck = false;
        let mut update_changed = false;

        while let Ok(event) = self.bg_rx.try_recv() {
            match event {
                BackgroundEvent::Loaded { seq, result } => {
                    if seq != self.load_seq {
                        continue;
                    }
                    match result {
                        Ok(data) => {
                            let had_editor = self.state.editor.is_some();
                            self.state.apply_loaded(data, today_date());
                            rebuild_editor = !had_editor && self.state.editor.is_some();
                        }
                        Err(error) => {
                            self.state.apply_load_error(error);
                        }
                    }
                    changed = true;
                }
                BackgroundEvent::Saved { result } => {
                    match result {
                        Ok((overrides, effective, select_id)) => {
                            self.state.commit_saved(overrides, effective, select_id);
                            trigger_reprice = true;
                        }
                        Err(error) => {
                            self.state.fail_save(error);
                        }
                    }
                    changed = true;
                }
                BackgroundEvent::UpdateChecked(result) => {
                    self.state.update = result.into();
                    update_changed = true;
                }
                BackgroundEvent::UpdateApplied(result) => {
                    match result {
                        Ok(PriceApply::Saved) => {
                            self.state.update = UpdateStatus::Idle;
                            reload = true;
                            trigger_reprice = true;
                        }
                        Ok(PriceApply::Stale) => {
                            self.state.update = UpdateStatus::Idle;
                            recheck = true;
                        }
                        Err(error) => {
                            eprintln!("保存价格更新失败：{error}");
                            if let UpdateStatus::Available {
                                applying,
                                save_failed,
                                ..
                            } = &mut self.state.update
                            {
                                *applying = false;
                                *save_failed = true;
                            }
                        }
                    }
                    update_changed = true;
                }
            }
        }

        if changed {
            self.sync_all(rebuild_editor);
        }
        if update_changed {
            self.sync_update_only();
        }
        if reload {
            self.start_load();
        }
        if recheck {
            self.start_update_check();
        }
        if trigger_reprice && let Some(trigger) = &self.reprice_trigger {
            trigger.trigger_reprice();
        }
    }

    fn reap_finished_workers(&mut self) {
        let mut i = 0;
        while i < self.workers.len() {
            if self.workers[i].is_finished() {
                let handle = self.workers.swap_remove(i);
                let _ = handle.join();
            } else {
                i += 1;
            }
        }
    }

    fn start_load(&mut self) {
        self.reap_finished_workers();
        self.load_seq = self.load_seq.wrapping_add(1);
        let seq = self.load_seq;
        self.state.load_state = LoadState::Loading;
        self.sync_all(false);

        let data_dir = self.context.env.data_dir.clone();
        let db_path = self.context.env.db_path.clone();
        let tx = self.bg_tx.clone();
        let window = self.context.window.clone();

        let spawn_result = thread::Builder::new()
            .name("pikatok-pricing-load".into())
            .spawn(move || {
                let result = load_pricing_snapshot(&data_dir, &db_path);
                let _ = tx.send(BackgroundEvent::Loaded { seq, result });
                let _ = window.upgrade_in_event_loop(|win| {
                    win.global::<PricingData>().invoke_poll_background();
                });
            });

        match spawn_result {
            Ok(handle) => self.workers.push(handle),
            Err(error) => {
                self.state
                    .apply_load_error(format!("{ERR_LOAD_FAILED}：{error}"));
                self.sync_all(false);
            }
        }
    }

    fn spawn_save(
        &mut self,
        overrides: PriceTable,
        effective: PriceTable,
        select_model_id: Option<String>,
    ) {
        self.reap_finished_workers();
        self.state.saving = true;
        self.state.save_error = None;
        self.sync_all(false);

        let path = overrides_path(&self.context.env.data_dir);
        let tx = self.bg_tx.clone();
        let window = self.context.window.clone();

        let spawn_result = thread::Builder::new()
            .name("pikatok-pricing-save".into())
            .spawn(move || {
                let result = save_overrides(&path, &overrides)
                    .map(|()| (overrides, effective, select_model_id))
                    .map_err(|error| format!("{ERR_SAVE_FAILED}：{error}"));
                let _ = tx.send(BackgroundEvent::Saved { result });
                let _ = window.upgrade_in_event_loop(|win| {
                    win.global::<PricingData>().invoke_poll_background();
                });
            });

        match spawn_result {
            Ok(handle) => self.workers.push(handle),
            Err(error) => {
                self.state.fail_save(format!("{ERR_SAVE_FAILED}：{error}"));
                self.sync_all(false);
            }
        }
    }

    /// 只在用户点击时联网。请求最长等到超时，退出时不等它。
    fn start_update_check(&mut self) {
        if matches!(
            self.state.update,
            UpdateStatus::Checking | UpdateStatus::Available { applying: true, .. }
        ) {
            return;
        }
        self.state.update = UpdateStatus::Checking;
        self.sync_update_only();

        let http = Arc::clone(&self.http);
        let data_dir = self.context.env.data_dir.clone();
        let tx = self.bg_tx.clone();
        let window = self.context.window.clone();
        thread::Builder::new()
            .name("pikatok-price-check".into())
            .spawn(move || {
                let result = check_price_update(http.as_ref(), &data_dir);
                let _ = tx.send(BackgroundEvent::UpdateChecked(result));
                let _ = window.upgrade_in_event_loop(|win| {
                    win.global::<PricingData>().invoke_poll_background();
                });
            })
            .expect("启动价格检查线程失败");
    }

    fn start_update_apply(&mut self) {
        let UpdateStatus::Available {
            update,
            applying,
            save_failed,
        } = &mut self.state.update
        else {
            return;
        };
        if *applying {
            return;
        }
        *applying = true;
        *save_failed = false;
        let update = Arc::clone(update);
        self.sync_update_only();

        let data_dir = self.context.env.data_dir.clone();
        let tx = self.bg_tx.clone();
        let window = self.context.window.clone();
        let handle = thread::Builder::new()
            .name("pikatok-price-apply".into())
            .spawn(move || {
                let result = apply_price_update(&data_dir, &update);
                let _ = tx.send(BackgroundEvent::UpdateApplied(result));
                let _ = window.upgrade_in_event_loop(|win| {
                    win.global::<PricingData>().invoke_poll_background();
                });
            })
            .expect("启动价格保存线程失败");
        self.workers.push(handle);
    }

    fn cancel_update(&mut self) {
        if matches!(
            self.state.update,
            UpdateStatus::Available {
                applying: false,
                ..
            }
        ) {
            self.state.update = UpdateStatus::Idle;
            self.sync_update_only();
        }
    }

    fn sync_update_only(&self) {
        if let Some(window) = self.context.window.upgrade() {
            sync_update(&window, &self.state.update);
        }
    }

    fn sync_all(&self, rebuild_editor: bool) {
        if let Some(window) = self.context.window.upgrade() {
            sync_ui(&window, &self.state, rebuild_editor);
        }
    }

    fn sync_reprice_only(&self) {
        if let Some(window) = self.context.window.upgrade() {
            sync_reprice(&window.global::<PricingData>(), &self.state.reprice);
        }
    }
}

impl ViewModule for Pricing {
    fn activate(&mut self) {
        self.start_load();
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if self.state.editor.is_some() || self.state.saving {
            return;
        }
        if matches!(
            signal,
            ChangeSignal::Usage { .. }
                | ChangeSignal::PricerApplied
                | ChangeSignal::Repriced
                | ChangeSignal::Purged { .. }
        ) {
            self.start_load();
        }
    }

    fn navigate(&mut self, target: &Navigation) {
        if let Navigation::Pricing { provider, model } = target {
            self.state.handle_navigation(
                PendingNavigation {
                    provider: provider.clone(),
                    model: model.clone(),
                },
                today_date(),
            );
            self.sync_all(true);
        }
    }
}

/// 在后台线程加载内置层、用户覆盖文件与未定价模型列表。
fn load_pricing_snapshot(data_dir: &Path, db_path: &Path) -> Result<LoadedPricingData, String> {
    let layer = load_builtin(data_dir).map_err(|error| format!("{ERR_LOAD_FAILED}：{error}"))?;
    let update_error = layer.update_error.map(|error| error.to_string());
    let builtin = layer.table;
    let path: PathBuf = overrides_path(data_dir);
    let (overrides, effective, override_error) = match load_overrides(&path) {
        Ok(Some(table)) => match merge_overrides(&builtin, &table) {
            Ok(merged) => (table, merged, None),
            Err(error) => (
                PriceTable { models: Vec::new() },
                builtin.clone(),
                Some(format!("{ERR_OVERRIDE_CORRUPT}：{error}")),
            ),
        },
        Ok(None) => (PriceTable { models: Vec::new() }, builtin.clone(), None),
        Err(error) => (
            PriceTable { models: Vec::new() },
            builtin.clone(),
            Some(format!("{ERR_OVERRIDE_CORRUPT}：{error}")),
        ),
    };

    let unpriced = if db_path.exists() {
        let conn =
            open_read_only(db_path).map_err(|error| format!("{ERR_LOAD_FAILED}：{error}"))?;
        query_unpriced_models(&conn).map_err(|error| format!("{ERR_LOAD_FAILED}：{error}"))?
    } else {
        Vec::new()
    };

    Ok(LoadedPricingData {
        builtin,
        overrides,
        effective,
        override_error,
        update_error,
        unpriced,
    })
}

fn today_date() -> jiff::civil::Date {
    Zoned::now().date()
}

fn bind_callbacks(window: &MainWindow, weak: Weak<RefCell<Pricing>>) {
    let data = window.global::<PricingData>();

    {
        let weak = weak.clone();
        data.on_poll_background(move || {
            if let Some(module) = weak.upgrade() {
                module.borrow_mut().poll_background();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_check_update(move || {
            if let Some(module) = weak.upgrade() {
                module.borrow_mut().start_update_check();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_apply_update(move || {
            if let Some(module) = weak.upgrade() {
                module.borrow_mut().start_update_apply();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_cancel_update(move || {
            if let Some(module) = weak.upgrade() {
                module.borrow_mut().cancel_update();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_search_changed(move |query| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.state.set_search_query(query.to_string());
                m.sync_all(false);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_retry_load(move || {
            if let Some(module) = weak.upgrade() {
                module.borrow_mut().start_load();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_select_unpriced(move |idx| {
            if let Some(module) = weak.upgrade()
                && idx >= 0
            {
                let mut m = module.borrow_mut();
                m.state.select_unpriced_index(idx as usize);
                m.sync_all(false);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_select_model(move |idx| {
            if let Some(module) = weak.upgrade()
                && idx >= 0
            {
                let mut m = module.borrow_mut();
                m.state.select_model_index(idx as usize);
                m.sync_all(false);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_move_selection(move |delta| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.state.move_selection(delta);
                m.sync_all(false);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_start_new_model(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.state.start_new_model(today_date());
                m.sync_all(true);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_start_add_unpriced(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.state.start_add_selected_unpriced(today_date());
                m.sync_all(true);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_start_edit_selected(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.state.start_edit_selected();
                m.sync_all(true);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_restore_builtin(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                let Some(id) = m.state.selected_model().map(|model| model.id.clone()) else {
                    return;
                };
                match m.state.prepare_remove_override(&id) {
                    Ok((overrides, effective)) => {
                        m.spawn_save(overrides, effective, Some(id));
                    }
                    Err(error) => {
                        m.state.fail_save(error);
                        m.sync_all(false);
                    }
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_delete_custom(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                let Some(id) = m.state.selected_model().map(|model| model.id.clone()) else {
                    return;
                };
                match m.state.prepare_remove_override(&id) {
                    Ok((overrides, effective)) => {
                        m.spawn_save(overrides, effective, None);
                    }
                    Err(error) => {
                        m.state.fail_save(error);
                        m.sync_all(false);
                    }
                }
            }
        });
    }

    // —— 编辑表单回调 ——
    {
        let weak = weak.clone();
        data.on_edit_id_changed(move |val| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.id = val.to_string();
                }
                m.state.editor_errors.id.clear();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_provider_changed(move |val| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.provider = val.to_string();
                }
                m.state.editor_errors.provider.clear();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_currency_changed(move |idx| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.currency = if idx == 1 {
                        ::model::Currency::Cny
                    } else {
                        ::model::Currency::Usd
                    };
                }
                if let Some(win) = m.context.window.upgrade() {
                    let g = win.global::<PricingData>();
                    let cur = m
                        .state
                        .editor
                        .as_ref()
                        .map(|e| e.currency)
                        .unwrap_or(::model::Currency::Usd);
                    g.set_edit_currency_index(if cur == ::model::Currency::Cny { 1 } else { 0 });
                    g.set_edit_currency_text(currency_code(cur).into());
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_basis_changed(move |idx| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.basis = if idx == 1 {
                        pricing::Basis::InputOnly
                    } else {
                        pricing::Basis::PromptTotal
                    };
                }
                if let Some(win) = m.context.window.upgrade() {
                    let g = win.global::<PricingData>();
                    let basis = m
                        .state
                        .editor
                        .as_ref()
                        .map(|e| e.basis)
                        .unwrap_or(pricing::Basis::PromptTotal);
                    g.set_edit_basis_index(if basis == pricing::Basis::InputOnly {
                        1
                    } else {
                        0
                    });
                    g.set_edit_basis_text(basis_label(basis).into());
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_matches_changed(move |val| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.matches = val.to_string();
                }
                m.state.editor_errors.matches.clear();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_source_url_changed(move |val| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.source_url = val.to_string();
                }
                m.state.editor_errors.source_url.clear();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_checked_changed(move |val| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.checked = val.to_string();
                }
                m.state.editor_errors.checked.clear();
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_add_group(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.groups.push(EditGroupDraft {
                        from: today_date().to_string(),
                        service_tier: ::model::ServiceTier::Standard,
                        tiers: vec![EditTierDraft::default()],
                    });
                }
                m.state.editor_errors = self::model::EditValidationErrors::default();
                m.sync_all(true);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_remove_group(move |gidx| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut()
                    && (gidx as usize) < editor.groups.len()
                {
                    editor.groups.remove(gidx as usize);
                }
                m.state.editor_errors = self::model::EditValidationErrors::default();
                m.sync_all(true);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_group_from_changed(move |gidx, val| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(group) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                {
                    group.from = val.to_string();
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_group_service_tier_changed(move |gidx, tidx| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(group) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                {
                    group.service_tier = service_tier_from_index(tidx);
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_add_tier(move |gidx| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(group) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                {
                    group.tiers.push(EditTierDraft::default());
                }
                m.state.editor_errors = self::model::EditValidationErrors::default();
                m.sync_all(true);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_remove_tier(move |gidx, tidx| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
                && tidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(group) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                    && (tidx as usize) < group.tiers.len()
                {
                    group.tiers.remove(tidx as usize);
                }
                m.state.editor_errors = self::model::EditValidationErrors::default();
                m.sync_all(true);
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_tier_field_changed(move |gidx, tidx, field_idx, val| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
                && tidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(tier) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                    .and_then(|g| g.tiers.get_mut(tidx as usize))
                {
                    let text = val.to_string();
                    match field_idx {
                        0 => tier.prompt_max = text,
                        1 => tier.output_max = text,
                        2 => tier.input = text,
                        3 => tier.output = text,
                        4 => tier.cache_read = text,
                        5 => tier.cache_write_5m = text,
                        6 => tier.cache_write_1h = text,
                        _ => {}
                    }
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_save_edit(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                match m.state.prepare_save() {
                    Some((overrides, effective, model_id)) => {
                        m.spawn_save(overrides, effective, Some(model_id));
                    }
                    None => {
                        m.sync_all(true);
                    }
                }
            }
        });
    }

    {
        let weak = weak;
        data.on_cancel_edit(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.state.cancel_edit();
                m.sync_all(true);
            }
        });
    }
}

fn sync_options(window: &MainWindow) {
    let data = window.global::<PricingData>();
    data.set_currency_options(ModelRc::new(VecModel::from(vec![
        SharedString::from("USD"),
        SharedString::from("CNY"),
    ])));
    data.set_basis_options(ModelRc::new(VecModel::from(vec![
        SharedString::from(basis_label(pricing::Basis::PromptTotal)),
        SharedString::from(basis_label(pricing::Basis::InputOnly)),
    ])));
    let tier_opts: Vec<SharedString> = ALL_SERVICE_TIERS
        .iter()
        .map(|&tier| SharedString::from(service_tier_label(tier)))
        .collect();
    data.set_service_tier_options(ModelRc::new(VecModel::from(tier_opts)));
}

/// 将 `PricingState` 同步到 `PricingData`（供运行时与离屏渲染测试共用）。
pub(crate) fn sync_ui(window: &MainWindow, state: &PricingState, rebuild_editor: bool) {
    let data = window.global::<PricingData>();

    match &state.load_state {
        LoadState::Loading => {
            data.set_load_state(PricingLoadState::Loading);
            data.set_load_error(SharedString::new());
        }
        LoadState::Ready => {
            data.set_load_state(PricingLoadState::Ready);
            data.set_load_error(SharedString::new());
        }
        LoadState::Error(msg) => {
            data.set_load_state(PricingLoadState::Error);
            data.set_load_error(msg.as_str().into());
        }
    }

    data.set_override_error(state.override_error.as_deref().unwrap_or_default().into());
    data.set_update_error(state.update_error.as_deref().unwrap_or_default().into());

    if data.get_search_query().as_str() != state.search_query.as_str() {
        data.set_search_query(state.search_query.as_str().into());
    }

    // 左栏：未定价分组与已定价列表
    let unpriced = state.filtered_unpriced();
    data.set_unpriced_count_text(unpriced.len().to_string().into());
    let unpriced_items: Vec<PricingUnpricedItem> = unpriced
        .iter()
        .map(|item| PricingUnpricedItem {
            model: item.model.as_str().into(),
            requests_text: format_thousands(item.requests).into(),
            selected: matches!(&state.selection, Selection::Unpriced(name) if name == &item.model),
        })
        .collect();

    let models = state.filtered_models();
    let model_items: Vec<PricingModelItem> = models
        .iter()
        .map(|model| PricingModelItem {
            id: model.id.as_str().into(),
            provider: model.provider.as_str().into(),
            source: to_slint_source(state.model_origin(&model.id)),
            selected: matches!(&state.selection, Selection::Model(id) if id == &model.id),
        })
        .collect();

    data.set_list_empty(unpriced_items.is_empty() && model_items.is_empty());
    data.set_unpriced_models(ModelRc::new(VecModel::from(unpriced_items)));
    data.set_models(ModelRc::new(VecModel::from(model_items)));

    // 右栏：未定价预览或模型详情
    if let Some(unpriced_item) = state.selected_unpriced() {
        data.set_has_selected_unpriced(true);
        data.set_selected_unpriced_model(unpriced_item.model.as_str().into());
        data.set_selected_unpriced_requests(format_thousands(unpriced_item.requests).into());
        data.set_has_selected_model(false);
    } else if let Some(model) = state.selected_model() {
        data.set_has_selected_unpriced(false);
        data.set_has_selected_model(true);
        data.set_detail(build_detail(model, state.model_origin(&model.id)));
    } else {
        data.set_has_selected_unpriced(false);
        data.set_has_selected_model(false);
    }

    // 编辑状态
    data.set_saving(state.saving);
    data.set_save_error(state.save_error.as_deref().unwrap_or_default().into());
    data.set_editing(state.editor.is_some());

    if rebuild_editor && let Some(editor) = state.editor.as_ref() {
        data.set_edit_is_new(editor.is_new);
        data.set_edit_id(editor.id.as_str().into());
        data.set_edit_id_readonly(!editor.is_new);
        data.set_edit_provider(editor.provider.as_str().into());
        data.set_edit_currency_index(if editor.currency == ::model::Currency::Cny {
            1
        } else {
            0
        });
        data.set_edit_currency_text(currency_code(editor.currency).into());
        data.set_edit_basis_index(if editor.basis == pricing::Basis::InputOnly {
            1
        } else {
            0
        });
        data.set_edit_basis_text(basis_label(editor.basis).into());
        data.set_edit_matches(editor.matches.as_str().into());
        data.set_edit_source_url(editor.source_url.as_str().into());
        data.set_edit_checked(editor.checked.as_str().into());

        data.set_edit_id_error(state.editor_errors.id.as_str().into());
        data.set_edit_provider_error(state.editor_errors.provider.as_str().into());
        data.set_edit_matches_error(state.editor_errors.matches.as_str().into());
        data.set_edit_source_url_error(state.editor_errors.source_url.as_str().into());
        data.set_edit_checked_error(state.editor_errors.checked.as_str().into());
        data.set_edit_groups_error(state.editor_errors.groups_error.as_str().into());

        let groups: Vec<PricingEditGroup> = editor
            .groups
            .iter()
            .enumerate()
            .map(|(gidx, group)| {
                let group_err = state
                    .editor_errors
                    .group_errors
                    .get(gidx)
                    .map(String::as_str)
                    .unwrap_or_default();
                let tiers: Vec<PricingEditTier> = group
                    .tiers
                    .iter()
                    .enumerate()
                    .map(|(tidx, tier)| {
                        let tier_err = state
                            .editor_errors
                            .tier_errors
                            .get(gidx)
                            .and_then(|v| v.get(tidx))
                            .map(String::as_str)
                            .unwrap_or_default();
                        PricingEditTier {
                            prompt_max: tier.prompt_max.as_str().into(),
                            output_max: tier.output_max.as_str().into(),
                            input_price: tier.input.as_str().into(),
                            output_price: tier.output.as_str().into(),
                            cache_read_price: tier.cache_read.as_str().into(),
                            cache_write_5m_price: tier.cache_write_5m.as_str().into(),
                            cache_write_1h_price: tier.cache_write_1h.as_str().into(),
                            error_text: tier_err.into(),
                        }
                    })
                    .collect();
                PricingEditGroup {
                    from_date: group.from.as_str().into(),
                    service_tier_index: service_tier_index(group.service_tier),
                    service_tier_text: service_tier_label(group.service_tier).into(),
                    error_text: group_err.into(),
                    tiers: ModelRc::new(VecModel::from(tiers)),
                }
            })
            .collect();
        data.set_edit_groups(ModelRc::new(VecModel::from(groups)));
    }

    sync_reprice(&data, &state.reprice);
}

/// 同步在线更新区。只在其状态变化时调用，避免重置改动列表的滚动位置。
fn sync_update(window: &MainWindow, status: &UpdateStatus) {
    let data = window.global::<PricingData>();
    let mut changes = Vec::new();
    let mut apply_failed = false;
    let state = match status {
        UpdateStatus::Idle => PricingUpdateState::Idle,
        UpdateStatus::Checking => PricingUpdateState::Checking,
        UpdateStatus::NoChanges => PricingUpdateState::NoChanges,
        UpdateStatus::NotPublished => PricingUpdateState::NotPublished,
        UpdateStatus::Failed(failure) => {
            data.set_update_failure(match failure {
                CheckFailure::Network => PricingUpdateFailure::Network,
                CheckFailure::Status(status) => {
                    data.set_update_status((*status).into());
                    PricingUpdateFailure::Status
                }
                CheckFailure::Response => PricingUpdateFailure::Response,
            });
            PricingUpdateState::Failed
        }
        UpdateStatus::Available {
            update,
            applying,
            save_failed,
        } => {
            changes = update
                .changes()
                .iter()
                .map(|change| {
                    let (id, added) = match change {
                        ModelChange::Added { id, .. } => (id, true),
                        ModelChange::Replaced { id, .. } => (id, false),
                    };
                    PricingChangeItem {
                        id: id.as_str().into(),
                        added,
                    }
                })
                .collect();
            apply_failed = *save_failed;
            if *applying {
                PricingUpdateState::Applying
            } else {
                PricingUpdateState::Available
            }
        }
    };
    data.set_update_changes(ModelRc::new(VecModel::from(changes)));
    data.set_update_apply_failed(apply_failed);
    data.set_update_state(state);
}

fn sync_reprice(data: &PricingData<'_>, status: &RepriceStatus) {
    match status {
        RepriceStatus::Idle => {
            data.set_reprice_state(PricingRepriceState::Idle);
            data.set_reprice_progress(0.0);
            data.set_reprice_indeterminate(false);
            data.set_reprice_label(SharedString::new());
            data.set_reprice_error(SharedString::new());
        }
        RepriceStatus::Running { done, total } => {
            data.set_reprice_state(PricingRepriceState::Running);
            if *total == 0 {
                data.set_reprice_indeterminate(true);
                data.set_reprice_progress(0.0);
                data.set_reprice_label(crate::tr!("重算中").into());
            } else {
                data.set_reprice_indeterminate(false);
                let progress = (*done as f64 / *total as f64).clamp(0.0, 1.0) as f32;
                data.set_reprice_progress(progress);
                data.set_reprice_label(crate::tr!("重算 {}/{}", done, total).into());
            }
            data.set_reprice_error(SharedString::new());
        }
        RepriceStatus::Failed(msg) => {
            data.set_reprice_state(PricingRepriceState::Failed);
            data.set_reprice_progress(0.0);
            data.set_reprice_indeterminate(false);
            data.set_reprice_label(SharedString::new());
            data.set_reprice_error(msg.as_str().into());
        }
    }
}

fn to_slint_source(origin: ModelOrigin) -> PricingModelSource {
    match origin {
        ModelOrigin::Builtin => PricingModelSource::Builtin,
        ModelOrigin::Overridden => PricingModelSource::Overridden,
        ModelOrigin::Custom => PricingModelSource::Custom,
    }
}

fn build_detail(model: &pricing::PriceModel, origin: ModelOrigin) -> PricingModelDetail {
    let currency = model.currency;
    let unit_label = format!("{} / 1M", currency_code(currency));

    let groups: Vec<PricingGroupCard> = model
        .groups
        .iter()
        .map(|group| {
            let chart =
                build_step_chart(&group.tiers, currency, STEP_CHART_WIDTH, STEP_CHART_HEIGHT);
            let x_labels: Vec<PricingAxisLabel> = chart
                .x_labels
                .into_iter()
                .map(|(x_ratio, text)| PricingAxisLabel {
                    x_ratio,
                    text: text.into(),
                })
                .collect();

            let tiers: Vec<PricingTierRow> = group
                .tiers
                .iter()
                .enumerate()
                .map(|(idx, tier)| PricingTierRow {
                    tier_label: format!("T{}", idx + 1).into(),
                    high_tier: idx >= 1,
                    prompt_max: tier
                        .prompt_max
                        .map(format_thousands)
                        .unwrap_or_else(|| crate::tr!("无上限"))
                        .into(),
                    output_max: tier
                        .output_max
                        .map(format_thousands)
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                    input_price: tier
                        .input
                        .map(|v| format_micro_price(v, currency))
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                    output_price: tier
                        .output
                        .map(|v| format_micro_price(v, currency))
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                    cache_read_price: tier
                        .cache_read
                        .map(|v| format_micro_price(v, currency))
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                    cache_write_5m_price: tier
                        .cache_write_5m
                        .map(|v| format_micro_price(v, currency))
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                    cache_write_1h_price: tier
                        .cache_write_1h
                        .map(|v| format_micro_price(v, currency))
                        .unwrap_or_else(|| "—".to_owned())
                        .into(),
                })
                .collect();

            PricingGroupCard {
                from_date: group.from.to_string().into(),
                service_tier: service_tier_label(group.service_tier).into(),
                unit_label: unit_label.as_str().into(),
                chart_has_data: chart.has_data,
                chart_path: chart.path.into(),
                chart_thresholds: ModelRc::new(VecModel::from(chart.thresholds)),
                chart_x_labels: ModelRc::new(VecModel::from(x_labels)),
                chart_y_max: chart.y_max.into(),
                chart_y_min: chart.y_min.into(),
                tiers: ModelRc::new(VecModel::from(tiers)),
            }
        })
        .collect();

    PricingModelDetail {
        id: model.id.as_str().into(),
        provider: if model.provider.is_empty() {
            "—".into()
        } else {
            model.provider.as_str().into()
        },
        source: to_slint_source(origin),
        currency: currency_code(currency).into(),
        basis_label: basis_label(model.basis).into(),
        matches_text: model.matches.join(", ").into(),
        source_url: model.source_url.as_str().into(),
        checked: model.checked.to_string().into(),
        can_restore_builtin: origin == ModelOrigin::Overridden,
        can_delete_custom: origin == ModelOrigin::Custom,
        groups: ModelRc::new(VecModel::from(groups)),
    }
}

#[cfg(test)]
mod tests;
