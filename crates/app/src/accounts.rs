//! 额度账户的应用侧（dev-core.md Q01）：手动账户的保存与删除、自动账户的生成与移除。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::Timestamp;
use model::{Account, WriteRequest};
use plugin::{
    AccountMode, Environment, InputType, LoadedPlugin, Manifest, PluginStatus, RootError, UserRoot,
    resolve_roots,
};
use quota::{CredentialError, CredentialReader, read_credential};
use store::{ChangeSignal, StoreError, open_read_only, query_accounts};

use crate::secrets::{Secret, SecretError, SecretStore};

#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Secret(#[from] SecretError),
    #[error("写线程已关闭")]
    WriterClosed,
    #[error("账户 {0} 不存在")]
    NotFound(i64),
    #[error("插件不支持手动添加账户")]
    NotManual,
    #[error("插件没有输入项 {0}")]
    UnknownInput(String),
    #[error("缺少必填输入 {0}")]
    MissingInput(String),
    #[error("账户缺少输入 {0} 的密钥")]
    SecretMissing(String),
}

/// 添加或编辑账户时提交的内容。
#[derive(Debug, Clone)]
pub struct AccountForm {
    /// 0 表示新建。
    pub id: i64,
    pub label: String,
    /// 输入 id → 填写值，按清单的输入类型分别保存。非密钥输入须给全，缺省或空值即不保存；
    /// 密钥输入缺省表示沿用已保存的值，空值表示清除。
    pub values: BTreeMap<String, Secret>,
    /// 与 `sort` 一样只在新建时取用；已有账户经 [`Accounts::set_refresh_secs`] 与
    /// [`Accounts::move_account`] 修改，打开中的表单不会写回旧值。
    pub refresh_secs: Option<u32>,
    pub enabled: bool,
    pub sort: i32,
}

/// 手动排序的次序：与账户分段的列出顺序一致，自动账户组在前，组内按 `sort`。
pub fn manual_order(account: &Account) -> (bool, i32, i64) {
    (!account.auto, account.sort, account.id)
}

#[derive(Debug)]
pub struct SaveOutcome {
    pub id: i64,
    /// 账户已保存，但被替换或清除的旧密钥条目删除失败。
    pub stale_secret: Option<SecretError>,
}

/// 一次查询使用的全部输入值（含密钥）；`Debug` 不显示内容。
pub struct AccountInputs(BTreeMap<String, String>);

impl AccountInputs {
    pub fn values(&self) -> &BTreeMap<String, String> {
        &self.0
    }
}

impl fmt::Debug for AccountInputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccountInputs { .. }")
    }
}

/// 合并账户的非密钥输入与系统凭据管理器中的密钥。
pub fn account_inputs(
    account: &Account,
    secrets: &dyn SecretStore,
) -> Result<AccountInputs, AccountError> {
    let mut values = account.inputs.clone();
    for (input, name) in &account.secret_refs {
        let secret = secrets
            .get(name)?
            .ok_or_else(|| AccountError::SecretMissing(input.clone()))?;
        values.insert(input.clone(), secret.expose().to_owned());
    }
    Ok(AccountInputs(values))
}

/// 自动账户同步中单个插件的失败；该插件的账户保持原状。
#[derive(Debug)]
pub struct AutoFailure {
    pub plugin_id: String,
    pub error: PresenceError,
}

