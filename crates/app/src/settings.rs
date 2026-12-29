use std::{fs, io, path::Path, str::Utf8Error};

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use toml_edit::{DocumentMut, Item, de::Error as DecodeError, ser};

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub general: General,
    pub money: Money,
    pub pricing: PricingSettings,
    #[serde(deserialize_with = "overview")]
    pub overview: Overview,
    pub quota: Quota,
    pub plugins: Plugins,
    pub update: UpdateSettings,
    pub developer: DeveloperSettings,
    pub alerts: Alerts,
    pub window: WindowSettings,
}

/// 概览所选的时间范围（data-model.md §3）。切到其他选项时保留自定义起止。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Overview {
    pub range: OverviewRange,
    /// 自定义起点：本地时间，精确到分钟。
    #[serde(
        deserialize_with = "read_local_minute",
        serialize_with = "write_local_minute",
        skip_serializing_if = "Option::is_none"
    )]
    pub custom_start: Option<DateTime>,
    #[serde(
        deserialize_with = "read_local_minute",
        serialize_with = "write_local_minute",
        skip_serializing_if = "Option::is_none"
    )]
    pub custom_end: Option<DateTime>,
    /// 终点随当前时刻，忽略 `custom_end`。
    pub custom_end_now: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum OverviewRange {
    #[serde(rename = "today")]
    Today,
    #[serde(rename = "24h")]
    Last24Hours,
    #[default]
    #[serde(rename = "7d")]
    Last7Days,
    #[serde(rename = "30d")]
    Last30Days,
    #[serde(rename = "month")]
    ThisMonth,
    #[serde(rename = "all")]
    All,
    #[serde(rename = "custom")]
    Custom,
}

const LOCAL_MINUTE: &str = "%Y-%m-%dT%H:%M";

fn read_local_minute<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<DateTime>, D::Error> {
    let value = String::deserialize(deserializer)?;
    DateTime::strptime(LOCAL_MINUTE, &value)
        .map(Some)
        .map_err(de::Error::custom)
}

fn write_local_minute<S: Serializer>(
    value: &Option<DateTime>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value
        .map(|value| value.strftime(LOCAL_MINUTE).to_string())
        .serialize(serializer)
}

/// 选中自定义范围时起止必须齐全且开始早于结束。
fn overview<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Overview, D::Error> {
    let overview = Overview::deserialize(deserializer)?;
    let complete = match (overview.custom_start, overview.custom_end) {
        (Some(_), _) if overview.custom_end_now => true,
        (Some(start), Some(end)) => start < end,
        _ => false,
    };
    if overview.range == OverviewRange::Custom && !complete {
        return Err(de::Error::custom(
            "自定义时间范围需要开始时间与晚于它的结束时间（或结束时间为现在）",
        ));
    }
    Ok(overview)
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

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct General {
    pub language: Language,
    pub theme: Theme,
    pub autostart: bool,
    pub show_first_token: bool,
    /// 本机用量的定时重扫间隔（秒），取 2、5、10、30、60。
    #[serde(deserialize_with = "usage_refresh_secs")]
    pub usage_refresh_secs: u64,
}

impl Default for General {
    fn default() -> Self {
        Self {
            language: Language::default(),
            theme: Theme::default(),
            autostart: false,
            show_first_token: false,
            usage_refresh_secs: 5,
        }
    }
}

pub const DEFAULT_PRICE_REFRESH_MINUTES: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct PricingSettings {
    pub peak_pricing: bool,
    #[serde(deserialize_with = "price_refresh_minutes")]
    pub refresh_minutes: u64,
}

impl Default for PricingSettings {
    fn default() -> Self {
        Self {
            peak_pricing: true,
            refresh_minutes: DEFAULT_PRICE_REFRESH_MINUTES,
        }
    }
}

fn price_refresh_minutes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let minutes = u64::deserialize(deserializer)?;
    if ![5, 10, 30, 60].contains(&minutes) {
        return Err(de::Error::custom(
            "定价自动获取间隔只能是 5、10、30、60 分钟",
        ));
    }
    Ok(minutes)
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
}

