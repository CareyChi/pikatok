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
use pricing::{OverrideData, PriceTable, merge_overrides};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use store::{ChangeSignal, open_read_only};

use self::model::{
    EDIT_SERVICE_TIERS, EditGroupDraft, EditPeakWindow, EditScheduleDraft, EditTierDraft,
    LoadState, LoadedPricingData, ModelOrigin, PendingNavigation, PricingState, RepriceStatus,
    STEP_CHART_HEIGHT, STEP_CHART_WIDTH, Selection, basis_label, build_step_chart, currency_code,
    edit_price_fields, format_micro_price, format_schedule_summary, format_thousands,
    redundant_priority_froms, service_tier_from_index, service_tier_index, service_tier_label,
};
use super::{
    ui::{
        MainWindow, PriceSourceRow, PricingAxisLabel, PricingData, PricingEditGroup,
        PricingEditTier, PricingFollowOption, PricingGroupCard, PricingLoadState,
        PricingMappedItem, PricingModelDetail, PricingModelItem, PricingModelSource,
        PricingPeakWindow, PricingRepriceState, PricingTierRow, PricingUnpricedItem,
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
        result: Result<Box<LoadedPricingData>, String>,
        errors: Vec<String>,
    },
    Saved {
        edit_seq: u64,
        result: Result<Option<String>, String>,
    },
}

/// Refresh generation and pending work are independent of the editor's save state.
#[derive(Default)]
struct SnapshotReload {
    seq: u64,
    pending: bool,
    running: Option<u64>,
    errors: Vec<String>,
    select_after_load: Option<(u64, Selection, Selection)>,
    awaiting_saved_snapshot: bool,
}

#[derive(Default)]
struct BackgroundEffects {
    rebuild_editor: bool,
    reprice: bool,
}

impl SnapshotReload {
    fn begin_load(&mut self, state: &mut PricingState) -> Option<u64> {
        if self.running.is_some() || state.saving {
            self.pending = true;
            return None;
        }
        self.pending = false;
        self.seq = self.seq.wrapping_add(1);
        self.running = Some(self.seq);
        Some(self.seq)
    }

    fn begin_save(&mut self, state: &mut PricingState) -> bool {
        if state.saving {
            return false;
        }

        // 保存前读出的覆盖文件已过期，等该查询退出后再读。
        self.seq = self.seq.wrapping_add(1);
        self.pending |= self.running.is_some();
        state.saving = true;
        state.save_error = None;
        true
    }

    fn can_flush(&self, state: &PricingState) -> bool {
        self.pending && self.running.is_none() && !state.saving
    }

