//! 概览视图的数据接入（ui.md §4.2；dev-ui.md U05）。
//!
//! 读取（插件清单与聚合查询）始终在后台线程进行；同时只有一个读取，期间的请求合并为结束后的一次。

use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::Path,
    rc::{Rc, Weak},
    sync::Arc,
    thread,
};

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use jiff::{ToSpan, civil::Date};
use model::{Currency, TokenCounts};
use plugin::RegistryError;
use pricing::PriceMatcher;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use store::{
    ChangeSignal, CurrencyTotals, DateRange, OverviewReport, StoreError, query_overview_report,
};
use thiserror::Error;

use super::{
    converted_nano, format_currency_totals, format_tokens_short,
    ledger::query::EffectivePricing,
    money_conversion,
    plugin_meta::{PluginMetas, read_plugin_metas},
    ui::{MainWindow, OverviewData, OverviewDimension, OverviewProject, OverviewShare},
    views::{LedgerFilter, Navigation, ViewContext, ViewModule},
};
use crate::bridge::panel::{PANEL_EMPTY_VALUE, format_count};

/// 分类板颜色数；超过时末位合并为“其他”（ui.md §2.1）。
const MAX_SHARES: usize = 6;

#[derive(Debug, Error)]
enum LoadError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Plugins(#[from] RegistryError),
}

struct Load {
    report: OverviewReport,
    plugins: PluginMetas,
    matcher: Arc<PriceMatcher>,
}

fn load(db_path: &Path, data_dir: &Path, range: DateRange) -> Result<Load, LoadError> {
    let connection = store::open_read_only(db_path)?;
    Ok(Load {
        report: query_overview_report(&connection, range, previous_range(range))?,
        plugins: read_plugin_metas(data_dir)?,
        matcher: EffectivePricing::load(data_dir).matcher,
    })
}

/// 紧邻所选范围之前的等长范围。
fn previous_range(range: DateRange) -> DateRange {
    let end = range.start.saturating_sub(1.day());
    DateRange {
        start: end.saturating_sub((range.end - range.start).get_days().days()),
        end,
    }
}

/// 变更是否落在所选范围或其比较范围内。
fn affects(signal: &ChangeSignal, range: DateRange) -> bool {
    let first: Date = previous_range(range).start;
    match signal {
        ChangeSignal::Usage { days, .. } | ChangeSignal::Purged { days } => {
            days.range(first..=range.end).next().is_some()
        }
        ChangeSignal::FileReset { .. }
        | ChangeSignal::PricerApplied
        | ChangeSignal::Repriced
        | ChangeSignal::RollupRebuilt
        | ChangeSignal::PluginChanged { .. } => true,
        _ => false,
    }
}

/// 展示币种与固定汇率。
#[derive(Clone, Copy)]
struct Exchange {
    display: Currency,
    usd_cny_nano: i128,
}

impl Exchange {
    fn nano(self, cost: CurrencyTotals) -> i128 {
        converted_nano(cost, self.display, self.usd_cny_nano)
    }

    /// 金额读数。没有一条已计价请求时金额未知，不显示为 0（pricing.md §1、§6）。
    fn cost_text(self, cost: CurrencyTotals, requests: u64, unpriced: u64) -> String {
        if unpriced >= requests {
            return PANEL_EMPTY_VALUE.to_string();
        }
        format_currency_totals(
            i128::from(cost.usd_nano),
            i128::from(cost.cny_nano),
            self.display,
            self.usd_cny_nano,
        )
    }
}

/// 一次读取换算出的界面数据。
#[derive(Default)]
struct Frame {
    has_requests: bool,
    cost: String,
    tokens: String,
    requests: String,
    hit_rate: String,
    cost_delta: String,
    tokens_delta: String,
    requests_delta: String,
    hit_rate_delta: String,
    unpriced_count: String,
    high_requests: String,
    high_cost: String,
    model_shares: Vec<OverviewShare>,
    model_filters: Vec<Option<LedgerFilter>>,
    client_shares: Vec<OverviewShare>,
    client_filters: Vec<Option<LedgerFilter>>,
    projects: Vec<OverviewProject>,
}

fn prompt_tokens(tokens: &TokenCounts) -> u64 {
    tokens.input + tokens.cache_read + tokens.cache_write_5m + tokens.cache_write_1h
}

