//! 设置的提醒分段：窗口阈值与余额阈值（ui.md §4.6；dev-ui.md U12）。
//!
//! 输入框提交（回车、失去焦点、离开设置）时校验并写入设置，再下发给额度服务。

use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

use model::Decimal;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use super::{
    ui::{AlertBalanceRow, AlertsData, CurrencyData, MainWindow},
    views::{ViewContext, ViewModule},
};
use crate::{
    quota_service::QuotaControl,
    settings::{BalanceCurrency, BalanceThreshold, Settings},
};

/// 下拉选项的顺序，与 .slint 中的选项一致。
const CURRENCIES: [BalanceCurrency; 2] = [BalanceCurrency::Usd, BalanceCurrency::Cny];

pub struct AlertSettings {
    context: ViewContext,
    quota: Option<QuotaControl>,
    rows: Rc<VecModel<AlertBalanceRow>>,
    /// 各行已写入设置的值；尚未填过有效金额的行为 `None`。
    saved: Vec<Option<BalanceThreshold>>,
}

impl AlertSettings {
    /// 在此注册 `AlertsData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let rows = Rc::new(VecModel::default());
        let data = window.global::<AlertsData>();
        data.set_balances(ModelRc::from(rows.clone()));

        let module = Rc::new(RefCell::new(Self {
            context,
            quota: None,
            rows,
            saved: Vec::new(),
        }));
        let weak = Rc::downgrade(&module);

        let this = weak.clone();
        data.on_thresholds_committed(move || with(&this, Self::commit_thresholds));
        let this = weak.clone();
        data.on_currency_selected(move |row, currency| {
            with(&this, |module, window| {
                module.select_currency(window, row, currency);
            });
        });
        let this = weak.clone();
        data.on_amount_edited(move |row, text| {
            with(&this, |module, _| {
                module.update_row(row, |row| row.amount = text);
            });
        });
        let this = weak.clone();
        data.on_amount_committed(move |row| {
            with(&this, |module, window| module.commit_amount(window, row));
        });
        let this = weak.clone();
        data.on_remove_requested(move |row| {
            with(&this, |module, window| module.remove(window, row));
        });
        data.on_add_requested(move || {
            with(&weak, |module, _| {
                module.saved.push(None);
                module.rows.push(AlertBalanceRow::default());
            });
        });

        module
    }

    /// 装配层在额度服务启动后注入，保存后把新阈值下发给它。
    pub fn set_quota_control(&mut self, quota: QuotaControl) {
        self.quota = Some(quota);
    }

    fn save(&self, window: &MainWindow, change: impl FnOnce(&mut Settings)) {
        let sent = self.context.settings.update(change);
        if let Err(error) = &sent {
            eprintln!("保存设置失败：{error}");
        }
        // 设置文件无法解析或读取时写入不会落盘（由 general.rs 读取并记录）
        let file = window.global::<CurrencyData>();
        let broken = file.get_file_error_line() > 0 || file.get_read_failed();
        window
            .global::<AlertsData>()
            .set_save_failed(sent.is_err() || broken);
        if let Some(quota) = &self.quota
            && let Err(error) = quota.apply_settings(&self.context.settings.get())
        {
            eprintln!("下发提醒阈值失败：{error}");
        }
    }

    fn save_balances(&self, window: &MainWindow) {
        let balances: Vec<_> = self.saved.iter().flatten().cloned().collect();
        if balances != self.context.settings.get().alerts.balance_below {
            self.save(window, |settings| settings.alerts.balance_below = balances);
        }
    }

    fn commit_thresholds(&mut self, window: &MainWindow) {
        let data = window.global::<AlertsData>();
        let Some(thresholds) = parse_thresholds(&data.get_thresholds_text()) else {
            data.set_thresholds_invalid(true);
            return;
        };
        data.set_thresholds_invalid(false);
        data.set_thresholds_text(thresholds_text(&thresholds).into());
        if thresholds != self.context.settings.get().alerts.thresholds {
            self.save(window, |settings| settings.alerts.thresholds = thresholds);
        }
    }

    fn update_row(&self, row: i32, change: impl FnOnce(&mut AlertBalanceRow)) {
        let Ok(index) = usize::try_from(row) else {
            return;
        };
        if let Some(mut data) = self.rows.row_data(index) {
            change(&mut data);
            self.rows.set_row_data(index, data);
        }
    }

    fn select_currency(&mut self, window: &MainWindow, row: i32, choice: i32) {
        let Some(&currency) = usize::try_from(choice)
            .ok()
            .and_then(|choice| CURRENCIES.get(choice))
        else {
            return;
        };
        self.update_row(row, |row| row.currency_index = choice);
        if let Some(Some(saved)) = usize::try_from(row)
            .ok()
            .and_then(|row| self.saved.get_mut(row))
        {
            saved.currency = currency;
            self.save_balances(window);
        }
    }

    fn commit_amount(&mut self, window: &MainWindow, row: i32) {
        // 行被删除时输入框的失焦事件仍可能到达
        let Some((index, data)) = usize::try_from(row)
            .ok()
            .and_then(|index| Some((index, self.rows.row_data(index)?)))
        else {
            return;
        };
        let amount = data.amount.trim().to_owned();
        let positive = amount
            .parse::<Decimal>()
            .ok()
            .zip(Decimal::from_integer(0).ok())
            .is_some_and(|(value, zero)| value > zero);
        let untouched = amount.is_empty() && self.saved[index].is_none();
        self.update_row(row, |row| row.invalid = !positive && !untouched);
        if positive {
            self.saved[index] = Some(BalanceThreshold {
                currency: CURRENCIES[data.currency_index as usize],
                amount,
            });
            self.save_balances(window);
        }
    }

    fn remove(&mut self, window: &MainWindow, row: i32) {
        let Some(index) = usize::try_from(row)
            .ok()
            .filter(|&index| index < self.saved.len())
        else {
            return;
        };
        self.saved.remove(index);
        self.rows.remove(index);
        self.save_balances(window);
    }
}

