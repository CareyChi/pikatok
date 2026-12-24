//! 设置的账户分段（ui.md §4.6；dev-ui.md U12）。
//!
//! 账户与插件清单在后台线程读取；试查询、保存与删除交给额度服务
//! （`QuotaControl`），结果经通道送回界面线程。密钥只随提交内容传递，不读回界面。

mod form;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    error::Error,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    thread::{self, JoinHandle},
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::tz::TimeZone;
use model::{Account, QuotaReport};
use plugin::{AccountMode, BuiltinPlugin, HostInfo, Manifest, PluginStatus, load_plugins};
use quota::QuotaError;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use store::ChangeSignal;

pub(super) use self::form::is_web_url;
use self::form::{Field, FieldError, Form, preview_rows};
use super::{
    ledger::format::plugin_color_index,
    plugin_meta::PluginMetas,
    ui::{
        AccountField, AccountFieldError, AccountGroupToggle, AccountPluginChoice,
        AccountPreviewRow, AccountRow, AccountsData, AccountsListError, AccountsLoadState,
        AccountsStep, AccountsTrialState, CurrencyData, MainWindow,
    },
    views::{Navigation, SharedSettings, ViewContext, ViewModule},
};
use crate::{
    accounts::{AccountForm, Accounts},
    bridge::panel_quota::quota_error_phrase,
    quota_service::{QuotaControl, QuotaServiceError},
    resources::builtin_plugins,
    secrets::Secret,
    settings::QuotaOrder,
    usage::{PLUGIN_API_VERSION, read_plugin_rows},
};

/// 试查询错误原文的最大字符数。
const ERROR_DETAIL_CHARS: usize = 200;
/// 下拉选项的顺序，与 .slint 中的选项一致。
const ORDERS: [QuotaOrder; 2] = [QuotaOrder::Remaining, QuotaOrder::Manual];
const REFRESH_CHOICES: [Option<u32>; 7] = [
    None,
    Some(60),
    Some(300),
    Some(900),
    Some(1800),
    Some(3600),
    Some(0),
];

/// 从其他位置打开账户分段时要做的事。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountsTarget {
    Section,
    /// 开始添加账户。
    Add,
    /// 编辑指定的手动账户；自动账户与插件不可用的账户只定位到分段。
    Edit(i64),
}

pub struct AccountsConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    /// 内置插件的（目录名，清单）。
    pub builtins: &'static [(&'static str, &'static str)],
}

struct PluginEntry {
    manifest: Option<Manifest>,
    enabled: bool,
    name: String,
    badge: String,
}

fn account_can_delete(auto: bool, entry: Option<&PluginEntry>) -> bool {
    !auto || !entry.is_some_and(|entry| entry.enabled && entry.manifest.is_some())
}

struct Loaded {
    accounts: Vec<Account>,
    plugins: BTreeMap<String, PluginEntry>,
    visibility: BTreeMap<i64, BTreeMap<String, bool>>,
    remaining_order: Vec<i64>,
}

enum Reply {
    Loaded {
        request: u64,
        loaded: Option<Box<Loaded>>,
    },
    Trial {
        generation: u64,
        result: Result<QuotaReport, QuotaError>,
    },
    /// 成功时的值为旧密钥条目是否删除失败。
    Saved {
        generation: u64,
        result: Result<bool, String>,
    },
    /// 启停或刷新间隔写入完成。
    Updated(Result<(), String>),
    Moved(Result<(), String>),
    Reordered(Result<(), String>),
    Deleted {
        id: i64,
        result: Result<(), String>,
    },
}

/// 把后台结果送回界面线程。
#[derive(Clone)]
struct Outbox {
    replies: Sender<Reply>,
    window: slint::Weak<MainWindow>,
}

impl Outbox {
    fn send(&self, reply: Reply) {
        // 模块或事件循环已结束时没有接收方
        if self.replies.send(reply).is_ok()
            && let Err(error) = self.window.upgrade_in_event_loop(|window| {
                window.global::<AccountsData>().invoke_deliver();
            })
        {
            eprintln!("送回账户结果失败：{error}");
        }
    }
}

/// 读取线程；模块销毁时等它做完并退出，之后不再占用数据库。
struct Worker {
    jobs: Option<Sender<u64>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // 关闭任务通道后线程退出
        self.jobs = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("账户读取线程异常退出");
        }
    }
}

pub struct AccountSettings {
    window: slint::Weak<MainWindow>,
    outbox: Outbox,
    replies: Receiver<Reply>,
    worker: Worker,
    quota: Option<QuotaControl>,
    settings: Option<Rc<SharedSettings>>,
    loaded: Option<Box<Loaded>>,
    /// 最近一次提交的读取序号与已收到的序号。
    requested: u64,
    received: u64,
    active: bool,
    pending: Option<AccountsTarget>,
    /// 尚未完成的移动数；一次移动要写多个账户，期间读到的中间顺序不显示。
    moving: u32,
    /// 拖动排序前的排序方式；有一次保存成功即清除，全部失败时据此还原。
    order_before_drag: Option<QuotaOrder>,
    /// 序号早于它的读取可能含移动的中间顺序。
    settled: u64,
    /// 最近移动的账户，重排时保留它的行。
    moved: i32,
    /// 选择步骤各项对应的插件 id。
    choices: Vec<String>,
    form: Option<Form>,
    /// 试查询过的提交内容，保存时原样使用。
    submitted: Option<AccountForm>,
    /// 区分已放弃的试查询与保存。
    generation: u64,
    auto_rows: Rc<VecModel<AccountRow>>,
    manual_rows: Rc<VecModel<AccountRow>>,
    rows: Rc<VecModel<AccountRow>>,
    fields: Rc<VecModel<AccountField>>,
}