/// token 总量。`reasoning` 已含在 `output` 中（pricing.md §2）。
fn total_tokens(tokens: &TokenCounts) -> u64 {
    prompt_tokens(tokens) + tokens.output
}

/// 四舍五入（远离零）的整数除法，`divisor` 为正。
fn rounded(dividend: i128, divisor: i128) -> i128 {
    (dividend + dividend.signum() * (divisor / 2)) / divisor
}

fn signed(value: i128) -> String {
    if value > 0 {
        format!("+{value}")
    } else {
        value.to_string()
    }
}

/// 占比；分母为零时为 `—`。
fn share_text(part: i128, whole: i128) -> String {
    if whole <= 0 {
        return PANEL_EMPTY_VALUE.to_string();
    }
    format!("{}%", rounded(part * 100, whole))
}

/// 相对上一范围的增减；上一范围为零时没有可比值。
fn change_text(current: i128, previous: i128) -> String {
    if previous <= 0 {
        return String::new();
    }
    format!("{}%", signed(rounded((current - previous) * 100, previous)))
}

fn build_frame(load: &Load, exchange: Exchange) -> Frame {
    let report = &load.report;
    let summary = &report.summary;
    let unpriced = &report.unpriced;
    let totals = &summary.totals;
    if totals.requests == 0 {
        let empty = || PANEL_EMPTY_VALUE.to_string();
        return Frame {
            cost: empty(),
            tokens: empty(),
            requests: empty(),
            hit_rate: empty(),
            ..Frame::default()
        };
    }

    let tokens = total_tokens(&totals.tokens);
    let prompt = i128::from(prompt_tokens(&totals.tokens));
    let cache_read = i128::from(totals.tokens.cache_read);
    let previous = &report.previous;
    let previous_prompt = i128::from(prompt_tokens(&previous.tokens));
    let priced = totals.requests > unpriced.total;
    let previous_priced = previous.requests > report.previous_unpriced;

    let mut frame = Frame {
        has_requests: true,
        cost: exchange.cost_text(totals.cost, totals.requests, unpriced.total),
        tokens: format_tokens_short(tokens),
        requests: format_count(totals.requests),
        hit_rate: share_text(cache_read, prompt),
        tokens_delta: change_text(
            i128::from(tokens),
            i128::from(total_tokens(&previous.tokens)),
        ),
        requests_delta: change_text(i128::from(totals.requests), i128::from(previous.requests)),
        ..Frame::default()
    };
    if priced && previous_priced {
        frame.cost_delta = change_text(exchange.nano(totals.cost), exchange.nano(previous.cost));
    }
    if prompt > 0 && previous_prompt > 0 {
        let previous_read = i128::from(previous.tokens.cache_read);
        frame.hit_rate_delta = signed(rounded(
            (cache_read * previous_prompt - previous_read * prompt) * 100,
            prompt * previous_prompt,
        ));
    }
    if unpriced.total > 0 {
        frame.unpriced_count = format_count(unpriced.total);
    }

    let high = &summary.high_tier;
    frame.high_requests = share_text(i128::from(high.requests), i128::from(totals.requests));
    let high_cost_unknown = !priced || (high.requests > 0 && unpriced.high_tier >= high.requests);
    frame.high_cost = if high_cost_unknown {
        PANEL_EMPTY_VALUE.to_string()
    } else {
        share_text(exchange.nano(high.cost), exchange.nano(totals.cost))
    };

    // 模型维度按展示名称合并日志原名（pricing.md §8.2）。
    let mut models: BTreeMap<&str, Group> = BTreeMap::new();
    for item in &summary.by_model {
        let name = load.matcher.display_name(None, &item.model);
        let group = models.entry(name).or_insert_with(|| Group {
            name: name.to_owned(),
            filter: LedgerFilter::Model(name.to_owned()),
            cost: CurrencyTotals::default(),
            requests: 0,
            unpriced: 0,
        });
        group.cost.usd_nano += item.totals.cost.usd_nano;
        group.cost.cny_nano += item.totals.cost.cny_nano;
        group.requests += item.totals.requests;
        group.unpriced += unpriced.by_model.get(&item.model).copied().unwrap_or(0);
    }
    (frame.model_shares, frame.model_filters) = shares(models.into_values().collect(), exchange);
    let clients = summary.by_plugin.iter().map(|item| Group {
        name: load.plugins.get(&item.plugin_id).name,
        filter: LedgerFilter::Plugin(item.plugin_id.clone()),
        cost: item.totals.cost,
        requests: item.totals.requests,
        unpriced: unpriced
            .by_plugin
            .get(&item.plugin_id)
            .copied()
            .unwrap_or(0),
    });
    (frame.client_shares, frame.client_filters) = shares(clients.collect(), exchange);
    frame.projects = projects(report, exchange);
    frame
}

