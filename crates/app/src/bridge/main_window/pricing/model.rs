//! 价格视图的纯业务状态、整数价格格式化与解析、台阶图几何计算与表单校验（ui.md §4.5；pricing.md）。

use std::collections::{HashMap, HashSet};

use jiff::civil::Date;
use model::{Currency, PriceFrom, ServiceTier};
use pricing::{Basis, PriceGroup, PriceModel, PriceTable, PriceTier, merge_overrides};
use store::UnpricedModelCount;

/// 台阶图默认画布尺寸（与 `pricing.slint` 中 `StepChart` 一致）。
pub const STEP_CHART_WIDTH: f32 = 480.0;
pub const STEP_CHART_HEIGHT: f32 = 112.0;

/// 编辑表单提供的服务层级选项（顺序与下拉选项一致）。
pub const EDIT_SERVICE_TIERS: [ServiceTier; 2] = [ServiceTier::Standard, ServiceTier::Fast];

/// 模型来源分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelOrigin {
    Builtin,
    Overridden,
    Custom,
    Plugin,
}

/// 数据加载状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    Ready,
    Error(String),
}

/// 标题栏重算状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepriceStatus {
    Idle,
    Running { done: u64, total: u64 },
    Failed(String),
}

/// 左栏当前选中项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    None,
    Unpriced(String),
    Mapped(MappedKey),
    Model(String),
}

/// 跨视图跳转来的待处理目标（`Navigation::Pricing`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingNavigation {
    pub plugin_id: String,
    pub at: jiff::Timestamp,
    pub price_model: Option<String>,
    pub model: String,
}

/// 台阶图几何数据（Rust 侧计算，直接交给 Slint 绘制）。
#[derive(Debug, Clone, PartialEq)]
pub struct StepChartData {
    pub has_data: bool,
    pub path: String,
    pub thresholds: Vec<f32>,
    pub x_labels: Vec<(f32, String)>,
    pub y_max: String,
    pub y_min: String,
}

/// 编辑表单中的单个档位草稿。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditTierDraft {
    pub off_peak: Option<[String; 5]>,
    pub prompt_max: String,
    pub output_max: String,
    pub input: String,
    pub output: String,
    pub cache_read: String,
    pub cache_write_5m: String,
    pub cache_write_1h: String,
}

impl EditTierDraft {
    pub(super) fn set_field(&mut self, field_index: i32, text: String) {
        match field_index {
            0 => self.prompt_max = text,
            1 => self.output_max = text,
            2 => self.input = text,
            3 => self.output = text,
            4 => self.cache_read = text,
            5 => self.cache_write_5m = text,
            6 => self.cache_write_1h = text,
            7..=11 => {
                if let Some(off_peak) = &mut self.off_peak {
                    off_peak[(field_index - 7) as usize] = text;
                }
            }
            _ => {}
        }
    }
}

pub(super) fn edit_price_fields(prices: &pricing::UnitPrices) -> [String; 5] {
    [
        prices.input,
        prices.output,
        prices.cache_read,
        prices.cache_write_5m,
        prices.cache_write_1h,
    ]
    .map(|value| value.map(format_micro_price_plain).unwrap_or_default())
}

/// 编辑表单中的单个高峰时段草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditPeakWindow {
    pub days: [bool; 7],
    pub start: String,
    pub end: String,
}

impl EditPeakWindow {
    pub fn default_workday() -> Self {
        Self {
            days: [true, true, true, true, true, false, false],
            start: "09:00".into(),
            end: "18:00".into(),
        }
    }
}

/// 编辑表单中的峰谷时段草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditScheduleDraft {
    pub original: Option<std::sync::Arc<pricing::Schedule>>,
    pub offset: String,
    pub windows: Vec<EditPeakWindow>,
    pub holidays: bool,
}

impl EditScheduleDraft {
    pub fn default_new() -> Self {
        Self {
            original: None,
            offset: "+08:00".into(),
            windows: vec![EditPeakWindow::default_workday()],
            holidays: false,
        }
    }

    pub fn from_schedule(schedule: &std::sync::Arc<pricing::Schedule>) -> Self {
        let windows = schedule
            .peak
            .iter()
            .map(|w| {
                let mut days = [false; 7];
                for &day in &w.days {
                    if (1..=7).contains(&day) {
                        days[(day - 1) as usize] = true;
                    }
                }
                EditPeakWindow {
                    days,
                    start: w.start.clone(),
                    end: w.end.clone(),
                }
            })
            .collect();
        Self {
            original: Some(std::sync::Arc::clone(schedule)),
            offset: format_offset_hhmm(schedule.utc_offset_minutes),
            windows,
            holidays: schedule.holidays.is_some(),
        }
    }
}

fn format_offset_hhmm(offset_minutes: i16) -> String {
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.unsigned_abs();
    format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
}

/// 编辑表单中的单个价格组草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditGroupDraft {
    pub schedule: Option<EditScheduleDraft>,
    pub from: String,
    pub service_tier: ServiceTier,
    pub fast_auto: bool,
    pub tiers: Vec<EditTierDraft>,
}

/// 编辑表单草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditDraft {
    pub is_new: bool,
    pub id: String,
    /// 已有条目的展示名称，表单不编辑、保存时原样保留；新建条目取 `id`。
    pub name: String,
    pub provider: String,
    pub currency: Currency,
    pub basis: Basis,
    pub match_custom: bool,
    pub matches: String,
    pub source_url: String,
    pub checked: String,
    pub groups: Vec<EditGroupDraft>,
}

/// 编辑表单逐字段校验错误。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditValidationErrors {
    pub id: String,
    pub provider: String,
    pub matches: String,
    pub checked: String,
    pub groups_error: String,
    pub group_errors: Vec<String>,
    pub schedule_errors: Vec<String>,
    pub tier_errors: Vec<Vec<String>>,
}

impl EditValidationErrors {
    pub fn has_any(&self) -> bool {
        !self.id.is_empty()
            || !self.provider.is_empty()
            || !self.matches.is_empty()
            || !self.checked.is_empty()
            || !self.groups_error.is_empty()
            || self.group_errors.iter().any(|e| !e.is_empty())
            || self.schedule_errors.iter().any(|e| !e.is_empty())
            || self
                .tier_errors
                .iter()
                .any(|tiers| tiers.iter().any(|e| !e.is_empty()))
    }
}

#[derive(Clone, Debug)]
pub struct VerifiedSource {
    pub id: String,
    pub label: String,
    pub checked_at: String,
    pub ids: std::collections::BTreeSet<String>,
}
pub type SourceLabels = std::collections::BTreeMap<String, VerifiedSource>;

#[derive(Clone, Debug, Default)]
pub struct MappingData {
    pub(super) index: Option<MatcherIndex>,
    pub original: Option<String>,
    pub links: Vec<pricing::ModelLink>,
    pub maps: std::collections::BTreeMap<String, Vec<pricing::ModelMap>>,
    pub rows: Vec<MappedRow>,
}

#[derive(Clone, Debug)]
pub struct MappedRow {
    pub model: String,
    pub requests: u64,
    pub target: String,
    pub following: bool,
    pub missing: bool,
}

#[derive(Default)]
pub struct FollowPicker {
    pub source: String,
    pub query: String,
    pub target: Option<String>,
}

#[derive(Clone)]
pub(super) struct MatcherIndex(pub std::sync::Arc<pricing::PriceMatcher>);

impl std::fmt::Debug for MatcherIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PriceMatcher")
    }
}

/// 映射行即使已被下一份快照替换，也能从原选择中取得所属模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedKey {
    pub(super) model: String,
    pub(super) target: String,
    pub(super) following: bool,
}

impl MappedRow {
    pub(super) fn key(&self) -> MappedKey {
        MappedKey {
            model: self.model.clone(),
            target: self.target.clone(),
            following: self.following,
        }
    }
    pub(super) fn matches(&self, key: &MappedKey) -> bool {
        self.model == key.model && self.target == key.target && self.following == key.following
    }
}

impl MappingData {
    pub fn link(&self, name: &str) -> Option<&pricing::ModelLink> {
        let key = name.to_lowercase();
        self.links.iter().find(|l| l.model.to_lowercase() == key)
    }