impl AccountSettings {
    pub fn attach(window: &MainWindow, context: &ViewContext) -> Rc<RefCell<Self>> {
        let module = Self::new(
            window,
            AccountsConfig {
                data_dir: context.env.data_dir.clone(),
                db_path: context.env.db_path.clone(),
                builtins: builtin_plugins(),
            },
        );
        module
            .borrow_mut()
            .set_settings(Rc::clone(&context.settings));
        module
    }

    /// 在此注册 `AccountsData` 上的回调。
    pub fn new(window: &MainWindow, config: AccountsConfig) -> Rc<RefCell<Self>> {
        let (reply_sender, replies) = unbounded();
        let outbox = Outbox {
            replies: reply_sender,
            window: window.as_weak(),
        };
        let worker = spawn_worker(config, outbox.clone());
        let auto_rows = Rc::new(VecModel::default());
        let manual_rows = Rc::new(VecModel::default());
        let rows = Rc::new(VecModel::default());
        let fields = Rc::new(VecModel::default());
        let data = window.global::<AccountsData>();
        data.set_auto_rows(ModelRc::from(auto_rows.clone()));
        data.set_manual_rows(ModelRc::from(manual_rows.clone()));
        data.set_rows(ModelRc::from(rows.clone()));
        data.set_fields(ModelRc::from(fields.clone()));

        let module = Rc::new(RefCell::new(Self {
            window: window.as_weak(),
            outbox,
            replies,
            worker,
            quota: None,
            settings: None,
            loaded: None,
            requested: 0,
            received: 0,
            active: false,
            pending: None,
            moving: 0,
            order_before_drag: None,
            settled: 0,
            moved: 0,
            choices: Vec::new(),
            form: None,
            submitted: None,
            generation: 0,
            auto_rows,
            manual_rows,
            rows,
            fields,
        }));
        let weak = Rc::downgrade(&module);

        let this = weak.clone();
        data.on_add_requested(move || with(&this, Self::add));
        let this = weak.clone();
        data.on_plugin_chosen(move |index| {
            with(&this, |module, window| module.choose(window, index));
        });
        let this = weak.clone();
        data.on_label_edited(move |text| {
            with(&this, |module, _| {
                if let Some(form) = &mut module.form {
                    form.label = text.into();
                }
            });
        });
        let this = weak.clone();
        data.on_field_edited(move |index, text| {
            with(&this, |module, _| {
                if let Some(field) = module.field_mut(index) {
                    field.value = text.into();
                }
            });
        });
        let this = weak.clone();
        data.on_field_selected(move |index, choice| {
            with(&this, |module, _| module.select_choice(index, choice));
        });
        let this = weak.clone();
        data.on_submit_requested(move || with(&this, Self::trial));
        let this = weak.clone();
        data.on_back_requested(move || with(&this, Self::back));
        let this = weak.clone();
        data.on_cancel_requested(move || with(&this, Self::cancel));
        let this = weak.clone();
        data.on_save_requested(move || with(&this, Self::save));
        let this = weak.clone();
        data.on_toggle_requested(move |id, enabled| {
            with(&this, |module, window| {
                module.toggle(window, id.into(), enabled);
            });
        });
        let this = weak.clone();
        data.on_order_selected(move |choice| {
            with(&this, |module, window| module.select_order(window, choice));
        });
        let this = weak.clone();
        data.on_interval_selected(move |id, choice| {
            with(&this, |module, window| {
                module.select_interval(window, id.into(), choice);
            });
        });
        let this = weak.clone();
        data.on_move_requested(move |id, up| {
            with(&this, |module, window| module.move_account(window, id, up));
        });
        let this = weak.clone();
        data.on_group_visibility_requested(move |id, name, visible| {
            with(&this, |module, window| {
                module.set_group_visibility(window, id.into(), name.into(), visible);
            });
        });
        let this = weak.clone();
        data.on_reorder_requested(move |from, to| {
            with(&this, |module, window| module.reorder(window, from, to));
        });
        let this = weak.clone();
        data.on_reorder_overview(move |from, to| {
            with(&this, |module, window| {
                let rows = window.global::<super::ui::OverviewData>().get_quota_rows();
                let mut ids: Vec<i64> = Vec::new();
                for row in rows.iter() {
                    let id = i64::from(row.account_id);
                    if ids.last() != Some(&id) {
                        ids.push(id);
                    }
                }
                module.apply_reorder(window, ids.into_iter(), from, to);
            });
        });
        let this = weak.clone();
        data.on_edit_requested(move |id| {
            with(&this, |module, window| module.edit(window, id.into()));
        });
        let this = weak.clone();
        data.on_delete_requested(move |id| {
            with(&this, |module, window| {
                if !module.can_delete(id) {
                    return;
                }
                let data = window.global::<AccountsData>();
                data.set_list_error(AccountsListError::None);
                data.set_confirm_id(id);
            });
        });
        let this = weak.clone();
        data.on_delete_confirmed(move || with(&this, Self::delete));
        let this = weak.clone();
        data.on_delete_cancelled(move || {
            with(&this, |_, window| {
                window.global::<AccountsData>().set_confirm_id(0);
            });
        });
        data.on_deliver(move || with(&weak, Self::receive));

        module
    }

    /// 装配层在额度服务启动后注入；试查询与账户写入经它完成。
    pub fn set_quota_control(&mut self, quota: QuotaControl) {
        self.quota = Some(quota);
    }

    /// 排序方式经它读写。
    pub fn set_settings(&mut self, settings: Rc<SharedSettings>) {
        self.settings = Some(settings);
        self.show_order();
    }

    fn show_order(&self) {
        let (Some(settings), Some(window)) = (&self.settings, self.window.upgrade()) else {
            return;
        };
        let order = settings.get().quota.order;
        if let Some(index) = ORDERS.iter().position(|&choice| choice == order) {
            window
                .global::<AccountsData>()
                .set_order_index(index as i32);
        }
    }