#[derive(Debug, thiserror::Error)]
pub enum PresenceError {
    #[error(transparent)]
    Root(#[from] RootError),
    #[error(transparent)]
    Credential(#[from] CredentialError),
}

/// 把写线程的变更信号分成两路：原样转给界面的全部信号，以及账户写入确认的账户 id。
/// 写线程退出后两路随之关闭。
pub fn split_account_signals(
    signals: Receiver<ChangeSignal>,
) -> io::Result<(Receiver<ChangeSignal>, Receiver<i64>)> {
    let (forward, forwarded) = unbounded();
    let (changed, changes) = unbounded();
    thread::Builder::new()
        .name("pikatok-account-signals".into())
        .spawn(move || {
            for signal in signals {
                // 任一接收方关闭后，另一路仍须继续转发。
                if let ChangeSignal::AccountChanged { id } = signal {
                    let _ = changed.send(id);
                }
                let _ = forward.send(signal);
            }
        })?;
    Ok((forwarded, changes))
}

/// `quota_accounts` 的唯一写入入口：逐条提交并等写线程确认，多线程以 `Mutex` 共享同一实例。
/// 绕过它写账户会打乱确认顺序，并可能重复插入自动账户使写线程出错退出。
///
/// 持有写请求发送端，须在 `WriterHandle::join` 之前丢弃。方法会阻塞，不在界面线程调用。
pub struct Accounts {
    db_path: PathBuf,
    writer: Sender<WriteRequest>,
    changes: Receiver<i64>,
    secrets: Box<dyn SecretStore>,
    /// 已有自动账户的插件；被动额度逐条到达，不为此查库。
    auto: BTreeSet<String>,
}

struct PreparedAccount<'a> {
    account: Account,
    old_refs: Option<BTreeMap<String, String>>,
    pending: Vec<(String, &'a Secret)>,
}

impl Accounts {
    /// `changes` 来自 [`split_account_signals`]。
    pub fn new(
        db_path: PathBuf,
        writer: Sender<WriteRequest>,
        changes: Receiver<i64>,
        secrets: Box<dyn SecretStore>,
    ) -> Result<Self, AccountError> {
        let auto = query_accounts(&open_read_only(&db_path)?)?
            .into_iter()
            .filter(|account| account.auto)
            .map(|account| account.plugin_id)
            .collect();
        Ok(Self {
            db_path,
            writer,
            changes,
            secrets,
            auto,
        })
    }

    /// 先把新密钥写入新条目，账户提交后再删旧条目；中途失败时删除本次写入的条目。
    pub fn save(
        &mut self,
        manifest: &Manifest,
        form: &AccountForm,
    ) -> Result<SaveOutcome, AccountError> {
        let PreparedAccount {
            account,
            old_refs,
            pending,
        } = self.prepare(manifest, form, false)?;
        let secret_refs = account.secret_refs.clone();
        let mut written = Vec::new();
        for (name, secret) in &pending {
            if let Err(error) = self.secrets.set(name, secret) {
                self.discard(&written);
                return Err(error.into());
            }
            written.push(name.as_str());
        }
        let request = WriteRequest::AccountSave(account);
        let id = match self.commit(request) {
            Ok(id) => id,
            Err(error) => {
                self.discard(&written);
                return Err(error);
            }
        };

        let mut stale_secret = None;
        for name in old_refs.iter().flat_map(BTreeMap::values) {
            if !secret_refs.values().any(|kept| kept == name)
                && let Err(error) = self.secrets.delete(name)
            {
                stale_secret = Some(error);
            }
        }
        Ok(SaveOutcome { id, stale_secret })
    }

    pub(crate) fn prepare_trial(
        &self,
        manifest: &Manifest,
        form: &AccountForm,
    ) -> Result<(Account, BTreeMap<String, String>), AccountError> {
        let prepared = self.prepare(manifest, form, true)?;
        let secrets = prepared
            .pending
            .into_iter()
            .map(|(name, secret)| (name, secret.expose().to_owned()))
            .collect();
        Ok((prepared.account, secrets))
    }

    fn prepare<'a>(
        &self,
        manifest: &Manifest,
        form: &'a AccountForm,
        trial: bool,
    ) -> Result<PreparedAccount<'a>, AccountError> {
        let plugin_id = &manifest.plugin.id;
        let existing = match form.id {
            0 => None,
            id => Some(
                self.find(id)?
                    .filter(|account| account.plugin_id == *plugin_id)
                    .ok_or(AccountError::NotFound(id))?,
            ),
        };
        let manual_plugin = matches!(
            manifest.quota.as_ref().map(|quota| &quota.account),
            Some(AccountMode::Manual)
        );
        if existing.is_none() && !manual_plugin {
            return Err(AccountError::NotManual);
        }
        let auto = existing.as_ref().is_some_and(|account| account.auto);
        let declared = if auto { &[][..] } else { &manifest.input[..] };
        if let Some(unknown) = form
            .values
            .keys()
            .find(|id| declared.iter().all(|input| input.id != **id))
        {
            return Err(AccountError::UnknownInput(unknown.clone()));
        }

        let (refresh_secs, sort) = existing
            .as_ref()
            .map_or((form.refresh_secs, form.sort), |account| {
                (account.refresh_secs, account.sort)
            });
        let old_refs = existing.map(|account| account.secret_refs);
        let mut inputs = BTreeMap::new();
        let mut secret_refs = BTreeMap::new();
        let mut pending = Vec::new();
        for input in declared {
            let value = form.values.get(&input.id);
            let filled = value.filter(|value| !value.expose().is_empty());
            if matches!(input.r#type, InputType::Secret) {
                if let Some(secret) = filled {
                    let name = entry_name(plugin_id, &input.id);
                    secret_refs.insert(input.id.clone(), name.clone());
                    pending.push((name, secret));
                } else if (trial || value.is_none())
                    && let Some(name) = old_refs.as_ref().and_then(|refs| refs.get(&input.id))
                {
                    secret_refs.insert(input.id.clone(), name.clone());
                }
            } else if let Some(value) = filled {
                inputs.insert(input.id.clone(), value.expose().to_owned());
            }
            if input.required.unwrap_or(true)
                && !inputs.contains_key(&input.id)
                && !secret_refs.contains_key(&input.id)
            {
                return Err(AccountError::MissingInput(input.id.clone()));
            }
        }

        let account = Account {
            id: form.id,
            plugin_id: plugin_id.clone(),
            auto,
            label: form.label.clone(),
            inputs,
            secret_refs,
            refresh_secs,
            enabled: form.enabled,
            sort,
        };
        Ok(PreparedAccount {
            account,
            old_refs,
            pending,
        })
    }