    pub fn matcher(
        &self,
        table: &PriceTable,
        prices: &PriceTable,
    ) -> Result<pricing::PriceMatcher, String> {
        let mut matcher = pricing::PriceMatcher::new(std::sync::Arc::new(table.clone()))
            .with_links(&pricing::OverrideData {
                prices: prices.clone(),
                links: self.links.clone(),
            })
            .map_err(|e| e.to_string())?;
        for (plugin, maps) in &self.maps {
            matcher.add_maps(plugin, maps)?;
        }
        Ok(matcher)
    }

    pub fn classify(
        &mut self,
        matcher: &pricing::PriceMatcher,
        counts: Vec<super::ModelCounts>,
    ) -> Vec<UnpricedModelCount> {
        let mut unknown = HashMap::<String, u64>::new();
        let mut mapped = HashMap::<_, MappedRow>::new();
        let now = jiff::Timestamp::now();
        for (plugin, name, count, unpriced) in counts {
            let hit = matcher.resolve(&plugin, &name, now);
            // 当前无法匹配且账本状态确为未匹配模型才列入；历史计价与其他状态不混入。
            if hit.is_none() && unpriced > 0 {
                *unknown.entry(name.clone()).or_default() += unpriced;
            }
            let missing = matcher.missing_target(&name);
            let (target, following) = match hit {
                Some(hit) if hit.kind == pricing::MatchKind::Linked || hit.is_estimated() => {
                    (hit.model.id.clone(), hit.kind == pricing::MatchKind::Linked)
                }
                _ => continue,
            };
            let row = mapped
                .entry((name.clone(), target.clone(), following))
                .or_insert(MappedRow {
                    model: name,
                    requests: 0,
                    target,
                    following,
                    missing,
                });
            row.requests += count;
        }
        self.rows = mapped.into_values().collect();
        self.rows.sort_by(|a, b| {
            b.following
                .cmp(&a.following)
                .then(b.requests.cmp(&a.requests))
                .then(a.model.cmp(&b.model))
                .then(a.target.cmp(&b.target))
        });
        let mut rows: Vec<_> = unknown
            .into_iter()
            .map(|(model, requests)| UnpricedModelCount { model, requests })
            .collect();
        rows.sort_by(|a, b| b.requests.cmp(&a.requests).then(a.model.cmp(&b.model)));
        rows
    }
}

/// 后台加载一次价格视图所需数据的结果。
#[derive(Debug, Clone)]
pub struct LoadedPricingData {
    pub mapping: MappingData,
    pub builtin: PriceTable,
    pub overrides: PriceTable,
    pub effective: PriceTable,
    pub cached_sources: SourceLabels,
    /// 插件专属的只读展示项，绝不写入全局覆盖。
    pub private_rows: std::collections::BTreeMap<String, (String, PriceModel)>,
    pub override_error: Option<String>,
    pub update_error: Option<String>,
    pub unpriced: Vec<UnpricedModelCount>,
}

/// 价格视图核心状态机。
pub struct PricingState {
    pub(super) baseline: Option<String>,
    pub(super) edit_seq: u64,
    pub(super) local_error: Option<String>,
    pub load_state: LoadState,
    pub mapping: MappingData,
    pub builtin: PriceTable,
    pub overrides: PriceTable,
    pub effective: PriceTable,
    pub cached_sources: SourceLabels,
    /// 插件专属的只读展示项，绝不写入全局覆盖。
    pub private_rows: std::collections::BTreeMap<String, (String, PriceModel)>,
    pub override_error: Option<String>,
    pub update_error: Option<String>,
    pub source_report: crate::price_sources::FetchReport,
    pub unpriced: Vec<UnpricedModelCount>,
    pub picker: Option<FollowPicker>,
    pub search_query: String,
    pub selection: Selection,
    pub editor: Option<EditDraft>,
    pub(super) editor_initial: Option<EditDraft>,
    pub editor_errors: EditValidationErrors,
    pub saving: bool,
    pub save_error: Option<String>,
    pub reprice: RepriceStatus,
    pub pending_nav: Option<PendingNavigation>,
}

impl Default for PricingState {
    fn default() -> Self {
        Self {
            baseline: None,
            edit_seq: 0,
            local_error: None,
            load_state: LoadState::Loading,
            mapping: MappingData::default(),
            picker: None,
            builtin: PriceTable { models: Vec::new() },
            overrides: PriceTable { models: Vec::new() },
            effective: PriceTable { models: Vec::new() },
            cached_sources: Default::default(),
            private_rows: Default::default(),
            override_error: None,
            update_error: None,
            source_report: Default::default(),
            unpriced: Vec::new(),
            search_query: String::new(),
            selection: Selection::None,
            editor: None,
            editor_initial: None,
            editor_errors: EditValidationErrors::default(),
            saving: false,
            save_error: None,
            reprice: RepriceStatus::Idle,
            pending_nav: None,
        }
    }
}

impl PricingState {
    /// 应用后台加载成功的数据，并处理可能存在的跨视图跳转。
    pub fn apply_loaded(&mut self, data: LoadedPricingData, today: Date) {
        self.local_error = None;
        self.mapping = data.mapping;
        self.builtin = data.builtin;
        self.overrides = data.overrides;
        self.effective = data.effective;
        self.private_rows = data.private_rows;
        self.cached_sources = data.cached_sources;
        self.override_error = data.override_error;
        self.update_error = data.update_error;
        self.unpriced = data.unpriced;
        self.load_state = LoadState::Ready;
        if let Some(picker) = &mut self.picker
            && let Some(id) = picker.target.as_ref()
            && (!self.effective.models.iter().any(|m| &m.id == id)
                || self.mapping.link(id).is_some())
        {
            picker.target = None;
        }

        if let Some(nav) = self.pending_nav.take() {
            self.apply_navigation(&nav, today);
            return;
        }
        // 外部变化只更新列表，不把仍在编辑的草稿换到一个无关的首行。
        self.reconcile_selection(self.editor.is_some() || self.picker.is_some());
    }

    /// 只替换外部来源的抓取结果，不清除本地读取错误。
    pub(super) fn apply_source_report(&mut self, report: crate::price_sources::FetchReport) {
        self.source_report = report;
    }

    /// 应用后台加载失败状态。
    pub fn apply_load_error(&mut self, message: impl Into<String>) {
        if self.load_state == LoadState::Ready {
            self.local_error = Some(message.into());
        } else {
            self.load_state = LoadState::Error(message.into());
        }
    }

    /// 处理跨视图跳转（`Navigation::Pricing`）。
    pub fn handle_navigation(&mut self, nav: PendingNavigation, today: Date) {
        if self.saving {
            return;
        }
        self.close_picker();
        if self.load_state != LoadState::Ready {
            self.pending_nav = Some(nav);
            return;
        }
        self.apply_navigation(&nav, today);
    }

    fn apply_navigation(&mut self, nav: &PendingNavigation, today: Date) {
        self.search_query.clear();
        self.save_error = None;
        self.cancel_edit();
        if let Some(id) = nav.price_model.as_ref()
            && self.effective.models.iter().any(|m| &m.id == id)
        {
            self.selection = Selection::Model(id.clone());
            return;
        }
        if let Some(hit) = self
            .mapping
            .index
            .as_ref()
            .and_then(|index| index.0.resolve(&nav.plugin_id, &nav.model, nav.at))
        {
            let following = hit.kind == pricing::MatchKind::Linked;
            self.selection = if (following || hit.is_estimated())
                && let Some(row) = self.mapping.rows.iter().find(|row| {
                    row.model == nav.model
                        && row.target == hit.model.id
                        && row.following == following
                }) {
                Selection::Mapped(row.key())
            } else {
                Selection::Model(hit.model.id.clone())
            };
            return;
        }
        self.begin_edit();
        // 未定价模型：直接进入预填的新建表单
        self.selection = Selection::Unpriced(nav.model.clone());
        self.open_editor(EditDraft::new_for_model(&nav.model, "", today));
        self.editor_errors = EditValidationErrors::default();
    }

