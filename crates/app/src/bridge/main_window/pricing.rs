//! 价格视图与重算进度的数据接入（ui.md §4.5；dev-ui.md U07）。

pub mod model;

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    thread,
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{Timestamp, Zoned, tz::TimeZone};
use pricing::{PriceTable, load_overrides, merge_overrides, save_overrides};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use store::{ChangeSignal, open_read_only, query_unpriced_models};

use self::model::{
    ALL_SERVICE_TIERS, EditGroupDraft, EditTierDraft, LoadState, LoadedPricingData, ModelOrigin,
    PendingNavigation, PricingState, RepriceStatus, STEP_CHART_HEIGHT, STEP_CHART_WIDTH, Selection,
    basis_label, build_step_chart, currency_code, edit_price_fields, format_micro_price,
    format_schedule_summary, format_thousands, service_tier_from_index, service_tier_index,
    service_tier_label,
};
use super::{
    ui::{
        MainWindow, PriceSourceRow, PricingAxisLabel, PricingData, PricingEditGroup,
        PricingEditTier, PricingGroupCard, PricingLoadState, PricingModelDetail, PricingModelItem,
        PricingModelSource, PricingRepriceState, PricingTierRow, PricingUnpricedItem,
    },
    views::{Navigation, ViewContext, ViewModule},
};
use crate::{
    price_sources::{FetchReport, RefreshControl},
    pricing_sync::{load_builtin, overrides_path},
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
}

/// Refresh generation and pending work are independent of the editor's save state.
#[derive(Default)]
struct SnapshotReload {
    seq: u64,
    pending: bool,
}

#[derive(Default)]
struct BackgroundEffects {
    rebuild_editor: bool,
    reprice: bool,
}

impl SnapshotReload {
    fn begin_load(&mut self, state: &mut PricingState) -> Option<u64> {
        if state.editor.is_some() || state.saving {
            self.pending = true;
            return None;
        }
        self.pending = false;
        self.seq = self.seq.wrapping_add(1);
        state.load_state = LoadState::Loading;
        Some(self.seq)
    }

    fn begin_save(&mut self, state: &mut PricingState) -> bool {
        if state.saving {
            return false;
        }

        // A load may have read the old override file already. Invalidate its
        // event even when it arrives after Saved and the editor is gone.
        self.seq = self.seq.wrapping_add(1);
        if state.load_state == LoadState::Loading {
            state.load_state = LoadState::Ready;
            self.pending = true;
        }
        state.saving = true;
        state.save_error = None;
        true
    }

    fn can_flush(&self, state: &PricingState) -> bool {
        self.pending
            && state.editor.is_none()
            && !state.saving
            && state.load_state == LoadState::Ready
    }

    fn apply_event(
        &mut self,
        state: &mut PricingState,
        event: BackgroundEvent,
        today: jiff::civil::Date,
    ) -> Option<BackgroundEffects> {
        let mut effects = BackgroundEffects::default();
        match event {
            BackgroundEvent::Loaded { seq, result } => {
                if seq != self.seq {
                    return None;
                }
                if state.saving {
                    self.pending = true;
                    return None;
                }
                if state.editor.is_some() {
                    state.load_state = LoadState::Ready;
                    self.pending = true;
                    return Some(effects);
                }
                match result {
                    Ok(data) => {
                        state.apply_loaded(data, today);
                        effects.rebuild_editor = state.editor.is_some();
                    }
                    Err(error) => state.apply_load_error(error),
                }
            }
            BackgroundEvent::Saved { result } => {
                if !state.saving {
                    return None;
                }
                match result {
                    Ok((overrides, effective, select_id)) => {
                        state.commit_saved(overrides, effective, select_id);
                        effects.reprice = true;
                    }
                    Err(error) => state.fail_save(error),
                }
            }
        }
        Some(effects)
    }
}

