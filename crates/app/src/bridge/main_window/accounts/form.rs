//! 按插件 `[[input]]` 生成的账户表单，以及试查询结果的预览行。

use std::collections::BTreeMap;

use jiff::{Timestamp, tz::TimeZone};
use model::{Account, Currency, Decimal, QuotaReport, Unit};
use plugin::{Input, InputDefault, InputType, Manifest};

use super::super::format_nano_money;
use crate::{accounts::AccountForm, secrets::Secret};

const FULL_PPM: u32 = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldError {
    Required,
    Url,
    Number,
}

/// 一个输入项及其当前填写值。
pub struct Field {
    input: Input,
    pub value: String,
    /// 账户已保存了这项密钥，留空沿用；已保存的值不读进界面。
    pub stored: bool,
    pub error: Option<FieldError>,
}

impl Field {
    pub fn label(&self) -> &str {
        &self.input.label
    }

    pub fn is_secret(&self) -> bool {
        matches!(self.input.r#type, InputType::Secret)
    }

    fn required(&self) -> bool {
        self.input.required.unwrap_or(true)
    }

    fn default_value(&self) -> Option<String> {
        match self.input.default.as_ref()? {
            InputDefault::String(value) => Some(value.clone()),
            InputDefault::Integer(value) => Some(value.to_string()),
        }
    }

    /// 下拉选项对应的值；可不填且没有缺省值时首项为空值。非下拉返回空表。
    pub fn choices(&self) -> Vec<String> {
        if !matches!(self.input.r#type, InputType::Choice) {
            return Vec::new();
        }
        let blank = (!self.required() && self.input.default.is_none()).then(String::new);
        blank
            .into_iter()
            .chain(self.input.choices.iter().flatten().cloned())
            .collect()
    }

    /// 保存用的值：留空时取缺省值（decisions.md D47）。
    fn resolved(&self) -> String {
        let value = self.value.trim();
        if value.is_empty() {
            self.default_value().unwrap_or_default()
        } else {
            value.to_owned()
        }
    }

    fn check(&self, value: &str) -> Option<FieldError> {
        if value.is_empty() {
            return (self.required() && !self.stored).then_some(FieldError::Required);
        }
        match self.input.r#type {
            InputType::Url if !is_web_url(value) => Some(FieldError::Url),
            InputType::Number if value.parse::<Decimal>().is_err() => Some(FieldError::Number),
            _ => None,
        }
    }
}

pub fn is_web_url(value: &str) -> bool {
    value.split_once("://").is_some_and(|(scheme, rest)| {
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !rest.is_empty()
            && !rest.starts_with('/')
    })
}

/// 添加或编辑中的账户。
pub struct Form {
    pub manifest: Manifest,
    pub account_id: i64,
    pub label: String,
    pub label_error: Option<FieldError>,
    pub fields: Vec<Field>,
    refresh_secs: Option<u32>,
    enabled: bool,
    /// 新建账户的手动顺序位置。
    pub sort: i32,
}

impl Form {
    /// `existing` 为空时新建：名称取插件名，各项取缺省值。
    pub fn new(manifest: Manifest, existing: Option<&Account>) -> Self {
        let fields = manifest
            .input
            .iter()
            .map(|input| {
                let mut field = Field {
                    input: input.clone(),
                    value: String::new(),
                    stored: false,
                    error: None,
                };
                match existing {
                    Some(account) if field.is_secret() => {
                        field.stored = account.secret_refs.contains_key(&input.id);
                    }
                    Some(account) => {
                        field.value = account.inputs.get(&input.id).cloned().unwrap_or_default();
                    }
                    None => {
                        // 必填且没有缺省值的下拉停在首项
                        field.value = field
                            .default_value()
                            .or_else(|| field.choices().first().cloned())
                            .unwrap_or_default();
                    }
                }
                field
            })
            .collect();
        Self {
            account_id: existing.map_or(0, |account| account.id),
            label: existing.map_or_else(
                || manifest.plugin.name.clone(),
                |account| account.label.clone(),
            ),
            label_error: None,
            fields,
            refresh_secs: existing.and_then(|account| account.refresh_secs),
            enabled: existing.is_none_or(|account| account.enabled),
            sort: existing.map_or(0, |account| account.sort),
            manifest,
        }
    }