    /// 更新搜索关键词，若当前选中项不在过滤结果中则自动调整选中项。
    pub fn set_search_query(&mut self, query: String) {
        if self.saving {
            return;
        }
        let old = self.selection.clone();
        self.search_query = query;
        self.ensure_valid_selection();
        if self.selection != old {
            self.cancel_edit();
        }
    }

    /// 过滤后的未定价模型列表。
    pub fn filtered_unpriced(&self) -> Vec<&UnpricedModelCount> {
        let q = self.search_query.trim().to_lowercase();
        self.unpriced
            .iter()
            .filter(|item| q.is_empty() || item.model.to_lowercase().contains(&q))
            .collect()
    }

    pub fn filtered_mapped(&self) -> Vec<&MappedRow> {
        let q = self.search_query.trim().to_lowercase();
        self.mapping
            .rows
            .iter()
            .filter(|r| r.model.to_lowercase().contains(&q) || r.target.to_lowercase().contains(&q))
            .collect()
    }

    pub fn selected_name(&self) -> Option<&str> {
        match &self.selection {
            Selection::None => None,
            Selection::Unpriced(s) | Selection::Model(s) => Some(s),
            Selection::Mapped(key) => Some(&key.model),
        }
    }

    pub(super) fn close_picker(&mut self) {
        if self.picker.take().is_some() {
            self.baseline = None;
            self.save_error = None;
        }
    }

    fn begin_edit(&mut self) {
        self.close_picker();
        self.edit_seq = self.edit_seq.wrapping_add(1);
        self.baseline = self.mapping.original.clone();
    }

    pub fn start_follow(&mut self) {
        if self.saving
            || self.editor.is_some()
            || self
                .selected_name()
                .is_none_or(|n| self.private_rows.contains_key(n))
        {
            return;
        }
        self.begin_edit();
        if let Some(name) = self.selected_name() {
            self.picker = Some(FollowPicker {
                source: name.to_owned(),
                target: self.mapping.link(name).map(|l| l.target.clone()),
                query: String::new(),
            });
            self.save_error = None;
        }
    }

    pub fn options(&self) -> Vec<&PriceModel> {
        let Some(picker) = &self.picker else {
            return vec![];
        };
        let q = picker.query.trim().to_lowercase();
        let source = picker.source.to_lowercase();
        self.effective
            .models
            .iter()
            .filter(|m| {
                m.id.to_lowercase() != source
                    && self.mapping.link(&m.id).is_none()
                    && [&m.id, &m.name, &m.provider]
                        .iter()
                        .any(|s| s.to_lowercase().contains(&q))
            })
            .collect()
    }

    pub fn can_follow(&self) -> bool {
        self.picker
            .as_ref()
            .filter(|p| self.selected_name() == Some(p.source.as_str()))
            .and_then(|p| p.target.as_ref())
            .is_some_and(|id| self.options().iter().any(|m| &m.id == id))
    }

    pub fn choose_follow(&mut self, index: i32, relative: bool) {
        if self.saving {
            return;
        }
        let options = self.options();
        let current = self
            .picker
            .as_ref()
            .and_then(|p| p.target.as_ref())
            .and_then(|id| options.iter().position(|m| &m.id == id));
        let idx = if relative {
            current.map_or(0, |i| (i as i32 + index).clamp(0, options.len() as i32 - 1))
        } else {
            index
        };
        if let Some(id) = options.get(idx as usize).map(|m| m.id.clone()) {
            self.picker.as_mut().unwrap().target = Some(id);
            self.save_error = None;
        }
    }

    fn check_refreshed_edit(
        &self,
        source: &str,
        target: Option<&str>,
        kind: super::OverrideSlotKind,
    ) -> Result<(), String> {
        if (self.editor.is_some() || self.picker.is_some())
            && self.mapping.original != self.baseline
        {
            let current = super::parse_snapshot(self.mapping.original.as_deref())
                .map_err(|e| crate::tr!("保存价格覆盖失败：{}", e))?;
            super::check_edit_conflict(self.baseline.as_deref(), &current, source, target, kind)?;
        }
        Ok(())
    }

    pub fn prepare_link(
        &self,
        name: &str,
        target: Option<String>,
    ) -> Result<pricing::OverrideData, String> {
        if self.override_error.is_some() {
            return Err(crate::tr!("保存价格覆盖失败：请先修复损坏的覆盖文件"));
        }
        self.check_refreshed_edit(name, target.as_deref(), super::OverrideSlotKind::Follow)?;
        let mut next = pricing::OverrideData {
            prices: self.overrides.clone(),
            links: self.mapping.links.clone(),
        };
        if let Some(target) = target {
            next.set_link(pricing::ModelLink {
                model: name.into(),
                target,
            })
            .map_err(|_| {
                crate::tr!("不能链式跟随：目标已跟随其他模型，或当前模型正被其他模型跟随")
            })?;
        } else {
            next.unlink(name);
        }
        Ok(next)
    }

    /// 过滤后的已定价模型列表。
    pub fn filtered_models(&self) -> Vec<&PriceModel> {
        let q = self.search_query.trim().to_lowercase();
        self.effective
            .models
            .iter()
            .chain(self.private_rows.values().map(|(_, m)| m))
            .filter(|m| {
                q.is_empty()
                    || m.id.to_lowercase().contains(&q)
                    || m.name.to_lowercase().contains(&q)
                    || m.provider.to_lowercase().contains(&q)
                    || m.matches
                        .iter()
                        .any(|pattern| pattern.to_lowercase().contains(&q))
            })
            .collect()
    }

    pub(super) fn raw_override(&self, id: &str) -> Option<&PriceModel> {
        let key = pricing::model_id_key(id);
        self.overrides
            .models
            .iter()
            .find(|m| pricing::model_id_key(&m.id) == key)
    }

    /// 判断某个模型 id 的来源（内置 / 覆盖内置 / 自定义新增）。
    pub fn model_origin(&self, id: &str) -> ModelOrigin {
        if self.private_rows.contains_key(id) {
            return ModelOrigin::Plugin;
        }
        let in_builtin = self.builtin.models.iter().any(|m| m.id == id);
        let in_override = self.raw_override(id).is_some();
        match (in_builtin, in_override) {
            (true, true) => ModelOrigin::Overridden,
            (true, false) => ModelOrigin::Builtin,
            (false, _) => ModelOrigin::Custom,
        }
    }

    /// 选中过滤后列表中的未定价项。
    pub fn select_unpriced_index(&mut self, index: usize) {
        if self.saving {
            return;
        }
        if let Some(model) = self
            .filtered_unpriced()
            .get(index)
            .map(|item| item.model.clone())
        {
            self.close_picker();
            self.selection = Selection::Unpriced(model);
            self.clear_editor();
            self.editor_errors = EditValidationErrors::default();
            self.save_error = None;
        }
    }

    /// 选中过滤后列表中的已定价模型。
    pub fn select_model_index(&mut self, index: usize) {
        if self.saving {
            return;
        }
        if let Some(id) = self.filtered_models().get(index).map(|m| m.id.clone()) {
            self.close_picker();
            self.selection = Selection::Model(id);
            self.clear_editor();
            self.editor_errors = EditValidationErrors::default();
            self.save_error = None;
        }
    }

    /// 键盘上下方向键移动左栏选中项（依次跨越未定价、估算与指定、已定价）。
    pub fn move_selection(&mut self, delta: i32) {
        if self.saving {
            return;
        }
        if self.editor.is_some() || delta == 0 {
            return;
        }
        self.close_picker();
        let unpriced: Vec<Selection> = self
            .filtered_unpriced()
            .into_iter()
            .map(|item| Selection::Unpriced(item.model.clone()))
            .collect();
        let models: Vec<Selection> = self
            .filtered_models()
            .into_iter()
            .map(|m| Selection::Model(m.id.clone()))
            .collect();
        let all: Vec<Selection> = unpriced
            .into_iter()
            .chain(
                self.filtered_mapped()
                    .into_iter()
                    .map(|r| Selection::Mapped(r.key())),
            )
            .chain(models)
            .collect();
        if all.is_empty() {
            self.selection = Selection::None;
            return;
        }
        let current = all.iter().position(|item| item == &self.selection);
        let next_idx = match current {
            Some(idx) => {
                let target = idx as isize + delta as isize;
                target.clamp(0, (all.len() - 1) as isize) as usize
            }
            None => 0,
        };
        self.selection = all[next_idx].clone();
        self.save_error = None;
    }

