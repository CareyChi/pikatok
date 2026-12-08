//! 软件侧边栏的数据接入（ui.md §4.1；dev-ui.md U17）。
//!
//! 读取（插件清单、插件标识与聚合查询）始终在后台线程进行；同时只有一个读取，期间合并为结束后的一次。

use std::{
    cell::RefCell,
    path::Path,
    rc::{Rc, Weak},
    thread,
};

use crossbeam_channel::{Receiver, TryRecvError, bounded};
use model::Currency;
use plugin::RegistryError;
use slint::{ComponentHandle, ModelRc, VecModel};
use store::{ChangeSignal, CurrencyTotals, DateRange, OverviewReport, StoreError};
use thiserror::Error;

use super::{
    format_currency_totals_plain,
    ledger::format::plugin_color_index,
    money_conversion,
    overview::sync_rows,
    plugin_meta::{PluginMetas, read_plugin_metas},
    ui::{MainWindow, SidebarData, SidebarItem},
    views::ViewContext,
};
use crate::bridge::panel::PANEL_EMPTY_VALUE;

#[derive(Debug, Error)]
enum LoadError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Plugins(#[from] RegistryError),
}

struct Load {
    /// 有用量记录（任意时间）的插件标识。
    ids: Vec<String>,
    report: OverviewReport,
    plugins: PluginMetas,
}

fn load(db_path: &Path, data_dir: &Path, range: DateRange) -> Result<Load, LoadError> {
    let connection = store::open_read_only(db_path)?;
    Ok(Load {
        ids: store::query_usage_plugin_ids(&connection)?,
        // 只取所选范围的数据，比较范围不用，传入同一范围。
        report: store::query_overview_report(&connection, range, range, None)?,
        plugins: read_plugin_metas(data_dir)?,
    })
}

/// 插件列表随任意时间的用量记录变化；金额随所选范围的数据变化。
fn affects(signal: &ChangeSignal) -> bool {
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

/// 所选范围内的折算金额：全部请求未计价或没有请求时金额未知，不显示为 0（pricing.md §1、§6）。
fn cost_text(
    display: Currency,
    usd_cny_nano: i128,
    cost: CurrencyTotals,
    requests: u64,
    unpriced: u64,
) -> String {
    if unpriced >= requests {
        return PANEL_EMPTY_VALUE.to_owned();
    }
    format_currency_totals_plain(
        i128::from(cost.usd_nano),
        i128::from(cost.cny_nano),
        display,
        usd_cny_nano,
    )
}

/// 首项为“全部”，其后是有用量记录的软件插件，按名称固定排序（ui.md §4.1）。
fn build_items(load: &Load, display: Currency, usd_cny_nano: i128) -> Vec<SidebarItem> {
    let summary = &load.report.summary;
    let mut items = vec![SidebarItem {
        plugin_id: String::new().into(),
        name: crate::tr!("全部").into(),
        badge: String::new().into(),
        color_idx: 0,
        cost: cost_text(
            display,
            usd_cny_nano,
            summary.totals.cost,
            summary.totals.requests,
            summary.unpriced_requests,
        )
        .into(),
    }];

    let mut plugins: Vec<SidebarItem> = load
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
            SidebarItem {
                plugin_id: id.clone().into(),
                name: meta.name.into(),
                badge: meta.badge.into(),
                color_idx: plugin_color_index(id),
                cost: match totals {
                    Some(totals) => cost_text(
                        display,
                        usd_cny_nano,
                        totals.cost,
                        totals.requests,
                        unpriced,
                    ),
                    None => PANEL_EMPTY_VALUE.to_owned(),
                }
                .into(),
            }
        })
        .collect();
    plugins.sort_by(|left, right| left.name.cmp(&right.name));
    items.extend(plugins);
    items
}

pub struct Sidebar {
    context: ViewContext,
    items: Rc<VecModel<SidebarItem>>,
    pending: Option<Receiver<Result<Load, LoadError>>>,
    /// 正在进行的读取线程；释放前等它结束，避免数据库连接在模块消失后仍被占用。
    worker: Option<thread::JoinHandle<()>>,
    queued: bool,
}