    fn select_order(&mut self, window: &MainWindow, choice: i32) {
        let order = usize::try_from(choice)
            .ok()
            .and_then(|choice| ORDERS.get(choice));
        let (Some(&order), Some(settings)) = (order, &self.settings) else {
            return;
        };
        if order == settings.get().quota.order {
            return;
        }
        let sent = settings.update(|settings| settings.quota.order = order);
        if let Err(error) = &sent {
            eprintln!("保存设置失败：{error}");
        }
        // 设置文件无法解析或读取时写入不会落盘（由 general.rs 读取并记录）
        let file = window.global::<CurrencyData>();
        let broken = file.get_file_error_line() > 0 || file.get_read_failed();
        window
            .global::<AccountsData>()
            .set_list_error(if sent.is_err() || broken {
                AccountsListError::Save
            } else {
                AccountsListError::None
            });
        self.show_order();
        self.show_accounts();
    }

    fn quota(&self) -> Result<&QuotaControl, QuotaServiceError> {
        self.quota.as_ref().ok_or(QuotaServiceError::Closed)
    }

    fn reload(&mut self) {
        let idle = self.requested == self.received;
        self.requested += 1;
        if idle {
            self.load_latest();
        }
    }

    // 已有读取时只更新代次；结果回来后才启动最新一份，不为每条通知重读整套清单。
    fn load_latest(&self) {
        if let Some(jobs) = &self.worker.jobs
            && jobs.send(self.requested).is_err()
        {
            eprintln!("账户读取线程已退出");
        }
    }

    fn account(&self, id: i64) -> Option<(&Account, &Manifest, &PluginEntry)> {
        let loaded = self.loaded.as_ref()?;
        let account = loaded.accounts.iter().find(|account| account.id == id)?;
        let entry = loaded.plugins.get(&account.plugin_id)?;
        Some((account, entry.manifest.as_ref()?, entry))
    }

    fn field_mut(&mut self, index: i32) -> Option<&mut Field> {
        self.form
            .as_mut()?
            .fields
            .get_mut(usize::try_from(index).ok()?)
    }

    fn select_choice(&mut self, index: i32, choice: i32) {
        let Ok(row) = usize::try_from(index) else {
            return;
        };
        let Some(field) = self.field_mut(index) else {
            return;
        };
        let Some(value) = usize::try_from(choice)
            .ok()
            .and_then(|choice| field.choices().into_iter().nth(choice))
        else {
            return;
        };
        field.value = value;
        let updated = field_row(field);
        self.fields.set_row_data(row, updated);
    }

    fn add(&mut self, window: &MainWindow) {
        if self.loaded.is_none() {
            return;
        }
        self.discard_form(window);
        self.show_choices(window);
        window
            .global::<AccountsData>()
            .set_step(AccountsStep::Choose);
        reveal(window);
    }

    /// 可手动添加账户的已启用插件。
    fn show_choices(&mut self, window: &MainWindow) {
        let plugins = self.loaded.iter().flat_map(|loaded| &loaded.plugins);
        let (ids, rows): (Vec<_>, Vec<_>) = plugins
            .filter(|(_, entry)| {
                let account = entry
                    .manifest
                    .as_ref()
                    .and_then(|manifest| manifest.quota.as_ref())
                    .map(|quota| &quota.account);
                entry.enabled && matches!(account, Some(AccountMode::Manual))
            })
            .map(|(id, entry)| {
                let row = AccountPluginChoice {
                    badge: entry.badge.as_str().into(),
                    plugin_id: id.clone().into(),
                    color_index: plugin_color_index(id),
                    name: entry.name.as_str().into(),
                };
                (id.clone(), row)
            })
            .unzip();
        self.choices = ids;
        window
            .global::<AccountsData>()
            .set_plugins(ModelRc::new(VecModel::from(rows)));
    }

    fn choose(&mut self, window: &MainWindow, index: i32) {
        let manifest = usize::try_from(index)
            .ok()
            .and_then(|index| self.choices.get(index))
            .and_then(|id| self.loaded.as_ref()?.plugins.get(id))
            .and_then(|entry| entry.manifest.clone());
        if let Some(manifest) = manifest {
            let mut form = Form::new(manifest, None);
            // 手动顺序里新账户排在末尾
            form.sort = self
                .loaded
                .iter()
                .flat_map(|loaded| &loaded.accounts)
                .map(|account| account.sort + 1)
                .max()
                .unwrap_or(0);
            self.form = Some(form);
            self.show_fill(window);
        }
    }

    fn edit(&mut self, window: &MainWindow, id: i64) {
        let Some((account, manifest, entry)) = self.account(id) else {
            return;
        };
        if account.auto || !entry.enabled {
            return;
        }
        let form = Form::new(manifest.clone(), Some(account));
        self.discard_form(window);
        self.form = Some(form);
        self.show_fill(window);
    }

    fn show_fill(&mut self, window: &MainWindow) {
        let Some(form) = &self.form else {
            return;
        };
        let data = window.global::<AccountsData>();
        data.set_editing(form.account_id != 0);
        data.set_form_plugin(form.manifest.plugin.name.as_str().into());
        data.set_label_text(form.label.as_str().into());
        data.set_label_error(field_error(form.label_error));
        self.fields
            .set_vec(form.fields.iter().map(field_row).collect::<Vec<_>>());
        data.set_step(AccountsStep::Fill);
        reveal(window);
    }

    /// 丢弃表单（含已填的密钥）与进行中请求的结果。
    fn discard_form(&mut self, window: &MainWindow) {
        self.generation += 1;
        self.form = None;
        self.submitted = None;
        self.fields.set_vec(Vec::new());
        let data = window.global::<AccountsData>();
        data.set_step(AccountsStep::Closed);
        data.set_label_text(SharedString::new());
        data.set_saving(false);
        data.set_save_failed(false);
        data.set_confirm_id(0);
        data.set_list_error(AccountsListError::None);
    }