    /// 当前选中的已定价模型详情。
    pub fn selected_model(&self) -> Option<&PriceModel> {
        match &self.selection {
            Selection::Model(id) => self
                .private_rows
                .get(id)
                .map(|(_, m)| m)
                .or_else(|| self.effective.models.iter().find(|m| m.id == *id)),
            _ => None,
        }
    }

    /// 当前选中的未定价模型。
    pub fn selected_unpriced(&self) -> Option<&UnpricedModelCount> {
        match &self.selection {
            Selection::Unpriced(name) => self.unpriced.iter().find(|item| item.model == *name),
            _ => None,
        }
    }

    fn open_editor(&mut self, draft: EditDraft) {
        self.editor_initial = Some(draft.clone());
        self.editor = Some(draft);
    }

    pub(super) fn clear_editor(&mut self) {
        self.editor = None;
        self.editor_initial = None;
    }

    /// 编辑器是否有未保存的改动（含保存进行中且编辑器未关闭）。
    pub fn has_unsaved_edit(&self) -> bool {
        let Some(editor) = self.editor.as_ref() else {
            return false;
        };
        self.saving || self.editor_initial.as_ref() != Some(editor)
    }

    /// 打开新建模型表单。
    pub fn start_new_model(&mut self, today: Date) {
        if self.saving {
            return;
        }
        self.begin_edit();
        self.open_editor(EditDraft::new_for_model("", "", today));
        self.editor_errors = EditValidationErrors::default();
        self.save_error = None;
    }

    /// 为当前选中的未定价模型打开添加价格表单。
    pub fn start_add_selected_unpriced(&mut self, today: Date) {
        if self.saving {
            return;
        }
        if let Selection::Unpriced(model) = self.selection.clone() {
            self.begin_edit();
            self.open_editor(EditDraft::new_for_model(&model, "", today));
            self.editor_errors = EditValidationErrors::default();
            self.save_error = None;
        }
    }

    /// 编辑当前选中的已定价模型。
    pub fn start_edit_selected(&mut self) {
        if self.saving {
            return;
        }
        if matches!(&self.selection,Selection::Model(id) if self.private_rows.contains_key(id)) {
            return;
        }
        if let Some(model) = self.selected_model().cloned() {
            self.begin_edit();
            let mut draft = EditDraft::from_price_model(&model);
            if let Some(raw) = self.raw_override(&model.id) {
                draft.id.clone_from(&raw.id);
                draft.match_custom = !raw.default_match;
            } else {
                draft.match_custom = false;
            }
            self.open_editor(draft);
            self.editor_errors = EditValidationErrors::default();
            self.save_error = None;
        }
    }

    /// 取消编辑（返回查看态）。
    pub fn cancel_edit(&mut self) {
        if self.saving {
            return;
        }
        self.close_picker();
        self.baseline = None;
        self.clear_editor();
        self.editor_errors = EditValidationErrors::default();
        self.save_error = None;
        self.ensure_valid_selection();
    }

    /// 校验当前编辑草稿，成功时返回新的覆盖表与合并后的生效表（不直接写盘）。
    pub fn prepare_save(&mut self) -> Option<(PriceTable, PriceTable, String)> {
        if self.override_error.is_some() {
            self.save_error = Some(crate::tr!("保存价格覆盖失败：请先修复损坏的覆盖文件"));
            return None;
        }
        let draft = self.editor.as_ref()?;
        if let Err(error) =
            self.check_refreshed_edit(draft.id.trim(), None, super::OverrideSlotKind::Price)
        {
            self.save_error = Some(error);
            return None;
        }
        let (mut model, mut errors) = validate_draft(draft, &self.effective, &self.builtin);
        // 同一规范价格槽不能静默覆盖已有用户记录。下层仅精确匹配的
        // 模型不同：从未定价日志名新增时，允许显式建立该名称的默认覆盖。
        if draft.is_new && self.raw_override(draft.id.trim()).is_some() {
            errors.id = crate::tr!("模型 ID 已存在");
            model = None;
        }
        self.editor_errors = errors;
        let Some(model) = model else {
            self.save_error = None;
            return None;
        };
        let next_overrides = upsert_override(&self.overrides, model.clone());
        match merge_overrides(&self.builtin, &next_overrides) {
            Ok(merged) => {
                self.save_error = None;
                Some((next_overrides, merged, model.id))
            }
            Err(error) => {
                self.save_error = Some(crate::tr!("保存价格覆盖失败：{}", error));
                None
            }
        }
    }

    /// 准备“恢复内置”或“删除自定义模型”的新覆盖表与合并生效表（不直接写盘）。
    pub fn prepare_remove_override(
        &mut self,
        id: &str,
    ) -> Result<(PriceTable, PriceTable), String> {
        if self.override_error.is_some() {
            return Err(crate::tr!("保存价格覆盖失败：请先修复损坏的覆盖文件"));
        }
        if self.raw_override(id).is_none() {
            return Err(crate::tr!("保存价格覆盖失败：该模型没有用户覆盖"));
        }
        let next_overrides = remove_override(&self.overrides, id);
        let merged = merge_overrides(&self.builtin, &next_overrides)
            .map_err(|error| crate::tr!("保存价格覆盖失败：{}", error))?;
        Ok((next_overrides, merged))
    }

    /// 模拟完整快照到达后的表单提交；运行时只发布后台装载的完整快照。
    #[cfg(test)]
    pub fn commit_saved(
        &mut self,
        overrides: PriceTable,
        effective: PriceTable,
        select_model_id: Option<String>,
    ) {
        self.overrides = overrides;
        self.effective = effective;
        self.override_error = None;
        self.saving = false;
        self.save_error = None;
        self.clear_editor();
        self.editor_errors = EditValidationErrors::default();
        if let Some(id) = select_model_id {
            if self.effective.models.iter().any(|m| m.id == id) {
                self.selection = Selection::Model(id);
            } else {
                self.ensure_valid_selection();
            }
        } else {
            self.ensure_valid_selection();
        }
    }

    /// 保存失败时保留表单与输入，展示错误短语。
    pub fn fail_save(&mut self, message: impl Into<String>) {
        self.saving = false;
        self.save_error = Some(message.into());
    }

    /// 更新标题栏重算进度。
    pub fn set_reprice_progress(&mut self, done: u64, total: u64) {
        self.reprice = RepriceStatus::Running { done, total };
    }

    /// 更新标题栏重算结束结果。
    pub fn set_reprice_finished(&mut self, result: Result<(), String>) {
        self.reprice = match result {
            Ok(()) => RepriceStatus::Idle,
            Err(error) => {
                if error.trim().is_empty() {
                    RepriceStatus::Failed(crate::tr!("重算失败"))
                } else {
                    RepriceStatus::Failed(crate::tr!("重算失败：{}", error))
                }
            }
        };
    }

    fn ensure_valid_selection(&mut self) {
        self.reconcile_selection(false);
    }

    fn reconcile_selection(&mut self, hold_owner: bool) {
        let valid = match &self.selection {
            Selection::None => false,
            Selection::Mapped(key) => self.filtered_mapped().iter().any(|r| r.matches(key)),
            Selection::Unpriced(name) => self
                .filtered_unpriced()
                .iter()
                .any(|item| item.model == *name),
            Selection::Model(id) => self.filtered_models().iter().any(|m| m.id == *id),
        };
        if valid {
            return;
        }
        if let Some(name) = self.selected_name()
            && let Some(row) = self
                .filtered_mapped()
                .into_iter()
                .filter(|r| r.model == name)
                .max_by_key(|r| {
                    (
                        r.following
                            && self
                                .mapping
                                .link(name)
                                .is_some_and(|l| l.target.eq_ignore_ascii_case(&r.target)),
                        matches!(&self.selection, Selection::Mapped(k) if k.target == r.target),
                        r.requests,
                    )
                })
        {
            self.selection = Selection::Mapped(row.key());
        } else if let Some(name) = self.selected_name()
            && self.filtered_unpriced().iter().any(|r| r.model == name)
        {
            self.selection = Selection::Unpriced(name.into());
        } else if let Some(name) = self.selected_name()
            && self.filtered_models().iter().any(|r| r.id == name)
        {
            self.selection = Selection::Model(name.into());
        } else if hold_owner {
            // 仍允许用户看到原草稿或冲突错误；主动取消后再回到可见的项目。
        } else if let Some(first_model) = self.filtered_models().first() {
            self.selection = Selection::Model(first_model.id.clone());
        } else if let Some(first_unpriced) = self.filtered_unpriced().first() {
            self.selection = Selection::Unpriced(first_unpriced.model.clone());
        } else if let Some(row) = self.filtered_mapped().first() {
            self.selection = Selection::Mapped(row.key());
        } else {
            self.selection = Selection::None;
        }
    }
}