pub struct Pricing {
    pub context: ViewContext,
    state: PricingState,
    reprice_trigger: Option<Box<dyn RepriceTrigger>>,
    public_sources: Option<RefreshControl>,
    bg_tx: Sender<BackgroundEvent>,
    bg_rx: Receiver<BackgroundEvent>,
    snapshot_reload: SnapshotReload,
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
            public_sources: None,
            bg_tx,
            bg_rx,
            snapshot_reload: SnapshotReload::default(),
            workers: Vec::new(),
        }));

        bind_callbacks(window, Rc::downgrade(&module));
        sync_options(window);
        sync_ui(window, &module.borrow().state, true);

        module
    }

    /// 选中模型的生效分组；每组含固定时区偏移、每周高峰区间与排除节假日表，
    /// 每档的 off_peak 为与高峰同单位的五项空闲单价。组、档次序与详情相同。
    pub fn selected_price_groups(&self) -> &[pricing::PriceGroup] {
        self.state
            .selected_model()
            .map_or(&[], |model| model.groups.as_slice())
    }

    /// 前端编辑器的结构化草稿；仅在编辑期间存在。
    pub fn edit_groups(&self) -> Option<&[EditGroupDraft]> {
        self.state.editor.as_ref().map(|e| e.groups.as_slice())
    }

    /// 显式切换时段；取消时段一并取消空闲价，启用时只建立空字段（不是零价）。
    pub fn set_edit_schedule(
        &mut self,
        index: usize,
        schedule: Option<pricing::Schedule>,
    ) -> Result<(), &'static str> {
        if let Some(schedule) = &schedule {
            schedule.validate()?;
        }
        let group = self
            .state
            .editor
            .as_mut()
            .and_then(|e| e.groups.get_mut(index))
            .ok_or("未找到编辑中的价格组")?;
        group.schedule = schedule.map(std::sync::Arc::new);
        for tier in &mut group.tiers {
            if group.schedule.is_some() {
                tier.off_peak.get_or_insert_with(Default::default);
            } else {
                tier.off_peak = None;
            }
        }
        Ok(())
    }

    /// 单价以百万分之一货币单位表示，None 为空字段。保存时统一核验与高峰字段一致。
    pub fn set_edit_off_peak(
        &mut self,
        index: usize,
        tier: usize,
        prices: &pricing::UnitPrices,
    ) -> Result<(), &'static str> {
        if [
            prices.input,
            prices.output,
            prices.cache_read,
            prices.cache_write_5m,
            prices.cache_write_1h,
        ]
        .into_iter()
        .flatten()
        .any(|v| v < 0)
        {
            return Err("空闲单价不能为负");
        }
        let group = self
            .state
            .editor
            .as_mut()
            .and_then(|e| e.groups.get_mut(index))
            .ok_or("未找到编辑中的价格组")?;
        if group.schedule.is_none() {
            return Err("请先设置计价时段");
        }
        group
            .tiers
            .get_mut(tier)
            .ok_or("未找到编辑中的档位")?
            .off_peak = Some(edit_price_fields(prices));
        Ok(())
    }

    /// 注入“价格已保存，请重算”的触发器。
    pub fn set_reprice_trigger(&mut self, trigger: Box<dyn RepriceTrigger>) {
        self.reprice_trigger = Some(trigger);
    }

    pub fn set_source_control(&mut self, control: RefreshControl) {
        self.public_sources = Some(control);
    }
    pub fn report_fetch_started(&self) {
        if let Some(win) = self.context.window.upgrade() {
            win.global::<PricingData>().set_fetching(true);
        }
    }
    pub fn report_sources(&mut self, report: FetchReport) {
        self.state.source_report = report;
        if let Some(window) = self.context.window.upgrade() {
            let data = window.global::<PricingData>();
            data.set_fetching(false);
            data.set_last_fetch(
                fetch_time(&self.state.source_report.checked_at, &TimeZone::system()).into(),
            );
            let rows: Vec<PriceSourceRow> = self
                .state
                .source_report
                .rows
                .iter()
                .map(|(id, url, status)| source_row(id, url, status))
                .collect();
            data.set_source_rows(ModelRc::new(VecModel::from(rows)));
            data.set_fetch_error(
                self.state
                    .source_report
                    .error
                    .as_deref()
                    .unwrap_or_default()
                    .into(),
            );
            // Reload only if this view already has data (a hidden unopened view stays inert).
            self.snapshot_reload.pending = true;
            self.flush_source_reload();
        }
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

        while let Ok(event) = self.bg_rx.try_recv() {
            if let Some(effects) =
                self.snapshot_reload
                    .apply_event(&mut self.state, event, today_date())
            {
                changed = true;
                rebuild_editor |= effects.rebuild_editor;
                trigger_reprice |= effects.reprice;
            }
        }

        if changed {
            self.sync_all(rebuild_editor);
        }
        self.flush_source_reload();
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

    fn flush_source_reload(&mut self) {
        if self.snapshot_reload.can_flush(&self.state) {
            self.start_load();
        }
    }

    fn start_load(&mut self) {
        let Some(seq) = self.snapshot_reload.begin_load(&mut self.state) else {
            return;
        };
        self.reap_finished_workers();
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
                    .apply_load_error(crate::tr!("读取价格数据失败：{}", error));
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
        if !self.snapshot_reload.begin_save(&mut self.state) {
            return;
        }
        self.reap_finished_workers();
        self.sync_all(false);

        let path = overrides_path(&self.context.env.data_dir);
        let tx = self.bg_tx.clone();
        let window = self.context.window.clone();

        let spawn_result = thread::Builder::new()
            .name("pikatok-pricing-save".into())
            .spawn(move || {
                let result = save_overrides(&path, &overrides)
                    .map(|()| (overrides, effective, select_model_id))
                    .map_err(|error| crate::tr!("保存价格覆盖失败：{}", error));
                let _ = tx.send(BackgroundEvent::Saved { result });
                let _ = window.upgrade_in_event_loop(|win| {
                    win.global::<PricingData>().invoke_poll_background();
                });
            });

        match spawn_result {
            Ok(handle) => self.workers.push(handle),
            Err(error) => {
                self.state
                    .fail_save(crate::tr!("保存价格覆盖失败：{}", error));
                self.sync_all(false);
                self.flush_source_reload();
            }
        }
    }

    /// 只在用户点击时联网。请求最长等到超时，退出时不等它。
    fn start_update_check(&self) {
        if let Some(source) = &self.public_sources {
            source.fetch_now();
            if let Some(win) = self.context.window.upgrade() {
                win.global::<PricingData>().set_fetching(true);
            }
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
    let layer = load_builtin(data_dir);
    let update_error = layer.update_error.map(|error| error.to_string());
    let builtin = layer.table;
    let path: PathBuf = overrides_path(data_dir);
    let (overrides, effective, override_error) = match load_overrides(&path) {
        Ok(Some(table)) => match merge_overrides(&builtin, &table) {
            Ok(merged) => (table, merged, None),
            Err(error) => (
                PriceTable { models: Vec::new() },
                builtin.clone(),
                Some(crate::tr!("覆盖文件无效，已回退内置价格：{}", error)),
            ),
        },
        Ok(None) => (PriceTable { models: Vec::new() }, builtin.clone(), None),
        Err(error) => (
            PriceTable { models: Vec::new() },
            builtin.clone(),
            Some(crate::tr!("覆盖文件无效，已回退内置价格：{}", error)),
        ),
    };

    let unpriced = if db_path.exists() {
        let conn =
            open_read_only(db_path).map_err(|error| crate::tr!("读取价格数据失败：{}", error))?;
        query_unpriced_models(&conn).map_err(|error| crate::tr!("读取价格数据失败：{}", error))?
    } else {
        Vec::new()
    };

    let mut private_rows = std::collections::BTreeMap::new();
    let mut cached_sources = std::collections::BTreeMap::new();
    if db_path.exists() {
        let (plugins, _) = crate::usage::load_plugin_registry(
            db_path,
            crate::resources::builtin_plugins(),
            &data_dir.join("plugins"),
        )
        .map_err(|_| crate::tr!("读取插件定价失败"))?;
        let (official, third) = crate::price_sources::declared_sources(&plugins)?;
        for (source, category) in official
            .iter()
            .map(|s| (s, crate::tr!("官方实时价")))
            .chain(third.iter().map(|s| (s, crate::tr!("第三方参考价"))))
        {
            if let Some((check, ids)) = layer.checked.get(&source.key()) {
                cached_sources
                    .entry(source.url.clone())
                    .or_insert_with(|| model::VerifiedSource {
                        id: source.id.clone(),
                        label: format!("{category} · {}", source.id),
                        checked_at: check.clone(),
                        ids: ids.clone(),
                    });
            }
        }
        for p in plugins.into_iter().filter(|p| p.authorized()) {
            let Some(info) = p.manifest.as_ref().map(|m| &m.plugin) else {
                continue;
            };
            let Some(raw) = info.prices_json.as_deref() else {
                continue;
            };
            let embedded = crate::pricing_sync::parse_embedded_prices(&p.source, raw)
                .map_err(|e| e.to_string())?;
            let scoped = crate::pricing_sync::effective_plugin_price_table(
                &builtin,
                override_error.is_none().then_some(&overrides),
                &embedded,
                info.prices_priority,
            )
            .map_err(|e| e.to_string())?;
            let matcher = pricing::PriceMatcher::new(std::sync::Arc::new(scoped));
            for sub in &embedded.models {
                let model = matcher
                    .find(Some(&sub.provider), &sub.id)
                    .or_else(|| {
                        sub.matches
                            .iter()
                            .find_map(|alias| matcher.find(Some(&sub.provider), alias))
                    })
                    .map(|(m, _)| m)
                    .unwrap_or(sub);
                let mut row = model.clone();
                // Virtual IDs cannot alias any serializable pricing ID (NUL is not a valid match name).
                row.id = format!("\0plugin:{}:{}", p.id, sub.id);
                let tier = if row.source_url == sub.source_url {
                    if info.prices_priority {
                        crate::tr!("优先内置价")
                    } else {
                        crate::tr!("补充内置价")
                    }
                } else if overrides
                    .models
                    .iter()
                    .any(|m| m.source_url == row.source_url && m.id == model.id)
                {
                    crate::tr!("用户定价")
                } else if let Some(source) = cached_sources.get(&row.source_url) {
                    source.label.clone()
                } else {
                    crate::tr!("官方离线快照")
                };
                private_rows.insert(row.id.clone(), (format!("{} · {tier}", p.id), row));
            }
        }
    }
    Ok(LoadedPricingData {
        cached_sources,
        private_rows,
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
                        schedule: None,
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
                    group.tiers.push(EditTierDraft {
                        off_peak: group.schedule.as_ref().map(|_| Default::default()),
                        ..EditTierDraft::default()
                    });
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
                    tier.set_field(field_idx, val.to_string());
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
                m.flush_source_reload();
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
    if state.source_report.checked_at.is_empty() && !state.cached_sources.is_empty() {
        let zone = TimeZone::system();
        if let Some(last) = state
            .cached_sources
            .values()
            .map(|source| &source.checked_at)
            .max()
        {
            data.set_last_fetch(fetch_time(last, &zone).into());
        }
        let rows: Vec<_> = state
            .cached_sources
            .iter()
            .map(|(url, source)| cached_source_row(url, source, &zone))
            .collect();
        data.set_source_rows(ModelRc::new(VecModel::from(rows)));
    }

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
    let overrides: std::collections::HashSet<&str> = state
        .overrides
        .models
        .iter()
        .map(|m| m.id.as_str())
        .collect();
    let builtin: std::collections::HashSet<&str> =
        state.builtin.models.iter().map(|m| m.id.as_str()).collect();
    let model_items: Vec<PricingModelItem> = models
        .iter()
        .map(|model| {
            let id = model.id.as_str();
            let origin = if state.private_rows.contains_key(id) {
                ModelOrigin::Plugin
            } else if !builtin.contains(id) {
                ModelOrigin::Custom
            } else if overrides.contains(id) {
                ModelOrigin::Overridden
            } else {
                ModelOrigin::Builtin
            };
            let label = source_label(model, state, origin);
            let checked = checked_text(state, model, origin);
            PricingModelItem {
                metadata: format!("{label} · {} · {checked}", model.source_url).into(),
                provenance: label.into(),
                id: id.into(),
                name: model.name.as_str().into(),
                provider: model.provider.as_str().into(),
                source: to_slint_source(origin),
                selected: matches!(&state.selection,Selection::Model(selected) if selected==id),
            }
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
        let origin = state.model_origin(&model.id);
        let mut detail = build_detail(model, origin, &jiff::tz::TimeZone::system());
        detail.provenance = source_label(model, state, origin).into();
        detail.checked = checked_text(state, model, origin).into();
        data.set_detail(detail);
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
                            off_peak_prices: ModelRc::new(VecModel::from(
                                tier.off_peak
                                    .iter()
                                    .flatten()
                                    .map(|value| SharedString::from(value.as_str()))
                                    .collect::<Vec<_>>(),
                            )),
                            error_text: tier_err.into(),
                        }
                    })
                    .collect();
                PricingEditGroup {
                    from_date: group.from.as_str().into(),
                    service_tier_index: service_tier_index(group.service_tier),
                    service_tier_text: service_tier_label(group.service_tier).into(),
                    has_schedule: group.schedule.is_some(),
                    error_text: group_err.into(),
                    tiers: ModelRc::new(VecModel::from(tiers)),
                }
            })
            .collect();
        data.set_edit_groups(ModelRc::new(VecModel::from(groups)));
    }

    sync_reprice(&data, &state.reprice);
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
        ModelOrigin::Plugin => PricingModelSource::Plugin,
    }
}

