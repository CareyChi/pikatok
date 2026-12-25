//! 客户端按钮行的数据接入（ui.md §4.1）。
//!
//! 读取（插件清单、插件标识与聚合查询）始终在后台线程进行；同时只有一个读取，期间合并为结束后的一次。

use std::{
    cell::RefCell,
    cmp::Ordering,
    path::Path,
    rc::{Rc, Weak},
    thread,
};

use crossbeam_channel::bounded;
use plugin::{PluginKind, PluginStatus};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use store::{ChangeSignal, CurrencyTotals, OverviewReport, StoreError};
use thiserror::Error;

use super::{
    converted_nano,
    ledger::format::plugin_color_index,
    money_conversion,
    overview::{LoadSlot, PollOutcome, sync_rows},
    plugin_meta::{PluginMeta, PluginMetas, insert_plugin},
    range_model::RangeSnapshot,
    ui::{ClientBarData, ClientItem, ClientMotion, MainView, MainWindow, Theme},
    views::ViewContext,
};
use crate::{
    bridge::panel::PANEL_EMPTY_VALUE,
    rates::ExchangeRates,
    settings::{Currency as SettingsCurrency, Settings},
};

#[derive(Debug, Error)]
enum LoadError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Plugins(#[from] crate::usage::UsageError),
}

struct Load {
    /// 注册表中全部插件 ID；概览只展示其中已启用的客户端。
    known: Vec<String>,
    ids: Vec<String>,
    report: OverviewReport,
    plugins: PluginMetas,
}

fn load(db_path: &Path, data_dir: &Path, selection: RangeSnapshot) -> Result<Load, LoadError> {
    let connection = store::open_read_only(db_path)?;
    let resolved = selection.resolve(|| store::query_first_usage_day(&connection))?;
    let (registry, _) = crate::usage::load_plugin_registry(
        db_path,
        crate::resources::builtin_plugins(),
        &data_dir.join("plugins"),
    )?;
    let known = registry.iter().map(|p| p.id.clone()).collect();
    let mut ids = Vec::new();
    let mut metas = PluginMetas::default();
    for plugin in registry {
        if plugin.status == PluginStatus::Enabled
            && let Some(manifest) = plugin.manifest
            && matches!(manifest.plugin.kind, PluginKind::Agent)
        {
            metas.insert(plugin.id.clone(), PluginMeta::from_manifest(&manifest));
            ids.push(plugin.id);
        }
    }
    Ok(Load {
        known,
        ids,
        // 按钮金额不与上一范围比较。
        report: store::query_overview_range_report(&connection, resolved.range, None, None)?,
        plugins: metas,
    })
}

/// 插件列表随任意时间的用量记录变化；金额随所选范围的数据变化。
pub(super) fn affects(signal: &ChangeSignal) -> bool {
    matches!(
        signal,
        ChangeSignal::Usage { .. }
            | ChangeSignal::Purged { .. }
            | ChangeSignal::FileReset { .. }
            | ChangeSignal::PricerApplied
            | ChangeSignal::Repriced
            | ChangeSignal::RollupRebuilt
            | ChangeSignal::PluginChanged { .. }
    )
}

/// 按钮上的折算金额：全部请求未计价或没有请求时金额未知，不显示为 0（pricing.md §1、§6）。
fn cost_text(
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
    cost: CurrencyTotals,
    requests: u64,
    unpriced: u64,
) -> String {
    cost_text_for(display, rates, cost, requests, unpriced, false)
}

fn cost_text_for(
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
    cost: CurrencyTotals,
    requests: u64,
    unpriced: u64,
    all: bool,
) -> String {
    if unpriced >= requests {
        return PANEL_EMPTY_VALUE.to_owned();
    }
    let format = |nano, currency| {
        if all {
            format_all_money(nano, currency)
        } else {
            format_button_money(nano, currency)
        }
    };
    let Some(nano) = converted_nano(cost, display, rates) else {
        // 从未取得汇率时保持原币种显示（ui.md §4.6）；每段用按钮的紧凑写法（ui.md §4.1）。
        if cost.usd_nano != 0 && cost.cny_nano != 0 {
            return format!(
                "{} + {}",
                format(i128::from(cost.usd_nano), SettingsCurrency::Usd),
                format(i128::from(cost.cny_nano), SettingsCurrency::Cny),
            );
        }
        // 只有一种币种时按原币种显示，同样用按钮的紧凑写法。
        if cost.usd_nano != 0 {
            return format(i128::from(cost.usd_nano), SettingsCurrency::Usd);
        }
        return format(i128::from(cost.cny_nano), SettingsCurrency::Cny);
    };
    format(nano, display)
}