impl EditDraft {
    pub fn new_for_model(model_name: &str, provider: &str, today: Date) -> Self {
        let today_str = today.to_string();
        Self {
            is_new: true,
            id: model_name.to_owned(),
            name: String::new(),
            provider: provider.to_owned(),
            currency: Currency::Usd,
            basis: Basis::PromptTotal,
            match_custom: false,
            matches: model_name.to_owned(),
            source_url: String::new(),
            checked: today_str.clone(),
            groups: vec![EditGroupDraft {
                schedule: None,
                from: today_str,
                service_tier: ServiceTier::Standard,
                fast_auto: false,
                tiers: vec![EditTierDraft::default()],
            }],
        }
    }

    pub fn from_price_model(model: &PriceModel) -> Self {
        let redundant = redundant_priority_froms(&model.groups);
        let groups = model
            .groups
            .iter()
            .filter(|group| {
                !(group.service_tier == ServiceTier::Priority && redundant.contains(&group.from))
            })
            .map(|group| EditGroupDraft {
                schedule: group
                    .schedule
                    .as_ref()
                    .map(EditScheduleDraft::from_schedule),
                from: group.from.to_string(),
                service_tier: group.service_tier,
                fast_auto: group.service_tier == ServiceTier::Fast
                    && redundant.contains(&group.from),
                tiers: group
                    .tiers
                    .iter()
                    .map(|tier| EditTierDraft {
                        off_peak: tier.off_peak.as_ref().map(edit_price_fields),
                        prompt_max: tier.prompt_max.map(|v| v.to_string()).unwrap_or_default(),
                        output_max: tier.output_max.map(|v| v.to_string()).unwrap_or_default(),
                        input: tier.input.map(format_micro_price_plain).unwrap_or_default(),
                        output: tier
                            .output
                            .map(format_micro_price_plain)
                            .unwrap_or_default(),
                        cache_read: tier
                            .cache_read
                            .map(format_micro_price_plain)
                            .unwrap_or_default(),
                        cache_write_5m: tier
                            .cache_write_5m
                            .map(format_micro_price_plain)
                            .unwrap_or_default(),
                        cache_write_1h: tier
                            .cache_write_1h
                            .map(format_micro_price_plain)
                            .unwrap_or_default(),
                    })
                    .collect(),
            })
            .collect();
        Self {
            is_new: false,
            id: model.id.clone(),
            name: model.name.clone(),
            provider: model.provider.clone(),
            currency: model.currency,
            basis: model.basis,
            match_custom: !model.default_match,
            matches: model.matches.join(", "),
            source_url: model.source_url.clone(),
            checked: model.checked.to_string(),
            groups,
        }
    }
}

/// 在覆盖表中新增或替换指定 `id` 的模型条目。
pub fn upsert_override(overrides: &PriceTable, model: PriceModel) -> PriceTable {
    let mut data = pricing::OverrideData {
        prices: overrides.clone(),
        links: Vec::new(),
    };
    data.set_price(model);
    data.prices
}

/// 从覆盖表中移除指定 `id` 的模型条目。
pub fn remove_override(overrides: &PriceTable, id: &str) -> PriceTable {
    let key = pricing::model_id_key(id);
    let models = overrides
        .models
        .iter()
        .filter(|item| pricing::model_id_key(&item.id) != key)
        .cloned()
        .collect();
    PriceTable { models }
}

fn parse_offset_hhmm(text: &str) -> Option<i16> {
    let trimmed = text.trim();
    let [sign, h1, h2, b':', m1, m2] = *<&[u8; 6]>::try_from(trimmed.as_bytes()).ok()? else {
        return None;
    };
    let mult: i16 = match sign {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    if ![h1, h2, m1, m2].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hours = i16::from(h1 - b'0') * 10 + i16::from(h2 - b'0');
    let mins = i16::from(m1 - b'0') * 10 + i16::from(m2 - b'0');
    if hours > 23 || mins >= 60 {
        return None;
    }
    let total = mult * (hours * 60 + mins);
    (-1439..=1439).contains(&total).then_some(total)
}

fn parse_hm(text: &str, endpoint: bool) -> Option<u16> {
    let trimmed = text.trim();
    let [a, b, b':', c, d] = *<&[u8; 5]>::try_from(trimmed.as_bytes()).ok()? else {
        return None;
    };
    if ![a, b, c, d].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hour = u16::from(a - b'0') * 10 + u16::from(b - b'0');
    let min = u16::from(c - b'0') * 10 + u16::from(d - b'0');
    (hour < 24 && min < 60 || endpoint && hour == 24 && min == 0).then_some(hour * 60 + min)
}

fn schedule_matches_original(
    orig: &pricing::Schedule,
    offset: i16,
    peak: &[pricing::PeakWindow],
    holidays: Option<&str>,
) -> bool {
    if orig.utc_offset_minutes != offset
        || orig.holidays.as_deref() != holidays
        || orig.peak.len() != peak.len()
    {
        return false;
    }
    orig.peak.iter().zip(peak).all(|(a, b)| {
        let mut a_days: Vec<u8> = a
            .days
            .iter()
            .copied()
            .filter(|d| (1..=7).contains(d))
            .collect();
        a_days.sort_unstable();
        a_days.dedup();
        a_days == b.days && a.start == b.start && a.end == b.end
    })
}

/// 找出与同生效时刻 `Fast` 组时段与档位完全相同的 `Priority` 组对应的生效时刻。
pub(super) fn redundant_priority_froms(groups: &[PriceGroup]) -> HashSet<PriceFrom> {
    let fast_by_from: HashMap<PriceFrom, &PriceGroup> = groups
        .iter()
        .filter(|g| g.service_tier == ServiceTier::Fast)
        .map(|g| (g.from, g))
        .collect();
    groups
        .iter()
        .filter(|g| {
            g.service_tier == ServiceTier::Priority
                && fast_by_from
                    .get(&g.from)
                    .is_some_and(|fast| fast.schedule == g.schedule && fast.tiers == g.tiers)
        })
        .map(|g| g.from)
        .collect()
}

fn resolve_fast_tier(provider: &str, builtin: &PriceTable) -> &'static [ServiceTier] {
    if provider.is_empty() {
        return &[ServiceTier::Priority, ServiceTier::Fast];
    }
    let mut has_priority = false;
    let mut has_fast = false;
    for model in &builtin.models {
        if !model.provider.eq_ignore_ascii_case(provider) {
            continue;
        }
        for group in &model.groups {
            match group.service_tier {
                ServiceTier::Priority => has_priority = true,
                ServiceTier::Fast => has_fast = true,
                _ => {}
            }
        }
    }
    match (has_priority, has_fast) {
        (true, false) => &[ServiceTier::Priority],
        (false, true) => &[ServiceTier::Fast],
        _ => &[ServiceTier::Priority, ServiceTier::Fast],
    }
}