    fn apply_event(
        &mut self,
        state: &mut PricingState,
        event: BackgroundEvent,
        today: jiff::civil::Date,
    ) -> Option<BackgroundEffects> {
        let mut effects = BackgroundEffects::default();
        match event {
            BackgroundEvent::Loaded {
                seq,
                result,
                errors,
            } => {
                if self.running != Some(seq) {
                    return None;
                }
                self.running = None;
                if seq != self.seq {
                    return None;
                }
                match result {
                    Ok(data) => {
                        if self.awaiting_saved_snapshot
                            && (!errors.is_empty()
                                || data.override_error.is_some()
                                || data.update_error.is_some())
                        {
                            // 保存成功但完整价表未读出，保留旧表与选区；下一次正常刷新再接管。
                            self.errors = errors;
                            state.local_error = data
                                .override_error
                                .into_iter()
                                .chain(data.update_error)
                                .reduce(|a, b| format!("{a}\n{b}"));
                            return Some(effects);
                        }
                        self.awaiting_saved_snapshot = false;
                        self.errors = errors;
                        let editing = state.editor.is_some();
                        let select = self.select_after_load.take().filter(|(seq, old, _)| {
                            *seq == state.edit_seq
                                && *old == state.selection
                                && state.editor.is_none()
                                && state.picker.is_none()
                                && state.pending_nav.is_none()
                        });
                        if let Some((_, _, target)) = select {
                            state.selection = target;
                        }
                        state.apply_loaded(*data, today);
                        effects.rebuild_editor = !editing && state.editor.is_some();
                    }
                    Err(error) => state.apply_load_error(error),
                }
            }
            BackgroundEvent::Saved { edit_seq, result } => {
                if !state.saving || state.edit_seq != edit_seq {
                    return None;
                }
                match result {
                    Ok(select_id) => {
                        let preferred = if let Some(id) = select_id {
                            Some(Selection::Model(id))
                        } else if let Some(picker) = &state.picker {
                            picker.target.as_ref().map(|id| {
                                Selection::Mapped(model::MappedKey {
                                    model: picker.source.clone(),
                                    target: id.clone(),
                                    following: true,
                                })
                            })
                        } else {
                            state
                                .selected_name()
                                .map(|name| Selection::Unpriced(name.to_owned()))
                        };
                        state.saving = false;
                        state.picker = None;
                        state.clear_editor();
                        state.editor_errors = Default::default();
                        state.baseline = None;
                        state.save_error = None;
                        // 等同一条完整加载路径返回，不先发布缺少插件层的价格表。
                        self.select_after_load =
                            preferred.map(|target| (edit_seq, state.selection.clone(), target));
                        self.awaiting_saved_snapshot = true;
                        self.pending = true;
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
    active: bool,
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
            active: false,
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

    /// 编辑器是否有未保存的改动（含保存进行中）。
    pub fn has_unsaved_edit(&self) -> bool {
        self.state.has_unsaved_edit()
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
        self.state.apply_source_report(report);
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
            sync_sources(&data, rows);
            self.sync_fetch_error(&data);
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
        if self.active && self.snapshot_reload.can_flush(&self.state) {
            self.start_load();
        }
    }

    fn start_load(&mut self) {
        if !self.active {
            return;
        }
        let Some(seq) = self.snapshot_reload.begin_load(&mut self.state) else {
            return;
        };
        self.reap_finished_workers();

        let data_dir = self.context.env.data_dir.clone();
        let db_path = self.context.env.db_path.clone();
        let tx = self.bg_tx.clone();
        let window = self.context.window.clone();

        let spawn_result = thread::Builder::new()
            .name("pikatok-pricing-load".into())
            .spawn(move || {
                let mut errors = Vec::new();
                let result = load_pricing_snapshot(&data_dir, &db_path, &mut errors).map(Box::new);
                let _ = tx.send(BackgroundEvent::Loaded {
                    seq,
                    result,
                    errors,
                });
                let _ = window.upgrade_in_event_loop(|win| {
                    win.global::<PricingData>().invoke_poll_background();
                });
            });

        match spawn_result {
            Ok(handle) => self.workers.push(handle),
            Err(error) => {
                self.snapshot_reload.running = None;
                self.state
                    .apply_load_error(crate::tr!("读取价格数据失败：{}", error));
                self.sync_all(false);
            }
        }
    }

    fn spawn_save(&mut self, overrides: PriceTable, source: String, select_id: Option<String>) {
        let mut next = OverrideData {
            prices: overrides,
            links: self.state.mapping.links.clone(),
        };
        let source = self
            .state
            .raw_override(&source)
            .map_or(source, |m| m.id.clone());
        if next.prices.models.iter().any(|m| m.id == source) {
            next.unlink(&source);
        }
        self.save_data(next, source, select_id, OverrideSlotKind::Price);
    }

    fn save_follow(&mut self, remove: bool) {
        if self.state.saving {
            return;
        }
        let (source, target) = if remove {
            let Some(name) = self.state.selected_name() else {
                return;
            };
            if self.state.mapping.link(name).is_none() {
                return;
            }
            (name.to_owned(), None)
        } else {
            if !self.state.can_follow() {
                return;
            }
            let picker = self.state.picker.as_ref().unwrap();
            (picker.source.clone(), picker.target.clone())
        };
        match self.state.prepare_link(&source, target) {
            Ok(next) => self.save_data(next, source, None, OverrideSlotKind::Follow),
            Err(error) => {
                self.state.fail_save(error);
                self.sync_all(false);
            }
        }
    }

    fn save_data(
        &mut self,
        next: OverrideData,
        source: String,
        select_model_id: Option<String>,
        kind: OverrideSlotKind,
    ) {
        if self.state.saving {
            return;
        }
        let expected = if self.state.editor.is_some() || self.state.picker.is_some() {
            self.state.baseline.clone()
        } else {
            self.state.edit_seq = self.state.edit_seq.wrapping_add(1);
            self.state.mapping.original.clone()
        };
        if !self.snapshot_reload.begin_save(&mut self.state) {
            return;
        }
        let edit_seq = self.state.edit_seq;
        self.reap_finished_workers();
        self.sync_all(false);
        let path = overrides_path(&self.context.env.data_dir);
        let tx = self.bg_tx.clone();
        let window = self.context.window.clone();
        let lower = self.state.builtin.clone();
        let spawn_result = thread::Builder::new()
            .name("pikatok-pricing-save".into())
            .spawn(move || {
                let result =
                    save_model_change(&path, expected.as_deref(), &next, &source, kind, &lower)
                        .map(|_| select_model_id);
                let _ = tx.send(BackgroundEvent::Saved { edit_seq, result });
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

    fn select_follow_option(&mut self, value: i32, relative: bool) {
        let Some(picker) = &mut self.state.picker else {
            return;
        };
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        let data = window.global::<PricingData>();
        let options = data.get_follow_options();
        let old = data.get_follow_selected_index();
        let len = options.row_count() as i32;
        if len == 0 {
            return;
        }
        let idx = if relative {
            if old < 0 {
                0
            } else {
                old.saturating_add(value).clamp(0, len - 1)
            }
        } else {
            value
        };
        if !(0..len).contains(&idx) {
            return;
        }
        let Some(mut row) = options.row_data(idx as usize) else {
            return;
        };
        if old >= 0
            && old != idx
            && let Some(mut previous) = options.row_data(old as usize)
        {
            previous.selected = false;
            options.set_row_data(old as usize, previous);
        }
        picker.target = Some(row.id.to_string());
        self.state.save_error = None;
        if !row.selected {
            row.selected = true;
            options.set_row_data(idx as usize, row);
        }
        data.set_follow_selected_index(idx);
        data.set_follow_can_save(true);
        data.set_follow_error(SharedString::new());
    }

    fn sync_all(&self, rebuild_editor: bool) {
        if let Some(window) = self.context.window.upgrade() {
            sync_ui(&window, &self.state, rebuild_editor);
            self.sync_fetch_error(&window.global::<PricingData>());
        }
    }

    fn sync_fetch_error(&self, data: &PricingData<'_>) {
        let errors = self
            .state
            .source_report
            .error
            .iter()
            .chain(self.state.local_error.iter())
            .chain(&self.snapshot_reload.errors)
            .map(String::as_str)
            .collect::<Vec<_>>();
        data.set_fetch_error(errors.join("\n").into());
    }

    fn sync_reprice_only(&self) {
        if let Some(window) = self.context.window.upgrade() {
            sync_reprice(&window.global::<PricingData>(), &self.state.reprice);
        }
    }
}

impl ViewModule for Pricing {
    fn language_changed(&mut self) {
        if let Some(window) = self.context.window.upgrade() {
            sync_options(&window);
        }
        self.sync_all(true);
    }

    fn deactivate(&mut self) {
        self.active = false;
    }

    fn activate(&mut self) {
        self.active = true;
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
        if let Navigation::Pricing {
            plugin_id,
            at,
            price_model,
            model,
        } = target
        {
            self.state.handle_navigation(
                PendingNavigation {
                    plugin_id: plugin_id.clone(),
                    at: *at,
                    price_model: price_model.clone(),
                    model: model.clone(),
                },
                today_date(),
            );
            self.sync_all(true);
        }
    }
}

#[derive(Clone, Copy)]
enum OverrideSlotKind {
    Price,
    Follow,
}

impl OverrideSlotKind {
    fn price_key(self, name: &str) -> String {
        match self {
            Self::Price => pricing::model_id_key(name),
            Self::Follow => name.to_lowercase(),
        }
    }
}

fn override_slot<'a>(
    data: &'a OverrideData,
    source: &str,
    kind: OverrideSlotKind,
) -> (
    Option<&'a pricing::PriceModel>,
    Option<&'a pricing::ModelLink>,
) {
    let key = source.to_lowercase();
    let price_key = kind.price_key(source);
    (
        data.prices
            .models
            .iter()
            .find(|m| kind.price_key(&m.id) == price_key),
        data.links.iter().find(|l| l.model.to_lowercase() == key),
    )
}

fn parse_snapshot(raw: Option<&str>) -> Result<OverrideData, pricing::PriceError> {
    match raw {
        Some(text) => OverrideData::parse(text),
        None => Ok(OverrideData {
            prices: PriceTable { models: vec![] },
            links: vec![],
        }),
    }
}

fn check_edit_conflict(
    baseline: Option<&str>,
    current: &OverrideData,
    source: &str,
    target: Option<&str>,
    kind: OverrideSlotKind,
) -> Result<(), String> {
    let before = parse_snapshot(baseline).map_err(|e| crate::tr!("保存价格覆盖失败：{}", e))?;
    if override_slot(&before, source, kind) != override_slot(current, source, kind)
        || target.is_some_and(|id| {
            override_slot(&before, id, OverrideSlotKind::Price)
                != override_slot(current, id, OverrideSlotKind::Price)
        })
    {
        return Err(crate::tr!("价格文件已被修改"));
    }
    Ok(())
}

/// 只合并本次操作所属模型的价格和跟随关系，保留磁盘上其他来源的修改。
fn save_model_change(
    path: &Path,
    baseline: Option<&str>,
    proposed: &OverrideData,
    source: &str,
    kind: OverrideSlotKind,
    lower: &PriceTable,
) -> Result<String, String> {
    let error = |e| match e {
        pricing::PriceError::OverrideChanged => crate::tr!("价格文件已被修改"),
        other => crate::tr!("保存价格覆盖失败：{}", other),
    };
    let current = OverrideData::read_snapshot(path).map_err(error)?;
    let mut merged = parse_snapshot(current.as_deref()).map_err(error)?;
    let (price, link) = override_slot(proposed, source, kind);
    let changed = current.as_deref() != baseline;
    if changed {
        check_edit_conflict(
            baseline,
            &merged,
            source,
            link.map(|l| l.target.as_str()),
            kind,
        )?;
    }
    let apply = |data: &mut OverrideData| -> Result<(), pricing::PriceError> {
        if let Some(price) = price {
            data.set_price(price.clone());
        } else if let Some(link) = link {
            data.set_link(link.clone())?;
        } else {
            data.unlink(source);
            let key = kind.price_key(source);
            data.prices.models.retain(|m| kind.price_key(&m.id) != key);
        }
        merge_overrides(lower, &data.prices)?;
        data.validate()?;
        Ok(())
    };
    if let Err(cause) = apply(&mut merged) {
        // 只有同一项改动在原基线上合法、在新磁盘内容上冲突，才归因于外部修改。
        if changed && apply(&mut parse_snapshot(baseline).map_err(error)?).is_ok() {
            return Err(error(pricing::PriceError::OverrideChanged));
        }
        return Err(error(cause));
    }
    merged.save_checked(path, current.as_deref()).map_err(error)
}

// 插件、日志模型名、总请求数、账本中未匹配模型的请求数。
type ModelCounts = (String, String, u64, u64);

fn model_counts(conn: &store::Connection) -> Result<Vec<ModelCounts>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT plugin_id, model, SUM(requests),
                    SUM(CASE WHEN status = ?1 THEN requests ELSE 0 END)
             FROM daily_rollup GROUP BY plugin_id, model ORDER BY plugin_id, model",
        )
        .map_err(|e| e.to_string())?;
    let status = i64::from(::model::PricingStatus::UnpricedModel);
    stmt.query_map([status], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .map_err(|e| e.to_string())?
    .collect::<Result<Vec<_>, _>>()
    .map_err(|e| e.to_string())
}

/// 在后台线程加载内置层、用户覆盖文件与未定价模型列表。
fn load_pricing_snapshot(
    data_dir: &Path,
    db_path: &Path,
    snapshot_errors: &mut Vec<String>,
) -> Result<LoadedPricingData, String> {
    let layer = load_builtin(data_dir);
    let update_error = layer.update_error.map(|error| error.to_string());
    let mut builtin = layer.table;
    let path: PathBuf = overrides_path(data_dir);
    let mut mapping = model::MappingData::default();
    let loaded = OverrideData::read_snapshot(&path).and_then(|raw| {
        let parsed = raw.as_deref().map(OverrideData::parse).transpose()?;
        mapping.original = raw;
        Ok(parsed)
    });
    let mut counts = Vec::new();
    if db_path.exists() {
        let conn = open_read_only(db_path).map_err(|e| e.to_string())?;
        // 两组共用每日汇总，按插件解析映射后再合并同名请求。
        counts = model_counts(&conn)?;
    }

    let private_rows = std::collections::BTreeMap::new();
    let mut cached_sources = std::collections::BTreeMap::new();
    if db_path.exists() {
        // 整个注册表读取失败时，缺少的映射并不代表插件已停用。
        // 保留上一次完整快照；单个插件价格无效仍局部降级。
        let (plugins, _) = crate::usage::load_plugin_registry(
            db_path,
            crate::resources::builtin_plugins(),
            &data_dir.join("plugins"),
        )
        .map_err(|_| crate::tr!("读取插件定价失败"))?;
        mapping.maps = crate::price_sources::model_maps(&plugins);
        let (official, third) =
            crate::price_sources::declared_sources(&plugins).unwrap_or_else(|error| {
                snapshot_errors.push(error);
                Default::default()
            });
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
        let (lower, errors) = crate::pricing_sync::merge_plugin_layers(builtin, &plugins);
        builtin = lower;
        snapshot_errors.extend(
            errors
                .into_iter()
                .map(|(id, error)| format!("{id}：{error}")),
        );
    }
    let (effective, overrides, override_error) =
        crate::pricing_sync::resolve_overrides(&builtin, loaded);
    let overrides = match overrides {
        Some(data) => {
            mapping.links = data.links;
            data.prices
        }
        None => PriceTable { models: vec![] },
    };
    let effective = std::sync::Arc::unwrap_or_clone(effective);
    let override_error =
        override_error.map(|error| crate::tr!("覆盖文件无效，已回退内置价格：{}", error));
    let matcher = mapping.matcher(&effective, &overrides)?;
    let unpriced = mapping.classify(&matcher, counts);
    mapping.index = Some(model::MatcherIndex(std::sync::Arc::new(matcher)));
    Ok(LoadedPricingData {
        mapping,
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
        data.on_follow_remove(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.save_follow(true);
            }
        });
    }
    {
        let weak = weak.clone();
        data.on_follow_confirm(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                m.save_follow(false);
            }
        });
    }
    {
        let weak = weak.clone();
        data.on_follow_cancel(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if m.state.saving {
                    return;
                }
                m.state.close_picker();
                m.sync_all(false);
            }
        });
    }
    {
        let weak = weak.clone();
        data.on_follow_move(move |delta| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if m.state.saving {
                    return;
                }
                m.select_follow_option(delta, true);
            }
        });
    }
    {
        let weak = weak.clone();
        data.on_follow_select(move |idx| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if m.state.saving {
                    return;
                }
                m.select_follow_option(idx, false);
            }
        });
    }
    {
        let weak = weak.clone();
        data.on_follow_search_changed(move |q| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if m.state.saving {
                    return;
                }
                if let Some(p) = &mut m.state.picker {
                    p.query = q.to_string();
                }
                if let Some(window) = m.context.window.upgrade() {
                    sync_follow(&window.global::<PricingData>(), &m.state);
                }
            }
        });
    }
    {
        let weak = weak.clone();
        data.on_follow_start(move || {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if m.state.saving {
                    return;
                }
                m.state.start_follow();
                m.sync_all(false);
            }
        });
    }
    {
        let weak = weak.clone();
        data.on_select_mapped(move |idx| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if m.state.saving {
                    return;
                }
                if let Some(name) = m.state.filtered_mapped().get(idx as usize).map(|r| r.key()) {
                    m.state.selection = Selection::Mapped(name);
                    m.state.cancel_edit();
                }
                m.sync_all(false);
            }
        });
    }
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
                if m.state.saving {
                    return;
                }
                let Some(id) = m.state.selected_model().map(|model| model.id.clone()) else {
                    return;
                };
                match m.state.prepare_remove_override(&id) {
                    Ok((overrides, _)) => {
                        m.spawn_save(overrides, id.clone(), Some(id));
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
                if m.state.saving {
                    return;
                }
                let Some(id) = m.state.selected_model().map(|model| model.id.clone()) else {
                    return;
                };
                match m.state.prepare_remove_override(&id) {
                    Ok((overrides, _)) => {
                        m.spawn_save(overrides, id, None);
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
        data.on_edit_match_custom_changed(move |custom| {
            if let Some(module) = weak.upgrade() {
                let mut m = module.borrow_mut();
                if let Some(editor) = m.state.editor.as_mut() {
                    editor.match_custom = custom;
                    m.state.editor_errors.matches.clear();
                    if let Some(win) = m.context.window.upgrade() {
                        let g = win.global::<PricingData>();
                        g.set_edit_match_custom(custom);
                        g.set_edit_matches_error(Default::default());
                    }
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
                        fast_auto: false,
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
                    match service_tier_from_index(tidx) {
                        ::model::ServiceTier::Fast => {
                            if !matches!(
                                group.service_tier,
                                ::model::ServiceTier::Priority | ::model::ServiceTier::Fast
                            ) {
                                group.service_tier = ::model::ServiceTier::Fast;
                                group.fast_auto = true;
                            }
                        }
                        other => {
                            group.service_tier = other;
                            group.fast_auto = false;
                        }
                    }
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_group_schedule_toggled(move |gidx, enabled| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let gidx = gidx as usize;
                let update = {
                    let mut m = module.borrow_mut();
                    let changed = if let Some(group) =
                        m.state.editor.as_mut().and_then(|e| e.groups.get_mut(gidx))
                    {
                        if enabled {
                            if group.schedule.is_none() {
                                group.schedule = Some(EditScheduleDraft::default_new());
                            }
                            for tier in &mut group.tiers {
                                tier.off_peak.get_or_insert_with(Default::default);
                            }
                        } else {
                            group.schedule = None;
                            for tier in &mut group.tiers {
                                tier.off_peak = None;
                            }
                        }
                        true
                    } else {
                        false
                    };
                    if changed {
                        clear_group_errors(&mut m.state.editor_errors, gidx);
                        m.context
                            .window
                            .upgrade()
                            .zip(build_edit_group(&m.state, gidx))
                    } else {
                        None
                    }
                };
                if let Some((window, row)) = update {
                    let groups = window.global::<PricingData>().get_edit_groups();
                    if gidx < groups.row_count() {
                        groups.set_row_data(gidx, row);
                    }
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_schedule_offset_changed(move |gidx, val| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(sched) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                    .and_then(|g| g.schedule.as_mut())
                {
                    sched.offset = val.to_string();
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_schedule_holidays_changed(move |gidx, holidays| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(sched) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                    .and_then(|g| g.schedule.as_mut())
                {
                    sched.holidays = holidays;
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_add_peak_window(move |gidx| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
            {
                let gidx = gidx as usize;
                let update = {
                    let mut m = module.borrow_mut();
                    let changed = if let Some(sched) = m
                        .state
                        .editor
                        .as_mut()
                        .and_then(|e| e.groups.get_mut(gidx))
                        .and_then(|g| g.schedule.as_mut())
                    {
                        sched.windows.push(EditPeakWindow::default_workday());
                        true
                    } else {
                        false
                    };
                    if changed {
                        clear_group_errors(&mut m.state.editor_errors, gidx);
                        m.context
                            .window
                            .upgrade()
                            .zip(build_edit_group(&m.state, gidx))
                    } else {
                        None
                    }
                };
                if let Some((window, row)) = update {
                    let groups = window.global::<PricingData>().get_edit_groups();
                    if gidx < groups.row_count() {
                        groups.set_row_data(gidx, row);
                    }
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_remove_peak_window(move |gidx, widx| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
                && widx >= 0
            {
                let gidx = gidx as usize;
                let widx = widx as usize;
                let update = {
                    let mut m = module.borrow_mut();
                    let changed = if let Some(sched) = m
                        .state
                        .editor
                        .as_mut()
                        .and_then(|e| e.groups.get_mut(gidx))
                        .and_then(|g| g.schedule.as_mut())
                        && sched.windows.len() > 1
                        && widx < sched.windows.len()
                    {
                        sched.windows.remove(widx);
                        true
                    } else {
                        false
                    };
                    if changed {
                        clear_group_errors(&mut m.state.editor_errors, gidx);
                        m.context
                            .window
                            .upgrade()
                            .zip(build_edit_group(&m.state, gidx))
                    } else {
                        None
                    }
                };
                if let Some((window, row)) = update {
                    let groups = window.global::<PricingData>().get_edit_groups();
                    if gidx < groups.row_count() {
                        groups.set_row_data(gidx, row);
                    }
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_peak_day_toggled(move |gidx, widx, day| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
                && widx >= 0
                && (0..7).contains(&day)
            {
                let gidx = gidx as usize;
                let widx = widx as usize;
                let day = day as usize;
                let update = {
                    let mut m = module.borrow_mut();
                    let next = m
                        .state
                        .editor
                        .as_mut()
                        .and_then(|e| e.groups.get_mut(gidx))
                        .and_then(|g| g.schedule.as_mut())
                        .and_then(|s| s.windows.get_mut(widx))
                        .map(|window| {
                            window.days[day] = !window.days[day];
                            window.days[day]
                        });
                    next.and_then(|checked| m.context.window.upgrade().map(|win| (win, checked)))
                };
                if let Some((window, checked)) = update
                    && let Some(group) = window
                        .global::<PricingData>()
                        .get_edit_groups()
                        .row_data(gidx)
                    && let Some(peak) = group.peak_windows.row_data(widx)
                    && day < peak.days.row_count()
                {
                    peak.days.set_row_data(day, checked);
                }
            }
        });
    }

    {
        let weak = weak.clone();
        data.on_edit_peak_time_changed(move |gidx, widx, endpoint, val| {
            if let Some(module) = weak.upgrade()
                && gidx >= 0
                && widx >= 0
            {
                let mut m = module.borrow_mut();
                if let Some(window) = m
                    .state
                    .editor
                    .as_mut()
                    .and_then(|e| e.groups.get_mut(gidx as usize))
                    .and_then(|g| g.schedule.as_mut())
                    .and_then(|s| s.windows.get_mut(widx as usize))
                {
                    match endpoint {
                        0 => window.start = val.to_string(),
                        1 => window.end = val.to_string(),
                        _ => {}
                    }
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
                if m.state.saving {
                    return;
                }
                match m.state.prepare_save() {
                    Some((overrides, effective, model_id)) => {
                        let key = pricing::model_id_key(&model_id);
                        let select_id = effective
                            .models
                            .iter()
                            .find(|row| pricing::model_id_key(&row.id) == key)
                            .map(|row| row.id.clone());
                        m.spawn_save(overrides, model_id, select_id);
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
    let tier_opts: Vec<SharedString> = EDIT_SERVICE_TIERS
        .iter()
        .map(|&tier| SharedString::from(service_tier_label(tier)))
        .collect();
    data.set_service_tier_options(ModelRc::new(VecModel::from(tier_opts)));
    data.set_weekday_labels(ModelRc::new(VecModel::from(vec![
        SharedString::from(crate::tr!("一")),
        SharedString::from(crate::tr!("二")),
        SharedString::from(crate::tr!("三")),
        SharedString::from(crate::tr!("四")),
        SharedString::from(crate::tr!("五")),
        SharedString::from(crate::tr!("六")),
        SharedString::from(crate::tr!("日")),
    ])));
}

// 先移除消失的键，避免删除一行时把后续所有行当作移动。重复键按出现次序配对。
fn sync_rows<T, K>(
    current: ModelRc<T>,
    rows: Vec<T>,
    key: impl Fn(&T) -> K,
    merge: impl Fn(&T, &mut T),
) -> ModelRc<T>
where
    T: Clone + PartialEq + 'static,
    K: Eq + std::hash::Hash,
{
    let Some(model) = current.as_any().downcast_ref::<VecModel<T>>() else {
        return ModelRc::new(VecModel::from(rows));
    };
    // 以键索引旧项；相同键按出现顺序配对，内嵌模型沿用对应旧行。
    let mut old_by_key = std::collections::HashMap::<K, std::collections::VecDeque<T>>::new();
    for row in model.iter() {
        old_by_key.entry(key(&row)).or_default().push_back(row);
    }
    let mut rows = rows;
    for row in &mut rows {
        if let Some(old) = old_by_key.get_mut(&key(row)).and_then(|q| q.pop_front()) {
            merge(&old, row);
        }
    }
    // 两端未变化的行不搬动。单次增删保留虚拟列表位置，大批重排直接逐槽更新。
    let mut start = 0;
    let old_len = model.row_count();
    while start < old_len.min(rows.len()) && model.row_data(start).as_ref() == rows.get(start) {
        start += 1;
    }
    let mut suffix = 0;
    while suffix < old_len.min(rows.len()) - start
        && model.row_data(old_len - suffix - 1).as_ref() == rows.get(rows.len() - suffix - 1)
    {
        suffix += 1;
    }
    let end = rows.len() - suffix;
    let old_end = old_len - suffix;
    if end == start && old_end == start + 1 {
        model.remove(start);
    } else if old_end == start && end == start + 1 {
        model.insert(start, rows[start].clone());
    } else {
        // 数量相同时按位置替换；数量变化时只在尾部增删，不反复移动中间大片数据。
        for (i, row) in rows
            .iter()
            .enumerate()
            .take(if rows.len() == old_len {
                end
            } else {
                rows.len().min(old_len)
            })
            .skip(start)
        {
            if model.row_data(i).as_ref() != Some(row) {
                model.set_row_data(i, row.clone());
            }
        }
        if rows.len() > old_len {
            model.extend(rows.into_iter().skip(old_len));
        } else {
            for i in (rows.len()..old_len).rev() {
                model.remove(i);
            }
        }
    }
    current
}

fn sync_values<T: Clone + PartialEq + 'static>(old: &ModelRc<T>, new: &mut ModelRc<T>) {
    *new = sync_rows(old.clone(), new.iter().collect(), |_| (), |_, _| {});
}

fn merge_group(old: &PricingGroupCard, new: &mut PricingGroupCard) {
    sync_values(&old.chart_thresholds, &mut new.chart_thresholds);
    sync_values(&old.chart_x_labels, &mut new.chart_x_labels);
    new.tiers = sync_rows(
        old.tiers.clone(),
        new.tiers.iter().collect(),
        |tier| tier.tier_label.clone(),
        |a, b| sync_values(&a.off_peak_prices, &mut b.off_peak_prices),
    );
}

fn sync_sources(data: &PricingData<'_>, rows: Vec<PriceSourceRow>) {
    let old = data.get_source_rows();
    let next = sync_rows(old.clone(), rows, |r| r.url.clone(), |_, _| {});
    if next != old {
        data.set_source_rows(next);
    }
}

fn follow_price(model: &pricing::PriceModel, now: Timestamp) -> String {
    let tier = model
        .groups
        .iter()
        .filter(|g| g.service_tier == ::model::ServiceTier::Standard && g.from.timestamp() <= now)
        .max_by_key(|g| g.from.timestamp())
        .and_then(|g| g.tiers.first());
    let price = |v: Option<i64>| {
        v.map(|n| format_micro_price(n, model.currency))
            .unwrap_or_else(|| "—".into())
    };
    format!(
        "{} / {}",
        price(tier.and_then(|t| t.input)),
        price(tier.and_then(|t| t.output))
    )
}

fn sync_follow(data: &PricingData<'_>, state: &PricingState) {
    let picker = state.picker.as_ref();
    let query = picker.map_or("", |p| p.query.as_str());
    if data.get_follow_query().as_str() != query {
        data.set_follow_query(query.into());
    }
    data.set_follow_saving(picker.is_some() && state.saving);
    data.set_follow_error(if picker.is_some() {
        state.save_error.as_deref().unwrap_or_default().into()
    } else {
        SharedString::new()
    });
    let now = Timestamp::now();
    let options: Vec<_> = state
        .options()
        .into_iter()
        .map(|m| PricingFollowOption {
            id: m.id.as_str().into(),
            provider: m.provider.as_str().into(),
            price_text: follow_price(m, now).into(),
            selected: picker.and_then(|p| p.target.as_ref()) == Some(&m.id),
        })
        .collect();
    let index = options
        .iter()
        .position(|o| o.selected)
        .map_or(-1, |i| i as i32);
    data.set_follow_source(picker.map_or("", |p| p.source.as_str()).into());
    data.set_follow_selected_index(index);
    data.set_follow_can_save(!state.saving && index >= 0);
    let old = data.get_follow_options();
    let next = sync_rows(old.clone(), options, |o| o.id.clone(), |_, _| {});
    if old != next {
        data.set_follow_options(next);
    }
    data.set_follow_open(picker.is_some());
}

/// 将 `PricingState` 同步到 `PricingData`（供运行时与离屏渲染测试共用）。
pub(crate) fn sync_ui(window: &MainWindow, state: &PricingState, rebuild_editor: bool) {
    let data = window.global::<PricingData>();
    if state.source_report.checked_at.is_empty() && state.source_report.rows.is_empty() {
        let zone = TimeZone::system();
        if let Some(last) = state
            .cached_sources
            .values()
            .map(|source| &source.checked_at)
            .max()
        {
            data.set_last_fetch(fetch_time(last, &zone).into());
        } else {
            data.set_last_fetch(SharedString::new());
        }
        let rows: Vec<_> = state
            .cached_sources
            .iter()
            .map(|(url, source)| cached_source_row(url, source, &zone))
            .collect();
        sync_sources(&data, rows);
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

    let mapped: Vec<_> = state
        .filtered_mapped()
        .into_iter()
        .map(|r| PricingMappedItem {
            model: r.model.as_str().into(),
            requests_text: format_thousands(r.requests).into(),
            target: r.target.as_str().into(),
            following: r.following,
            missing: r.missing,
            selected: matches!(&state.selection,Selection::Mapped(key) if r.matches(key)),
        })
        .collect();
    let selected = mapped.iter().find(|r| r.selected);
    data.set_has_selected_mapped(selected.is_some());
    data.set_selected_mapped(selected.cloned().unwrap_or_default());
    let mapped_empty = mapped.is_empty();
    let old = data.get_mapped_models();
    let next = sync_rows(
        old.clone(),
        mapped,
        |r| (r.model.clone(), r.target.clone(), r.following),
        |_, _| {},
    );
    if old != next {
        data.set_mapped_models(next);
    }
    let ids: std::collections::HashSet<_> = state
        .effective
        .models
        .iter()
        .map(|m| m.id.to_lowercase())
        .collect();
    let follow = |name: &str| -> (SharedString, bool) {
        state
            .mapping
            .link(name)
            .map(|l| {
                (
                    l.target.as_str().into(),
                    !ids.contains(&l.target.to_lowercase()),
                )
            })
            .unwrap_or_default()
    };
    let (target, missing) = state.selected_name().map(follow).unwrap_or_default();
    data.set_selected_follow_target(target);
    data.set_selected_follow_missing(missing);
    sync_follow(&data, state);
    let models = state.filtered_models();
    let overrides: std::collections::HashSet<String> = state
        .overrides
        .models
        .iter()
        .map(|m| pricing::model_id_key(&m.id))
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
            } else if overrides.contains(&pricing::model_id_key(id)) {
                ModelOrigin::Overridden
            } else {
                ModelOrigin::Builtin
            };
            let label = source_label(model, state, origin);
            let checked = checked_text(state, model, origin);
            let (follow_target, follow_missing) = follow(id);
            PricingModelItem {
                follow_target,
                follow_missing,
                metadata: if model.source_url.is_empty() {
                    format!("{label} · {checked}")
                } else {
                    format!("{label} · {} · {checked}", model.source_url)
                }
                .into(),
                provenance: label.into(),
                id: id.into(),
                name: model.name.as_str().into(),
                provider: model.provider.as_str().into(),
                source: to_slint_source(origin),
                selected: matches!(&state.selection,Selection::Model(selected) if selected==id),
            }
        })
        .collect();

    data.set_list_empty(mapped_empty && unpriced_items.is_empty() && model_items.is_empty());
    let old = data.get_unpriced_models();
    let next = sync_rows(old.clone(), unpriced_items, |r| r.model.clone(), |_, _| {});
    if next != old {
        data.set_unpriced_models(next);
    }
    let old = data.get_models();
    let next = sync_rows(old.clone(), model_items, |r| r.id.clone(), |_, _| {});
    if next != old {
        data.set_models(next);
    }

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
        let old = data.get_detail();
        detail.groups = sync_rows(
            old.groups.clone(),
            detail.groups.iter().collect(),
            |g| (g.from_date.clone(), g.service_tier.clone()),
            merge_group,
        );
        if detail != old {
            data.set_detail(detail);
        }
    } else {
        data.set_has_selected_unpriced(false);
        data.set_has_selected_model(false);
    }

    // 编辑状态
    data.set_saving(state.saving);
    data.set_save_error(if state.picker.is_none() {
        state.save_error.as_deref().unwrap_or_default().into()
    } else {
        SharedString::new()
    });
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
        data.set_edit_match_custom(editor.match_custom);
        data.set_edit_matches(editor.matches.as_str().into());
        data.set_edit_source_url(editor.source_url.as_str().into());
        data.set_edit_checked(editor.checked.as_str().into());

        data.set_edit_id_error(state.editor_errors.id.as_str().into());
        data.set_edit_provider_error(state.editor_errors.provider.as_str().into());
        data.set_edit_matches_error(state.editor_errors.matches.as_str().into());
        data.set_edit_checked_error(state.editor_errors.checked.as_str().into());
        data.set_edit_groups_error(state.editor_errors.groups_error.as_str().into());

        let groups: Vec<PricingEditGroup> = (0..editor.groups.len())
            .filter_map(|gidx| build_edit_group(state, gidx))
            .collect();
        data.set_edit_groups(ModelRc::new(VecModel::from(groups)));
    }

    sync_reprice(&data, &state.reprice);
}

fn clear_group_errors(errors: &mut self::model::EditValidationErrors, gidx: usize) {
    if let Some(err) = errors.schedule_errors.get_mut(gidx) {
        err.clear();
    }
    if let Some(err) = errors.group_errors.get_mut(gidx) {
        err.clear();
    }
    if let Some(errs) = errors.tier_errors.get_mut(gidx) {
        for err in errs {
            err.clear();
        }
    }
}

fn build_edit_group(state: &PricingState, gidx: usize) -> Option<PricingEditGroup> {
    let group = state.editor.as_ref()?.groups.get(gidx)?;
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
    let schedule_err = state
        .editor_errors
        .schedule_errors
        .get(gidx)
        .map(String::as_str)
        .unwrap_or_default();
    let (schedule_offset, schedule_holidays, peak_windows) = match group.schedule.as_ref() {
        Some(sched) => {
            let windows: Vec<PricingPeakWindow> = sched
                .windows
                .iter()
                .map(|w| PricingPeakWindow {
                    days: ModelRc::new(VecModel::from(w.days.to_vec())),
                    start: w.start.as_str().into(),
                    end: w.end.as_str().into(),
                })
                .collect();
            (
                SharedString::from(sched.offset.as_str()),
                sched.holidays,
                ModelRc::new(VecModel::from(windows)),
            )
        }
        None => (
            SharedString::new(),
            false,
            ModelRc::new(VecModel::from(Vec::new())),
        ),
    };
    Some(PricingEditGroup {
        from_date: group.from.as_str().into(),
        service_tier_index: service_tier_index(group.service_tier),
        service_tier_text: service_tier_label(group.service_tier).into(),
        has_schedule: group.schedule.is_some(),
        schedule_offset,
        schedule_holidays,
        peak_windows,
        schedule_error: schedule_err.into(),
        error_text: group_err.into(),
        tiers: ModelRc::new(VecModel::from(tiers)),
    })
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

    let redundant_priority = redundant_priority_froms(&model.groups);
    let groups: Vec<PricingGroupCard> = model
        .groups
        .iter()
        .filter(|group| {
            !(group.service_tier == ::model::ServiceTier::Priority
                && redundant_priority.contains(&group.from))
        })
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
        matches_text: if model.default_match && origin == ModelOrigin::Custom {
            crate::tr!("按品牌、系列、版本和规格自动识别").into()
        } else {
            model.matches.join(", ").into()
        },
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
                default_match: false,
                user_override: false,
                supplemental_matches: Vec::new(),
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

    pub(super) fn snapshot(input: i64, today: Date) -> LoadedPricingData {
        let table = prices(input, today);
        LoadedPricingData {
            mapping: Default::default(),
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
            errors: Vec::new(),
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
                    edit_seq: 1,
                    result: Ok(Some("example".into())),
                },
                today,
            )
            .unwrap();
        assert!(saved.reprice);
        assert!(!state.saving);
        assert!(state.editor.is_none());

        // The stale snapshot can even arrive in the same dispatch loop after Saved.
        let late_snapshot = BackgroundEvent::Loaded {
            errors: Vec::new(),
            seq: stale,
            result: Ok(Box::new(snapshot(100, today))),
        };
        assert!(
            reload
                .apply_event(&mut state, late_snapshot, today)
                .is_none()
        );
        assert_eq!(
            state.overrides.models[0].groups[0].tiers[0].input,
            Some(100)
        );
        assert_eq!(
            state.effective.models[0].groups[0].tiers[0].input,
            Some(100)
        );
        assert!(reload.can_flush(&state));

        let fresh = reload.begin_load(&mut state).unwrap();
        assert_ne!(fresh, stale);
        assert!(!reload.pending);
        let refreshed = snapshot(900, today);
        assert!(
            reload
                .apply_event(
                    &mut state,
                    BackgroundEvent::Loaded {
                        errors: Vec::new(),
                        seq: fresh,
                        result: Ok(Box::new(refreshed)),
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
        assert_eq!(
            state.effective.models[0].groups[0].tiers[0].input,
            Some(900)
        );
        assert!(state.update_error.is_none());
    }

    #[test]
    fn failed_save_allows_pending_reload_without_closing_editor() {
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
                        edit_seq: 1,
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
        assert!(reload.can_flush(&state));
        state.cancel_edit();
        assert!(reload.can_flush(&state));
    }
}

#[cfg(test)]
mod tests;