    /// 校验全部输入并生成提交内容；有错时记在各项上并返回 `None`。
    pub fn submit(&mut self) -> Option<AccountForm> {
        let label = self.label.trim().to_owned();
        self.label_error = label.is_empty().then_some(FieldError::Required);
        let mut values = BTreeMap::new();
        for field in &mut self.fields {
            let value = field.resolved();
            field.error = field.check(&value);
            // 留空的密钥不提交，沿用已保存的值
            if !value.is_empty() {
                values.insert(field.input.id.clone(), Secret::new(value));
            }
        }
        let valid = self.label_error.is_none() && self.fields.iter().all(|f| f.error.is_none());
        valid.then_some(AccountForm {
            id: self.account_id,
            label,
            values,
            refresh_secs: self.refresh_secs,
            enabled: self.enabled,
            sort: self.sort,
        })
    }
}

/// 预览中的一个窗口或一项余额。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRow {
    pub label: String,
    pub value: String,
    pub detail: String,
}

pub fn preview_rows(report: &QuotaReport, zone: &TimeZone) -> Vec<PreviewRow> {
    let windows = report.windows.iter().map(|window| {
        let mut detail = Vec::new();
        if let (Some(used), Some(limit)) = (window.used, window.limit) {
            detail.push(crate::tr!(
                "已用 {} / {}",
                amount_text(used, window.unit),
                amount_text(limit, window.unit)
            ));
        }
        if let Some(reset) = window.resets_at {
            detail.push(crate::tr!("回满 {}", time_text(reset, zone)));
        }
        let label = crate::tr!(window.label.as_deref().unwrap_or(&window.id));
        PreviewRow {
            label: match &window.group {
                Some(group) => format!("{group} · {label}"),
                None => label,
            },
            // 向下取整，不高报剩余量
            value: crate::tr!(
                "剩余 {}%",
                FULL_PPM.saturating_sub(window.used_ppm) / 10_000
            ),
            detail: detail.join(" · "),
        }
    });
    let balances = report.balances.iter().map(|balance| PreviewRow {
        label: crate::tr!(balance.label.as_deref().unwrap_or(&balance.id)),
        value: amount_text(balance.amount, balance.unit),
        detail: balance.total.map_or_else(String::new, |total| {
            crate::tr!("总额 {}", amount_text(total, balance.unit))
        }),
    });
    windows.chain(balances).collect()
}

fn amount_text(amount: Decimal, unit: Unit) -> String {
    match unit {
        Unit::Money(currency) => money_text(amount, currency),
        Unit::Percent => format!("{amount}%"),
        Unit::Tokens => crate::tr!("{} token", amount),
        Unit::Requests => crate::tr!("{} 次", amount),
        Unit::Credits => crate::tr!("{} 积分", amount),
    }
}

fn money_text(amount: Decimal, currency: Currency) -> String {
    // 定点数的小数位与纳元相同
    let nano = Decimal::from_integer(1_000_000_000)
        .and_then(|scale| amount.checked_mul(scale))
        .and_then(Decimal::to_integer);
    match nano {
        Ok(nano) => format_nano_money(nano, crate::settings::Currency::from_model(currency)),
        Err(_) => amount.to_string(),
    }
}

fn time_text(at: Timestamp, zone: &TimeZone) -> String {
    let at = at.to_zoned(zone.clone());
    crate::tr!(
        "{}月{}日 {}",
        at.month(),
        at.day(),
        format!("{:02}:{:02}", at.hour(), at.minute())
    )
}

#[cfg(test)]
mod tests {
    use model::{Balance, QuotaWindow};

    use super::*;