impl Sidebar {
    /// 在此注册 `SidebarData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let module = Rc::new(RefCell::new(Self {
            context,
            items: Rc::default(),
            pending: None,
            worker: None,
            queued: false,
        }));
        let data = window.global::<SidebarData>();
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

        // 展示币种与汇率变化后金额重新换算
        let weak = Rc::downgrade(&module);
        let settings = Rc::clone(&module.borrow().context.settings);
        settings.on_change(move |_| {
            if let Some(module) = weak.upgrade() {
                module.borrow_mut().reload();
            }
        });

        module
    }

    /// 侧边栏选中软件；空标识为“全部”。
    fn select(&self, plugin_id: &str) {
        let plugin = (!plugin_id.is_empty()).then(|| plugin_id.to_owned());
        self.context.select_plugin(plugin);
    }

    pub fn reload(&mut self) {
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
            .name("pikatok-sidebar-query".into())
            .spawn(move || {
                // 接收端随侧边栏释放时结果丢弃。
                let _ = sender.send(load(&db_path, &data_dir, range));
                if let Err(error) = window.upgrade_in_event_loop(|window| {
                    window.global::<SidebarData>().invoke_results_ready();
                }) {
                    eprintln!("回填侧边栏列表失败：{error}");
                }
            });
        match spawned {
            Ok(worker) => {
                self.pending = Some(receiver);
                self.worker = Some(worker);
            }
            Err(error) => {
                eprintln!("启动侧边栏后台查询失败：{error}");
                self.pending = None;
            }
        }
    }

    /// 写线程发出变更信号时按需重读。
    pub fn data_changed(&mut self, signal: &ChangeSignal) {
        if affects(signal) {
            self.reload();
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
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        match result {
            Some(Ok(load)) => self.apply(&load),
            Some(Err(error)) => eprintln!("查询侧边栏列表失败：{error}"),
            None => {}
        }
        if std::mem::take(&mut self.queued) {
            self.reload();
        }
    }

    fn apply(&mut self, load: &Load) {
        let (display, usd_cny_nano) = money_conversion(&self.context.settings.get().money);
        sync_rows(&self.items, build_items(load, display, usd_cny_nano));
    }
}

impl Drop for Sidebar {
    fn drop(&mut self) {
        // 先放掉接收端，线程发送失败后立即结束；再等它关掉只读连接。
        self.pending = None;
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

    const USD: Currency = Currency::Usd;
    const RATE: i128 = 7_200_000_000;

    fn totals(requests: u64, usd_nano: i64, cny_nano: i64) -> UsageTotals {
        UsageTotals {
            requests,
            cost: CurrencyTotals { usd_nano, cny_nano },
            ..UsageTotals::default()
        }
    }

    fn load(ids: &[&str], summary: OverviewSummary, unpriced: OverviewUnpriced) -> Load {
        Load {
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
    fn all_comes_first_and_plugins_are_sorted_by_name() {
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
        let items = build_items(&load, USD, RATE);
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
                ("", "全部", "$30.00"),
                ("example-a", "example-a", "$10.00"),
                ("example-b", "example-b", "$20.00"),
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
                ..OverviewSummary::default()
            },
            OverviewUnpriced {
                total: 1,
                by_plugin: [("example-unpriced".to_string(), 1)].into(),
                ..OverviewUnpriced::default()
            },
        );
        let items = build_items(&load, USD, RATE);
        let cost = |id: &str| {
            items
                .iter()
                .find(|item| item.plugin_id == id)
                .map(|item| item.cost.as_str())
                .unwrap()
                .to_owned()
        };
        // 多币种换算后不标 ≈
        assert_eq!(cost(""), "$21.00");
        assert_eq!(cost("example-priced"), "$21.00");
        // 全部未计价与范围内没有数据都是未知
        assert_eq!(cost("example-unpriced"), "—");
        assert_eq!(cost("example-empty"), "—");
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
}
