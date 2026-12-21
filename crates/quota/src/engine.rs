//! 单账户的一次额度查询：读密钥与凭据、执行请求、映射报告。

use std::{collections::BTreeMap, sync::Arc};

use jiff::Timestamp;
use model::{Account, QuotaErrorKind, QuotaReport};
use plugin::{
    Environment, InputType, LoadedPlugin, Manifest, PluginStatus, ResolvedRoot, UserRoot,
    resolve_roots,
};

use crate::{
    AttemptLog, CredentialReader, HttpClient, QuotaError, QuotaExecutor, read_credential,
    request::error,
};

/// 系统凭据管理器访问失败。
#[derive(Debug, thiserror::Error)]
#[error("无法读取系统凭据管理器")]
pub struct SecretError;

/// 用户自填密钥的读取接口。仅当条目不存在时返回 `Ok(None)`。
pub trait SecretStore {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError>;
}

pub struct FetchCtx<'a> {
    pub http: &'a dyn HttpClient,
    pub secrets: &'a dyn SecretStore,
    pub fs: &'a dyn CredentialReader,
    pub now: Timestamp,
}

struct QuotaPlugin {
    manifest: Manifest,
    user_roots: Vec<UserRoot>,
}

pub struct QuotaEngine {
    env: Environment,
    plugins: BTreeMap<String, QuotaPlugin>,
    commands: Option<Arc<dyn crate::CommandRunner>>,
    pub(crate) last_attempt: Option<Timestamp>,
    pub(crate) attempt_log: Option<Arc<dyn AttemptLog>>,
}

impl QuotaEngine {
    /// 只收录已启用且声明了 `[quota]` 的插件。
    pub fn new(plugins: &[LoadedPlugin], env: Environment) -> Self {
        let plugins = plugins
            .iter()
            .filter(|plugin| plugin.status == PluginStatus::Enabled)
            .filter_map(|plugin| {
                let manifest = plugin.manifest.as_ref()?;
                manifest.quota.as_ref()?;
                let user_roots = plugin
                    .extra_roots
                    .iter()
                    .map(|root| UserRoot {
                        id: root.id.clone(),
                        path: root.path.clone(),
                    })
                    .collect();
                Some((
                    plugin.id.clone(),
                    QuotaPlugin {
                        manifest: manifest.clone(),
                        user_roots,
                    },
                ))
            })
            .collect();
        Self {
            env,
            plugins,
            commands: None,
            last_attempt: None,
            attempt_log: None,
        }
    }

    /// 显式安装本机额度命令执行器；引擎默认不能运行程序。
    pub fn with_commands(mut self, commands: Arc<dyn crate::CommandRunner>) -> Self {
        self.commands = Some(commands);
        self
    }

    pub fn with_attempt_log(mut self, last: Option<Timestamp>, log: Arc<dyn AttemptLog>) -> Self {
        self.last_attempt = last;
        self.attempt_log = Some(log);
        self
    }

    /// 查询一个账户。凭据与密钥每次重新读取，返回前丢弃。
    pub fn fetch(&self, account: &Account, ctx: &FetchCtx) -> Result<QuotaReport, QuotaError> {
        let plugin = self
            .plugins
            .get(&account.plugin_id)
            .ok_or_else(|| error(QuotaErrorKind::BadInput, "插件没有可用的额度查询"))?;
        // 根目录只用于定位凭据；没有凭据声明时不访问。
        let roots = if plugin.manifest.credential.is_empty() {
            Vec::new()
        } else {
            resolve_roots(&plugin.manifest.root, &plugin.user_roots, &self.env)
                .map_err(|_| error(QuotaErrorKind::CredentialMissing, "无法解析凭据根目录"))?
                .roots
        };
        fetch_manifest(
            &plugin.manifest,
            &roots,
            &self.env,
            account,
            ctx,
            self.commands.as_deref(),
        )
    }

    pub(crate) fn trial(
        &self,
        account: &Account,
        secrets: &BTreeMap<String, String>,
        ctx: &FetchCtx<'_>,
    ) -> Result<QuotaReport, QuotaError> {
        let secrets = TrialSecrets {
            overrides: secrets,
            stored: ctx.secrets,
        };
        self.fetch(
            account,
            &FetchCtx {
                secrets: &secrets,
                ..*ctx
            },
        )
    }

    /// 外层 `None`：该插件没有可查询的额度；内层 `None`：插件未给出建议间隔。
    pub(crate) fn suggested_refresh(&self, plugin_id: &str) -> Option<Option<u64>> {
        let quota = self.plugins.get(plugin_id)?.manifest.quota.as_ref()?;
        Some(quota.refresh_secs)
    }
}

struct TrialSecrets<'a> {
    overrides: &'a BTreeMap<String, String>,
    stored: &'a dyn SecretStore,
}

impl SecretStore for TrialSecrets<'_> {
    fn read(&self, name: &str) -> Result<Option<String>, SecretError> {
        match self.overrides.get(name) {
            Some(secret) => Ok(Some(secret.clone())),
            None => self.stored.read(name),
        }
    }
}

pub(crate) fn fetch_manifest(
    manifest: &Manifest,
    roots: &[ResolvedRoot],
    env: &Environment,
    account: &Account,
    ctx: &FetchCtx,
    commands: Option<&dyn crate::CommandRunner>,
) -> Result<QuotaReport, QuotaError> {
    let mut inputs = account.inputs.clone();
    for input in &manifest.input {
        if !matches!(input.r#type, InputType::Secret) {
            continue;
        }
        // 密钥只认凭据管理器中的值。
        inputs.remove(&input.id);
        let Some(name) = account.secret_refs.get(&input.id) else {
            continue;
        };
        let secret = ctx
            .secrets
            .read(name)
            .map_err(|_| error(QuotaErrorKind::CredentialMissing, "无法读取密钥"))?;
        if let Some(secret) = secret {
            inputs.insert(input.id.clone(), secret);
        }
    }

    let mut credentials = BTreeMap::new();
    for credential in &manifest.credential {
        let values =
            read_credential(credential, roots, env, ctx.fs, ctx.now).map_err(|failure| {
                QuotaError {
                    kind: failure.into(),
                    message: failure.to_string(),
                }
            })?;
        for field in credential.fields.keys() {
            if let Some(value) = values.get(field) {
                credentials.insert(format!("{}.{field}", credential.id), value.to_owned());
            }
        }
    }

    QuotaExecutor {
        manifest,
        http: ctx.http,
    }
    .fetch_with_commands(&inputs, &credentials, ctx.now, commands)
}
