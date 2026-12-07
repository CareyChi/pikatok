//! 配置表单的校验与取值换算。

use std::collections::BTreeSet;

use serde_json::{Map, Value};
use switch::Target;

use super::super::{accounts::is_web_url, parse_rate_nano};
use crate::{profiles::ProfileForm, secrets::Secret};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldError {
    Required,
    Url,
    Number,
    Duplicate,
    Json,
}

/// 一行额外项的填写内容。`json` 为真时值按 JSON 解析，否则按原样作为字符串。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraInput {
    pub name: String,
    pub value: String,
    pub json: bool,
}

#[derive(Debug, Clone)]
pub struct FormInput {
    pub id: i64,
    pub target: Target,
    pub name: String,
    pub base_url: String,
    pub secret: String,
    /// 配置已保存了密钥，留空沿用。
    pub secret_stored: bool,
    /// （模型键，填写值）。
    pub models: Vec<(String, String)>,
    pub extras: Vec<ExtraInput>,
    pub multiplier: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormErrors {
    pub name: Option<FieldError>,
    pub base_url: Option<FieldError>,
    pub secret: Option<FieldError>,
    /// 与 `FormInput::extras` 一一对应：（名称错误，值错误）。
    pub extras: Vec<(Option<FieldError>, Option<FieldError>)>,
    pub multiplier: Option<FieldError>,
}

impl FormErrors {
    fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.base_url.is_none()
            && self.secret.is_none()
            && self.multiplier.is_none()
            && self.extras.iter().all(|row| *row == (None, None))
    }
}

/// 校验全部输入并生成提交内容。接口地址为空表示官方登录，不检查密钥与额外项。
pub fn submit(input: &FormInput) -> Result<ProfileForm, FormErrors> {
    let mut errors = FormErrors {
        extras: vec![(None, None); input.extras.len()],
        ..FormErrors::default()
    };
    let name = input.name.trim();
    if name.is_empty() {
        errors.name = Some(FieldError::Required);
    }
    let base_url = input.base_url.trim();
    let custom = !base_url.is_empty();
    let mut models = Map::new();
    let mut extra = Map::new();
    if custom {
        if !is_web_url(base_url) {
            errors.base_url = Some(FieldError::Url);
        }
        // 自定义接口必须有密钥（dev-core.md §8.1）。
        if input.secret.is_empty() && !input.secret_stored {
            errors.secret = Some(FieldError::Required);
        }
        for (key, value) in &input.models {
            let value = value.trim();
            if !value.is_empty() {
                models.insert(key.clone(), value.into());
            }
        }
        let mut names = BTreeSet::new();
        for (row, error) in input.extras.iter().zip(&mut errors.extras) {
            let name = row.name.trim();
            if name.is_empty() {
                error.0 = Some(FieldError::Required);
            } else if !names.insert(name) {
                error.0 = Some(FieldError::Duplicate);
            }
            let value = if row.json {
                serde_json::from_str(&row.value)
            } else {
                Ok(Value::from(row.value.as_str()))
            };
            match value {
                Ok(value) => {
                    extra.insert(name.to_owned(), value);
                }
                Err(_) => error.1 = Some(FieldError::Json),
            }
        }
    }
    let multiplier_ppm = parse_multiplier(&input.multiplier);
    if multiplier_ppm.is_none() {
        errors.multiplier = Some(FieldError::Number);
    }

    match multiplier_ppm {
        Some(multiplier_ppm) if errors.is_empty() => Ok(ProfileForm {
            id: input.id,
            target: input.target,
            name: name.to_owned(),
            base_url: custom.then(|| base_url.to_owned()),
            secret: (custom && !input.secret.is_empty()).then(|| Secret::new(&input.secret)),
            models,
            extra,
            multiplier_ppm,
        }),
        _ => Err(errors),
    }
}

/// 正的十进制倍率转百万分比，最多六位小数。
fn parse_multiplier(text: &str) -> Option<u32> {
    let nano = parse_rate_nano(text)?;
    (nano % 1000 == 0)
        .then(|| u32::try_from(nano / 1000).ok())
        .flatten()
}

