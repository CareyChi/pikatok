use std::{fs, path::PathBuf};

use model::{Profile, SwitchLogEntry};
use serde_json::{Value, json};

use super::prepare_switch;
use crate::{
    SwitchError, Target,
    file::tests::{TestDir, at, names},
};

const SECRET: &str = "example-secret-value";

/// 临时目录里的一个目标，像界面层那样保存最后一条切换记录。
struct Client {
    dir: TestDir,
    target: Target,
    latest: Option<SwitchLogEntry>,
    second: i64,
}

impl Client {
    fn new(target: Target, content: Option<&str>) -> Self {
        let client = Self {
            dir: TestDir::new(),
            target,
            latest: None,
            second: 0,
        };
        if let Some(content) = content {
            fs::create_dir(client.home()).unwrap();
            fs::write(client.path(), content).unwrap();
        }
        client
    }

    fn home(&self) -> PathBuf {
        self.dir.0.join("client")
    }

    fn path(&self) -> PathBuf {
        let name = match self.target {
            Target::ClaudeCode => "settings.json",
            Target::Codex => "config.toml",
        };
        self.home().join(name)
    }

    fn read(&self) -> String {
        fs::read_to_string(self.path()).unwrap()
    }

    fn backups(&self) -> PathBuf {
        self.dir.data().join("backups").join(self.target.as_str())
    }

    fn apply(&mut self, profile: &Profile) -> Result<Vec<String>, SwitchError> {
        self.second += 1;
        let now = at(self.second);
        let pending = prepare_switch(self.target, &self.path(), self.latest.as_ref(), now)?;
        assert_eq!(pending.external_change(), None);
        let secret = profile.base_url.as_ref().map(|_| SECRET);
        let entry = pending.apply(profile, secret, &self.dir.data(), now)?;
        assert_eq!(entry.target, self.target.as_str());
        assert_eq!(entry.profile_id, Some(profile.id));
        let keys = entry.written_keys.clone();
        self.latest = Some(entry);
        Ok(keys)
    }
}

fn custom(target: Target, models: Value, extra: Value) -> Profile {
    Profile {
        id: 1,
        target: target.as_str().into(),
        name: "示例接口".into(),
        base_url: Some("https://example.com/v1".into()),
        secret_ref: Some("example-secret-entry".into()),
        models,
        extra,
        multiplier_ppm: 1_000_000,
        sort: 0,
    }
}

fn official(target: Target) -> Profile {
    Profile {
        id: 2,
        base_url: None,
        secret_ref: None,
        ..custom(target, json!({}), json!({}))
    }
}

#[test]
fn claude_code_changes_only_managed_keys() {
    let original = r#"{
  "permissions": {
    "allow": ["Read"]
  },
  "apiKeyHelper": "example-helper",
  "env": {
    "EXAMPLE_FIRST": "1",
    "ANTHROPIC_API_KEY": "example-old-key",
    "ANTHROPIC_BASE_URL": "https://old.example.com",
    "EXAMPLE_LAST": "2"
  },
  "cleanupPeriodDays": 12345678901234567890
}
"#;
    let mut client = Client::new(Target::ClaudeCode, Some(original));
    let models = json!({
        "default": "m-default", "opus": "m-opus", "sonnet": "m-sonnet",
        "haiku": "m-haiku", "fable": "m-fable"
    });
    let profile = custom(Target::ClaudeCode, models, json!({"EXAMPLE_FLAG": "on"}));
    assert_eq!(
        client.apply(&profile).unwrap(),
        [
            "env.ANTHROPIC_BASE_URL",
            "env.ANTHROPIC_AUTH_TOKEN",
            "env.ANTHROPIC_MODEL",
            "env.ANTHROPIC_DEFAULT_OPUS_MODEL",
            "env.ANTHROPIC_DEFAULT_SONNET_MODEL",
            "env.ANTHROPIC_DEFAULT_HAIKU_MODEL",
            "env.ANTHROPIC_DEFAULT_FABLE_MODEL",
            "env.EXAMPLE_FLAG",
        ]
    );
    assert_eq!(
        client.read(),
        r#"{
  "permissions": {
    "allow": ["Read"]
  },
  "env": {
    "EXAMPLE_FIRST": "1",
    "ANTHROPIC_BASE_URL": "https://example.com/v1",
    "EXAMPLE_LAST": "2",
    "ANTHROPIC_AUTH_TOKEN": "example-secret-value",
    "ANTHROPIC_MODEL": "m-default",
    "ANTHROPIC_DEFAULT_OPUS_MODEL": "m-opus",
    "ANTHROPIC_DEFAULT_SONNET_MODEL": "m-sonnet",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "m-haiku",
    "ANTHROPIC_DEFAULT_FABLE_MODEL": "m-fable",
    "EXAMPLE_FLAG": "on"
  },
  "cleanupPeriodDays": 12345678901234567890
}
"#
    );

    // 官方登录删除固定键与上次写入的额外键。
    assert!(
        client
            .apply(&official(Target::ClaudeCode))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        client.read(),
        r#"{
  "permissions": {
    "allow": ["Read"]
  },
  "env": {
    "EXAMPLE_FIRST": "1",
    "EXAMPLE_LAST": "2"
  },
  "cleanupPeriodDays": 12345678901234567890
}
"#
    );
    assert_eq!(names(&client.home()), ["settings.json"]);
    assert_eq!(names(&client.backups()).len(), 2);
}