/// 按钮上的金额写法（ui.md §4.1）：四舍五入最多 1 位小数，不小于 10,000 用 K、M、B，
/// 不足 0.05 显示 <0.1。
fn format_button_money(nano: i128, currency: SettingsCurrency) -> String {
    let symbol = currency.symbol();
    let sign = if nano < 0 { "-" } else { "" };
    let magnitude = nano.unsigned_abs();
    // 不足 0.05 显示 <0.1
    if magnitude < 50_000_000 {
        return format!("{sign}<{symbol}0.1");
    }
    // 一位小数的单位：0.1 个货币单位为 1e8 纳元
    let tenths = |unit: u128| (magnitude + unit / 20) / (unit / 10);
    // 进位后不小于 10,000 才用 K、M、B；够 1000 就换更大的单位
    let plain = tenths(1_000_000_000);
    let (value, suffix) = if plain >= 100_000 {
        let thousands = tenths(1_000_000_000_000);
        if thousands >= 10_000 {
            let millions = tenths(1_000_000_000_000_000);
            if millions >= 10_000 {
                (tenths(1_000_000_000_000_000_000), "B")
            } else {
                (millions, "M")
            }
        } else {
            (thousands, "K")
        }
    } else {
        (plain, "")
    };
    format!("{sign}{symbol}{}{suffix}", decimal(value))
}

fn format_all_money(nano: i128, currency: SettingsCurrency) -> String {
    let magnitude = nano.unsigned_abs();
    let tenths = (magnitude + 50_000_000) / 100_000_000;
    if magnitude < 50_000_000 || tenths >= 10_000_000 {
        return format_button_money(nano, currency);
    }
    let sign = if nano < 0 { "-" } else { "" };
    let value = if tenths >= 100_000 {
        format!("{}.{:01}", tenths / 10, tenths % 10)
    } else {
        decimal(tenths)
    };
    format!("{sign}{}{value}", currency.symbol())
}

/// 一位小数写成文本：末尾的 0 省略。
fn decimal(tenths: u128) -> String {
    if tenths.is_multiple_of(10) {
        (tenths / 10).to_string()
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    }
}

/// 首项为“全部”，其后是已启用的软件插件，按设置里的软件顺序排列；
/// 顺序里没有的插件排在最后，按插件标识排序（ui.md §4.1、§4.6）。
fn build_items(
    load: &Load,
    display: SettingsCurrency,
    rates: Option<ExchangeRates>,
    order: &[String],
) -> Vec<ClientItem> {
    let summary = &load.report.summary;
    let mut items = vec![ClientItem {
        plugin_id: String::new().into(),
        name: crate::tr!("全部").into(),
        badge: String::new().into(),
        color_idx: 0,
        cost: cost_text_for(
            display,
            rates,
            summary.totals.cost,
            summary.totals.requests,
            summary.unpriced_requests,
            true,
        )
        .into(),
    }];

    let mut plugins: Vec<ClientItem> = load
        .ids
        .iter()
        .map(|id| {
            let meta = load.plugins.get(id);
            let totals = summary
                .by_plugin
                .iter()
                .find(|item| &item.plugin_id == id)
                .map(|item| &item.totals);
            let unpriced = load.report.unpriced.by_plugin.get(id).copied().unwrap_or(0);
            ClientItem {
                plugin_id: id.clone().into(),
                name: meta.name.into(),
                badge: meta.badge.into(),
                color_idx: plugin_color_index(id),
                cost: match totals {
                    Some(totals) => {
                        cost_text(display, rates, totals.cost, totals.requests, unpriced)
                    }
                    None => PANEL_EMPTY_VALUE.to_owned(),
                }
                .into(),
            }
        })
        .collect();
    plugins.sort_by(|left, right| {
        let left_rank = order
            .iter()
            .position(|id| id.as_str() == left.plugin_id.as_str());
        let right_rank = order
            .iter()
            .position(|id| id.as_str() == right.plugin_id.as_str());
        match (left_rank, right_rank) {
            (Some(left), Some(right)) => left.cmp(&right),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => left.plugin_id.as_str().cmp(right.plugin_id.as_str()),
        }
    });
    items.extend(plugins);
    items
}