/// 分布带的一个分组。
struct Group {
    name: String,
    filter: LedgerFilter,
    cost: CurrencyTotals,
    requests: u64,
    unpriced: u64,
}

/// 按费用排序生成分布带与图例，以及每项点击后的账本筛选（“其他”没有筛选）。
fn shares(
    mut groups: Vec<Group>,
    exchange: Exchange,
) -> (Vec<OverviewShare>, Vec<Option<LedgerFilter>>) {
    groups.sort_by(|left, right| {
        exchange
            .nano(right.cost)
            .cmp(&exchange.nano(left.cost))
            .then_with(|| right.requests.cmp(&left.requests))
            .then_with(|| left.name.cmp(&right.name))
    });
    let total: i128 = groups.iter().map(|group| exchange.nano(group.cost)).sum();
    let rest = if groups.len() > MAX_SHARES {
        groups.split_off(MAX_SHARES - 1)
    } else {
        Vec::new()
    };

    let mut before = 0_i128;
    let mut share = |name: &str, other: bool, cost: CurrencyTotals, requests, unpriced| {
        let nano = exchange.nano(cost);
        // 仅用于绘图几何。
        let ratio = |value: i128| {
            if total > 0 {
                (value as f64 / total as f64) as f32
            } else {
                0.0
            }
        };
        let item = OverviewShare {
            name: name.into(),
            other,
            cost: exchange.cost_text(cost, requests, unpriced).into(),
            requests: format_count(requests).into(),
            offset: ratio(before),
            ratio: ratio(nano),
        };
        before += nano;
        item
    };

    let mut items = Vec::new();
    let mut filters = Vec::new();
    for group in groups {
        items.push(share(
            &group.name,
            false,
            group.cost,
            group.requests,
            group.unpriced,
        ));
        filters.push(Some(group.filter));
    }
    if !rest.is_empty() {
        let mut cost = CurrencyTotals::default();
        let (mut requests, mut unpriced) = (0, 0);
        for group in rest {
            cost.usd_nano += group.cost.usd_nano;
            cost.cny_nano += group.cost.cny_nano;
            requests += group.requests;
            unpriced += group.unpriced;
        }
        items.push(share("", true, cost, requests, unpriced));
        filters.push(None);
    }
    (items, filters)
}

/// 按费用排序的项目列表。
fn projects(report: &OverviewReport, exchange: Exchange) -> Vec<OverviewProject> {
    let source = &report.summary.by_project;
    let labels = project_labels(
        &source
            .iter()
            .map(|item| item.path.as_deref())
            .collect::<Vec<_>>(),
    );
    let max = source
        .iter()
        .map(|item| exchange.nano(item.totals.cost))
        .max()
        .unwrap_or(0);
    let mut rows: Vec<_> = source.iter().zip(labels).collect();
    rows.sort_by(|(left, left_label), (right, right_label)| {
        exchange
            .nano(right.totals.cost)
            .cmp(&exchange.nano(left.totals.cost))
            .then_with(|| right.totals.requests.cmp(&left.totals.requests))
            .then_with(|| left_label.cmp(right_label))
    });
    rows.into_iter()
        .map(|(item, (name, parent))| {
            let unpriced = report
                .unpriced
                .by_project
                .get(&item.project_id)
                .copied()
                .unwrap_or(0);
            OverviewProject {
                name: name.into(),
                parent: parent.into(),
                unknown: item.path.is_none(),
                cost: exchange
                    .cost_text(item.totals.cost, item.totals.requests, unpriced)
                    .into(),
                ratio: if max > 0 {
                    (exchange.nano(item.totals.cost) as f64 / max as f64) as f32
                } else {
                    0.0
                },
            }
        })
        .collect()
}