    fn cancel(&mut self, window: &MainWindow) {
        self.discard_form(window);
        focus_add(window);
    }

    fn back(&mut self, window: &MainWindow) {
        match window.global::<AccountsData>().get_step() {
            AccountsStep::Preview => {
                self.generation += 1;
                self.submitted = None;
                self.show_fill(window);
            }
            AccountsStep::Fill => self.add(window),
            AccountsStep::Choose | AccountsStep::Closed => {}
        }
    }

    fn trial(&mut self, window: &MainWindow) {
        let data = window.global::<AccountsData>();
        if data.get_step() != AccountsStep::Fill {
            return;
        }
        let Some(form) = &mut self.form else {
            return;
        };
        let Some(submitted) = form.submit() else {
            data.set_label_error(field_error(form.label_error));
            for (row, field) in form.fields.iter().enumerate() {
                self.fields.set_row_data(row, field_row(field));
            }
            return;
        };
        let plugin_id = form.manifest.plugin.id.clone();
        self.generation += 1;
        let generation = self.generation;
        data.set_label_text(submitted.label.as_str().into());
        data.set_label_error(AccountFieldError::None);
        data.set_trial_state(AccountsTrialState::Running);
        data.set_save_failed(false);
        data.set_step(AccountsStep::Preview);
        reveal(window);

        self.submitted = Some(submitted.clone());
        let outbox = self.outbox.clone();
        let sent = self.quota().and_then(|quota| {
            quota.trial(plugin_id, submitted, move |result| {
                outbox.send(Reply::Trial { generation, result });
            })
        });
        if let Err(error) = sent {
            eprintln!("提交试查询失败：{error}");
            data.set_trial_state(AccountsTrialState::Failed);
            data.set_trial_error(error.to_string().into());
            data.set_trial_detail(SharedString::new());
        }
    }

    /// 在额度服务线程执行账户写入。
    fn write(
        &self,
        job: impl FnOnce(&mut Accounts) -> Reply + Send + 'static,
    ) -> Result<(), QuotaServiceError> {
        let outbox = self.outbox.clone();
        self.quota()?
            .accounts(move |accounts| outbox.send(job(accounts)))
    }

    fn save(&mut self, window: &MainWindow) {
        let data = window.global::<AccountsData>();
        if data.get_step() != AccountsStep::Preview
            || data.get_trial_state() != AccountsTrialState::Ready
            || data.get_saving()
        {
            return;
        }
        let (Some(form), Some(submitted)) = (&self.form, &self.submitted) else {
            return;
        };
        let (manifest, submitted) = (form.manifest.clone(), submitted.clone());
        let generation = self.generation;
        data.set_saving(true);
        data.set_save_failed(false);
        let sent = self.write(move |accounts| {
            let result = accounts
                .save(&manifest, &submitted)
                .map(|outcome| {
                    if let Some(error) = &outcome.stale_secret {
                        eprintln!("删除旧密钥条目失败：{error}");
                    }
                    outcome.stale_secret.is_some()
                })
                .map_err(|error| error.to_string());
            Reply::Saved { generation, result }
        });
        if let Err(error) = sent {
            self.save_failed(window, &error.to_string());
        }
    }

    fn save_failed(&self, window: &MainWindow, error: &str) {
        eprintln!("保存账户失败：{error}");
        let data = window.global::<AccountsData>();
        data.set_saving(false);
        data.set_save_failed(true);
        data.set_save_error(error.into());
    }

    fn toggle(&mut self, window: &MainWindow, id: i64, enabled: bool) {
        let Some((account, manifest, _)) = self.account(id) else {
            return;
        };
        let manifest = manifest.clone();
        let form = toggle_form(account, enabled);
        window
            .global::<AccountsData>()
            .set_list_error(AccountsListError::None);
        let sent = self.write(move |accounts| {
            Reply::Updated(
                accounts
                    .save(&manifest, &form)
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
            )
        });
        if let Err(error) = sent {
            self.update_failed(window, &error.to_string());
        }
    }

    fn select_interval(&mut self, window: &MainWindow, id: i64, choice: i32) {
        let Some(&secs) = usize::try_from(choice)
            .ok()
            .and_then(|choice| REFRESH_CHOICES.get(choice))
        else {
            return;
        };
        window
            .global::<AccountsData>()
            .set_list_error(AccountsListError::None);
        let sent = self.write(move |accounts| {
            Reply::Updated(
                accounts
                    .set_refresh_secs(id, secs)
                    .map_err(|error| error.to_string()),
            )
        });
        if let Err(error) = sent {
            self.update_failed(window, &error.to_string());
        }
    }

    fn move_account(&mut self, window: &MainWindow, id: i32, up: bool) {
        window
            .global::<AccountsData>()
            .set_list_error(AccountsListError::None);
        self.moved = id;
        let sent = self.write(move |accounts| {
            Reply::Moved(
                accounts
                    .move_account(id.into(), up)
                    .map_err(|error| error.to_string()),
            )
        });
        match sent {
            Ok(()) => self.moving += 1,
            Err(error) => self.update_failed(window, &error.to_string()),
        }
    }

    fn set_group_visibility(&mut self, window: &MainWindow, id: i64, name: String, visible: bool) {
        let Some((_, manifest, _)) = self.account(id) else {
            return;
        };
        if !manifest.quota.as_ref().is_some_and(|quota| {
            quota
                .group
                .iter()
                .any(|group| group.name == name && group.toggle_label.is_some())
        }) {
            return;
        }
        if let Err(error) = self.write(move |accounts| {
            Reply::Updated(
                accounts
                    .set_group_visibility(id, name, visible)
                    .map_err(|error| error.to_string()),
            )
        }) {
            self.update_failed(window, &error.to_string());
        }
    }

    fn reorder(&mut self, window: &MainWindow, from: i32, to: i32) {
        let order: Vec<_> = self.rows.iter().map(|row| i64::from(row.id)).collect();
        self.apply_reorder(window, order.into_iter(), from, to);
    }