pub struct ClientBar {
    context: ViewContext,
    items: Rc<VecModel<ClientItem>>,
    load_slot: LoadSlot<Result<Load, LoadError>>,
    /// 正在进行的读取线程；释放前等它结束，避免数据库连接在模块消失后仍被占用。
    worker: Option<thread::JoinHandle<()>>,
    /// 上次用于换算金额的展示币种与汇率；仅其变化时由设置监听触发重算。
    money: (SettingsCurrency, Option<ExchangeRates>),
    /// 上次应用到按钮的软件顺序；设置里的顺序变化时重读。
    order: Vec<String>,
    known: Vec<String>,
}

impl ClientBar {
    /// 在此注册 `ClientBarData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let settings = context.settings.get();
        let money = money_conversion(&settings.money);
        let module = Rc::new(RefCell::new(Self {
            context,
            items: Rc::default(),
            load_slot: LoadSlot::default(),
            worker: None,
            money,
            order: settings.plugins.order,
            known: Vec::new(),
        }));
        let data = window.global::<ClientBarData>();
        {
            let this = module.borrow();
            data.set_items(ModelRc::from(Rc::clone(&this.items)));
        }

        let weak = Rc::downgrade(&module);
        data.on_results_ready(move || {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow_mut().poll();
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_plugin_selected(move |plugin_id| {
            if let Some(module) = Weak::upgrade(&weak) {
                module.borrow().select(plugin_id.as_str());
            }
        });
        let weak = Rc::downgrade(&module);
        data.on_order_swapped(move |first, second| {
            let Some(module) = Weak::upgrade(&weak) else {
                return;
            };
            let (order, settings) = {
                let mut module = module.borrow_mut();
                let order = module.swap_rows(first.as_str(), second.as_str());
                (order, Rc::clone(&module.context.settings))
            };
            let Some(order) = order else {
                return;
            };
            // 写设置会同步通知设置监听者，故此时不能持有模块的借用。
            let sent = settings.update(|settings| settings.plugins.order = order);
            if let Err(error) = &sent {
                eprintln!("保存软件顺序失败：{error}");
            }
        });

        // 仅展示币种与汇率变化时重算，避免时间范围等其他设置写入与 views.rs 的 range_changed 重复查询
        let weak = Rc::downgrade(&module);
        let settings = Rc::clone(&module.borrow().context.settings);
        settings.on_change(move |settings| {
            if let Some(module) = weak.upgrade() {
                let changed = module.borrow_mut().update_settings(settings);
                if changed {
                    let context = module.borrow().context.clone();
                    context.settings_refresh();
                }
            }
        });

        module
    }

    /// 设置里的软件顺序变化时重读；其余设置变化只影响金额换算。
    fn update_settings(&mut self, settings: &Settings) -> bool {
        let money = money_conversion(&settings.money);
        if self.order == settings.plugins.order && self.money == money {
            return false;
        }
        self.order.clone_from(&settings.plugins.order);
        self.money = money;
        true
    }

    /// 按钮选中软件；空标识为“全部”。
    fn select(&self, plugin_id: &str) {
        let plugin = (!plugin_id.is_empty()).then(|| plugin_id.to_owned());
        self.context.select_plugin(plugin);
    }

    pub fn reload(&mut self) {
        let Some(generation) = self.load_slot.begin() else {
            return;
        };
        let (sender, receiver) = bounded(1);
        let db_path = self.context.env.db_path.clone();
        let data_dir = self.context.env.data_dir.clone();
        let selection = self.context.range_snapshot();
        let window = self.context.window.clone();
        let spawned = thread::Builder::new()
            .name("pikatok-client-bar-query".into())
            .spawn(move || {
                // 接收端随本模块释放时结果丢弃。
                let _ = sender.send((generation, load(&db_path, &data_dir, selection)));
                if let Err(error) = window.upgrade_in_event_loop(|window| {
                    window.global::<ClientBarData>().invoke_results_ready();
                }) {
                    eprintln!("回填客户端按钮失败：{error}");
                }
            });
        match spawned {
            Ok(worker) => {
                self.load_slot.attach(receiver);
                self.worker = Some(worker);
            }
            Err(error) => {
                eprintln!("启动客户端按钮后台查询失败：{error}");
                self.load_slot.clear_pending();
            }
        }
    }

    fn poll(&mut self) {
        let (outcome, need_reload) = self.load_slot.poll();
        if matches!(outcome, PollOutcome::Empty) {
            return;
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        match outcome {
            PollOutcome::Ready(Ok(load)) => self.apply(&load),
            PollOutcome::Ready(Err(error)) => eprintln!("查询客户端按钮失败：{error}"),
            PollOutcome::Stale | PollOutcome::Disconnected | PollOutcome::Empty => {}
        }
        if need_reload {
            self.reload();
        }
    }

    fn apply(&mut self, load: &Load) {
        let (display, rates) = money_conversion(&self.context.settings.get().money);
        self.money = (display, rates);
        let order = self.context.settings.get().plugins.order;
        self.order = order.clone();
        self.known.clone_from(&load.known);
        if let Some(id) = self.context.plugin()
            && !load.ids.contains(&id)
        {
            self.context.clear_stale_plugin(id);
        }
        self.publish_items(build_items(load, display, rates, &order), None);
    }

    // Capture the visible positions before replacing a moving list. Slot zero in these
    // tracks is the first software button; "All" is stationary and never covered.
    fn publish_items(&self, rows: Vec<ClientItem>, dragging: Option<&str>) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        let old: Vec<_> = self.items.iter().skip(1).collect();
        let new = &rows[1..];
        let data = window.global::<ClientBarData>();
        let visible = window.window().is_visible()
            && !window.get_settings_open()
            && window.get_active_view() == MainView::Overview;
        if !visible || window.global::<Theme>().get_reduce_motion() {
            // 隐藏的筛选栏不运行时间轴，再次打开从当前模型直接显示。
            data.set_motion_items(ModelRc::default());
            data.set_sampled_fraction(1.);
        } else if dragging
            .is_some_and(|id| data.get_drag_moved() && data.get_drag_id().as_str() == id)
        {
            // 拖动松手的回落由 client_bar.slint 的浮起层接续；其余按钮已让位，不叠加轨迹层。
            data.set_motion_items(ModelRc::default());
            data.set_sampled_fraction(1.);
        } else if self.items.row_count() != 0
            && !old
                .iter()
                .map(|r| &r.plugin_id)
                .eq(new.iter().map(|r| &r.plugin_id))
        {
            let fraction = data.get_sampled_fraction();
            let previous: Vec<_> = data.get_motion_items().iter().collect();
            let mut tracks = Vec::new();
            for item in new
                .iter()
                .chain(old.iter())
                .chain(previous.iter().map(|track| &track.item))
            {
                if tracks
                    .iter()
                    .any(|track: &ClientMotion| track.item.plugin_id == item.plugin_id)
                {
                    continue;
                }
                let id = &item.plugin_id;
                let source = old.iter().position(|r| r.plugin_id == id);
                let target = new.iter().position(|r| r.plugin_id == id);
                let previous = previous.iter().find(|r| r.item.plugin_id == id);
                let from = if let Some(t) = previous {
                    t.from + (t.to - t.from) * fraction
                } else {
                    source.or(target).unwrap_or(0) as f32
                };
                let start_alpha = previous.map_or(if source.is_some() { 1.0 } else { 0.0 }, |t| {
                    t.start_alpha + (t.end_alpha - t.start_alpha) * fraction
                });
                tracks.push(ClientMotion {
                    item: item.clone(),
                    from,
                    to: target.map_or(from, |v| v as f32),
                    start_alpha,
                    end_alpha: if target.is_some() { 1.0 } else { 0.0 },
                    start_scale: 1.0,
                });
            }
            data.set_motion_items(ModelRc::new(VecModel::from(tracks)));
            data.set_revision(data.get_revision().wrapping_add(1));
        }
        sync_rows(&self.items, rows);
    }

    /// 将软件按钮插入目标位置，返回含隐藏插件的持久顺序（ui.md §4.1、§4.6）。
    ///
    /// “全部”固定在第 0 行，不参与交换。
    fn swap_rows(&mut self, first: &str, second: &str) -> Option<Vec<String>> {
        let count = self.items.row_count();
        let mut first_index = None;
        let mut second_index = None;
        for index in 1..count {
            let Some(item) = self.items.row_data(index) else {
                continue;
            };
            if item.plugin_id == first {
                first_index = Some(index);
            }
            if item.plugin_id == second {
                second_index = Some(index);
            }
        }
        let (Some(first_index), Some(second_index)) = (first_index, second_index) else {
            return None;
        };
        // Insert at the target slot, preserving the relative order of the crossed buttons.
        let mut items: Vec<_> = self.items.iter().collect();
        let item = items.remove(first_index);
        items.insert(second_index, item);
        let order = insert_plugin(
            self.context.settings.get().plugins.order,
            self.known.iter().map(String::as_str),
            first,
            second,
        )?;
        self.publish_items(items, Some(first));
        self.order = order.clone();
        Some(order)
    }
}

impl Drop for ClientBar {
    fn drop(&mut self) {
        // 先放掉接收端，线程发送失败后立即结束；再等它关掉只读连接。
        self.load_slot.clear_pending();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use store::{OverviewSummary, OverviewUnpriced, PluginBreakdown, UsageTotals};

    use super::*;

    const USD: SettingsCurrency = SettingsCurrency::Usd;

    #[test]
    fn move_inserts_and_preserves_other_relative_positions() {
        let all = ["a", "off", "b", "c"];
        let order =
            insert_plugin(all.map(str::to_owned).to_vec(), all.into_iter(), "a", "c").unwrap();
        assert_eq!(order, ["off", "b", "c", "a"]);
        let order = insert_plugin(order, all.into_iter(), "c", "b").unwrap();
        assert_eq!(order, ["off", "c", "b", "a"]);
        assert!(insert_plugin(order, all.into_iter(), "removed", "b").is_none());
    }

    fn sample_rates() -> Option<ExchangeRates> {
        Some(
            ExchangeRates::from_usd_rates(
                jiff::Timestamp::from_millisecond(1_765_326_600_000).unwrap(),
                &[
                    (SettingsCurrency::Cny, 7_200_000_000),
                    (SettingsCurrency::Eur, 950_000_000),
                    (SettingsCurrency::Jpy, 150_000_000_000),
                    (SettingsCurrency::Gbp, 780_000_000),
                    (SettingsCurrency::Hkd, 7_800_000_000),
                    (SettingsCurrency::Twd, 32_000_000_000),
                    (SettingsCurrency::Krw, 1_400_000_000_000),
                    (SettingsCurrency::Sgd, 1_340_000_000),
                ],
            )
            .unwrap(),
        )
    }

    fn totals(requests: u64, usd_nano: i64, cny_nano: i64) -> UsageTotals {
        UsageTotals {
            requests,
            cost: CurrencyTotals { usd_nano, cny_nano },
            ..UsageTotals::default()
        }
    }

    fn load(ids: &[&str], summary: OverviewSummary, unpriced: OverviewUnpriced) -> Load {
        Load {
            known: ids.iter().map(|id| (*id).to_owned()).collect(),
            ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            report: store::OverviewReport {
                summary,
                unpriced,
                previous: UsageTotals::default(),
                previous_unpriced: 0,
            },
            plugins: PluginMetas::default(),
        }
    }

    #[test]
    fn all_comes_first_and_plugins_are_sorted_by_id() {
        let load = load(
            &["example-b", "example-a"],
            OverviewSummary {
                totals: totals(3, 30_000_000_000, 0),
                by_plugin: vec![
                    PluginBreakdown {
                        plugin_id: "example-b".into(),
                        totals: totals(2, 20_000_000_000, 0),
                    },
                    PluginBreakdown {
                        plugin_id: "example-a".into(),
                        totals: totals(1, 10_000_000_000, 0),
                    },
                ],
                ..OverviewSummary::default()
            },
            OverviewUnpriced::default(),
        );
        let items = build_items(&load, USD, sample_rates(), &[]);
        let rows: Vec<_> = items
            .iter()
            .map(|item| {
                (
                    item.plugin_id.as_str(),
                    item.name.as_str(),
                    item.cost.as_str(),
                )
            })
            .collect();
        // 没有清单时以标识作为名称
        assert_eq!(
            rows,
            [
                ("", "全部", "$30"),
                ("example-a", "example-a", "$10"),
                ("example-b", "example-b", "$20"),
            ]
        );
        assert_eq!(items[0].badge, "");
        assert_eq!(items[1].badge, "EX");
    }

    #[test]
    fn amounts_without_priced_requests_are_unknown_and_never_approx() {
        let load = load(
            &["example-priced", "example-unpriced", "example-empty"],
            OverviewSummary {
                totals: totals(3, 20_000_000_000, 7_200_000_000),
                unpriced_requests: 1,
                by_plugin: vec![
                    PluginBreakdown {
                        plugin_id: "example-priced".into(),
                        totals: totals(2, 20_000_000_000, 7_200_000_000),
                    },
                    PluginBreakdown {
                        plugin_id: "example-unpriced".into(),
                        totals: totals(1, 0, 0),
                    },
                ],
            },
            OverviewUnpriced {
                total: 1,
                by_plugin: [("example-unpriced".to_string(), 1)].into(),
            },
        );
        let items = build_items(&load, USD, sample_rates(), &[]);
        let cost = |id: &str| {
            items
                .iter()
                .find(|item| item.plugin_id == id)
                .map(|item| item.cost.as_str())
                .unwrap()
                .to_owned()
        };
        // 多币种换算后不标近似符号
        assert_eq!(cost(""), "$21");
        assert_eq!(cost("example-priced"), "$21");
        // 全部未计价与范围内没有数据都是未知
        assert_eq!(cost("example-unpriced"), "—");
        assert_eq!(cost("example-empty"), "—");
    }

    #[test]
    fn all_button_formats_amounts_and_currency_segments() {
        for (nano, expected) in [
            (3_187_200_000_000, "$3187.2"),
            (10_000_000_000_000, "$10000.0"),
            (12_345_670_000_000, "$12345.7"),
            (999_999_900_000_000, "$999999.9"),
            (1_234_567_890_000_000, "$1.2M"),
            (999_999_960_000_000, "$1M"),
            (-999_999_960_000_000, "-$1M"),
            (1_234_500_000_000, "$1234.5"),
            (40_000_000, "<$0.1"),
        ] {
            assert_eq!(format_all_money(nano, USD), expected);
        }
        let cost = CurrencyTotals {
            usd_nano: 12_345_670_000_000,
            cny_nano: 1_234_500_000_000,
        };
        assert_eq!(
            cost_text_for(USD, None, cost, 2, 0, true),
            "$12345.7 + ¥1234.5"
        );
        assert_eq!(cost_text_for(USD, None, cost, 2, 2, true), "—");
        assert_eq!(cost_text(USD, None, cost, 2, 0), "$12.3K + ¥1234.5");
    }

    #[test]
    fn button_amounts_use_one_decimal_and_short_units() {
        let money = |nano: i128| format_button_money(nano, USD);
        // 不足 0.05 显示 <0.1
        assert_eq!(money(0), "<$0.1");
        assert_eq!(money(40_000_000), "<$0.1");
        // 四舍五入最多 1 位小数
        assert_eq!(money(50_000_000), "$0.1");
        assert_eq!(money(1_250_000_000), "$1.3");
        assert_eq!(money(18_000_000_000), "$18");
        assert_eq!(money(84_100_000_000), "$84.1");
        // 进位后不小于 10,000 用 K、M、B
        assert_eq!(money(9_999_900_000_000), "$9999.9");
        assert_eq!(money(9_999_950_000_000), "$10K");
        assert_eq!(money(12_300_000_000_000), "$12.3K");
        assert_eq!(money(999_999_000_000_000), "$1M");
        assert_eq!(money(2_500_000_000_000_000_000), "$2.5B");
    }

    #[test]
    fn multi_currency_amounts_join_compact_segments() {
        // 从未取得汇率时按原币种显示，两段各自用按钮的紧凑写法（ui.md §4.1、§4.6）。
        let cost = CurrencyTotals {
            usd_nano: 67_260_000_000,
            cny_nano: 86_200_000_000,
        };
        assert_eq!(cost_text(USD, None, cost, 2, 0), "$67.3 + ¥86.2");
        // 只有一种币种时仍是单段金额
        assert_eq!(
            cost_text(
                USD,
                None,
                CurrencyTotals {
                    usd_nano: 67_260_000_000,
                    cny_nano: 0
                },
                1,
                0
            ),
            "$67.3"
        );
    }

    #[test]
    fn single_currency_without_rates_keeps_original_currency_and_compact_form() {
        // 从未取得汇率且展示币种与原币种不同：按原币种显示，并用按钮的紧凑写法（ui.md §4.1、§4.6）。
        assert_eq!(
            cost_text(
                SettingsCurrency::Cny,
                None,
                CurrencyTotals {
                    usd_nano: 50_000_000_000,
                    cny_nano: 0
                },
                1,
                0
            ),
            "$50"
        );
        assert_eq!(
            cost_text(
                SettingsCurrency::Usd,
                None,
                CurrencyTotals {
                    usd_nano: 0,
                    cny_nano: 12_340_000_000_000
                },
                1,
                0
            ),
            "¥12.3K"
        );
    }

    #[test]
    fn plugins_follow_the_saved_order_and_unlisted_ones_come_last() {
        let load = load(
            &["example-c", "example-a", "example-b"],
            OverviewSummary {
                totals: totals(3, 30_000_000_000, 0),
                ..OverviewSummary::default()
            },
            OverviewUnpriced::default(),
        );
        let order = vec!["example-b".to_string()];
        let items = build_items(&load, USD, sample_rates(), &order);
        let ids: Vec<_> = items.iter().map(|item| item.plugin_id.as_str()).collect();
        // “全部”固定在最前；顺序里的插件在前，其余按插件标识排序
        assert_eq!(ids, ["", "example-b", "example-a", "example-c"]);
    }

    #[test]
    fn data_changes_refresh_the_list() {
        let usage = ChangeSignal::Usage {
            plugin_id: "example".into(),
            days: [date(2026, 12, 7)].into(),
        };
        assert!(affects(&usage));
        assert!(affects(&ChangeSignal::Repriced));
        assert!(affects(&ChangeSignal::PluginChanged {
            id: "example".into()
        }));
        assert!(!affects(&ChangeSignal::SwitchLogged {
            target: "example".into(),
        }));
    }

    #[test]
    fn stale_client_bar_result_does_not_overwrite_items() {
        use slint::Model;

        let items = VecModel::<ClientItem>::default();
        let mut slot: LoadSlot<Load> = LoadSlot::default();

        // 发起第一次查询（近 7 天）
        let gen1 = slot.begin().unwrap();
        let (tx1, rx1) = bounded(1);
        slot.attach(rx1);

        // 返回前发起第二次查询（全部）
        assert_eq!(slot.begin(), None);

        // 旧结果先到：丢弃且不写模型
        let stale = load(
            &["example-a"],
            OverviewSummary {
                totals: totals(1, 10_000_000_000, 0),
                ..OverviewSummary::default()
            },
            OverviewUnpriced::default(),
        );
        tx1.send((gen1, stale)).unwrap();
        let (outcome, need_reload) = slot.poll();
        if let PollOutcome::Ready(loaded) = outcome {
            sync_rows(&items, build_items(&loaded, USD, sample_rates(), &[]));
        }
        assert!(need_reload);
        assert_eq!(items.row_count(), 0);

        // 第二次查询返回最新结果并写入模型
        let gen2 = slot.begin().unwrap();
        let (tx2, rx2) = bounded(1);
        slot.attach(rx2);
        let latest = load(
            &["example-a"],
            OverviewSummary {
                totals: totals(2, 50_000_000_000, 0),
                ..OverviewSummary::default()
            },
            OverviewUnpriced::default(),
        );
        tx2.send((gen2, latest)).unwrap();
        let (outcome, need_reload) = slot.poll();
        assert!(!need_reload);
        match outcome {
            PollOutcome::Ready(loaded) => {
                sync_rows(&items, build_items(&loaded, USD, sample_rates(), &[]));
            }
            _ => panic!("最新代次应写入模型"),
        }
        // 50 美元按按钮的紧凑写法显示（ui.md §4.1：四舍五入最多 1 位小数）
        assert_eq!(items.row_data(0).unwrap().cost, "$50");
    }
}