/// 项目名取路径最后一级；同名时附上级目录，直到能区分（data-model.md `projects`）。
/// 返回与输入一一对应的（名称，上级目录）。
fn project_labels(paths: &[Option<&str>]) -> Vec<(String, String)> {
    let segments: Vec<Vec<&str>> = paths
        .iter()
        .map(|path| {
            let path = path.unwrap_or_default();
            let parts: Vec<_> = path
                .split(['/', '\\'])
                .filter(|part| !part.is_empty())
                .collect();
            // 根目录没有可拆的层级。
            if parts.is_empty() && !path.is_empty() {
                vec![path]
            } else {
                parts
            }
        })
        .collect();
    let parent = |parts: &[&str], depth: usize| {
        let end = parts.len() - 1;
        parts[end.saturating_sub(depth)..end].join("/")
    };
    segments
        .iter()
        .enumerate()
        .map(|(index, parts)| {
            let Some(&name) = parts.last() else {
                return (String::new(), String::new());
            };
            let namesakes: Vec<_> = segments
                .iter()
                .enumerate()
                .filter(|&(other, candidate)| other != index && candidate.last() == Some(&name))
                .map(|(_, candidate)| candidate)
                .collect();
            if namesakes.is_empty() {
                return (name.to_string(), String::new());
            }
            let mut depth = 1;
            while depth + 1 < parts.len()
                && namesakes
                    .iter()
                    .any(|other| parent(other, depth) == parent(parts, depth))
            {
                depth += 1;
            }
            (name.to_string(), parent(parts, depth))
        })
        .collect()
}

/// 只改动变化的行，保留列表的滚动位置与键盘焦点。
fn sync_rows<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (index, row) in rows.into_iter().enumerate() {
        match model.row_data(index) {
            None => model.push(row),
            Some(old) if old != row => model.set_row_data(index, row),
            Some(_) => {}
        }
    }
}

pub struct Overview {
    pub context: ViewContext,
    model_shares: Rc<VecModel<OverviewShare>>,
    client_shares: Rc<VecModel<OverviewShare>>,
    projects: Rc<VecModel<OverviewProject>>,
    model_filters: Vec<Option<LedgerFilter>>,
    client_filters: Vec<Option<LedgerFilter>>,
    pending: Option<Receiver<Result<Load, LoadError>>>,
    queued: bool,
}