impl Default for Money {
    fn default() -> Self {
        Self {
            display: Currency::Usd,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Currency {
    Usd,
    Cny,
    Eur,
    Jpy,
    Gbp,
    Hkd,
    Twd,
    Krw,
    Sgd,
}

impl Currency {
    /// 支持的全部展示币种，顺序与界面下拉选项一致（ui.md §4.6）。
    pub const ALL: [Self; 9] = [
        Self::Usd,
        Self::Cny,
        Self::Eur,
        Self::Jpy,
        Self::Gbp,
        Self::Hkd,
        Self::Twd,
        Self::Krw,
        Self::Sgd,
    ];

    /// 在 [`Self::ALL`] 中的固定索引。
    pub const fn index(self) -> usize {
        match self {
            Self::Usd => 0,
            Self::Cny => 1,
            Self::Eur => 2,
            Self::Jpy => 3,
            Self::Gbp => 4,
            Self::Hkd => 5,
            Self::Twd => 6,
            Self::Krw => 7,
            Self::Sgd => 8,
        }
    }

    /// ISO 4217 大写代码。
    pub const fn code(self) -> &'static str {
        match self {
            Self::Usd => "USD",
            Self::Cny => "CNY",
            Self::Eur => "EUR",
            Self::Jpy => "JPY",
            Self::Gbp => "GBP",
            Self::Hkd => "HKD",
            Self::Twd => "TWD",
            Self::Krw => "KRW",
            Self::Sgd => "SGD",
        }
    }

    /// 按大写代码解析展示币种。
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "USD" => Some(Self::Usd),
            "CNY" => Some(Self::Cny),
            "EUR" => Some(Self::Eur),
            "JPY" => Some(Self::Jpy),
            "GBP" => Some(Self::Gbp),
            "HKD" => Some(Self::Hkd),
            "TWD" => Some(Self::Twd),
            "KRW" => Some(Self::Krw),
            "SGD" => Some(Self::Sgd),
            _ => None,
        }
    }

    /// 界面展示符号（ui.md §5）。
    pub const fn symbol(self) -> &'static str {
        match self {
            Self::Usd => "$",
            Self::Cny => "¥",
            Self::Eur => "€",
            Self::Jpy => "円",
            Self::Gbp => "£",
            Self::Hkd => "HK$",
            Self::Twd => "NT$",
            Self::Krw => "₩",
            Self::Sgd => "S$",
        }
    }

    /// 从领域层币种转换到展示币种。
    pub const fn from_model(currency: model::Currency) -> Self {
        match currency {
            model::Currency::Usd => Self::Usd,
            model::Currency::Cny => Self::Cny,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Quota {
    #[serde(deserialize_with = "refresh_secs")]
    pub default_refresh_secs: u64,
    /// 未单独设置间隔的账户使用的额度查询间隔（秒），优先于插件建议值；0 为仅手动，
    /// `None` 时按插件建议值与 `default_refresh_secs`。
    #[serde(deserialize_with = "quota_refresh_secs")]
    pub quota_refresh_secs: Option<u32>,
    pub order: QuotaOrder,
    #[serde(
        deserialize_with = "read_last_refresh_at",
        serialize_with = "write_last_refresh_at",
        skip_serializing_if = "Option::is_none"
    )]
    last_refresh_at: Option<Timestamp>,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            default_refresh_secs: 300,
            quota_refresh_secs: None,
            order: QuotaOrder::default(),
            last_refresh_at: None,
        }
    }
}

impl Quota {
    pub fn last_refresh_at(&self) -> Option<Timestamp> {
        self.last_refresh_at
    }

    pub fn set_last_refresh_at(&mut self, at: Option<Timestamp>) {
        self.last_refresh_at = at;
    }
}

fn read_last_refresh_at<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Timestamp>, D::Error> {
    let value = String::deserialize(deserializer)?;
    value.parse().map(Some).map_err(de::Error::custom)
}

fn write_last_refresh_at<S: Serializer>(
    value: &Option<Timestamp>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value
        .map(|at| {
            at.to_zoned(TimeZone::system())
                .strftime("%Y-%m-%dT%H:%M:%S%:z")
                .to_string()
        })
        .serialize(serializer)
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

/// 插件排序设置（data-model.md §3）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Plugins {
    pub order: Vec<String>,
}