#[test]
fn claude_code_creates_the_file_and_drops_an_emptied_env() {
    let mut client = Client::new(Target::ClaudeCode, None);
    let profile = custom(Target::ClaudeCode, json!({}), json!({"EXAMPLE_FLAG": "on"}));
    client.apply(&profile).unwrap();
    assert_eq!(
        client.read(),
        r#"{
  "env": {
    "ANTHROPIC_BASE_URL": "https://example.com/v1",
    "ANTHROPIC_AUTH_TOKEN": "example-secret-value",
    "EXAMPLE_FLAG": "on"
  }
}
"#
    );
    client.apply(&official(Target::ClaudeCode)).unwrap();
    assert_eq!(client.read(), "{}\n");
}

#[test]
fn codex_keeps_comments_order_and_unrelated_tables() {
    let original = r#"# 示例配置

# 常用模型
model = "m-user" # 行尾注释
approval_policy = "never"
# 选用的 profile
profile = "work"

[model_providers.other] # 自己的接口
name = "other"
base_url = "https://other.example.com"

[profiles.work]
model = "m-work"
"#;
    let mut client = Client::new(Target::Codex, Some(original));
    let extra = json!({
        "request_max_retries": 3,
        "query_params": {"api-version": "v1"}
    });
    let profile = custom(Target::Codex, json!({"default": "m-custom"}), extra);
    assert_eq!(
        client.apply(&profile).unwrap(),
        ["model_provider", "model", "model_providers.pikatok"]
    );
    assert_eq!(
        client.read(),
        r#"# 示例配置

# 常用模型
model = "m-custom" # 行尾注释
approval_policy = "never"
# 选用的 profile
model_provider = "pikatok"

[model_providers.other] # 自己的接口
name = "other"
base_url = "https://other.example.com"

[model_providers.pikatok]
name = "示例接口"
base_url = "https://example.com/v1"
wire_api = "responses"
experimental_bearer_token = "example-secret-value"
query_params = { api-version = "v1" }
request_max_retries = 3

[profiles.work]
model = "m-work"
"#
    );

    // 不指定模型的配置删除上次写入的 `model`，它上方的注释保留。
    let profile = custom(Target::Codex, json!({}), json!({}));
    assert_eq!(
        client.apply(&profile).unwrap(),
        ["model_provider", "model_providers.pikatok"]
    );
    assert_eq!(
        client.read(),
        r#"# 示例配置

# 常用模型
approval_policy = "never"
# 选用的 profile
model_provider = "pikatok"

[model_providers.other] # 自己的接口
name = "other"
base_url = "https://other.example.com"

[model_providers.pikatok]
name = "示例接口"
base_url = "https://example.com/v1"
wire_api = "responses"
experimental_bearer_token = "example-secret-value"

[profiles.work]
model = "m-work"
"#
    );

    assert!(client.apply(&official(Target::Codex)).unwrap().is_empty());
    assert_eq!(
        client.read(),
        r#"# 示例配置

# 常用模型
approval_policy = "never"
# 选用的 profile

[model_providers.other] # 自己的接口
name = "other"
base_url = "https://other.example.com"

[profiles.work]
model = "m-work"
"#
    );
    assert_eq!(names(&client.home()), ["config.toml"]);
    assert_eq!(names(&client.backups()).len(), 3);
}