pub fn multiplier_text(ppm: u32) -> String {
    let (whole, fraction) = (ppm / 1_000_000, ppm % 1_000_000);
    if fraction == 0 {
        return whole.to_string();
    }
    let fraction = format!("{fraction:06}");
    format!("{whole}.{}", fraction.trim_end_matches('0'))
}

/// 已保存的额外项值在表单中的填写内容。
pub fn extra_input(name: &str, value: &Value) -> ExtraInput {
    let (value, json) = match value {
        Value::String(text) => (text.clone(), false),
        other => (other.to_string(), true),
    };
    ExtraInput {
        name: name.to_owned(),
        value,
        json,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn input() -> FormInput {
        FormInput {
            id: 0,
            target: Target::ALL[0],
            name: " 示例中转 ".into(),
            base_url: "https://api.example.com/v1".into(),
            secret: "example-key".into(),
            secret_stored: false,
            models: vec![
                ("default".into(), "example-model".into()),
                ("opus".into(), "  ".into()),
            ],
            extras: Vec::new(),
            multiplier: "0.6".into(),
        }
    }

    #[test]
    fn custom_profile_keeps_filled_values_only() {
        let mut input = input();
        let stored = [
            ("A", json!("1")),
            ("B", json!(4)),
            ("C", json!({"x": true})),
        ];
        input.extras = stored
            .iter()
            .map(|(name, value)| extra_input(name, value))
            .collect();
        let form = submit(&input).unwrap();
        assert_eq!(form.name, "示例中转");
        assert_eq!(form.multiplier_ppm, 600_000);
        assert_eq!(
            Value::Object(form.models),
            json!({"default": "example-model"})
        );
        // 字符串与其他 JSON 值经编辑原样保留类型。
        assert_eq!(
            Value::Object(form.extra),
            json!({"A": "1", "B": 4, "C": {"x": true}})
        );
        assert_eq!(form.secret.unwrap().expose(), "example-key");
    }

    #[test]
    fn custom_profile_requires_secret_unless_stored() {
        let mut input = input();
        input.secret.clear();
        assert_eq!(
            submit(&input).unwrap_err().secret,
            Some(FieldError::Required)
        );
        input.secret_stored = true;
        assert!(submit(&input).unwrap().secret.is_none());
    }

    #[test]
    fn official_login_ignores_custom_fields() {
        let mut input = input();
        input.base_url = "  ".into();
        input.extras = vec![ExtraInput {
            name: String::new(),
            value: "{".into(),
            json: true,
        }];
        let form = submit(&input).unwrap();
        assert_eq!(form.base_url, None);
        assert!(form.secret.is_none() && form.models.is_empty() && form.extra.is_empty());
    }

    #[test]
    fn invalid_fields_are_reported_together() {
        let mut input = input();
        input.name = " ".into();
        input.base_url = "api.example.com".into();
        input.multiplier = "0".into();
        let row = |name: &str, value: &str, json| ExtraInput {
            name: name.into(),
            value: value.into(),
            json,
        };
        input.extras = vec![
            row("A", "x", false),
            row("A", "{", true),
            row("", "", false),
        ];
        let errors = submit(&input).unwrap_err();
        assert_eq!(errors.name, Some(FieldError::Required));
        assert_eq!(errors.base_url, Some(FieldError::Url));
        assert_eq!(errors.multiplier, Some(FieldError::Number));
        assert_eq!(
            errors.extras,
            [
                (None, None),
                (Some(FieldError::Duplicate), Some(FieldError::Json)),
                (Some(FieldError::Required), None),
            ]
        );
    }

    #[test]
    fn multiplier_round_trips_without_rounding() {
        for (text, ppm) in [("1", 1_000_000), ("0.6", 600_000), ("1.000001", 1_000_001)] {
            assert_eq!(parse_multiplier(text), Some(ppm));
            assert_eq!(multiplier_text(ppm), text);
        }
        for text in ["", "0", "-1", "1.0000001", "abc", "5000"] {
            assert_eq!(parse_multiplier(text), None, "{text}");
        }
    }
}