/// 软件更新设置（data-model.md §3）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct UpdateSettings {
    #[serde(deserialize_with = "update_check_minutes")]
    pub check_minutes: u64,
    pub automatic: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<UpdateChannel>,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self {
            check_minutes: 5,
            automatic: false,
            channel: None,
        }
    }
}

fn update_check_minutes<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let minutes = u64::deserialize(deserializer)?;
    if ![5, 10, 30, 60].contains(&minutes) {
        return Err(de::Error::custom("更新检测频率只能是 5、10、30、60 分钟"));
    }
    Ok(minutes)
}

impl UpdateSettings {
    pub fn channel_for(&self, version: &str) -> UpdateChannel {
        self.channel.unwrap_or_else(|| {
            if crate::update_service::is_valid_build_version(version) {
                UpdateChannel::Nightly
            } else {
                UpdateChannel::Release
            }
        })
    }

    pub fn automatic_for(&self, version: &str) -> bool {
        self.channel_for(version) == UpdateChannel::Nightly || self.automatic
    }
}

pub const DEFAULT_LOG_DAYS: u32 = 7;
pub const DEFAULT_LOG_MAX_MB: u32 = 10;

/// 开发者设置（data-model.md §3）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct DeveloperSettings {
    pub unlocked: bool,
    pub simulate_update: bool,
    pub tab_focus: bool,
    pub enhanced_readability: bool,
    pub tray_icon: TrayIconStyle,
    #[serde(deserialize_with = "log_days")]
    pub log_days: u32,
    #[serde(deserialize_with = "log_max_mb")]
    pub log_max_mb: u32,
}

impl Default for DeveloperSettings {
    fn default() -> Self {
        Self {
            unlocked: false,
            simulate_update: false,
            tab_focus: false,
            enhanced_readability: true,
            tray_icon: TrayIconStyle::default(),
            log_days: DEFAULT_LOG_DAYS,
            log_max_mb: DEFAULT_LOG_MAX_MB,
        }
    }
}

fn log_days<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let days = u32::deserialize(deserializer)?;
    if ![1, 3, 7, 14, 30].contains(&days) {
        return Err(de::Error::custom("日志保留天数只能是 1、3、7、14、30 天"));
    }
    Ok(days)
}

fn log_max_mb<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let mb = u32::deserialize(deserializer)?;
    if ![5, 10, 20, 50].contains(&mb) {
        return Err(de::Error::custom("日志大小上限只能是 5、10、20、50 MB"));
    }
    Ok(mb)
}

/// 托盘图标样式（ui.md §3.1）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TrayIconStyle {
    /// 固定的应用图标。
    #[default]
    App,
    /// 按剩余额度绘制的电池。
    Battery,
}

/// 软件更新通道。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Release,
    Nightly,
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

/// 余额阈值币种（data-model.md §3），与额度来源余额币种一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum BalanceCurrency {
    Usd,
    Cny,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct BalanceThreshold {
    pub currency: BalanceCurrency,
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

fn quota_refresh_secs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    let secs = u32::deserialize(deserializer)?;
    if (1..60).contains(&secs) {
        return Err(de::Error::custom("刷新间隔不能少于 60 秒，0 表示仅手动"));
    }
    Ok(Some(secs))
}