    const MANIFEST: &str = r#"
[plugin]
api_version = 1
id = "example-relay"
name = "Example Relay"
version = "1.0.0"
kind = "service"

[[input]]
id = "base"
label = "地址"
type = "url"
default = "https://api.example.com"

[[input]]
id = "key"
label = "密钥"
type = "secret"

[[input]]
id = "region"
label = "区域"
type = "choice"
required = false
choices = ["east", "west"]

[[input]]
id = "limit"
label = "上限"
type = "number"
required = false

[quota]
account = "manual"
hosts = ["api.example.com"]

[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/usage"

[[quota.report.window]]
id = "daily"
used_percent = { response = "usage", path = "/used" }
"#;

    fn form(existing: Option<&Account>) -> Form {
        Form::new(
            plugin::parse_manifest(MANIFEST).expect("测试清单"),
            existing,
        )
    }

    fn values(form: &AccountForm) -> Vec<(&str, &str)> {
        form.values
            .iter()
            .map(|(id, value)| (id.as_str(), value.expose()))
            .collect()
    }

    #[test]
    fn new_form_uses_defaults_and_reports_each_invalid_input() {
        let mut form = form(None);
        assert_eq!(form.label, "Example Relay");
        assert_eq!(form.fields[2].choices(), ["", "east", "west"]);
        assert!(form.submit().is_none());
        assert_eq!(form.fields[1].error, Some(FieldError::Required));

        form.label = "  ".into();
        form.fields[0].value = "api.example.com".into();
        form.fields[3].value = "很多".into();
        assert!(form.submit().is_none());
        assert_eq!(form.label_error, Some(FieldError::Required));
        assert_eq!(form.fields[0].error, Some(FieldError::Url));
        assert_eq!(form.fields[3].error, Some(FieldError::Number));

        // 清空带缺省值的项仍写入缺省值（D47）
        form.label = " 备用 ".into();
        form.fields[0].value = " ".into();
        form.fields[1].value = " fictional-key ".into();
        form.fields[3].value.clear();
        let submitted = form.submit().expect("输入有效");
        assert_eq!(submitted.label, "备用");
        assert_eq!(submitted.id, 0);
        assert!(submitted.enabled);
        assert_eq!(
            values(&submitted),
            [
                ("base", "https://api.example.com"),
                ("key", "fictional-key")
            ]
        );
    }

    #[test]
    fn editing_keeps_the_stored_secret_and_account_settings() {
        let account = Account {
            id: 7,
            plugin_id: "example-relay".into(),
            auto: false,
            label: "备用".into(),
            inputs: BTreeMap::from([("base".into(), "http://10.0.0.2:3000".into())]),
            secret_refs: BTreeMap::from([("key".into(), "entry".into())]),
            refresh_secs: Some(600),
            enabled: false,
            sort: 3,
        };
        let mut form = form(Some(&account));
        assert!(form.fields[1].stored && form.fields[1].value.is_empty());
        let submitted = form.submit().expect("密钥留空沿用");
        assert_eq!(values(&submitted), [("base", "http://10.0.0.2:3000")]);
        assert_eq!(
            (
                submitted.id,
                submitted.refresh_secs,
                submitted.enabled,
                submitted.sort
            ),
            (7, Some(600), false, 3)
        );
    }

    #[test]
    fn preview_lists_windows_then_balances() {
        let reset: Timestamp = "2026-12-08T03:30:00Z".parse().expect("时刻");
        let report = QuotaReport {
            plan: None,
            windows: vec![QuotaWindow {
                group: None,
                id: "daily".into(),
                label: None,
                used_ppm: 255_001,
                used: Some(Decimal::from_integer(51).expect("整数")),
                limit: Some(Decimal::from_integer(200).expect("整数")),
                unit: Unit::Requests,
                window_minutes: Some(1440),
                resets_at: Some(reset),
            }],
            balances: vec![Balance {
                id: "wallet".into(),
                label: Some("余额".into()),
                amount: "86.2".parse().expect("金额"),
                total: Some("100".parse().expect("金额")),
                unit: Unit::Money(Currency::Cny),
            }],
            fetched_at: reset,
        };
        let rows = preview_rows(&report, &TimeZone::UTC);
        assert_eq!(rows[0].label, "daily");
        assert_eq!(rows[0].value, "剩余 74%");
        assert_eq!(rows[0].detail, "已用 51 次 / 200 次 · 回满 12月8日 03:30");
        assert_eq!(rows[1].value, "¥86.20");
        assert_eq!(rows[1].detail, "总额 ¥100.00");
    }
}