/// 逐字段校验编辑草稿（pricing.md §8.3）。
pub fn validate_draft(
    draft: &EditDraft,
    effective: &PriceTable,
    builtin: &PriceTable,
) -> (Option<PriceModel>, EditValidationErrors) {
    let mut errors = EditValidationErrors {
        group_errors: vec![String::new(); draft.groups.len()],
        schedule_errors: vec![String::new(); draft.groups.len()],
        tier_errors: draft
            .groups
            .iter()
            .map(|g| vec![String::new(); g.tiers.len()])
            .collect(),
        ..EditValidationErrors::default()
    };

    let id = draft.id.trim().to_owned();
    if id.is_empty() {
        errors.id = crate::tr!("模型 ID 不能为空");
    } else if draft.is_new && effective.models.iter().any(|m| m.id == id) {
        errors.id = crate::tr!("模型 ID 已存在");
    }

    let provider = draft.provider.trim().to_owned();

    let matches: Vec<String> = if draft.match_custom {
        draft
            .matches
            .split([',', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };

    if draft.match_custom && matches.is_empty() {
        errors.matches = crate::tr!("至少填写一条匹配规则");
    } else if draft.match_custom {
        let mut other_patterns: HashMap<String, &str> = HashMap::new();
        let key = pricing::model_id_key(&id);
        for model in &effective.models {
            if model.default_match || (!draft.is_new && pricing::model_id_key(&model.id) == key) {
                continue;
            }
            for pattern in &model.matches {
                if !model
                    .supplemental_matches
                    .iter()
                    .any(|rule| rule.eq_ignore_ascii_case(pattern))
                {
                    other_patterns.insert(pattern.to_lowercase(), model.id.as_str());
                }
            }
        }
        for pattern in &matches {
            if pattern
                .find('*')
                .is_some_and(|idx| idx == 0 || idx != pattern.len() - 1)
            {
                errors.matches = crate::tr!("匹配规则 \"{}\" 的 * 只能在末尾且前有字符", pattern);
                break;
            }
            if let Some(other_id) = other_patterns.get(&pattern.to_lowercase()) {
                errors.matches = crate::tr!("匹配规则 \"{}\" 与模型 {} 冲突", pattern, other_id);
                break;
            }
        }
    }

    let source_url = draft.source_url.trim().to_owned();

    let checked = match draft.checked.trim().parse::<Date>() {
        Ok(date) => Some(date),
        Err(_) => {
            errors.checked = crate::tr!("核对日期须为 YYYY-MM-DD");
            None
        }
    };

    if draft.groups.is_empty() {
        errors.groups_error = crate::tr!("至少添加一个价格组");
    }

    let fast_tiers = resolve_fast_tier(&provider, builtin);
    let mut seen_group_keys: HashSet<(PriceFrom, &'static str)> = HashSet::new();
    let mut parsed_groups: Vec<PriceGroup> = Vec::with_capacity(draft.groups.len());

    for (gidx, group) in draft.groups.iter().enumerate() {
        let mut group_errs: Vec<String> = Vec::new();
        let resolved_tiers: &[ServiceTier] =
            if group.service_tier == ServiceTier::Fast && group.fast_auto {
                fast_tiers
            } else {
                std::slice::from_ref(&group.service_tier)
            };
        let effective_from = match group.from.trim().parse::<PriceFrom>() {
            Ok(from) => {
                let mut duplicate = false;
                for &tier in resolved_tiers {
                    if !seen_group_keys.insert((from, tier.as_str())) {
                        duplicate = true;
                    }
                }
                if duplicate {
                    group_errs.push(crate::tr!("生效时刻与服务层级组合重复"));
                }
                Some(from)
            }
            Err(_) => {
                group_errs.push(crate::tr!(
                    "生效时间须为 YYYY-MM-DD 或带偏移的 RFC 3339 时刻"
                ));
                None
            }
        };

        let mut parsed_schedule: Option<std::sync::Arc<pricing::Schedule>> = None;
        if let Some(sched) = &group.schedule {
            let mut sched_errs: Vec<String> = Vec::new();
            let mut push_sched_err = |msg: String| {
                if !sched_errs.contains(&msg) {
                    sched_errs.push(msg);
                }
            };
            let parsed_offset = parse_offset_hhmm(&sched.offset);
            if parsed_offset.is_none() {
                push_sched_err(crate::tr!("时区偏移须为 ±HH:MM"));
            }
            let mut parsed_windows: Vec<pricing::PeakWindow> =
                Vec::with_capacity(sched.windows.len());
            if sched.windows.is_empty() {
                push_sched_err(crate::tr!("至少添加一个高峰时段"));
            } else {
                for w in &sched.windows {
                    let days: Vec<u8> = (1..=7u8).filter(|&d| w.days[(d - 1) as usize]).collect();
                    if days.is_empty() {
                        push_sched_err(crate::tr!("每个时段至少选择一天"));
                    }
                    let start_trimmed = w.start.trim();
                    let end_trimmed = w.end.trim();
                    match (parse_hm(start_trimmed, false), parse_hm(end_trimmed, true)) {
                        (Some(a), Some(b)) => {
                            if a >= b {
                                push_sched_err(crate::tr!("开始时间须早于结束时间"));
                            } else if !days.is_empty() {
                                parsed_windows.push(pricing::PeakWindow {
                                    days,
                                    start: start_trimmed.to_owned(),
                                    end: end_trimmed.to_owned(),
                                });
                            }
                        }
                        _ => {
                            push_sched_err(crate::tr!("时间须为 HH:MM"));
                        }
                    }
                }
            }
            if !sched_errs.is_empty() {
                errors.schedule_errors[gidx] = sched_errs.join("；");
            } else if let Some(offset) = parsed_offset {
                let holidays = sched.holidays.then(|| "cn".to_owned());
                if let Some(orig) = sched.original.as_ref().filter(|orig| {
                    schedule_matches_original(orig, offset, &parsed_windows, holidays.as_deref())
                }) {
                    parsed_schedule = Some(std::sync::Arc::clone(orig));
                } else {
                    parsed_schedule = Some(std::sync::Arc::new(pricing::Schedule {
                        id: "user".into(),
                        utc_offset_minutes: offset,
                        peak: parsed_windows,
                        holidays,
                        source_url: source_url.clone(),
                        checked: checked.map(|d| d.to_string()).unwrap_or_default(),
                    }));
                }
            }
        }

        if group.tiers.is_empty() {
            group_errs.push(crate::tr!("至少添加一个档位"));
        }

        let mut parsed_tiers: Vec<PriceTier> = Vec::with_capacity(group.tiers.len());
        let mut seen_bounds: HashSet<(Option<u64>, Option<u64>)> = HashSet::new();

        for (tidx, tier) in group.tiers.iter().enumerate() {
            let mut field_errs: Vec<String> = Vec::new();
            let prompt_max = match parse_positive_u64(&tier.prompt_max) {
                Ok(v) => Some(v),
                Err(_) => {
                    field_errs.push(crate::tr!("计档量上限须为正整数"));
                    None
                }
            };
            let output_max = match parse_positive_u64(&tier.output_max) {
                Ok(v) => Some(v),
                Err(_) => {
                    field_errs.push(crate::tr!("输出上限须为正整数"));
                    None
                }
            };
            let [input, output, cache_read, cache_write_5m, cache_write_1h] = parse_edit_prices(
                [
                    &tier.input,
                    &tier.output,
                    &tier.cache_read,
                    &tier.cache_write_5m,
                    &tier.cache_write_1h,
                ],
                false,
                &mut field_errs,
            );

            if let (Some(pm), Some(om)) = (prompt_max, output_max)
                && !seen_bounds.insert((pm, om))
            {
                field_errs.push(crate::tr!("档位上限重复"));
            }

            if tier.off_peak.is_some() != group.schedule.is_some() {
                field_errs.push(crate::tr!("分时档位须同时提供空闲价与时段"));
            }
            let off_peak = tier.off_peak.as_ref().map(|prices| {
                parse_edit_prices(prices.each_ref().map(String::as_str), true, &mut field_errs)
            });
            if let Some(off_peak) = off_peak {
                let pairs = [
                    (input, off_peak[0]),
                    (output, off_peak[1]),
                    (cache_read, off_peak[2]),
                    (cache_write_5m, off_peak[3]),
                    (cache_write_1h, off_peak[4]),
                ];
                if pairs
                    .iter()
                    .any(|(base, off)| base.is_some_and(|p| p.is_some()) && *off == Some(None))
                {
                    field_errs.push(crate::tr!("已填写高峰价的字段须保留对应空闲价"));
                }
            }
            if field_errs.is_empty() {
                parsed_tiers.push(PriceTier {
                    off_peak: off_peak.map(|prices| pricing::UnitPrices {
                        input: prices[0].unwrap(),
                        output: prices[1].unwrap(),
                        cache_read: prices[2].unwrap(),
                        cache_write_5m: prices[3].unwrap(),
                        cache_write_1h: prices[4].unwrap(),
                    }),
                    prompt_max: prompt_max.unwrap(),
                    output_max: output_max.unwrap(),
                    input: input.unwrap(),
                    output: output.unwrap(),
                    cache_read: cache_read.unwrap(),
                    cache_write_5m: cache_write_5m.unwrap(),
                    cache_write_1h: cache_write_1h.unwrap(),
                });
            } else {
                errors.tier_errors[gidx][tidx] = field_errs.join("；");
            }
        }

        // 检查每个 prompt_max 下恰有一档不写 output_max（pricing.md §8.3）
        if parsed_tiers.len() == group.tiers.len() && !parsed_tiers.is_empty() {
            for tier in &parsed_tiers {
                let has_unbounded_output = parsed_tiers
                    .iter()
                    .any(|other| other.prompt_max == tier.prompt_max && other.output_max.is_none());
                if !has_unbounded_output {
                    group_errs.push(crate::tr!("每个计档量上限下须有一档不设输出上限"));
                    break;
                }
            }
        }

        if !group_errs.is_empty() {
            errors.group_errors[gidx] = group_errs.join("；");
        } else if errors.schedule_errors[gidx].is_empty()
            && let Some(from) = effective_from
        {
            parsed_tiers.sort_by_key(|tier| {
                (
                    tier.prompt_max.unwrap_or(u64::MAX),
                    tier.output_max.unwrap_or(u64::MAX),
                )
            });
            for (idx, &service_tier) in resolved_tiers.iter().enumerate() {
                let is_last = idx + 1 == resolved_tiers.len();
                parsed_groups.push(PriceGroup {
                    schedule: if is_last {
                        parsed_schedule.take()
                    } else {
                        parsed_schedule.clone()
                    },
                    from,
                    service_tier,
                    tiers: if is_last {
                        std::mem::take(&mut parsed_tiers)
                    } else {
                        parsed_tiers.clone()
                    },
                });
            }
        }
    }

    if errors.has_any() {
        return (None, errors);
    }

    parsed_groups
        .sort_by(|a, b| (a.from, a.service_tier.as_str()).cmp(&(b.from, b.service_tier.as_str())));

    let model = PriceModel {
        name: if draft.is_new {
            id.clone()
        } else {
            draft.name.clone()
        },
        id,
        provider,
        currency: draft.currency,
        basis: draft.basis,
        matches,
        default_match: !draft.match_custom,
        user_override: false,
        supplemental_matches: Vec::new(),
        normalized_matches: Vec::new(),
        source_url,
        checked: checked.expect("已校验日期合法"),
        groups: parsed_groups,
    };
    (Some(model), errors)
}

/// 纯整数解析正整数上限（留空返回 `Ok(None)`）。
pub fn parse_positive_u64(text: &str) -> Result<Option<u64>, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err("非法");
    }
    let value: u64 = trimmed.parse().map_err(|_| "溢出")?;
    if value == 0 {
        return Err("零");
    }
    Ok(Some(value))
}

fn parse_edit_prices(
    fields: [&str; 5],
    off_peak: bool,
    errors: &mut Vec<String>,
) -> [Option<Option<i64>>; 5] {
    std::array::from_fn(|index| match parse_micro_price(fields[index]) {
        Ok(value) => Some(value),
        Err(reason) => {
            let message = match (index, reason) {
                (0, "负") => crate::tr!("输入单价不能为负"),
                (0, "小数") => crate::tr!("输入单价最多 6 位小数"),
                (0, _) => crate::tr!("输入单价格式无效"),
                (1, "负") => crate::tr!("输出单价不能为负"),
                (1, "小数") => crate::tr!("输出单价最多 6 位小数"),
                (1, _) => crate::tr!("输出单价格式无效"),
                (2, "负") => crate::tr!("缓存读单价不能为负"),
                (2, "小数") => crate::tr!("缓存读单价最多 6 位小数"),
                (2, _) => crate::tr!("缓存读单价格式无效"),
                (3, "负") => crate::tr!("缓存写 5m 单价不能为负"),
                (3, "小数") => crate::tr!("缓存写 5m 单价最多 6 位小数"),
                (3, _) => crate::tr!("缓存写 5m 单价格式无效"),
                (4, "负") => crate::tr!("缓存写 1h 单价不能为负"),
                (4, "小数") => crate::tr!("缓存写 1h 单价最多 6 位小数"),
                (4, _) => crate::tr!("缓存写 1h 单价格式无效"),
                _ => unreachable!("价格分项索引来自长度为 5 的数组"),
            };
            errors.push(if off_peak {
                format!("{}: {message}", crate::tr!("空闲"))
            } else {
                message
            });
            None
        }
    })
}

/// 纯整数解析单价字符串为微元/百万 token（`i64`），最多 6 位小数、非负；留空返回 `Ok(None)`。
pub fn parse_micro_price(text: &str) -> Result<Option<i64>, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('-') {
        return Err("负");
    }
    let (whole, frac) = match trimmed.split_once('.') {
        Some((w, f)) => {
            if f.is_empty() {
                return Err("格式");
            }
            if f.len() > 6 {
                return Err("小数");
            }
            (w, f)
        }
        None => (trimmed, ""),
    };
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("格式");
    }
    let mut micro: i128 = 0;
    for byte in whole
        .bytes()
        .chain(frac.bytes())
        .chain(std::iter::repeat_n(b'0', 6 - frac.len()))
    {
        micro = micro
            .checked_mul(10)
            .and_then(|v| v.checked_add(i128::from(byte - b'0')))
            .ok_or("溢出")?;
    }
    i64::try_from(micro).map(Some).map_err(|_| "溢出")
}

