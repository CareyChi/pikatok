use std::{fs, io, path::Path, str::Utf8Error};

use serde::{Deserialize, Deserializer, Serialize, de};
use toml_edit::{DocumentMut, Item, de::Error as DecodeError, ser};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub general: General,
    pub money: Money,
    pub quota: Quota,
    pub alerts: Alerts,
    pub window: WindowSettings,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct WindowSettings {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct General {
    pub language: Language,
    pub theme: Theme,
    pub autostart: bool,
}

/// 界面语言：内置简体中文 `zh-CN` 或某个语言插件的 id（plugin-spec.md §13、data-model.md §3）。
/// 取值不受校验：所选插件不可用时界面用内置中文，设置值保留。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct Language(String);

impl Default for Language {
    fn default() -> Self {
        Self(crate::i18n::BUILTIN_LANGUAGE.to_owned())
    }
}

impl Language {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_builtin(&self) -> bool {
        self.0 == crate::i18n::BUILTIN_LANGUAGE
    }
}

impl From<&str> for Language {
    fn from(id: &str) -> Self {
        Self(id.to_owned())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Money {
    pub display: Currency,
    #[serde(deserialize_with = "decimal_string")]
    pub usd_cny: String,
}

impl Default for Money {
    fn default() -> Self {
        Self {
            display: Currency::Usd,
            usd_cny: "7.20".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Currency {
    Usd,
    Cny,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Quota {
    #[serde(deserialize_with = "refresh_secs")]
    pub default_refresh_secs: u64,
    pub order: QuotaOrder,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            default_refresh_secs: 300,
            order: QuotaOrder::default(),
        }
    }
}

/// 额度账户的排序方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum QuotaOrder {
    /// 剩余比例升序。
    #[default]
    Remaining,
    /// 按账户的手动顺序（`accounts::manual_order`）。
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Alerts {
    pub thresholds: Vec<u64>,
    pub balance_below: Vec<BalanceThreshold>,
}

impl Default for Alerts {
    fn default() -> Self {
        Self {
            thresholds: vec![80, 95],
            balance_below: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct BalanceThreshold {
    pub currency: Currency,
    #[serde(deserialize_with = "decimal_string")]
    pub amount: String,
}

fn decimal_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    value.parse::<model::Decimal>().map_err(de::Error::custom)?;
    Ok(value)
}

fn refresh_secs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let secs = u64::deserialize(deserializer)?;
    if secs < 60 {
        return Err(de::Error::custom("刷新间隔不能少于 60 秒"));
    }
    Ok(secs)
}

#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct ParseIssue {
    /// 从 1 开始的行号与列号。
    pub line: usize,
    pub column: usize,
    #[source]
    pub source: ParseError,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error(transparent)]
    Toml(#[from] DecodeError),
    #[error("设置文件包含无效的 UTF-8")]
    Utf8(#[source] Utf8Error),
}

impl ParseIssue {
    fn at(prefix: &str, source: ParseError) -> Self {
        let line = prefix.bytes().filter(|&byte| byte == b'\n').count() + 1;
        let column = prefix.rsplit('\n').next().unwrap_or("").chars().count() + 1;
        Self {
            line,
            column,
            source,
        }
    }

    fn toml(text: &str, source: DecodeError) -> Self {
        let offset = source.span().map_or(0, |span| span.start);
        Self::at(&text[..offset], source.into())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Parse(#[from] ParseIssue),
    #[error("无法生成设置文件")]
    Encode(#[from] ser::Error),
    #[error("无法编辑设置文件")]
    Edit(#[from] toml_edit::TomlError),
}

impl Settings {
    pub fn load(path: &Path) -> Result<(Self, Option<ParseIssue>), SettingsError> {
        match read_settings(path).and_then(|text| decode_settings(&text).map_err(Into::into)) {
            Ok(settings) => Ok((settings, None)),
            Err(SettingsError::Parse(issue)) => Ok((Self::default(), Some(issue))),
            Err(err) => Err(err),
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), SettingsError> {
        let text = read_settings(path)?;
        let current = decode_settings(&text)?;
        let old = ser::to_document(&current)?;
        let new = ser::to_document(self)?;
        let mut edited: DocumentMut = text.parse()?;
        let mut changed = false;

        for (section, values) in new.iter() {
            for (key, value) in values
                .as_table_like()
                .into_iter()
                .flat_map(|table| table.iter())
            {
                if old
                    .get(section)
                    .and_then(|table| table.get(key))
                    .map(ToString::to_string)
                    .as_deref()
                    == Some(value.to_string().as_str())
                {
                    continue;
                }

                if !edited.contains_key(section) {
                    edited[section] = Item::Table(toml_edit::Table::new());
                }
                if let Some(table) = edited[section].as_table_like_mut() {
                    let mut value = value.clone();
                    if let Some(existing) = table.get_mut(key) {
                        if let (Some(old), Some(new)) = (existing.as_value(), value.as_value_mut())
                        {
                            *new.decor_mut() = old.decor().clone();
                        }
                        *existing = value;
                    } else {
                        table.insert(key, value);
                    }
                    changed = true;
                }
            }
        }

        if changed {
            let updated = edited.to_string();
            decode_settings(&updated)?;
            fs::write(path, updated)?;
        }
        Ok(())
    }
}

fn decode_settings(text: &str) -> Result<Settings, ParseIssue> {
    toml_edit::de::from_str(text).map_err(|source| ParseIssue::toml(text, source))
}

fn read_settings(path: &Path) -> Result<String, SettingsError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(err) => return Err(err.into()),
    };
    String::from_utf8(bytes).map_err(|err| {
        let source = err.utf8_error();
        let prefix = String::from_utf8_lossy(&err.as_bytes()[..source.valid_up_to()]);
        ParseIssue::at(&prefix, ParseError::Utf8(source)).into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging::tests::TempDir;

    #[test]
    fn absent_file_uses_documented_defaults() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let (settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(settings.general.language.as_str(), "zh-CN");
        assert!(matches!(settings.general.theme, Theme::System));
        assert!(!settings.general.autostart);
        assert!(matches!(settings.money.display, Currency::Usd));
        assert_eq!(settings.money.usd_cny, "7.20");
        assert_eq!(settings.quota.default_refresh_secs, 300);
        assert_eq!(settings.quota.order, QuotaOrder::Remaining);
        assert_eq!(settings.alerts.thresholds, [80, 95]);
        assert!(settings.alerts.balance_below.is_empty());
    }

    #[test]
    fn save_only_edits_changed_keys_and_preserves_comments() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let text = "# settings\n[general]\n# appearance\n\"theme\" = 'light' # theme\ncustom = 2\n\n[extra]\nkeep = true\n";
        fs::write(&path, text).unwrap();
        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        settings.general.theme = Theme::Dark;
        settings.save(&path).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text.replace("'light'", "\"dark\"")
        );
    }

    #[test]
    fn invalid_settings_report_location_without_touching_file() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        for (text, line) in [
            (&b"[general]\nautostart = true\ntheme = ]\n"[..], 3),
            (
                &b"[general]\nautostart = true\n[quota]\ndefault_refresh_secs = 59\n"[..],
                4,
            ),
            (&b"[general]\ntheme = \"\xff\"\n"[..], 2),
        ] {
            fs::write(&path, text).unwrap();
            let (settings, issue) = Settings::load(&path).unwrap();
            assert!(!settings.general.autostart);
            assert_eq!(settings.quota.default_refresh_secs, 300);
            let issue = issue.unwrap();
            assert_eq!(issue.line, line);
            assert!(issue.column > 1);
            assert!(matches!(settings.save(&path), Err(SettingsError::Parse(_))));
            assert_eq!(fs::read(&path).unwrap(), text);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn language_keeps_a_plugin_id_that_is_not_available() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        fs::write(&path, "[general]\nlanguage = \"lang-missing\"\n").unwrap();
        let (settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(settings.general.language.as_str(), "lang-missing");
        assert!(!settings.general.language.is_builtin());
    }

    #[test]
    fn window_settings_round_trip_and_preserve_other_sections() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(settings.window, WindowSettings::default());

        settings.window = WindowSettings {
            width: Some(1120),
            height: Some(720),
            x: Some(120),
            y: Some(80),
            maximized: true,
        };
        settings.save(&path).unwrap();

        let (reloaded, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(reloaded.window, settings.window);
    }
}