    fn apply_reorder(
        &mut self,
        window: &MainWindow,
        order: impl Iterator<Item = i64>,
        from: i32,
        to: i32,
    ) {
        let Some(order) = super::plugin_meta::reorder_account_ids(order, from.into(), to.into())
        else {
            return;
        };
        self.moved = from;
        let saved = order.clone();
        // 结果经事件循环送回，一定晚于下面的界面更新。
        if let Err(error) = self.write(move |accounts| {
            Reply::Reordered(
                accounts
                    .reorder_accounts(saved)
                    .map_err(|error| error.to_string()),
            )
        }) {
            self.update_failed(window, &error.to_string());
            return;
        }
        self.moving += 1;
        self.show_new_order(window, &order);
    }

    /// 保存完成前就把内存中的账户与各界面的行换成新顺序。
    fn show_new_order(&mut self, window: &MainWindow, order: &[i64]) {
        let rank = |id: i64| {
            order
                .iter()
                .position(|&other| other == id)
                .unwrap_or(order.len())
        };
        if let Some(loaded) = &mut self.loaded {
            loaded.accounts.sort_by_key(|account| rank(account.id));
            for (sort, account) in (0..).zip(&mut loaded.accounts) {
                account.sort = sort;
            }
        }
        // 原地改写行，不销毁正在执行拖动回调的行元素。
        let mut rows: Vec<_> = self.rows.iter().collect();
        rows.sort_by_key(|row| rank(row.id.into()));
        for (index, row) in rows.into_iter().enumerate() {
            if self.rows.row_data(index).as_ref() != Some(&row) {
                self.rows.set_row_data(index, row);
            }
        }
        if let Some(settings) = &self.settings {
            let previous = settings.get().quota.order;
            self.order_before_drag.get_or_insert(previous);
        }
        self.select_order(window, order_choice(QuotaOrder::Manual));
        self.show_accounts();
        super::overview::begin_account_order(window, order);
    }

    fn update_failed(&mut self, window: &MainWindow, error: &str) {
        eprintln!("修改账户失败：{error}");
        window
            .global::<AccountsData>()
            .set_list_error(AccountsListError::Save);
        // 重建行，使开关与下拉回到已保存的状态
        self.auto_rows.set_vec(Vec::new());
        self.manual_rows.set_vec(Vec::new());
        self.rows.set_vec(Vec::new());
        self.show_accounts();
    }

    fn can_delete(&self, id: i32) -> bool {
        self.rows.iter().any(|row| row.id == id && row.can_delete)
    }

    fn delete(&mut self, window: &MainWindow) {
        let data = window.global::<AccountsData>();
        let id = i64::from(data.get_confirm_id());
        if !self.can_delete(id as i32) {
            data.set_confirm_id(0);
            return;
        }
        data.set_confirm_id(0);
        let sent = self.write(move |accounts| Reply::Deleted {
            id,
            result: accounts.delete(id).map_err(|error| error.to_string()),
        });
        if let Err(error) = sent {
            eprintln!("删除账户失败：{error}");
            data.set_list_error(AccountsListError::Delete);
        }
    }

    fn receive(&mut self, window: &MainWindow) {
        while let Ok(reply) = self.replies.try_recv() {
            self.apply(window, reply);
        }
    }

    fn apply(&mut self, window: &MainWindow, reply: Reply) {
        let data = window.global::<AccountsData>();
        match reply {
            Reply::Loaded { request, loaded } => {
                self.received = request;
                if request != self.requested {
                    self.load_latest();
                } else if self.moving == 0 && request >= self.settled {
                    // 不显示过时代次，也不消耗刚写账后的导航目标。
                    self.show_loaded(window, loaded);
                }
            }
            Reply::Trial { generation, result } => {
                if generation == self.generation {
                    show_trial(window, result);
                }
            }
            Reply::Saved { generation, result } => {
                match result {
                    Ok(stale_secret) => {
                        if generation == self.generation {
                            self.cancel(window);
                        }
                        if stale_secret {
                            data.set_list_error(AccountsListError::StaleSecret);
                        }
                    }
                    Err(error) if generation == self.generation => {
                        self.save_failed(window, &error);
                    }
                    Err(error) => {
                        eprintln!("保存账户失败：{error}");
                        data.set_list_error(AccountsListError::Save);
                    }
                }
                self.reload();
            }
            Reply::Updated(result) => {
                if let Err(error) = result {
                    self.update_failed(window, &error);
                }
                self.reload();
            }
            Reply::Moved(result) => {
                self.moving -= 1;
                if let Err(error) = result {
                    self.update_failed(window, &error);
                }
                self.reload();
                self.settled = self.requested;
            }
            Reply::Reordered(result) => {
                self.moving -= 1;
                match result {
                    Ok(()) => self.order_before_drag = None,
                    Err(error) => {
                        if self.moving == 0
                            && let Some(previous) = self.order_before_drag.take()
                        {
                            self.select_order(window, order_choice(previous));
                        }
                        self.update_failed(window, &error);
                    }
                }
                if self.moving == 0 {
                    self.order_before_drag = None;
                }
                self.reload();
                self.settled = self.requested;
                super::overview::finish_account_order(window);
            }
            Reply::Deleted { id, result } => {
                match result {
                    Ok(()) => {
                        if self.form.as_ref().is_some_and(|form| form.account_id == id) {
                            self.discard_form(window);
                        }
                        focus_add(window);
                    }
                    Err(error) => {
                        eprintln!("删除账户失败：{error}");
                        data.set_list_error(AccountsListError::Delete);
                    }
                }
                self.reload();
            }
        }
    }

