use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    str::FromStr,
};

use crate::SwitchError;

/// 支持配置切换的目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    ClaudeCode,
    Codex,
}

impl Target {
    pub const ALL: [Self; 2] = [Self::ClaudeCode, Self::Codex];

    /// `profiles.target`、`switch_log.target` 与备份子目录使用的标识。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    /// 产出该目标用量记录的插件 id。
    pub fn plugin_id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
        }
    }

    /// `profiles.models` 可用的键。`default` 为主模型，其余为分档模型。
    pub fn model_keys(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeCode => &["default", "opus", "sonnet", "haiku", "fable"],
            Self::Codex => &["default"],
        }
    }

    /// 配置文件位置。`env` 读取环境变量，空值视为未设置。
    pub fn config_path(self, env: impl Fn(&str) -> Option<OsString>, home: &Path) -> PathBuf {
        let (variable, directory, file) = match self {
            Self::ClaudeCode => ("CLAUDE_CONFIG_DIR", ".claude", "settings.json"),
            Self::Codex => ("CODEX_HOME", ".codex", "config.toml"),
        };
        env(variable)
            .filter(|value| !value.is_empty())
            .map_or_else(|| home.join(directory), PathBuf::from)
            .join(file)
    }
}

impl FromStr for Target {
    type Err = SwitchError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|target| target.as_str() == value)
            .ok_or_else(|| SwitchError::UnknownTarget(value.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_path_uses_override_and_falls_back_to_home() {
        let home = Path::new("example-home");
        let unset = |_: &str| None;
        let empty = |_: &str| Some(OsString::new());
        for (target, variable, directory, file) in [
            (
                Target::ClaudeCode,
                "CLAUDE_CONFIG_DIR",
                ".claude",
                "settings.json",
            ),
            (Target::Codex, "CODEX_HOME", ".codex", "config.toml"),
        ] {
            let expected = home.join(directory).join(file);
            assert_eq!(target.config_path(unset, home), expected);
            assert_eq!(target.config_path(empty, home), expected);
            let set = |name: &str| (name == variable).then(|| OsString::from("example-override"));
            assert_eq!(
                target.config_path(set, home),
                Path::new("example-override").join(file)
            );
        }
    }

    #[test]
    fn identifiers_round_trip_and_map_to_plugins() {
        assert_eq!(
            Target::ALL.map(|target| (target.as_str(), target.plugin_id())),
            [("claude_code", "claude-code"), ("codex", "codex")]
        );
        for target in Target::ALL {
            assert_eq!(target.as_str().parse::<Target>().unwrap(), target);
        }
        assert!(matches!(
            "claude-code".parse::<Target>(),
            Err(SwitchError::UnknownTarget(_))
        ));
    }
}