    /// 先删密钥再删账户：任一步失败账户仍在列表中，可再次删除，不留无人引用的密钥。
    /// 账户已不存在时什么都不做。
    pub fn delete(&mut self, id: i64) -> Result<(), AccountError> {
        let Some(account) = self.find(id)? else {
            return Ok(());
        };
        for name in account.secret_refs.values() {
            self.secrets.delete(name)?;
        }
        self.commit(WriteRequest::AccountDelete { id })?;
        if account.auto {
            self.auto.remove(&account.plugin_id);
        }
        Ok(())
    }

    /// `None` 跟随插件或设置，`Some(0)` 仅手动。
    pub fn set_refresh_secs(
        &mut self,
        id: i64,
        refresh_secs: Option<u32>,
    ) -> Result<(), AccountError> {
        let mut account = self.find(id)?.ok_or(AccountError::NotFound(id))?;
        account.refresh_secs = refresh_secs;
        self.commit(WriteRequest::AccountSave(account))?;
        Ok(())
    }

    /// 在所属分组内上移或下移一位，并按手动顺序重写全部 `sort`；已在组端时什么都不做。
    pub fn move_account(&mut self, id: i64, up: bool) -> Result<(), AccountError> {
        let mut accounts = query_accounts(&open_read_only(&self.db_path)?)?;
        accounts.sort_by_key(manual_order);
        let from = accounts
            .iter()
            .position(|account| account.id == id)
            .ok_or(AccountError::NotFound(id))?;
        let to = if up {
            from.checked_sub(1)
        } else {
            Some(from + 1)
        };
        let Some(to) = to.filter(|&to| {
            accounts
                .get(to)
                .is_some_and(|other| other.auto == accounts[from].auto)
        }) else {
            return Ok(());
        };
        accounts.swap(from, to);
        for (sort, mut account) in (0..).zip(accounts) {
            if account.sort != sort {
                account.sort = sort;
                self.commit(WriteRequest::AccountSave(account))?;
            }
        }
        Ok(())
    }

    /// 按拖动前的显示顺序保存；未显示的账户保留在表尾。
    pub fn reorder_accounts(&self, mut order: Vec<i64>) -> Result<(), AccountError> {
        for account in query_accounts(&open_read_only(&self.db_path)?)? {
            if !order.contains(&account.id) {
                order.push(account.id);
            }
        }
        self.commit(WriteRequest::AccountReorder { order })?;
        Ok(())
    }