#[test]
fn codex_round_trip_keeps_crlf_line_endings() {
    let original = "# 示例\r\napproval_policy = \"never\"\r\n\r\n[tools]\r\nweb_search = true\r\n";
    let mut client = Client::new(Target::Codex, Some(original));
    client
        .apply(&custom(Target::Codex, json!({}), json!({})))
        .unwrap();
    let written = client.read();
    assert_eq!(
        written.matches('\n').count(),
        written.matches("\r\n").count()
    );
    client.apply(&official(Target::Codex)).unwrap();
    assert_eq!(client.read(), original);
}

#[test]
fn unparsable_files_are_reported_and_left_alone() {
    for (target, content) in [
        (Target::ClaudeCode, r#"{"env": {"A": "file-secret",}}"#),
        (Target::ClaudeCode, r#""file-secret""#),
        (Target::ClaudeCode, r#"{"env": "file-secret"}"#),
        (Target::ClaudeCode, ""),
        (Target::Codex, "token = \"file-secret\" trailing"),
        (Target::Codex, "model_providers = \"file-secret\""),
        (Target::Codex, "file-secret = "),
    ] {
        let mut client = Client::new(target, Some(content));
        for profile in [custom(target, json!({}), json!({})), official(target)] {
            let error = client.apply(&profile).unwrap_err();
            assert!(
                matches!(
                    &error,
                    SwitchError::Parse { detail, .. }
                        if !detail.split_once(": ").is_some_and(|(_, reason)| reason.trim().is_empty())
                ),
                "{content}: {error}"
            );
            assert!(!error.to_string().contains("file-secret"), "{error}");
        }
        assert_eq!(client.read(), content);
        assert!(!client.dir.data().exists());
    }
}

#[test]
fn invalid_profiles_write_nothing() {
    for target in Target::ALL {
        let client = Client::new(target, None);
        let pending = prepare_switch(target, &client.path(), None, at(0)).unwrap();
        let apply = |profile: &Profile, secret| {
            pending
                .apply(profile, secret, &client.dir.data(), at(0))
                .unwrap_err()
        };
        let valid = custom(target, json!({}), json!({}));
        assert!(matches!(apply(&valid, None), SwitchError::MissingSecret));
        for (models, extra) in [
            (json!({"unknown": "m"}), json!({})),
            (json!({"default": 1}), json!({})),
            (json!([]), json!({})),
            (json!({}), json!({"EXAMPLE_FLAG": null})),
        ] {
            let profile = custom(target, models, extra);
            assert!(matches!(
                apply(&profile, Some(SECRET)),
                SwitchError::InvalidProfile(_)
            ));
        }
        let other = match target {
            Target::ClaudeCode => Target::Codex,
            Target::Codex => Target::ClaudeCode,
        };
        assert!(matches!(
            apply(&official(other), None),
            SwitchError::TargetMismatch { .. }
        ));
        assert!(!client.home().exists());
    }
}

#[test]
fn external_change_is_reported_and_later_edits_block_the_write() {
    let mut client = Client::new(Target::Codex, None);
    let profile = custom(Target::Codex, json!({"default": "m-custom"}), json!({}));
    client.apply(&profile).unwrap();
    let edited = client.read() + "approval_policy = \"never\"\n";
    fs::write(client.path(), &edited).unwrap();

    let pending =
        prepare_switch(Target::Codex, &client.path(), client.latest.as_ref(), at(5)).unwrap();
    let change = pending.external_change().unwrap();
    assert_eq!(change.profile_id, None);
    assert_eq!(
        change.written_keys,
        client.latest.as_ref().unwrap().written_keys
    );

    fs::write(client.path(), "edited again = true\n").unwrap();
    let result = pending.apply(&official(Target::Codex), None, &client.dir.data(), at(6));
    assert!(matches!(result, Err(SwitchError::ChangedSinceRead(_))));
    assert_eq!(client.read(), "edited again = true\n");
}

#[test]
fn switching_rotates_backups_per_target() {
    for target in Target::ALL {
        let mut client = Client::new(target, None);
        // 首次写入没有原文件，之后每次产生一份备份。
        for _ in 0..23 {
            client.apply(&custom(target, json!({}), json!({}))).unwrap();
        }
        assert_eq!(names(&client.backups()).len(), 20);
        assert_eq!(names(&client.home()).len(), 1);
    }
}