fn usage_refresh_secs<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let secs = u64::deserialize(deserializer)?;
    if ![2, 5, 10, 30, 60].contains(&secs) {
        return Err(de::Error::custom("手动刷新间隔只能是 2、5、10、30、60 秒"));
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

        // 值变回“未设置”的键从文件中删除。
        for (section, values) in old.iter() {
            for (key, _) in values
                .as_table_like()
                .into_iter()
                .flat_map(|table| table.iter())
            {
                if new.get(section).and_then(|table| table.get(key)).is_none()
                    && let Some(table) = edited.get_mut(section).and_then(Item::as_table_like_mut)
                {
                    changed |= table.remove(key).is_some();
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
        assert_eq!(settings.overview.range, OverviewRange::Last7Days);
        assert_eq!(settings.overview.custom_start, None);
        assert_eq!(settings.overview.custom_end, None);
        assert!(!settings.overview.custom_end_now);
        assert_eq!(settings.general.usage_refresh_secs, 5);
        assert_eq!(settings.quota.default_refresh_secs, 300);
        assert_eq!(settings.quota.quota_refresh_secs, None);
        assert_eq!(settings.quota.order, QuotaOrder::Remaining);
        assert_eq!(settings.quota.last_refresh_at(), None);
        assert!(settings.plugins.order.is_empty());
        assert!(!settings.update.automatic);
        assert_eq!(settings.update.channel, None);
        assert_eq!(settings.alerts.thresholds, [80, 95]);
        assert!(settings.alerts.balance_below.is_empty());
    }

    #[test]
    fn last_refresh_at_round_trips_with_local_offset_and_can_be_cleared() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let at: Timestamp = "2026-12-12T03:30:05Z".parse().unwrap();
        let mut settings = Settings::default();
        settings.quota.set_last_refresh_at(Some(at));
        settings.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        let document: DocumentMut = text.parse().unwrap();
        let written = document["quota"]["last_refresh_at"].as_str().unwrap();
        let expected = at
            .to_zoned(TimeZone::system())
            .strftime("%Y-%m-%dT%H:%M:%S%:z")
            .to_string();
        assert_eq!(written, expected);
        let bytes = written.as_bytes();
        assert_eq!(bytes.len(), 25);
        for (index, separator) in [
            (4, b'-'),
            (7, b'-'),
            (10, b'T'),
            (13, b':'),
            (16, b':'),
            (22, b':'),
        ] {
            assert_eq!(bytes[index], separator);
        }
        assert!(matches!(bytes[19], b'+' | b'-'));
        assert!(bytes.iter().enumerate().all(|(index, byte)| {
            [4, 7, 10, 13, 16, 19, 22].contains(&index) || byte.is_ascii_digit()
        }));
        let (loaded, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(loaded.quota.last_refresh_at(), Some(at));

        settings.quota.set_last_refresh_at(None);
        settings.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let document: DocumentMut = text.parse().unwrap();
        assert!(document["quota"].get("last_refresh_at").is_none());
    }

    #[test]
    fn invalid_last_refresh_at_reports_parse_issue() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let text = "[quota]\nlast_refresh_at = \"invalid\"\n";
        fs::write(&path, text).unwrap();
        let (settings, issue) = Settings::load(&path).unwrap();
        assert_eq!(settings.quota.last_refresh_at(), None);
        assert_eq!(issue.unwrap().line, 2);
        assert!(matches!(settings.save(&path), Err(SettingsError::Parse(_))));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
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
    fn refresh_intervals_are_validated() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        for secs in [2, 5, 10, 30, 60] {
            fs::write(&path, format!("[general]\nusage_refresh_secs = {secs}\n")).unwrap();
            let (settings, issue) = Settings::load(&path).unwrap();
            assert!(issue.is_none());
            assert_eq!(settings.general.usage_refresh_secs, secs);
        }
        for secs in [0, 60, 900] {
            fs::write(&path, format!("[quota]\nquota_refresh_secs = {secs}\n")).unwrap();
            let (settings, issue) = Settings::load(&path).unwrap();
            assert!(issue.is_none());
            assert_eq!(settings.quota.quota_refresh_secs, Some(secs));
        }
        for text in [
            "[general]\nusage_refresh_secs = 0\n",
            "[general]\nusage_refresh_secs = 3\n",
            "[quota]\nquota_refresh_secs = 1\n",
            "[quota]\nquota_refresh_secs = 59\n",
        ] {
            fs::write(&path, text).unwrap();
            let (settings, issue) = Settings::load(&path).unwrap();
            assert_eq!(issue.unwrap().line, 2, "{text}");
            assert_eq!(settings, Settings::default());
        }
    }

    #[test]
    fn batch4_settings_default_round_trip_and_reject_invalid_values() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        fs::write(&path, "[developer]\ncustom = 9 # keep\n").unwrap();
        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert!(settings.pricing.peak_pricing);
        assert_eq!(settings.pricing.refresh_minutes, 30);
        assert!(!settings.developer.tab_focus);
        assert!(settings.developer.enhanced_readability);
        assert!(!settings.general.show_first_token);
        settings.developer.enhanced_readability = false;
        settings.general.show_first_token = true;
        settings.developer.tab_focus = true;
        settings.pricing.peak_pricing = false;
        for minutes in [5, 10, 30, 60] {
            settings.pricing.refresh_minutes = minutes;
            settings.save(&path).unwrap();
            assert_eq!(Settings::load(&path).unwrap().0, settings);
            assert!(
                fs::read_to_string(&path)
                    .unwrap()
                    .contains("custom = 9 # keep")
            );
        }
        for invalid in ["0", "6", "-1", "5.5", "\"10\""] {
            let input = format!("[pricing]\nrefresh_minutes = {invalid}\n");
            fs::write(&path, &input).unwrap();
            assert_eq!(Settings::load(&path).unwrap().1.unwrap().line, 2);
            assert!(settings.save(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), input);
        }
    }

    #[test]
    fn update_check_interval_round_trips_and_rejects_invalid_values() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(settings.update.check_minutes, 5);
        for minutes in [5, 10, 30, 60] {
            settings.update.check_minutes = minutes;
            settings.save(&path).unwrap();
            assert_eq!(
                Settings::load(&path).unwrap().0.update.check_minutes,
                minutes
            );
        }
        for invalid in ["0", "6", "-1", "5.5", "\"10\""] {
            let input = format!("[update]\ncheck_minutes = {invalid}\n");
            fs::write(&path, &input).unwrap();
            let (fallback, issue) = Settings::load(&path).unwrap();
            assert_eq!(issue.unwrap().line, 2);
            assert_eq!(fallback, Settings::default());
            assert!(settings.save(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), input);
        }
    }

    #[test]
    fn clearing_the_quota_interval_removes_its_key() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let text = "[quota]\norder = \"manual\"\ncustom = 2\n";
        fs::write(&path, text).unwrap();
        let (mut settings, _) = Settings::load(&path).unwrap();
        settings.quota.quota_refresh_secs = Some(0);
        settings.save(&path).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{text}quota_refresh_secs = 0\n")
        );
        settings.quota.quota_refresh_secs = None;
        settings.save(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn overview_range_round_trips_and_drops_cleared_end() {
        use jiff::civil::date;

        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let (mut settings, _) = Settings::load(&path).unwrap();
        settings.overview = Overview {
            range: OverviewRange::Custom,
            custom_start: Some(date(2026, 11, 10).at(0, 0, 0, 0)),
            custom_end: Some(date(2026, 12, 9).at(2, 14, 0, 0)),
            custom_end_now: false,
        };
        settings.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("range = \"custom\""), "{text}");
        assert!(
            text.contains("custom_start = \"2026-11-10T00:00\""),
            "{text}"
        );
        assert!(text.contains("custom_end = \"2026-12-09T02:14\""), "{text}");
        let (reloaded, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(reloaded.overview, settings.overview);

        settings.overview.custom_end = None;
        settings.overview.custom_end_now = true;
        settings.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("custom_end ="), "{text}");
        assert_eq!(Settings::load(&path).unwrap().0.overview, settings.overview);

        // 不完整的自定义范围不写入文件。
        settings.overview.custom_start = None;
        assert!(matches!(settings.save(&path), Err(SettingsError::Parse(_))));
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn overview_range_values_are_validated() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        for (value, range) in [
            ("today", OverviewRange::Today),
            ("24h", OverviewRange::Last24Hours),
            ("7d", OverviewRange::Last7Days),
            ("30d", OverviewRange::Last30Days),
            ("month", OverviewRange::ThisMonth),
            ("all", OverviewRange::All),
        ] {
            fs::write(&path, format!("[overview]\nrange = \"{value}\"\n")).unwrap();
            let (settings, issue) = Settings::load(&path).unwrap();
            assert!(issue.is_none());
            assert_eq!(settings.overview.range, range);
            settings.save(&path).unwrap();
            assert!(
                fs::read_to_string(&path)
                    .unwrap()
                    .contains(&format!("range = \"{value}\""))
            );
            assert_eq!(Settings::load(&path).unwrap().0.overview.range, range);
        }
        for body in [
            "range = \"week\"",
            "custom_start = \"2026-11-10 00:00\"",
            "custom_start = \"2026-11-31T00:00\"",
            "custom_end = \"2026-11-10\"",
            "range = \"custom\"",
            "range = \"custom\"\ncustom_start = \"2026-11-10T00:00\"",
            "range = \"custom\"\ncustom_start = \"2026-11-10T08:00\"\ncustom_end = \"2026-11-10T08:00\"",
        ] {
            fs::write(&path, format!("[overview]\n{body}\n")).unwrap();
            let (settings, issue) = Settings::load(&path).unwrap();
            assert!(issue.is_some(), "{body}");
            assert_eq!(settings, Settings::default());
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

    #[test]
    fn implicit_update_channel_follows_build_until_user_selects() {
        let update = UpdateSettings::default();
        assert_eq!(update.channel_for("0.1.0"), UpdateChannel::Release);
        assert_eq!(update.channel_for("0.1.0+0123abcd"), UpdateChannel::Nightly);
        assert!(!update.automatic_for("0.1.0"));
        assert!(update.automatic_for("0.1.0+0123abcd"));
        let raw = ser::to_string(&update).unwrap();
        assert!(!raw.contains("channel"));
        let mut explicit = UpdateSettings {
            automatic: false,
            channel: Some(UpdateChannel::Nightly),
            ..UpdateSettings::default()
        };
        assert!(explicit.automatic_for("0.1.0"));
        assert!(!explicit.automatic);
        explicit.channel = Some(UpdateChannel::Release);
        assert!(!explicit.automatic_for("0.1.0+0123abcd"));
        let saved = ser::to_string(&explicit).unwrap();
        assert!(saved.contains("channel = \"release\""));
    }

    #[test]
    fn plugins_and_update_default_for_legacy_file_and_round_trip() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let legacy = "[general]\ntheme = \"dark\"\nkeep = 1\n";
        fs::write(&path, legacy).unwrap();

        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert!(settings.plugins.order.is_empty());
        assert!(!settings.update.automatic);
        assert_eq!(settings.update.channel, None);

        settings.plugins.order = vec!["codex".into(), "claude-code".into()];
        settings.update.automatic = true;
        settings.update.channel = Some(UpdateChannel::Nightly);
        settings.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("keep = 1"), "{text}");
        assert!(text.contains("channel = \"nightly\""), "{text}");

        let (reloaded, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(reloaded.plugins.order, ["codex", "claude-code"]);
        assert!(reloaded.update.automatic);
        assert_eq!(reloaded.update.channel, Some(UpdateChannel::Nightly));

        // 非法更新通道报错且不覆盖原文件。
        let invalid = "[update]\nchannel = \"beta\"\n";
        fs::write(&path, invalid).unwrap();
        let (fallback, issue) = Settings::load(&path).unwrap();
        assert_eq!(issue.unwrap().line, 2);
        assert_eq!(fallback, Settings::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }

    #[test]
    fn developer_settings_default_and_round_trip() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        fs::write(&path, "[general]\n").unwrap();

        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert!(!settings.developer.unlocked);
        assert!(!settings.developer.simulate_update);
        assert_eq!(settings.developer.tray_icon, TrayIconStyle::App);
        assert_eq!(settings.developer.log_days, DEFAULT_LOG_DAYS);
        assert_eq!(settings.developer.log_max_mb, DEFAULT_LOG_MAX_MB);

        settings.developer.unlocked = true;
        settings.developer.simulate_update = true;
        settings.developer.tray_icon = TrayIconStyle::Battery;
        settings.developer.log_days = 14;
        settings.developer.log_max_mb = 20;
        settings.save(&path).unwrap();

        let (reloaded, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(reloaded.developer, settings.developer);
    }

    #[test]
    fn log_limits_round_trip_and_reject_invalid_values() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(settings.developer.log_days, 7);
        assert_eq!(settings.developer.log_max_mb, 10);

        for days in [1, 3, 7, 14, 30] {
            settings.developer.log_days = days;
            settings.save(&path).unwrap();
            assert_eq!(Settings::load(&path).unwrap().0.developer.log_days, days);
        }
        for max_mb in [5, 10, 20, 50] {
            settings.developer.log_max_mb = max_mb;
            settings.save(&path).unwrap();
            assert_eq!(
                Settings::load(&path).unwrap().0.developer.log_max_mb,
                max_mb
            );
        }

        for invalid in ["0", "2", "15", "-1", "\"7\""] {
            let input = format!("[developer]\nlog_days = {invalid}\n");
            fs::write(&path, &input).unwrap();
            let (fallback, issue) = Settings::load(&path).unwrap();
            assert_eq!(issue.unwrap().line, 2, "{input}");
            assert_eq!(fallback, Settings::default());
            assert!(settings.save(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), input);
        }
        for invalid in ["0", "1", "15", "100", "-5", "\"10\""] {
            let input = format!("[developer]\nlog_max_mb = {invalid}\n");
            fs::write(&path, &input).unwrap();
            let (fallback, issue) = Settings::load(&path).unwrap();
            assert_eq!(issue.unwrap().line, 2, "{input}");
            assert_eq!(fallback, Settings::default());
            assert!(settings.save(&path).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), input);
        }
    }

    #[test]
    fn developer_settings_save_preserves_unknown_keys_and_comments() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let text = "# settings\n[developer]\nunlocked = true\n# toggle\nsimulate_update = true # keep\ncustom = 2\n";
        fs::write(&path, text).unwrap();
        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        settings.developer.simulate_update = false;
        settings.save(&path).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            text.replace("simulate_update = true", "simulate_update = false")
        );
    }

    #[test]
    fn all_nine_display_currencies_round_trip() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        for currency in Currency::ALL {
            fs::write(&path, "").unwrap();
            let (mut settings, issue) = Settings::load(&path).unwrap();
            assert!(issue.is_none());
            settings.money.display = currency;
            settings.save(&path).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            if currency != Currency::Usd {
                assert!(
                    text.contains(&format!("display = \"{}\"", currency.code())),
                    "{text}"
                );
            }
            let (reloaded, issue) = Settings::load(&path).unwrap();
            assert!(issue.is_none());
            assert_eq!(reloaded.money.display, currency);
        }
    }

    #[test]
    fn legacy_usd_cny_key_is_ignored_and_preserved_as_unknown() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let legacy = "[money]\ndisplay = \"CNY\"\nusd_cny = \"7.15\"\n";
        fs::write(&path, legacy).unwrap();

        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(settings.money.display, Currency::Cny);

        settings.money.display = Currency::Eur;
        settings.save(&path).unwrap();
        let updated = fs::read_to_string(&path).unwrap();
        assert!(updated.contains("display = \"EUR\""), "{updated}");
        assert!(updated.contains("usd_cny = \"7.15\""), "{updated}");
    }

    #[test]
    fn balance_threshold_currency_round_trips_and_rejects_other_currencies() {
        let dir = TempDir::new();
        let path = dir.path().join("settings.toml");
        let (mut settings, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());

        settings.alerts.balance_below = vec![
            BalanceThreshold {
                currency: BalanceCurrency::Usd,
                amount: "5".into(),
            },
            BalanceThreshold {
                currency: BalanceCurrency::Cny,
                amount: "35.5".into(),
            },
        ];
        settings.save(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("currency = \"USD\""), "{text}");
        assert!(text.contains("currency = \"CNY\""), "{text}");

        let (reloaded, issue) = Settings::load(&path).unwrap();
        assert!(issue.is_none());
        assert_eq!(reloaded.alerts.balance_below, settings.alerts.balance_below);

        // 非 USD/CNY 的余额阈值币种报错且不覆盖原文件。
        let invalid = "[alerts]\nbalance_below = [{ currency = \"EUR\", amount = \"5\" }]\n";
        fs::write(&path, invalid).unwrap();
        let (fallback, issue) = Settings::load(&path).unwrap();
        assert_eq!(issue.unwrap().line, 2);
        assert_eq!(fallback, Settings::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
    }
}