/// 纯整数格式化微元单价（带币种符号，至少 2 位小数，多于 2 位时去尾零至有效位）。
pub fn format_micro_price(micro: i64, currency: Currency) -> String {
    let symbol = match currency {
        Currency::Usd => "$",
        Currency::Cny => "¥",
    };
    let sign = if micro < 0 { "-" } else { "" };
    let abs = micro.unsigned_abs();
    let whole = abs / 1_000_000;
    let frac = abs % 1_000_000;
    if frac.is_multiple_of(10_000) {
        let cents = frac / 10_000;
        format!("{sign}{symbol}{whole}.{cents:02}")
    } else {
        let padded = format!("{frac:06}");
        let trimmed = padded.trim_end_matches('0');
        format!("{sign}{symbol}{whole}.{trimmed}")
    }
}

/// 纯整数格式化微元单价（表单编辑用，不带币种符号）。
pub fn format_micro_price_plain(micro: i64) -> String {
    let sign = if micro < 0 { "-" } else { "" };
    let abs = micro.unsigned_abs();
    let whole = abs / 1_000_000;
    let frac = abs % 1_000_000;
    if frac == 0 {
        format!("{sign}{whole}")
    } else {
        let padded = format!("{frac:06}");
        let trimmed = padded.trim_end_matches('0');
        format!("{sign}{whole}.{trimmed}")
    }
}

/// 格式化千分位整数。
pub fn format_thousands(value: u64) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// 台阶图横轴阈值标签（只对整千/整百万缩写，不擅自换算非整千如 32,768）。
pub fn format_threshold_label(value: u64) -> String {
    if value >= 1_000_000 && value.is_multiple_of(1_000_000) {
        format!("{}M", value / 1_000_000)
    } else if value >= 1_000 && value.is_multiple_of(1_000) {
        format!("{}K", value / 1_000)
    } else {
        format_thousands(value)
    }
}

pub fn basis_label(basis: Basis) -> String {
    match basis {
        Basis::PromptTotal => crate::tr!("完整输入"),
        Basis::InputOnly => crate::tr!("仅输入"),
    }
}

pub const fn currency_code(currency: Currency) -> &'static str {
    match currency {
        Currency::Usd => "USD",
        Currency::Cny => "CNY",
    }
}

pub fn service_tier_label(tier: ServiceTier) -> String {
    match tier {
        ServiceTier::Standard => crate::tr!("标准"),
        ServiceTier::Priority | ServiceTier::Fast => crate::tr!("快速"),
        ServiceTier::Flex => crate::tr!("弹性"),
        ServiceTier::Batch => crate::tr!("批处理"),
    }
}