fn fetch_time(value: &str, zone: &TimeZone) -> String {
    match value.parse::<Timestamp>() {
        Ok(at) => at
            .to_zoned(zone.clone())
            .strftime("%Y-%m-%d %H:%M")
            .to_string(),
        Err(_) => value.to_owned(),
    }
}

fn source_row(id: &str, url: &str, status: &str) -> PriceSourceRow {
    PriceSourceRow {
        title: format!("{id} · {status}").into(),
        url: url.into(),
    }
}

fn cached_source_row(url: &str, source: &model::VerifiedSource, zone: &TimeZone) -> PriceSourceRow {
    source_row(&source.id, url, &fetch_time(&source.checked_at, zone))
}

fn checked_text(state: &PricingState, model: &pricing::PriceModel, origin: ModelOrigin) -> String {
    if origin == ModelOrigin::Builtin
        && let Some(source) = cached_label(state, model)
    {
        return fetch_time(&source.checked_at, &TimeZone::system());
    }
    model.checked.to_string()
}

fn cached_label<'a>(
    state: &'a PricingState,
    model: &pricing::PriceModel,
) -> Option<&'a model::VerifiedSource> {
    state
        .cached_sources
        .get(&model.source_url)
        .filter(|source| {
            source.ids.contains(&model.id)
                || model.matches.iter().any(|alias| source.ids.contains(alias))
        })
}
fn source_label(model: &pricing::PriceModel, state: &PricingState, origin: ModelOrigin) -> String {
    match origin {
        ModelOrigin::Custom | ModelOrigin::Overridden => crate::tr!("用户定价"),
        ModelOrigin::Plugin => state
            .private_rows
            .get(&model.id)
            .map(|(name, _)| name.clone())
            .unwrap_or_default(),
        ModelOrigin::Builtin => cached_label(state, model)
            .map(|source| source.label.clone())
            .unwrap_or_else(|| {
                let host = url::Url::parse(&model.source_url)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_owned))
                    .unwrap_or_default();
                format!("{} · {host}", crate::tr!("官方离线快照"))
            }),
    }
}
fn build_detail(
    model: &pricing::PriceModel,
    origin: ModelOrigin,
    zone: &jiff::tz::TimeZone,
) -> PricingModelDetail {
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

            let schedule_summary = group
                .schedule
                .as_deref()
                .map(format_schedule_summary)
                .unwrap_or_default();
            let has_schedule = !schedule_summary.is_empty();

            let tiers: Vec<PricingTierRow> = group
                .tiers
                .iter()
                .enumerate()
                .map(|(idx, tier)| {
                    let format_opt = |price: Option<i64>| -> SharedString {
                        price
                            .map(|v| format_micro_price(v, currency))
                            .unwrap_or_else(|| "—".to_owned())
                            .into()
                    };
                    let has_off_peak = has_schedule && tier.off_peak.is_some();
                    let off_peak_prices: Vec<SharedString> = match tier.off_peak.as_ref() {
                        Some(off_peak) if has_schedule => vec![
                            format_opt(off_peak.input),
                            format_opt(off_peak.output),
                            format_opt(off_peak.cache_read),
                            format_opt(off_peak.cache_write_5m),
                            format_opt(off_peak.cache_write_1h),
                        ],
                        _ => Vec::new(),
                    };
                    PricingTierRow {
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
                        input_price: format_opt(tier.input),
                        output_price: format_opt(tier.output),
                        cache_read_price: format_opt(tier.cache_read),
                        cache_write_5m_price: format_opt(tier.cache_write_5m),
                        cache_write_1h_price: format_opt(tier.cache_write_1h),
                        has_off_peak,
                        off_peak_prices: ModelRc::new(VecModel::from(off_peak_prices)),
                    }
                })
                .collect();

            PricingGroupCard {
                from_date: group.from.display_in(zone).into(),
                service_tier: service_tier_label(group.service_tier).into(),
                unit_label: unit_label.as_str().into(),
                schedule_summary: schedule_summary.into(),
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
        provenance: Default::default(),
        name: model.name.as_str().into(),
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
mod snapshot_race_tests {
    use super::*;
    use ::model::{Currency, ServiceTier};
    use jiff::civil::{Date, date};
    use pricing::{Basis, PriceGroup, PriceModel, PriceTier};

    fn prices(input: i64, today: Date) -> PriceTable {
        PriceTable {
            models: vec![PriceModel {
                id: "example".into(),
                name: "Example".into(),
                provider: "example".into(),
                currency: Currency::Usd,
                basis: Basis::PromptTotal,
                matches: vec!["example".into()],
                normalized_matches: Vec::new(),
                source_url: "https://example.com/pricing".into(),
                checked: today,
                groups: vec![PriceGroup {
                    schedule: None,
                    from: today.try_into().unwrap(),
                    service_tier: ServiceTier::Standard,
                    tiers: vec![PriceTier {
                        off_peak: None,
                        prompt_max: None,
                        output_max: None,
                        input: Some(input),
                        output: None,
                        cache_read: None,
                        cache_write_5m: None,
                        cache_write_1h: None,
                    }],
                }],
            }],
        }
    }

    fn snapshot(input: i64, today: Date) -> LoadedPricingData {
        let table = prices(input, today);
        LoadedPricingData {
            builtin: table.clone(),
            overrides: table.clone(),
            effective: table,
            cached_sources: Default::default(),
            private_rows: Default::default(),
            override_error: None,
            update_error: None,
            unpriced: Vec::new(),
        }
    }

    #[test]
    fn stale_snapshot_cannot_clear_saving_or_roll_back_commit() {
        let today = date(2026, 12, 22);
        let mut state = PricingState::default();
        let mut reload = SnapshotReload::default();
        state.apply_loaded(snapshot(100, today), today);

        // Automatic load read the old file first but hasn't completed its database scan.
        let stale = reload.begin_load(&mut state).unwrap();
        state.start_edit_selected();
        assert!(reload.begin_save(&mut state));
        assert!(!reload.begin_save(&mut state));
        assert!(reload.pending);
        assert!(!reload.can_flush(&state));
        assert_eq!(state.load_state, LoadState::Ready);

        let late_error = BackgroundEvent::Loaded {
            seq: stale,
            result: Err("stale load error".into()),
        };
        assert!(reload.apply_event(&mut state, late_error, today).is_none());
        assert!(state.saving);
        assert!(state.editor.is_some());
        assert!(state.save_error.is_none());
        assert_eq!(state.load_state, LoadState::Ready);

        state.source_report.checked_at = "latest source check".into();
        let saved = reload
            .apply_event(
                &mut state,
                BackgroundEvent::Saved {
                    result: Ok((
                        prices(900, today),
                        prices(900, today),
                        Some("example".into()),
                    )),
                },
                today,
            )
            .unwrap();
        assert!(saved.reprice);
        assert!(!state.saving);
        assert!(state.editor.is_none());

        // The stale snapshot can even arrive in the same dispatch loop after Saved.
        let late_snapshot = BackgroundEvent::Loaded {
            seq: stale,
            result: Ok(snapshot(100, today)),
        };
        assert!(
            reload
                .apply_event(&mut state, late_snapshot, today)
                .is_none()
        );
        assert_eq!(
            state.overrides.models[0].groups[0].tiers[0].input,
            Some(900)
        );
        assert_eq!(
            state.effective.models[0].groups[0].tiers[0].input,
            Some(900)
        );
        assert!(reload.can_flush(&state));

        let fresh = reload.begin_load(&mut state).unwrap();
        assert_ne!(fresh, stale);
        assert!(!reload.pending);
        let mut refreshed = snapshot(900, today);
        refreshed.update_error = Some("fresh source status".into());
        assert!(
            reload
                .apply_event(
                    &mut state,
                    BackgroundEvent::Loaded {
                        seq: fresh,
                        result: Ok(refreshed),
                    },
                    today,
                )
                .is_some()
        );
        assert_eq!(
            state.effective.models[0].groups[0].tiers[0].input,
            Some(900)
        );
        assert_eq!(state.source_report.checked_at, "latest source check");
        assert_eq!(state.update_error.as_deref(), Some("fresh source status"));
    }

    #[test]
    fn failed_save_keeps_pending_source_reload_until_editor_closes() {
        let today = date(2026, 12, 22);
        let mut state = PricingState::default();
        let mut reload = SnapshotReload::default();
        state.apply_loaded(snapshot(100, today), today);
        state.start_edit_selected();
        assert!(reload.begin_save(&mut state));
        assert!(reload.begin_load(&mut state).is_none());
        assert!(
            !reload
                .apply_event(
                    &mut state,
                    BackgroundEvent::Saved {
                        result: Err("disk write failed".into()),
                    },
                    today,
                )
                .unwrap()
                .reprice
        );
        assert_eq!(state.save_error.as_deref(), Some("disk write failed"));
        assert!(state.editor.is_some());
        assert!(reload.pending);
        assert!(!reload.can_flush(&state));
        state.cancel_edit();
        assert!(reload.can_flush(&state));
    }
}

#[cfg(test)]
mod tests;