impl Overview {
    /// 在此注册 `OverviewData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let module = Rc::new(RefCell::new(Self {
            context,
            model_shares: Rc::default(),
            client_shares: Rc::default(),
            projects: Rc::default(),
            model_filters: Vec::new(),
            client_filters: Vec::new(),
            pending: None,
            queued: false,
        }));
        let data = window.global::<OverviewData>();
        {
            let this = module.borrow();
            data.set_model_shares(ModelRc::from(Rc::clone(&this.model_shares)));
            data.set_client_shares(ModelRc::from(Rc::clone(&this.client_shares)));
            data.set_projects(ModelRc::from(Rc::clone(&this.projects)));
        }

        let weak = Rc::downgrade(&module);
        data.on_results_ready(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow_mut().poll();
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_share_activated(move |dimension, index| {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().open_share(dimension, index);
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_high_tier_activated(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().open_ledger(LedgerFilter::HighTier);
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_unpriced_activated(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().open_ledger(LedgerFilter::Unpriced);
            }
        });
        module
    }

    fn open_ledger(&self, filter: LedgerFilter) {
        self.context.navigate(Navigation::Ledger(filter));
    }

    fn open_share(&self, dimension: OverviewDimension, index: i32) {
        let filters = match dimension {
            OverviewDimension::Model => &self.model_filters,
            OverviewDimension::Client => &self.client_filters,
        };
        if let Some(Some(filter)) = usize::try_from(index)
            .ok()
            .and_then(|index| filters.get(index))
        {
            self.open_ledger(filter.clone());
        }
    }

    fn reload(&mut self) {
        if self.pending.is_some() {
            self.queued = true;
            return;
        }
        let (sender, receiver) = bounded(1);
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let range = self.context.range();
        let window = self.context.window.clone();
        let spawned = thread::Builder::new()
            .name("pikatok-overview-query".into())
            .spawn(move || {
                // 接收端随视图模块释放时结果丢弃。
                let _ = sender.send(load(&db_path, &data_dir, range));
                if let Err(error) = window.upgrade_in_event_loop(|window| {
                    window.global::<OverviewData>().invoke_results_ready();
                }) {
                    eprintln!("回填概览读数失败：{error}");
                }
            });
        match spawned {
            Ok(_) => self.pending = Some(receiver),
            Err(error) => {
                eprintln!("启动概览后台查询失败：{error}");
                self.set_failed();
            }
        }
    }

    fn poll(&mut self) {
        let Some(pending) = &self.pending else {
            return;
        };
        let result = match pending.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => None,
        };
        self.pending = None;
        match result {
            Some(Ok(load)) => self.apply(&load),
            Some(Err(error)) => {
                eprintln!("查询概览读数失败：{error}");
                self.set_failed();
            }
            None => self.set_failed(),
        }
        if std::mem::take(&mut self.queued) {
            self.reload();
        }
    }

    /// 读取失败时保留上一次的读数。
    fn set_failed(&self) {
        if let Some(window) = self.context.window.upgrade() {
            window.global::<OverviewData>().set_failed(true);
        }
    }

    fn apply(&mut self, load: &Load) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        let (display, usd_cny_nano) = money_conversion(&self.context.settings.get().money);
        let frame = build_frame(
            load,
            Exchange {
                display,
                usd_cny_nano,
            },
        );
        let data = window.global::<OverviewData>();
        data.set_failed(false);
        data.set_has_requests(frame.has_requests);
        data.set_cost(frame.cost.into());
        data.set_tokens(frame.tokens.into());
        data.set_requests(frame.requests.into());
        data.set_hit_rate(frame.hit_rate.into());
        data.set_cost_delta(frame.cost_delta.into());
        data.set_tokens_delta(frame.tokens_delta.into());
        data.set_requests_delta(frame.requests_delta.into());
        data.set_hit_rate_delta(frame.hit_rate_delta.into());
        data.set_unpriced_count(frame.unpriced_count.into());
        data.set_high_requests(frame.high_requests.into());
        data.set_high_cost(frame.high_cost.into());
        sync_rows(&self.model_shares, frame.model_shares);
        sync_rows(&self.client_shares, frame.client_shares);
        sync_rows(&self.projects, frame.projects);
        self.model_filters = frame.model_filters;
        self.client_filters = frame.client_filters;
        data.set_loaded(true);
    }
}

impl ViewModule for Overview {
    fn activate(&mut self) {
        self.reload();
    }