pub fn service_tier_index(tier: ServiceTier) -> i32 {
    match tier {
        ServiceTier::Standard => 0,
        ServiceTier::Priority | ServiceTier::Fast => 1,
        _ => -1,
    }
}

pub fn service_tier_from_index(index: i32) -> ServiceTier {
    match index {
        1 => ServiceTier::Fast,
        _ => ServiceTier::Standard,
    }
}

fn weekday_label(day: u8) -> &'static str {
    match day {
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        6 => "周六",
        7 => "周日",
        _ => "",
    }
}

fn format_weekdays(days: &[u8]) -> String {
    let mut sorted: Vec<u8> = days
        .iter()
        .copied()
        .filter(|d| (1..=7).contains(d))
        .collect();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return String::new();
    }

    let mut parts: Vec<String> = Vec::new();
    let mut start = sorted[0];
    let mut end = sorted[0];
    for &day in &sorted[1..] {
        if day == end + 1 {
            end = day;
            continue;
        }
        push_weekday_run(&mut parts, start, end);
        start = day;
        end = day;
    }
    push_weekday_run(&mut parts, start, end);
    parts.join(&crate::tr!("、"))
}

fn push_weekday_run(parts: &mut Vec<String>, start: u8, end: u8) {
    if start == end {
        parts.push(crate::tr!(weekday_label(start)));
    } else if end == start + 1 {
        parts.push(crate::tr!(weekday_label(start)));
        parts.push(crate::tr!(weekday_label(end)));
    } else {
        parts.push(crate::tr!(
            "{}至{}",
            crate::tr!(weekday_label(start)),
            crate::tr!(weekday_label(end))
        ));
    }
}

fn format_utc_offset(offset_minutes: i16) -> String {
    if offset_minutes == 0 {
        return "UTC".to_owned();
    }
    let sign = if offset_minutes > 0 { '+' } else { '-' };
    let abs = offset_minutes.unsigned_abs();
    let hours = abs / 60;
    let mins = abs % 60;
    if mins == 0 {
        format!("UTC{sign}{hours}")
    } else {
        format!("UTC{sign}{hours}:{mins:02}")
    }
}

/// 将价格组的时段规则格式化为界面说明行（pricing.md §8.2）。
pub fn format_schedule_summary(schedule: &pricing::Schedule) -> String {
    let mut grouped: Vec<(Vec<u8>, Vec<String>)> = Vec::new();
    for window in &schedule.peak {
        let mut days: Vec<u8> = window
            .days
            .iter()
            .copied()
            .filter(|d| (1..=7).contains(d))
            .collect();
        days.sort_unstable();
        days.dedup();
        if days.is_empty() {
            continue;
        }
        let range = format!("{}–{}", window.start, window.end);
        if let Some((_, ranges)) = grouped.iter_mut().find(|(k, _)| *k == days) {
            ranges.push(range);
        } else {
            grouped.push((days, vec![range]));
        }
    }
    let sep = crate::tr!("、");
    let windows_text = grouped
        .into_iter()
        .map(|(days, ranges)| format!("{} {}", format_weekdays(&days), ranges.join(&sep)))
        .collect::<Vec<_>>()
        .join(&sep);
    let tz_text = format_utc_offset(schedule.utc_offset_minutes);
    if schedule.holidays.is_some() {
        crate::tr!(
            "高峰：{}（{}），法定节假日除外；其余为空闲",
            windows_text,
            tz_text
        )
    } else {
        crate::tr!("高峰：{}（{}）；其余为空闲", windows_text, tz_text)
    }
}

/// 计算单组价格的台阶图几何（横轴计档量、纵轴输入单价；同一 `prompt_max` 只画无 `output_max` 的一档）。
pub fn build_step_chart(
    tiers: &[PriceTier],
    currency: Currency,
    width: f32,
    height: f32,
) -> StepChartData {
    let mut plotted: Vec<&PriceTier> = tiers.iter().filter(|t| t.output_max.is_none()).collect();
    plotted.sort_by_key(|t| t.prompt_max.unwrap_or(u64::MAX));

    let prices: Vec<i64> = plotted.iter().filter_map(|t| t.input).collect();
    if plotted.is_empty() || prices.is_empty() {
        return StepChartData {
            has_data: false,
            path: String::new(),
            thresholds: Vec::new(),
            x_labels: Vec::new(),
            y_max: String::new(),
            y_min: String::new(),
        };
    }

    let max_price = prices.iter().copied().max().unwrap_or(0);
    let pad_top = 14.0_f32;
    let pad_bottom = 14.0_f32;
    let usable_h = (height - pad_top - pad_bottom).max(1.0);

    let y_for_price = |price: i64| -> f32 {
        if max_price <= 0 {
            height - pad_bottom
        } else if plotted.len() == 1 {
            pad_top + usable_h * 0.35
        } else {
            let ratio = (price.max(0) as f64 / max_price as f64).clamp(0.0, 1.0) as f32;
            pad_top + usable_h * (1.0 - ratio)
        }
    };

    let y_max = format_micro_price(max_price, currency);
    let y_min = format_micro_price(0, currency);

    // 计算每个档位区间的 [x0_ratio, x1_ratio] 与阈值竖线
    let mut segments: Vec<(f32, f32, Option<i64>)> = Vec::with_capacity(plotted.len());
    let mut thresholds: Vec<f32> = Vec::new();
    let mut x_labels: Vec<(f32, String)> = Vec::new();

    if plotted.len() == 1 {
        segments.push((0.0, 1.0, plotted[0].input));
        if let Some(limit) = plotted[0].prompt_max {
            x_labels.push((0.0, "0".to_owned()));
            x_labels.push((1.0, format_threshold_label(limit)));
        } else {
            x_labels.push((0.0, "0".to_owned()));
            x_labels.push((1.0, crate::tr!("无上限")));
        }
    } else {
        let has_unbounded = plotted.last().is_some_and(|t| t.prompt_max.is_none());
        let finite_limits: Vec<u64> = plotted.iter().filter_map(|t| t.prompt_max).collect();
        let last_finite = finite_limits.last().copied().unwrap_or(1).max(1);
        let x_max = if has_unbounded {
            (last_finite as f64) * 1.4
        } else {
            last_finite as f64
        };

        let mut prev_ratio = 0.0_f32;
        for (idx, tier) in plotted.iter().enumerate() {
            let is_last = idx + 1 == plotted.len();
            let end_ratio = if let Some(limit) = tier.prompt_max {
                if is_last && !has_unbounded {
                    1.0_f32
                } else {
                    let raw = (limit as f64 / x_max) as f32;
                    let min_step = prev_ratio + 0.06;
                    raw.clamp(min_step, 0.92)
                }
            } else {
                1.0_f32
            };
            segments.push((prev_ratio, end_ratio, tier.input));
            if let Some(limit) = tier.prompt_max {
                if !is_last {
                    thresholds.push(end_ratio);
                }
                x_labels.push((end_ratio, format_threshold_label(limit)));
            }
            prev_ratio = end_ratio;
        }
    }

    // 生成 SVG 台阶折线路径
    let mut path = String::new();
    let mut prev_end: Option<(f32, f32)> = None;
    for (r0, r1, input) in segments {
        let Some(price) = input else {
            prev_end = None;
            continue;
        };
        let x0 = r0 * width;
        let x1 = r1 * width;
        let y = y_for_price(price);
        if let Some((px, _py)) = prev_end {
            if (px - x0).abs() < 0.01 {
                path.push_str(&format!(" L {x0:.1} {y:.1} L {x1:.1} {y:.1}"));
            } else {
                path.push_str(&format!(" M {x0:.1} {y:.1} L {x1:.1} {y:.1}"));
            }
        } else {
            if !path.is_empty() {
                path.push(' ');
            }
            path.push_str(&format!("M {x0:.1} {y:.1} L {x1:.1} {y:.1}"));
        }
        prev_end = Some((x1, y));
    }

    StepChartData {
        has_data: !path.is_empty(),
        path,
        thresholds,
        x_labels,
        y_max,
        y_min,
    }
}