    fn show_loaded(&mut self, window: &MainWindow, loaded: Option<Box<Loaded>>) {
        let data = window.global::<AccountsData>();
        data.set_load_state(match loaded {
            Some(_) => AccountsLoadState::Ready,
            None => AccountsLoadState::Failed,
        });
        self.loaded = loaded;
        self.show_accounts();
        if data.get_step() == AccountsStep::Choose {
            self.show_choices(window);
        }
        self.apply_target(window);
    }

    fn show_accounts(&self) {
        let (mut auto, mut manual) = (Vec::new(), Vec::new());
        let mut unified = Vec::new();
        if let Some(loaded) = &self.loaded {
            let metas = PluginMetas::default();
            for account in &loaded.accounts {
                let entry = loaded.plugins.get(&account.plugin_id);
                let (name, badge) = entry.map_or_else(
                    || {
                        let meta = metas.get(&account.plugin_id);
                        (meta.name.to_string(), meta.badge.to_string())
                    },
                    |entry| (entry.name.clone(), entry.badge.clone()),
                );
                let has_manifest = entry.is_some_and(|entry| entry.manifest.is_some());
                let enabled_plugin = entry.is_some_and(|entry| entry.enabled);
                let row = AccountRow {
                    id: account.id as i32,
                    auto: account.auto,
                    can_delete: account_can_delete(account.auto, entry),
                    group_toggles: ModelRc::from(Rc::new(VecModel::from(
                        entry
                            .and_then(|entry| entry.manifest.as_ref())
                            .and_then(|manifest| manifest.quota.as_ref())
                            .into_iter()
                            .flat_map(|quota| &quota.group)
                            .filter_map(|group| {
                                Some(AccountGroupToggle {
                                    name: group.name.clone().into(),
                                    label: crate::tr!(group.toggle_label.as_ref()?).into(),
                                    visible: loaded
                                        .visibility
                                        .get(&account.id)
                                        .and_then(|overrides| overrides.get(&group.name))
                                        .copied()
                                        .unwrap_or(group.default_visible.unwrap_or(true)),
                                })
                            })
                            .collect::<Vec<_>>(),
                    ))),
                    badge: badge.into(),
                    plugin_id: account.plugin_id.clone().into(),
                    color_index: plugin_color_index(&account.plugin_id),
                    name: account.label.as_str().into(),
                    plugin: name.into(),
                    enabled: account.enabled,
                    unencrypted: account.inputs.values().any(|value| is_plain_http(value)),
                    usable: has_manifest && (account.auto || enabled_plugin),
                    interval: REFRESH_CHOICES
                        .iter()
                        .position(|&choice| choice == account.refresh_secs)
                        .map_or(-1, |index| index as i32),
                    can_move_up: false,
                    can_move_down: false,
                };
                unified.push(row.clone());
                if account.auto {
                    auto.push(row);
                } else {
                    manual.push(row);
                }
            }
        }
        if let Some(loaded) = &self.loaded
            && self
                .settings
                .as_ref()
                .is_some_and(|settings| settings.get().quota.order == QuotaOrder::Remaining)
        {
            unified.sort_by_key(|row| {
                loaded
                    .remaining_order
                    .iter()
                    .position(|&id| id == i64::from(row.id))
                    .unwrap_or(usize::MAX)
            });
        }
        sync_rows(&self.rows, unified, self.moved);
        for (model, mut rows) in [(&self.auto_rows, auto), (&self.manual_rows, manual)] {
            let last = rows.len().saturating_sub(1);
            for (index, row) in rows.iter_mut().enumerate() {
                row.can_move_up = index > 0;
                row.can_move_down = index < last;
            }
            sync_rows(model, rows, self.moved);
        }
    }

    /// 分段可见且最近提交的读取已完成时处理跳转目标，不按过时的账户列表处理。
    fn apply_target(&mut self, window: &MainWindow) {
        if !self.active || self.loaded.is_none() || self.received != self.requested {
            return;
        }
        let Some(target) = self.pending.take() else {
            return;
        };
        match target {
            AccountsTarget::Section => {}
            AccountsTarget::Add => self.add(window),
            AccountsTarget::Edit(id) => self.edit(window, id),
        }
        reveal(window);
    }
}

impl ViewModule for AccountSettings {
    fn activate(&mut self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.active = true;
        let data = window.global::<AccountsData>();
        data.set_list_error(AccountsListError::None);
        self.show_order();
        if self.loaded.is_none() {
            data.set_load_state(AccountsLoadState::Loading);
        }
        self.reload();
    }

    fn deactivate(&mut self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.active = false;
        self.pending = None;
        self.discard_form(&window);
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        if matches!(
            signal,
            ChangeSignal::AccountChanged { .. }
                | ChangeSignal::PluginChanged { .. }
                | ChangeSignal::QuotaChanged { .. }
        ) {
            self.reload();
        }
    }

    fn navigate(&mut self, target: &Navigation) {
        let Navigation::Accounts(target) = target else {
            return;
        };
        self.pending = Some(*target);
        if let Some(window) = self.window.upgrade() {
            self.apply_target(&window);
        }
    }
}

/// 排序方式在下拉中的序号。
fn order_choice(order: QuotaOrder) -> i32 {
    ORDERS
        .iter()
        .position(|&choice| choice == order)
        .map_or(-1, |index| index as i32)
}

/// 在模块与窗口仍存在时执行界面回调。
fn with(
    module: &Weak<RefCell<AccountSettings>>,
    action: impl FnOnce(&mut AccountSettings, &MainWindow),
) {
    let Some(module) = module.upgrade() else {
        return;
    };
    let mut module = module.borrow_mut();
    if let Some(window) = module.window.upgrade() {
        action(&mut module, &window);
    }
}

fn reveal(window: &MainWindow) {
    let data = window.global::<AccountsData>();
    data.set_reveal_seq(data.get_reveal_seq().wrapping_add(1));
}

fn focus_add(window: &MainWindow) {
    let data = window.global::<AccountsData>();
    data.set_focus_add_seq(data.get_focus_add_seq().wrapping_add(1));
}