    fn range_changed(&mut self, _range: DateRange) {
        self.reload();
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if affects(signal, self.context.range()) {
            self.reload();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use jiff::civil::date;
    use store::{ModelBreakdown, OverviewSummary, OverviewUnpriced, ProjectBreakdown, UsageTotals};

    use super::*;

    const USD: Exchange = Exchange {
        display: Currency::Usd,
        usd_cny_nano: 7_200_000_000,
    };

    fn totals(requests: u64, usd_nano: i64, cny_nano: i64) -> UsageTotals {
        UsageTotals {
            requests,
            cost: CurrencyTotals { usd_nano, cny_nano },
            ..UsageTotals::default()
        }
    }

    #[test]
    fn previous_range_has_the_same_length_and_drives_refresh() {
        let range = DateRange {
            start: date(2026, 12, 1),
            end: date(2026, 12, 7),
        };
        assert_eq!(
            previous_range(range),
            DateRange {
                start: date(2026, 11, 24),
                end: date(2026, 11, 30),
            }
        );
        let usage = |day| ChangeSignal::Usage {
            plugin_id: "example".into(),
            days: BTreeSet::from([day]),
        };
        assert!(affects(&usage(date(2026, 11, 24)), range));
        assert!(!affects(&usage(date(2026, 11, 23)), range));
        assert!(affects(&ChangeSignal::Repriced, range));
    }

    #[test]
    fn unpriced_amounts_are_unknown_rather_than_zero() {
        let load = Load {
            report: OverviewReport {
                summary: OverviewSummary {
                    totals: totals(3, 0, 0),
                    high_tier: totals(1, 0, 0),
                    by_model: vec![ModelBreakdown {
                        model: "example-model".into(),
                        totals: totals(3, 0, 0),
                    }],
                    by_project: vec![ProjectBreakdown {
                        project_id: None,
                        path: None,
                        totals: totals(3, 0, 0),
                    }],
                    ..OverviewSummary::default()
                },
                unpriced: OverviewUnpriced {
                    total: 3,
                    high_tier: 1,
                    by_model: [("example-model".to_string(), 3)].into(),
                    by_project: [(None, 3)].into(),
                    ..OverviewUnpriced::default()
                },
                previous: totals(2, 5_000_000_000, 0),
                previous_unpriced: 0,
            },
            plugins: PluginMetas::default(),
            matcher: matcher(r#"{"models": []}"#),
        };
        let frame = build_frame(&load, USD);
        assert_eq!(frame.cost, "—");
        assert_eq!(frame.cost_delta, "");
        assert_eq!(frame.high_requests, "33%");
        assert_eq!(frame.high_cost, "—");
        assert_eq!(frame.model_shares[0].cost, "—");
        assert_eq!(frame.projects[0].cost, "—");
        assert!(frame.projects[0].unknown);
        assert_eq!(frame.unpriced_count, "3");
    }

    fn matcher(table: &str) -> Arc<PriceMatcher> {
        Arc::new(PriceMatcher::new(Arc::new(
            pricing::parse_price_table(table).unwrap(),
        )))
    }

    #[test]
    fn model_shares_merge_log_names_with_the_same_display_name() {
        let breakdown = |model: &str, requests, usd_nano| ModelBreakdown {
            model: model.into(),
            totals: totals(requests, usd_nano, 0),
        };
        let load = Load {
            report: OverviewReport {
                summary: OverviewSummary {
                    totals: totals(6, 6_000_000_000, 0),
                    by_model: vec![
                        breakdown("example-other", 3, 2_500_000_000),
                        breakdown("example-model-0101", 2, 3_000_000_000),
                        breakdown("example-model", 1, 500_000_000),
                    ],
                    ..OverviewSummary::default()
                },
                ..OverviewReport::default()
            },
            plugins: PluginMetas::default(),
            matcher: matcher(
                r#"{"models": [{"id": "example-model", "name": "Example Model",
"match": ["example-model*"], "provider": "example", "currency": "USD",
"basis": "prompt_total", "source_url": "https://example.com/prices",
"checked": "2026-01-01", "prices": []}]}"#,
            ),
        };
        let frame = build_frame(&load, USD);
        let shares: Vec<_> = frame
            .model_shares
            .iter()
            .map(|share| {
                (
                    share.name.as_str(),
                    share.cost.as_str(),
                    share.requests.as_str(),
                )
            })
            .collect();
        assert_eq!(
            shares,
            [
                ("Example Model", "$3.50", "3"),
                ("example-other", "$2.50", "3"),
            ]
        );
        assert_eq!(
            frame.model_filters,
            [
                Some(LedgerFilter::Model("Example Model".into())),
                Some(LedgerFilter::Model("example-other".into())),
            ]
        );
    }

    #[test]
    fn shares_merge_the_tail_and_convert_mixed_currencies() {
        let groups = (1..=8)
            .map(|index| Group {
                name: format!("example-{index}"),
                filter: LedgerFilter::Model(format!("example-{index}")),
                cost: CurrencyTotals {
                    usd_nano: index * 1_000_000_000,
                    cny_nano: if index == 8 { 7_200_000_000 } else { 0 },
                },
                requests: 1,
                unpriced: 0,
            })
            .collect();
        let (items, filters) = shares(groups, USD);
        assert_eq!(items.len(), MAX_SHARES);
        assert_eq!(items[0].cost, "$9.00≈");
        assert_eq!(
            filters[0],
            Some(LedgerFilter::Model("example-8".to_string()))
        );
        assert!(items[5].other);
        assert_eq!(items[5].cost, "$6.00");
        assert_eq!(items[5].requests, "3");
        assert_eq!(filters[5], None);
        assert!((items[5].offset + items[5].ratio - 1.0).abs() < 1e-5);
    }

    #[test]
    fn namesake_projects_carry_enough_parent_directories() {
        let labels = project_labels(&[
            Some("/home/example/work/api"),
            Some(r"C:\example\play\api"),
            Some("/home/example/other/work/api"),
            Some("/home/example/site"),
            None,
        ]);
        let pair = |name: &str, parent: &str| (name.to_string(), parent.to_string());
        assert_eq!(
            labels,
            [
                pair("api", "example/work"),
                pair("api", "play"),
                pair("api", "other/work"),
                pair("site", ""),
                pair("", ""),
            ]
        );
    }
}