impl ViewModule for AlertSettings {
    fn activate(&mut self) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        let alerts = self.context.settings.get().alerts;
        let data = window.global::<AlertsData>();
        data.set_thresholds_text(thresholds_text(&alerts.thresholds).into());
        data.set_thresholds_invalid(false);
        data.set_save_failed(false);
        self.rows.set_vec(
            alerts
                .balance_below
                .iter()
                .map(|threshold| AlertBalanceRow {
                    currency_index: i32::from(threshold.currency == BalanceCurrency::Cny),
                    amount: threshold.amount.as_str().into(),
                    invalid: false,
                })
                .collect::<Vec<_>>(),
        );
        self.saved = alerts.balance_below.into_iter().map(Some).collect();
    }

    fn deactivate(&mut self) {
        let Some(window) = self.context.window.upgrade() else {
            return;
        };
        // 输入后直接离开设置时输入框不会失去焦点
        self.commit_thresholds(&window);
        for row in 0..self.saved.len() {
            self.commit_amount(&window, row as i32);
        }
    }
}

/// 在模块与窗口仍存在时执行界面回调。
fn with(
    module: &Weak<RefCell<AlertSettings>>,
    action: impl FnOnce(&mut AlertSettings, &MainWindow),
) {
    let Some(module) = module.upgrade() else {
        return;
    };
    let mut module = module.borrow_mut();
    if let Some(window) = module.context.window.upgrade() {
        action(&mut module, &window);
    }
}

/// 逗号分隔的 1–100 整数，排序去重；全部留空表示不提醒。
fn parse_thresholds(text: &str) -> Option<Vec<u64>> {
    let mut thresholds = text
        .split([',', '，'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok().filter(|value| (1..=100).contains(value)))
        .collect::<Option<Vec<u64>>>()?;
    thresholds.sort_unstable();
    thresholds.dedup();
    Some(thresholds)
}

fn thresholds_text(thresholds: &[u64]) -> String {
    thresholds
        .iter()
        .map(u64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_accept_percentages_and_reject_other_input() {
        assert_eq!(parse_thresholds(" 95，80, 95, "), Some(vec![80, 95]));
        assert_eq!(parse_thresholds("  "), Some(Vec::new()));
        for invalid in ["0", "101", "80%", "八十", "80 95", "-5", "12.5"] {
            assert_eq!(parse_thresholds(invalid), None, "{invalid}");
        }
    }
}