fn show_trial(window: &MainWindow, result: Result<QuotaReport, QuotaError>) {
    let data = window.global::<AccountsData>();
    match result {
        Ok(report) => {
            let rows: Vec<_> = preview_rows(&report, &TimeZone::system())
                .into_iter()
                .map(|row| AccountPreviewRow {
                    label: row.label.into(),
                    value: row.value.into(),
                    detail: row.detail.into(),
                })
                .collect();
            data.set_preview_plan(report.plan.unwrap_or_default().into());
            data.set_preview_rows(ModelRc::new(VecModel::from(rows)));
            data.set_trial_state(AccountsTrialState::Ready);
        }
        Err(error) => {
            data.set_trial_error(quota_error_phrase(error.kind).into());
            data.set_trial_detail(clip(&error.message, ERROR_DETAIL_CHARS).into());
            data.set_trial_state(AccountsTrialState::Failed);
        }
    }
}

fn clip(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let head: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn is_plain_http(value: &str) -> bool {
    value
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
}

fn field_error(error: Option<FieldError>) -> AccountFieldError {
    match error {
        None => AccountFieldError::None,
        Some(FieldError::Required) => AccountFieldError::Required,
        Some(FieldError::Url) => AccountFieldError::Url,
        Some(FieldError::Number) => AccountFieldError::Number,
    }
}

fn field_row(field: &Field) -> AccountField {
    let choices = field.choices();
    let selected = choices.iter().position(|choice| *choice == field.value);
    let choices: Vec<SharedString> = choices
        .into_iter()
        .map(|choice| match choice.as_str() {
            "" => "—".into(),
            _ => choice.into(),
        })
        .collect();
    AccountField {
        label: field.label().into(),
        secret: field.is_secret(),
        choices: ModelRc::new(VecModel::from(choices)),
        selected: selected.map_or(-1, |index| index as i32),
        value: field.value.as_str().into(),
        stored: field.stored,
        error: field_error(field.error),
    }
}

/// 账户集合不变时原地更新行，保留行内焦点；相邻两行互换时只挪动 `moved` 之外的那一行。
fn sync_rows(model: &VecModel<AccountRow>, rows: Vec<AccountRow>, moved: i32) {
    let old: Vec<_> = model.iter().map(|row| row.id).collect();
    let new: Vec<_> = rows.iter().map(|row| row.id).collect();
    if old != new {
        let Some(first) = adjacent_swap(&old, &new) else {
            model.set_vec(rows);
            return;
        };
        let (from, to) = if old[first] == moved {
            (first + 1, first)
        } else {
            (first, first + 1)
        };
        let row = model.remove(from);
        model.insert(to, row);
    }
    for (index, row) in rows.into_iter().enumerate() {
        if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
}

/// `new` 由 `old` 互换相邻两项得到时，返回两项中靠前的位置。
fn adjacent_swap(old: &[i32], new: &[i32]) -> Option<usize> {
    let first = old.iter().zip(new).position(|(old, new)| old != new)?;
    let mut swapped = old.to_vec();
    if first + 1 >= swapped.len() {
        return None;
    }
    swapped.swap(first, first + 1);
    (swapped == new).then_some(first)
}

fn spawn_worker(config: AccountsConfig, outbox: Outbox) -> Worker {
    let (jobs, queue) = unbounded();
    let thread = thread::Builder::new()
        .name("pikatok-account-settings".into())
        .spawn(move || {
            for request in queue {
                let loaded = load(&config.data_dir, &config.db_path, config.builtins)
                    .map_err(|error| eprintln!("读取账户失败：{error}"))
                    .ok();
                outbox.send(Reply::Loaded {
                    request,
                    loaded: loaded.map(Box::new),
                });
            }
        })
        .expect("启动账户读取线程失败");
    Worker {
        jobs: Some(jobs),
        thread: Some(thread),
    }
}

fn load(
    data_dir: &Path,
    db_path: &Path,
    builtins: &[(&str, &str)],
) -> Result<Loaded, Box<dyn Error>> {
    let rows = read_plugin_rows(db_path)?;
    let builtins: Vec<_> = builtins
        .iter()
        .map(|&(directory, manifest)| BuiltinPlugin {
            directory,
            manifest,
        })
        .collect();
    let host = HostInfo {
        api_version: PLUGIN_API_VERSION,
        version: env!("CARGO_PKG_VERSION").parse()?,
        other_ids: Vec::new(),
    };
    let metas = PluginMetas::default();
    let mut quota_metas = PluginMetas::default();
    let plugins = load_plugins(&builtins, &data_dir.join("plugins"), &host, &rows)?
        .into_iter()
        .map(|plugin| {
            if let Some(manifest) = &plugin.manifest {
                quota_metas.insert_manifest(&plugin.id, manifest);
            }
            let name = plugin.manifest.as_ref().map_or_else(
                || plugin.id.clone(),
                |manifest| manifest.plugin.name.clone(),
            );
            let badge = plugin
                .manifest
                .as_ref()
                .and_then(|manifest| manifest.plugin.badge.clone())
                .unwrap_or_else(|| metas.get(&name).badge.to_string());
            let entry = PluginEntry {
                enabled: plugin.status == PluginStatus::Enabled,
                manifest: plugin.manifest,
                name,
                badge,
            };
            (plugin.id, entry)
        })
        .collect();
    let connection = store::open_read_only(db_path)?;
    let accounts = store::query_accounts(&connection)?;
    let mut visibility = BTreeMap::new();
    for account in &accounts {
        let switches = store::query_quota_group_visibility(&connection, account.id)?;
        if !switches.is_empty() {
            visibility.insert(account.id, switches);
        }
    }
    let now = jiff::Zoned::now();
    let quota = crate::bridge::panel_quota::load_accounts(db_path, &quota_metas, now.timestamp())?;
    let mut remaining_order = Vec::new();
    for group in crate::bridge::panel_quota::quota_groups(&quota, &now, QuotaOrder::Remaining) {
        if remaining_order.last() != Some(&group.account_id) {
            remaining_order.push(group.account_id);
        }
    }
    Ok(Loaded {
        accounts,
        plugins,
        visibility,
        remaining_order,
    })
}

fn toggle_form(account: &Account, enabled: bool) -> AccountForm {
    let values = account
        .inputs
        .iter()
        .map(|(id, value)| (id.clone(), Secret::new(value.clone())))
        .collect();
    AccountForm {
        id: account.id,
        label: account.label.clone(),
        values,
        refresh_secs: account.refresh_secs,
        enabled,
        sort: account.sort,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeMap,
        fs,
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
    };

    use jiff::tz::TimeZone;
    use plugin::parse_manifest;

    use super::{PluginEntry, account_can_delete, toggle_form};
    use crate::{
        accounts::{AccountForm, Accounts, split_account_signals},
        secrets::{Secret, SecretError, SecretStore},
    };

    const MANUAL_WITH_REQUIRED_INPUT: &str = r#"
[plugin]
id = "example-manual"
name = "Example Manual"
version = "1.0.0"
api_version = 1
kind = "service"

[[input]]
id = "base_url"
label = "接口地址"
type = "url"
required = true

[[input]]
id = "note"
label = "备注"
type = "text"
required = false

[[input]]
id = "key"
label = "密钥"
type = "secret"
required = true

[quota]
hosts = ["api.example.com"]
account = "manual"
refresh_secs = 300

[[quota.request]]
id = "balance"
method = "GET"
url = "https://api.example.com/balance"
headers = { Authorization = "Bearer {{input.key}}" }

[[quota.report.balance]]
id = "main"
amount = { response = "balance", path = "/remaining" }
"#;

    #[derive(Clone, Default)]
    struct MemorySecrets(Arc<Mutex<BTreeMap<String, String>>>);

    impl SecretStore for MemorySecrets {
        fn set(&self, name: &str, secret: &Secret) -> Result<(), SecretError> {
            self.0
                .lock()
                .unwrap()
                .insert(name.to_owned(), secret.expose().to_owned());
            Ok(())
        }

        fn get(&self, name: &str) -> Result<Option<Secret>, SecretError> {
            Ok(self.0.lock().unwrap().get(name).cloned().map(Secret::new))
        }

        fn delete(&self, name: &str) -> Result<(), SecretError> {
            self.0.lock().unwrap().remove(name);
            Ok(())
        }
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pikatok-accounts-toggle-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn db(&self) -> PathBuf {
            self.0.join("pikatok.db")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn deletion_availability_follows_plugin_status() {
        let mut entry = PluginEntry {
            manifest: Some(parse_manifest(MANUAL_WITH_REQUIRED_INPUT).unwrap()),
            enabled: true,
            name: String::new(),
            badge: String::new(),
        };
        assert!(account_can_delete(false, Some(&entry)));
        assert!(!account_can_delete(true, Some(&entry)));
        entry.enabled = false;
        assert!(account_can_delete(true, Some(&entry)));
        entry.enabled = true;
        entry.manifest = None;
        assert!(account_can_delete(true, Some(&entry)));
        assert!(account_can_delete(true, None));
    }

    #[test]
    fn toggle_form_preserves_required_non_secret_inputs() {
        let dir = TestDir::new();
        crate::resources::init_from_repository();
        let prices = Arc::new(crate::resources::builtin_prices().clone());
        let writer = store::spawn_writer(
            store::open(dir.db()).unwrap(),
            pricing::make_pricer(prices),
            TimeZone::UTC,
        )
        .unwrap();
        let (_forwarded, changes) = split_account_signals(writer.signals.clone()).unwrap();
        let secrets = MemorySecrets::default();
        let mut accounts = Accounts::new(
            dir.db(),
            writer.sender.clone(),
            changes,
            Box::new(secrets.clone()),
        )
        .unwrap();
        let manifest = parse_manifest(MANUAL_WITH_REQUIRED_INPUT).unwrap();
        let find = |id: i64| {
            store::query_accounts(&store::open_read_only(dir.db()).unwrap())
                .unwrap()
                .into_iter()
                .find(|account| account.id == id)
                .unwrap()
        };

        let created = accounts
            .save(
                &manifest,
                &AccountForm {
                    id: 0,
                    label: "主力".into(),
                    values: BTreeMap::from([
                        ("base_url".into(), Secret::new("https://api.example.com")),
                        ("note".into(), Secret::new("fictional")),
                        ("key".into(), Secret::new("fictional-key")),
                    ]),
                    refresh_secs: Some(600),
                    enabled: true,
                    sort: 3,
                },
            )
            .unwrap();
        let saved = find(created.id);
        let initial_refs = saved.secret_refs.clone();
        let initial_secrets = secrets.0.lock().unwrap().clone();

        // 停用
        accounts
            .save(&manifest, &toggle_form(&saved, false))
            .unwrap();
        let disabled = find(created.id);
        assert!(!disabled.enabled);
        assert_eq!(disabled.inputs, saved.inputs);
        assert_eq!(disabled.secret_refs, initial_refs);
        assert_eq!(disabled.label, "主力");
        assert_eq!(disabled.refresh_secs, Some(600));
        assert_eq!(disabled.sort, 3);
        assert_eq!(*secrets.0.lock().unwrap(), initial_secrets);

        // 再启用
        accounts
            .save(&manifest, &toggle_form(&disabled, true))
            .unwrap();
        let reenabled = find(created.id);
        assert!(reenabled.enabled);
        assert_eq!(reenabled.inputs, saved.inputs);
        assert_eq!(reenabled.secret_refs, initial_refs);
        assert_eq!(*secrets.0.lock().unwrap(), initial_secrets);

        drop(accounts);
        writer.join().unwrap();
    }
}