    pub fn set_group_visibility(
        &self,
        account_id: i64,
        group_name: String,
        visible: bool,
    ) -> Result<(), AccountError> {
        self.commit(WriteRequest::QuotaGroupVisibility {
            account_id,
            group_name,
            visible,
        })?;
        Ok(())
    }

    /// 按凭据是否存在生成或移除 `account = "auto"` 插件的账户。
    ///
    /// 凭据已过期视为存在；有被动额度规则的插件不因凭据消失而移除账户；
    /// 未启用的插件不处理。
    pub fn sync_auto(
        &mut self,
        plugins: &[LoadedPlugin],
        env: &Environment,
        reader: &dyn CredentialReader,
        now: Timestamp,
    ) -> Result<Vec<AutoFailure>, AccountError> {
        let accounts = query_accounts(&open_read_only(&self.db_path)?)?;
        let mut failures = Vec::new();
        for plugin in plugins {
            let Some(manifest) = &plugin.manifest else {
                continue;
            };
            if plugin.status != PluginStatus::Enabled
                || !matches!(
                    manifest.quota.as_ref().map(|quota| &quota.account),
                    Some(AccountMode::Auto)
                )
            {
                continue;
            }
            match credentials_present(plugin, manifest, env, reader, now) {
                Ok(true) => self.ensure_auto(&plugin.id, &manifest.plugin.name)?,
                Ok(false) if !has_passive_quota(manifest) => {
                    if let Some(account) = accounts
                        .iter()
                        .find(|account| account.auto && account.plugin_id == plugin.id)
                    {
                        self.delete(account.id)?;
                    }
                }
                Ok(false) => {}
                Err(error) => failures.push(AutoFailure {
                    plugin_id: plugin.id.clone(),
                    error,
                }),
            }
        }
        Ok(failures)
    }

    /// 插件没有自动账户时生成一个，显示名为插件名。被动额度出现时在发送额度数据之前调用。
    pub fn ensure_auto(&mut self, plugin_id: &str, name: &str) -> Result<(), AccountError> {
        if self.auto.contains(plugin_id) {
            return Ok(());
        }
        // 手动顺序里新账户排在末尾。
        let sort = query_accounts(&open_read_only(&self.db_path)?)?
            .iter()
            .map(|account| account.sort + 1)
            .max()
            .unwrap_or(0);
        self.commit(WriteRequest::AccountSave(Account {
            id: 0,
            plugin_id: plugin_id.to_owned(),
            auto: true,
            label: name.to_owned(),
            inputs: BTreeMap::new(),
            secret_refs: BTreeMap::new(),
            refresh_secs: None,
            enabled: true,
            sort,
        }))?;
        self.auto.insert(plugin_id.to_owned());
        Ok(())
    }

    fn find(&self, id: i64) -> Result<Option<Account>, AccountError> {
        Ok(query_accounts(&open_read_only(&self.db_path)?)?
            .into_iter()
            .find(|account| account.id == id))
    }

    /// 发送一条账户写请求并等待确认，返回账户 id。
    fn commit(&self, request: WriteRequest) -> Result<i64, AccountError> {
        self.writer
            .send(request)
            .map_err(|_| AccountError::WriterClosed)?;
        // 写线程出错时直接退出，确认通道随之关闭。
        self.changes.recv().map_err(|_| AccountError::WriterClosed)
    }

    /// 撤销本次已写入的条目；调用方返回原始错误，撤销失败另行输出。
    fn discard(&self, names: &[&str]) {
        for name in names {
            if let Err(error) = self.secrets.delete(name) {
                eprintln!("撤销密钥条目失败：{error}");
            }
        }
    }
}

/// 每次使用新的条目名，使编辑账户时旧密钥在提交前保持不变。
fn entry_name(plugin_id: &str, input_id: &str) -> String {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    format!(
        "{plugin_id}/{input_id}/{:x}-{:x}",
        Timestamp::now().as_nanosecond(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    )
}

/// 清单声明的凭据是否全部存在；读出的值随即丢弃。
fn credentials_present(
    plugin: &LoadedPlugin,
    manifest: &Manifest,
    env: &Environment,
    reader: &dyn CredentialReader,
    now: Timestamp,
) -> Result<bool, PresenceError> {
    let user_roots: Vec<_> = plugin
        .extra_roots
        .iter()
        .map(|root| UserRoot {
            id: root.id.clone(),
            path: root.path.clone(),
        })
        .collect();
    let roots = resolve_roots(&manifest.root, &user_roots, env)?.roots;
    let mut failure = None;
    for credential in &manifest.credential {
        match read_credential(credential, &roots, env, reader, now) {
            Ok(_) | Err(CredentialError::Expired) => {}
            Err(CredentialError::Missing) => return Ok(false),
            Err(error) => failure = Some(error),
        }
    }
    match failure {
        Some(error) => Err(error.into()),
        None => Ok(true),
    }
}

fn has_passive_quota(manifest: &Manifest) -> bool {
    manifest
        .stream
        .iter()
        .flat_map(|stream| &stream.rule)
        .any(|rule| rule.quota.is_some())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use jiff::tz::TimeZone;
    use plugin::{BuiltinPlugin, HostInfo, load_plugins};
    use quota::SystemCredentialReader;
    use store::{WriterHandle, spawn_writer};

    use super::*;

    const MANUAL: &str = r#"
[plugin]
api_version = 1
id = "example-manual"
name = "Example Manual"
version = "1.0.0"
kind = "service"

[[input]]
id = "site"
label = "站点"
type = "text"

[[input]]
id = "key"
label = "密钥"
type = "secret"

[[input]]
id = "extra"
label = "附加密钥"
type = "secret"
required = false

[quota]
hosts = ["api.example.com"]
account = "manual"

[[quota.request]]
id = "balance"
method = "GET"
url = "https://api.example.com/balance"
headers = { Authorization = "Bearer {{input.key}}" }

[[quota.report.balance]]
id = "main"
amount = { response = "balance", path = "/remaining" }
"#;

    const AUTO: &str = r#"
[plugin]
api_version = 1
id = "example-auto"
name = "Example Auto"
version = "1.0.0"
kind = "service"

[[credential]]
id = "login"
from = [{ path = "{home}/login.json" }]
format = "json"
fields = { token = "/access" }

[quota]
hosts = ["api.example.com"]
account = "auto"

[[quota.request]]
id = "usage"
method = "GET"
url = "https://api.example.com/usage"
headers = { Authorization = "Bearer {{cred.login.token}}" }

[[quota.report.window]]
id = "primary"
used_percent = { response = "usage", path = "/used" }
"#;

    const PASSIVE_STREAM: &str = r#"
[[root]]
path = "{home}/events"

[[stream]]
id = "events"
globs = ["*.jsonl"]
format = "jsonl"

[[stream.rule]]
when = [{ path = "/kind", eq = "limit" }]
quota_time = { path = "/at", time = "rfc3339" }
quota = [{ id = "primary", used_percent = { path = "/used" } }]
"#;

    #[derive(Clone, Default)]
    struct MemorySecrets(Arc<Mutex<MemoryState>>);

    #[derive(Default)]
    struct MemoryState {
        entries: BTreeMap<String, String>,
        /// 条目名含该片段时写入失败。
        fail_set: Option<&'static str>,
        fail_delete: bool,
    }

    impl MemorySecrets {
        fn entries(&self) -> BTreeMap<String, String> {
            self.0.lock().unwrap().entries.clone()
        }
    }

    impl SecretStore for MemorySecrets {
        fn set(&self, name: &str, secret: &Secret) -> Result<(), SecretError> {
            let mut state = self.0.lock().unwrap();
            if state.fail_set.is_some_and(|part| name.contains(part)) {
                return Err(SecretError::Unavailable);
            }
            state
                .entries
                .insert(name.to_owned(), secret.expose().to_owned());
            Ok(())
        }

        fn get(&self, name: &str) -> Result<Option<Secret>, SecretError> {
            Ok(self.0.lock().unwrap().entries.get(name).map(Secret::new))
        }

        fn delete(&self, name: &str) -> Result<(), SecretError> {
            let mut state = self.0.lock().unwrap();
            if state.fail_delete {
                return Err(SecretError::Unavailable);
            }
            state.entries.remove(name);
            Ok(())
        }
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "pikatok-accounts-{}-{}-{}",
                std::process::id(),
                Timestamp::now().as_nanosecond(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn db(&self) -> PathBuf {
            self.0.join("pikatok.db")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let cleanup = fs::remove_dir_all(&self.0);
            if !std::thread::panicking() {
                cleanup.unwrap();
            }
        }
    }

    struct Fixture {
        accounts: Accounts,
        secrets: MemorySecrets,
        writer: WriterHandle,
        dir: TestDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = TestDir::new();
            crate::resources::init_from_repository();
            let prices = Arc::new(crate::resources::builtin_prices().clone());
            let writer = spawn_writer(
                store::open(dir.db()).unwrap(),
                pricing::make_pricer(prices),
                TimeZone::UTC,
            )
            .unwrap();
            let (_forwarded, changes) = split_account_signals(writer.signals.clone()).unwrap();
            let secrets = MemorySecrets::default();
            let accounts = Accounts::new(
                dir.db(),
                writer.sender.clone(),
                changes,
                Box::new(secrets.clone()),
            )
            .unwrap();
            Self {
                accounts,
                secrets,
                writer,
                dir,
            }
        }

        fn rows(&self) -> Vec<Account> {
            query_accounts(&open_read_only(self.dir.db()).unwrap()).unwrap()
        }

        /// 停止写线程；返回数据目录供检查。
        fn shutdown(self) -> TestDir {
            drop(self.accounts);
            self.writer.join().unwrap();
            self.dir
        }
    }

    fn load(directory: &str, manifest: &str) -> Vec<LoadedPlugin> {
        let host = HostInfo {
            api_version: 1,
            version: env!("CARGO_PKG_VERSION").parse().unwrap(),
            other_ids: Vec::new(),
        };
        let builtin = [BuiltinPlugin {
            directory,
            manifest,
        }];
        let plugins =
            load_plugins(&builtin, Path::new("no-user-plugins"), &host, &[]).expect("加载测试插件");
        assert!(plugins[0].errors.is_empty(), "{:?}", plugins[0].errors);
        plugins
    }

    fn manual() -> Manifest {
        plugin::parse_manifest(MANUAL).unwrap()
    }

    fn form(id: i64, values: &[(&str, &str)]) -> AccountForm {
        AccountForm {
            id,
            label: "示例账户".into(),
            values: values
                .iter()
                .map(|&(input, value)| (input.to_owned(), Secret::new(value)))
                .collect(),
            refresh_secs: None,
            enabled: true,
            sort: 0,
        }
    }

    const FILLED: &[(&str, &str)] = &[
        ("site", "example.com"),
        ("key", "fictional-key-one"),
        ("extra", "fictional-extra"),
    ];

    #[test]
    fn manual_account_keeps_secrets_only_in_the_secret_store() {
        let mut fixture = Fixture::new();
        let new = form(0, FILLED);
        assert!(!format!("{new:?}").contains("fictional"));
        let saved = fixture.accounts.save(&manual(), &new).unwrap();

        let account = fixture.rows().remove(0);
        assert_eq!(account.id, saved.id);
        assert!(!account.auto);
        assert_eq!(
            account.inputs,
            BTreeMap::from([("site".into(), "example.com".into())])
        );
        let entries = fixture.secrets.entries();
        assert_eq!(entries[&account.secret_refs["key"]], "fictional-key-one");
        assert_eq!(entries[&account.secret_refs["extra"]], "fictional-extra");

        let inputs = account_inputs(&account, &fixture.secrets).unwrap();
        assert_eq!(inputs.values()["key"], "fictional-key-one");
        assert_eq!(inputs.values()["site"], "example.com");
        assert!(!format!("{inputs:?}").contains("fictional"));

        let dir = fixture.shutdown();
        for entry in fs::read_dir(&dir.0).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let bytes = fs::read(path).unwrap();
                assert!(!bytes.windows(9).any(|window| window == b"fictional"));
            }
        }
    }

    #[test]
    fn editing_keeps_replaces_and_clears_secrets_then_delete_removes_all() {
        let mut fixture = Fixture::new();
        let id = fixture
            .accounts
            .save(&manual(), &form(0, FILLED))
            .unwrap()
            .id;
        let first = fixture.rows().remove(0);

        // 密钥缺省：沿用原条目。
        fixture
            .accounts
            .save(&manual(), &form(id, &[("site", "other.example.com")]))
            .unwrap();
        let kept = fixture.rows().remove(0);
        assert_eq!(kept.secret_refs, first.secret_refs);
        assert_eq!(kept.inputs["site"], "other.example.com");

        // 一个替换、一个清除：旧条目都删除。
        let outcome = fixture
            .accounts
            .save(
                &manual(),
                &form(
                    id,
                    &[
                        ("site", "example.com"),
                        ("key", "fictional-key-two"),
                        ("extra", ""),
                    ],
                ),
            )
            .unwrap();
        assert_eq!(outcome.stale_secret, None);
        let replaced = fixture.rows().remove(0);
        assert!(!replaced.secret_refs.contains_key("extra"));
        assert_eq!(
            fixture.secrets.entries(),
            BTreeMap::from([(
                replaced.secret_refs["key"].clone(),
                "fictional-key-two".into()
            )])
        );

        // 密钥删除失败时账户保留，可再次删除。
        fixture.secrets.0.lock().unwrap().fail_delete = true;
        assert!(matches!(
            fixture.accounts.delete(id),
            Err(AccountError::Secret(SecretError::Unavailable))
        ));
        assert_eq!(fixture.rows().len(), 1);
        fixture.secrets.0.lock().unwrap().fail_delete = false;
        fixture.accounts.delete(id).unwrap();
        fixture.accounts.delete(id).unwrap();
        assert!(fixture.rows().is_empty());
        assert!(fixture.secrets.entries().is_empty());
        fixture.shutdown();
    }

    #[test]
    fn order_and_interval_change_only_through_their_own_writes() {
        let mut fixture = Fixture::new();
        let first = fixture
            .accounts
            .save(&manual(), &form(0, FILLED))
            .unwrap()
            .id;
        let second = fixture
            .accounts
            .save(&manual(), &form(0, FILLED))
            .unwrap()
            .id;
        fixture
            .accounts
            .ensure_auto("example-auto", "Example Auto")
            .unwrap();
        let ordered = |fixture: &Fixture| {
            let mut rows = fixture.rows();
            rows.sort_by_key(manual_order);
            rows.iter().map(|account| account.id).collect::<Vec<_>>()
        };
        let auto = ordered(&fixture)[0];
        assert_eq!(ordered(&fixture), [auto, first, second]);

        // 组端不跨组移动。
        fixture.accounts.move_account(first, true).unwrap();
        fixture.accounts.move_account(auto, false).unwrap();
        assert_eq!(ordered(&fixture), [auto, first, second]);

        fixture.accounts.move_account(second, true).unwrap();
        assert_eq!(ordered(&fixture), [auto, second, first]);
        // 重写后单看 sort 即为手动顺序。
        let by_sort: Vec<_> = fixture.rows().iter().map(|account| account.id).collect();
        assert_eq!(by_sort, [auto, second, first]);

        fixture.accounts.set_refresh_secs(first, Some(900)).unwrap();
        fixture.accounts.set_refresh_secs(auto, Some(0)).unwrap();
        // 编辑表单带着旧的间隔与顺序，保存时不写回。
        fixture
            .accounts
            .save(&manual(), &form(first, &[("site", "example.com")]))
            .unwrap();
        let rows = fixture.rows();
        let intervals: Vec<_> = rows.iter().map(|account| account.refresh_secs).collect();
        assert_eq!(intervals, [Some(0), None, Some(900)]);
        assert_eq!(ordered(&fixture), [auto, second, first]);
        fixture.shutdown();
    }

    #[test]
    fn rejected_or_failed_save_leaves_nothing_behind() {
        let mut fixture = Fixture::new();
        let missing = fixture
            .accounts
            .save(&manual(), &form(0, &[("site", "example.com")]));
        assert!(matches!(missing, Err(AccountError::MissingInput(id)) if id == "key"));
        let unknown = fixture
            .accounts
            .save(&manual(), &form(0, &[("other", "fictional")]));
        assert!(matches!(unknown, Err(AccountError::UnknownInput(id)) if id == "other"));
        assert!(matches!(
            fixture.accounts.save(&manual(), &form(41, FILLED)),
            Err(AccountError::NotFound(41))
        ));
        assert!(matches!(
            fixture
                .accounts
                .save(&plugin::parse_manifest(AUTO).unwrap(), &form(0, &[])),
            Err(AccountError::NotManual)
        ));

        // 清单顺序为 key 在前：第二个密钥写入失败时撤销第一个。
        fixture.secrets.0.lock().unwrap().fail_set = Some("/extra/");
        assert!(matches!(
            fixture.accounts.save(&manual(), &form(0, FILLED)),
            Err(AccountError::Secret(SecretError::Unavailable))
        ));
        assert!(fixture.rows().is_empty());
        assert!(fixture.secrets.entries().is_empty());
        fixture.shutdown();
    }

    #[test]
    fn writer_failure_removes_secrets_written_for_the_save() {
        let dir = TestDir::new();
        drop(store::open(dir.db()).unwrap());
        let (writer, requests) = unbounded();
        let (confirm, changes) = unbounded::<i64>();
        let failing_writer = thread::spawn(move || {
            requests.recv().unwrap();
            drop(confirm);
        });
        let secrets = MemorySecrets::default();
        let mut accounts =
            Accounts::new(dir.db(), writer, changes, Box::new(secrets.clone())).unwrap();
        assert!(matches!(
            accounts.save(&manual(), &form(0, FILLED)),
            Err(AccountError::WriterClosed)
        ));
        assert!(secrets.entries().is_empty());
        failing_writer.join().unwrap();
    }

    #[test]
    fn auto_account_follows_the_credential() {
        let mut fixture = Fixture::new();
        let mut env = Environment::current().unwrap();
        env.home = fixture.dir.0.clone();
        env.variables.clear();
        let login = fixture.dir.0.join("login.json");
        let plugins = load("example-auto", AUTO);
        let sync = |accounts: &mut Accounts| {
            accounts
                .sync_auto(&plugins, &env, &SystemCredentialReader, Timestamp::now())
                .unwrap()
        };

        assert!(sync(&mut fixture.accounts).is_empty());
        assert!(fixture.rows().is_empty());

        fs::write(&login, r#"{"access":"fictional-token"}"#).unwrap();
        assert!(sync(&mut fixture.accounts).is_empty());
        assert!(sync(&mut fixture.accounts).is_empty());
        let rows = fixture.rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].auto && rows[0].enabled);
        assert_eq!(rows[0].label, "Example Auto");
        assert!(rows[0].inputs.is_empty() && rows[0].secret_refs.is_empty());

        // 停用后删除不会被同步重建；重新启用后凭据仍存在则重建。
        let mut disabled = load("example-auto", AUTO);
        disabled[0].status = PluginStatus::Disabled;
        fixture.accounts.delete(rows[0].id).unwrap();
        fixture
            .accounts
            .sync_auto(&disabled, &env, &SystemCredentialReader, Timestamp::now())
            .unwrap();
        assert!(fixture.rows().is_empty());
        assert!(sync(&mut fixture.accounts).is_empty());
        assert_eq!(fixture.rows().len(), 1);

        // 内容无法解析不等于凭据消失。
        fs::write(&login, "{").unwrap();
        let failures = sync(&mut fixture.accounts);
        assert!(matches!(
            failures[0].error,
            PresenceError::Credential(CredentialError::InvalidContent)
        ));
        assert_eq!(fixture.rows().len(), 1);

        fs::remove_file(&login).unwrap();
        assert!(sync(&mut fixture.accounts).is_empty());
        assert!(fixture.rows().is_empty());

        // 同一插件另有被动额度时，没有凭据也保留账户。
        let combined = load("example-auto", &format!("{AUTO}{PASSIVE_STREAM}"));
        fixture
            .accounts
            .ensure_auto("example-auto", "Example Auto")
            .unwrap();
        fixture
            .accounts
            .ensure_auto("example-auto", "Example Auto")
            .unwrap();
        fixture
            .accounts
            .sync_auto(&combined, &env, &SystemCredentialReader, Timestamp::now())
            .unwrap();
        assert_eq!(fixture.rows().len(), 1);
        fixture.shutdown();
    }
}
