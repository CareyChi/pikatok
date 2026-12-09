//! 设置的配置分段、切换对话框与托盘子菜单数据（dev-ui.md U13、dev-core.md §8.1）。
//!
//! 配置的读写、凭据访问与配置文件改写在后台线程完成（[`Profiles`]），结果经通道送回
//! 界面线程。密钥只随提交内容传递，不读回界面。

mod form;

use std::{
    cell::RefCell,
    path::PathBuf,
    rc::{Rc, Weak},
    thread::{self, JoinHandle},
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use model::Profile;
use plugin::Environment;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use switch::{PendingSwitch, SwitchError, Target};

use self::form::{ExtraInput, FieldError, FormErrors, FormInput, extra_input, multiplier_text};
use super::{
    ledger::format::plugin_color_index,
    plugin_meta::{PluginMetas, read_plugin_metas},
    ui::{
        MainWindow, ProfileExtraField, ProfileFailure, ProfileFieldError, ProfileGroup,
        ProfileModelField, ProfileRow, ProfileSwitchPhase, ProfilesData, ProfilesListError,
        ProfilesLoadState,
    },
    views::{ViewContext, ViewModule},
};
use crate::{
    profiles::{ProfileError, ProfileForm, ProfileList, Profiles, SwitchStep},
    secrets::{SecretError, SecretStore},
    tray::TrayProfile,
};

/// 托盘菜单项文字的最大字符数。
const MENU_LABEL_CHARS: usize = 48;

type MenuListener = Box<dyn Fn(Vec<Vec<TrayProfile>>)>;

enum Command {
    Load,
    Save(Box<ProfileForm>),
    Delete(i64),
    Move(i64, bool),
    Switch(i64),
    /// 外部修改提示后继续。
    Resume,
    /// 外部修改提示后取消。
    Abandon,
}

enum Reply {
    Loaded(Result<Box<Loaded>, ProfileError>),
    Saved(Result<Option<SecretError>, ProfileError>),
    Deleted(Result<(), ProfileError>),
    Moved(Result<(), ProfileError>),
    ExternalChange,
    Switched(Result<(), ProfileError>),
}

#[derive(Default)]
struct Loaded {
    list: ProfileList,
    metas: PluginMetas,
    /// 与 [`Target::ALL`] 一一对应。
    paths: [PathBuf; Target::ALL.len()],
}

struct Outbox {
    replies: Sender<Reply>,
    window: slint::Weak<MainWindow>,
}

impl Outbox {
    fn send(&self, reply: Reply) {
        // 模块或事件循环已结束时没有接收方
        if self.replies.send(reply).is_ok()
            && let Err(error) = self.window.upgrade_in_event_loop(|window| {
                window.global::<ProfilesData>().invoke_deliver();
            })
        {
            eprintln!("送回配置结果失败：{error}");
        }
    }
}

/// 配置线程；模块销毁时等它做完并退出，之后不再持有写请求发送端。
struct Worker {
    commands: Option<Sender<Command>>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // 关闭命令通道后线程退出
        self.commands = None;
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("配置线程异常退出");
        }
    }
}

fn spawn_worker(mut profiles: Profiles, data_dir: PathBuf, outbox: Outbox) -> Worker {
    let (commands, queue) = unbounded();
    let thread = thread::Builder::new()
        .name("pikatok-profiles".into())
        .spawn(move || {
            // 等待用户决定的切换。
            let mut pending: Option<(i64, Box<PendingSwitch>)> = None;
            for command in queue {
                match command {
                    Command::Load => {}
                    Command::Save(form) => outbox.send(Reply::Saved(profiles.save(*form))),
                    Command::Delete(id) => outbox.send(Reply::Deleted(profiles.delete(id))),
                    Command::Move(id, up) => {
                        outbox.send(Reply::Moved(profiles.move_profile(id, up)));
                    }
                    Command::Switch(id) => outbox.send(match profiles.begin_switch(id) {
                        Ok(SwitchStep::Done) => Reply::Switched(Ok(())),
                        Ok(SwitchStep::ExternalChange(switch)) => {
                            pending = Some((id, switch));
                            Reply::ExternalChange
                        }
                        Err(error) => Reply::Switched(Err(error)),
                    }),
                    Command::Resume => {
                        let (id, switch) = pending.take().expect("只在外部修改提示后继续");
                        outbox.send(Reply::Switched(profiles.resume_switch(id, &switch)));
                    }
                    Command::Abandon => pending = None,
                }
                outbox.send(Reply::Loaded(load(&profiles, &data_dir).map(Box::new)));
            }
        })
        .expect("启动配置线程失败");
    Worker {
        commands: Some(commands),
        thread: Some(thread),
    }
}

fn load(profiles: &Profiles, data_dir: &std::path::Path) -> Result<Loaded, ProfileError> {
    Ok(Loaded {
        list: profiles.list()?,
        // 清单不可用时以插件标识显示（plugin_meta）。
        metas: read_plugin_metas(data_dir).unwrap_or_else(|error| {
            eprintln!("读取插件清单失败：{error}");
            PluginMetas::default()
        }),
        paths: Target::ALL.map(|target| profiles.config_path(target)),
    })
}

/// 切换对话框的状态。
enum Phase {
    Confirm,
    Running,
    External,
    Failed(ProfileFailure, String),
}

struct Switching {
    id: i64,
    name: String,
    client: String,
    path: String,
    phase: Phase,
    /// 从托盘发起且尚不需要用户决定时不显示对话框。
    hidden: bool,
}

struct FormState {
    id: i64,
    target: Target,
    secret_stored: bool,
}

pub struct ProfileSettings {
    window: slint::Weak<MainWindow>,
    context: ViewContext,
    replies_sender: Sender<Reply>,
    replies: Receiver<Reply>,
    worker: Option<Worker>,
    loaded: Loaded,
    form: Option<FormState>,
    models: Rc<VecModel<ProfileModelField>>,
    extras: Rc<VecModel<ProfileExtraField>>,
    switching: Option<Switching>,
    on_menu: Option<MenuListener>,
    on_attention: Option<Box<dyn Fn()>>,
}

fn with(
    module: &Weak<RefCell<ProfileSettings>>,
    action: impl FnOnce(&mut ProfileSettings, &MainWindow),
) {
    let Some(module) = module.upgrade() else {
        return;
    };
    let window = module.borrow().window.upgrade();
    if let Some(window) = window {
        action(&mut module.borrow_mut(), &window);
    }
}

impl ProfileSettings {
    pub fn attach(window: &MainWindow, context: &ViewContext) -> Rc<RefCell<Self>> {
        let (replies_sender, replies) = unbounded();
        let models = Rc::new(VecModel::default());
        let extras = Rc::new(VecModel::default());
        let data = window.global::<ProfilesData>();
        data.set_models(ModelRc::from(Rc::clone(&models)));
        data.set_extras(ModelRc::from(Rc::clone(&extras)));
        let module = Rc::new(RefCell::new(Self {
            window: window.as_weak(),
            context: context.clone(),
            replies_sender,
            replies,
            worker: None,
            loaded: Loaded::default(),
            form: None,
            models,
            extras,
            switching: None,
            on_menu: None,
            on_attention: None,
        }));

        let weak = Rc::downgrade(&module);
        data.on_deliver({
            let weak = weak.clone();
            move || with(&weak, Self::deliver)
        });
        data.on_add_requested({
            let weak = weak.clone();
            move || with(&weak, Self::add)
        });
        data.on_edit_requested({
            let weak = weak.clone();
            move |id| with(&weak, |module, window| module.edit(window, id.into()))
        });
        data.on_client_selected({
            let weak = weak.clone();
            move |index| {
                with(&weak, |module, window| {
                    module.select_client(window, index as usize);
                });
            }
        });
        data.on_model_edited({
            let weak = weak.clone();
            move |index, text| {
                with(&weak, |module, _| {
                    update_row(&module.models, index, |row| row.value = text);
                });
            }
        });
        data.on_extra_added({
            let weak = weak.clone();
            move || {
                with(&weak, |module, _| {
                    module.extras.push(ProfileExtraField::default());
                });
            }
        });
        data.on_extra_removed({
            let weak = weak.clone();
            move |index| {
                with(&weak, |module, _| {
                    module.extras.remove(index as usize);
                });
            }
        });
        data.on_extra_name_edited({
            let weak = weak.clone();
            move |index, text| {
                with(&weak, |module, _| {
                    update_row(&module.extras, index, |row| row.name = text);
                });
            }
        });
        data.on_extra_value_edited({
            let weak = weak.clone();
            move |index, text| {
                with(&weak, |module, _| {
                    update_row(&module.extras, index, |row| row.value = text);
                });
            }
        });
        data.on_extra_type_selected({
            let weak = weak.clone();
            move |index, choice| {
                with(&weak, |module, _| {
                    update_row(&module.extras, index, |row| row.json = choice == 1);
                });
            }
        });
        data.on_save_requested({
            let weak = weak.clone();
            move || with(&weak, Self::save)
        });
        data.on_cancel_requested({
            let weak = weak.clone();
            move || with(&weak, Self::close_form_to_list)
        });
        data.on_delete_requested({
            let weak = weak.clone();
            move |id| with(&weak, |_, window| set_confirm(window, id))
        });
        data.on_delete_cancelled({
            let weak = weak.clone();
            move || with(&weak, |_, window| set_confirm(window, 0))
        });
        data.on_delete_confirmed({
            let weak = weak.clone();
            move || {
                with(&weak, |module, window| {
                    let data = window.global::<ProfilesData>();
                    let id = data.get_confirm_id();
                    data.set_confirm_id(0);
                    data.set_list_error(ProfilesListError::None);
                    module.send(Command::Delete(id.into()));
                });
            }
        });
        data.on_move_requested({
            let weak = weak.clone();
            move |id, up| {
                with(&weak, |module, window| {
                    window
                        .global::<ProfilesData>()
                        .set_list_error(ProfilesListError::None);
                    module.send(Command::Move(id.into(), up));
                });
            }
        });
        data.on_switch_requested({
            let weak = weak.clone();
            move |id| {
                with(&weak, |module, window| {
                    module.begin(id.into(), Phase::Confirm, false);
                    module.publish_switch(window);
                });
            }
        });
        data.on_switch_confirmed({
            let weak = weak.clone();
            move || with(&weak, Self::confirm_switch)
        });
        data.on_switch_cancelled(move || with(&weak, Self::cancel_switch));

        module
    }

    /// 装配层启动配置线程。`confirmations` 来自
    /// [`split_profile_signals`](crate::profiles::split_profile_signals)。
    pub fn start(
        &mut self,
        confirmations: Receiver<()>,
        secrets: Box<dyn SecretStore>,
        env: Environment,
    ) {
        let view = &self.context.env;
        let profiles = Profiles::new(
            view.data_dir.clone(),
            view.db_path.clone(),
            view.writer.clone(),
            confirmations,
            secrets,
            env,
        );
        let outbox = Outbox {
            replies: self.replies_sender.clone(),
            window: self.window.clone(),
        };
        self.worker = Some(spawn_worker(profiles, view.data_dir.clone(), outbox));
        self.send(Command::Load);
    }

    /// 订阅托盘子菜单内容：按目标分组，组内按配置顺序。回调中不得再访问本模块。
    pub fn on_menu(&mut self, listener: impl Fn(Vec<Vec<TrayProfile>>) + 'static) {
        self.on_menu = Some(Box::new(listener));
    }

    /// 从托盘发起的切换需要用户决定或失败时调用，装配层据此打开主窗口。
    /// 回调中不得再访问本模块。
    pub fn on_attention(&mut self, listener: impl Fn() + 'static) {
        self.on_attention = Some(Box::new(listener));
    }

    /// 托盘子菜单选中配置：直接切换，不再确认。
    pub fn switch_from_tray(&mut self, id: i64) {
        // 系统菜单点击时已自行改动勾选，按当前状态还原。
        self.publish_menu();
        match self.switching.as_ref().map(|switching| &switching.phase) {
            // 先让用户处理完正在进行的切换。
            Some(Phase::Running) => {}
            Some(Phase::External) => self.attention(),
            _ => {
                self.begin(id, Phase::Running, true);
                self.send(Command::Switch(id));
                if let Some(window) = self.window.upgrade() {
                    self.publish_switch(&window);
                }
            }
        }
    }

    fn send(&self, command: Command) {
        if let Some(commands) = self.worker.as_ref().and_then(|w| w.commands.as_ref())
            && commands.send(command).is_err()
        {
            eprintln!("配置线程已退出");
        }
    }

    fn attention(&self) {
        if let Some(listener) = &self.on_attention {
            listener();
        }
    }

    fn client_name(&self, target: Target) -> String {
        self.loaded.metas.get(target.plugin_id()).name
    }

    fn profile(&self, id: i64) -> Option<&Profile> {
        self.loaded.list.profiles.iter().find(|p| p.id == id)
    }

    fn begin(&mut self, id: i64, phase: Phase, hidden: bool) {
        let Some(profile) = self.profile(id) else {
            return;
        };
        let name = profile.name.clone();
        let index = Target::ALL
            .iter()
            .position(|target| target.as_str() == profile.target)
            .expect("列表只显示已知目标的配置");
        self.switching = Some(Switching {
            id,
            name,
            client: self.client_name(Target::ALL[index]),
            path: self.loaded.paths[index].display().to_string(),
            phase,
            hidden,
        });
    }

    fn confirm_switch(&mut self, window: &MainWindow) {
        let Some(switching) = &mut self.switching else {
            return;
        };
        let command = match switching.phase {
            Phase::Confirm => Command::Switch(switching.id),
            Phase::External => Command::Resume,
            Phase::Running | Phase::Failed(..) => return,
        };
        switching.phase = Phase::Running;
        self.send(command);
        self.publish_switch(window);
    }

    fn cancel_switch(&mut self, window: &MainWindow) {
        match self.switching.as_ref().map(|switching| &switching.phase) {
            Some(Phase::Running) | None => return,
            Some(Phase::External) => self.send(Command::Abandon),
            Some(Phase::Confirm | Phase::Failed(..)) => {}
        }
        self.switching = None;
        self.publish_switch(window);
    }

    fn publish_switch(&self, window: &MainWindow) {
        let data = window.global::<ProfilesData>();
        data.set_switching(matches!(
            self.switching,
            Some(Switching {
                phase: Phase::Running,
                ..
            })
        ));
        let Some(switching) = self.switching.as_ref().filter(|s| !s.hidden) else {
            data.set_switch_phase(ProfileSwitchPhase::Closed);
            return;
        };
        data.set_switch_name(switching.name.as_str().into());
        data.set_switch_client(switching.client.as_str().into());
        data.set_switch_path(switching.path.as_str().into());
        data.set_switch_phase(match &switching.phase {
            Phase::Confirm => ProfileSwitchPhase::Confirm,
            Phase::Running => ProfileSwitchPhase::Running,
            Phase::External => ProfileSwitchPhase::External,
            Phase::Failed(failure, detail) => {
                data.set_switch_failure(*failure);
                data.set_switch_detail(detail.as_str().into());
                ProfileSwitchPhase::Failed
            }
        });
    }

    /// 切换需要用户决定或已失败：显示对话框，从托盘发起时引起注意。
    fn surface(&mut self, window: &MainWindow, phase: Phase) {
        let Some(switching) = &mut self.switching else {
            return;
        };
        switching.phase = phase;
        let from_tray = std::mem::take(&mut switching.hidden);
        self.publish_switch(window);
        if from_tray {
            self.attention();
        }
    }

    fn deliver(&mut self, window: &MainWindow) {
        while let Ok(reply) = self.replies.try_recv() {
            let data = window.global::<ProfilesData>();
            match reply {
                Reply::Loaded(Ok(loaded)) => {
                    self.loaded = *loaded;
                    data.set_load_state(ProfilesLoadState::Ready);
                    self.publish_list(window);
                    self.publish_menu();
                }
                Reply::Loaded(Err(error)) => {
                    eprintln!("读取配置失败：{error}");
                    data.set_load_state(ProfilesLoadState::Failed);
                }
                Reply::Saved(result) => self.saved(window, result),
                Reply::Deleted(Err(error)) => {
                    eprintln!("删除配置失败：{error}");
                    data.set_list_error(ProfilesListError::Delete);
                }
                Reply::Moved(Err(error)) => {
                    eprintln!("调整配置顺序失败：{error}");
                    data.set_list_error(ProfilesListError::Order);
                }
                Reply::Deleted(Ok(())) | Reply::Moved(Ok(())) => {}
                Reply::ExternalChange => self.surface(window, Phase::External),
                Reply::Switched(Ok(())) => {
                    self.switching = None;
                    self.publish_switch(window);
                }
                Reply::Switched(Err(error)) => {
                    eprintln!("切换配置失败：{error}");
                    let (failure, detail) = failure(&error);
                    self.surface(window, Phase::Failed(failure, detail));
                }
            }
        }
    }

    fn publish_list(&self, window: &MainWindow) {
        let groups: Vec<ProfileGroup> = self
            .groups()
            .map(|(target, current, profiles)| {
                let meta = self.loaded.metas.get(target.plugin_id());
                let rows: Vec<ProfileRow> = profiles
                    .iter()
                    .enumerate()
                    .map(|(index, profile)| ProfileRow {
                        id: row_id(profile.id),
                        name: profile.name.as_str().into(),
                        address: profile.base_url.as_deref().unwrap_or_default().into(),
                        current: current == Some(profile.id),
                        can_move_up: index > 0,
                        can_move_down: index + 1 < profiles.len(),
                    })
                    .collect();
                ProfileGroup {
                    badge: meta.badge.into(),
                    plugin_id: target.plugin_id().into(),
                    color_index: plugin_color_index(target.plugin_id()),
                    client: meta.name.into(),
                    rows: ModelRc::new(VecModel::from(rows)),
                }
            })
            .collect();
        window
            .global::<ProfilesData>()
            .set_groups(ModelRc::new(VecModel::from(groups)));
    }

    /// 有配置的目标：（目标，当前配置，该目标的配置）。
    fn groups(&self) -> impl Iterator<Item = (Target, Option<i64>, Vec<&Profile>)> {
        Target::ALL
            .into_iter()
            .zip(self.loaded.list.current)
            .filter_map(|(target, current)| {
                let profiles: Vec<&Profile> = self
                    .loaded
                    .list
                    .profiles
                    .iter()
                    .filter(|profile| profile.target == target.as_str())
                    .collect();
                (!profiles.is_empty()).then_some((target, current, profiles))
            })
    }

    fn publish_menu(&self) {
        let Some(listener) = &self.on_menu else {
            return;
        };
        let menu = self
            .groups()
            .map(|(target, current, profiles)| {
                let client = self.client_name(target);
                profiles
                    .into_iter()
                    .map(|profile| TrayProfile {
                        id: profile.id,
                        label: menu_label(&client, &profile.name),
                        current: current == Some(profile.id),
                    })
                    .collect()
            })
            .collect();
        listener(menu);
    }

    fn add(&mut self, window: &MainWindow) {
        self.open_form(window, None);
    }

    fn edit(&mut self, window: &MainWindow, id: i64) {
        if let Some(profile) = self.profile(id).cloned() {
            self.open_form(window, Some(&profile));
        }
    }

    fn open_form(&mut self, window: &MainWindow, existing: Option<&Profile>) {
        let target = existing
            .and_then(|profile| profile.target.parse().ok())
            .unwrap_or(Target::ALL[0]);
        let secret_stored = existing.is_some_and(|profile| profile.secret_ref.is_some());
        self.form = Some(FormState {
            id: existing.map_or(0, |profile| profile.id),
            target,
            secret_stored,
        });

        let data = window.global::<ProfilesData>();
        set_confirm(window, 0);
        data.set_list_error(ProfilesListError::None);
        let clients: Vec<SharedString> = Target::ALL
            .into_iter()
            .map(|target| self.client_name(target).into())
            .collect();
        data.set_clients(ModelRc::new(VecModel::from(clients)));
        data.set_editing(existing.is_some());
        data.set_name_text(existing.map(|p| p.name.as_str()).unwrap_or_default().into());
        data.set_url_text(
            existing
                .and_then(|p| p.base_url.as_deref())
                .unwrap_or_default()
                .into(),
        );
        data.set_secret_text(SharedString::new());
        data.set_secret_stored(secret_stored);
        data.set_multiplier_text(
            multiplier_text(existing.map_or(1_000_000, |p| p.multiplier_ppm)).into(),
        );
        let extras: Vec<ProfileExtraField> = existing
            .and_then(|profile| profile.extra.as_object())
            .into_iter()
            .flatten()
            .map(|(name, value)| {
                let row = extra_input(name, value);
                ProfileExtraField {
                    name: row.name.into(),
                    value: row.value.into(),
                    json: row.json,
                    ..Default::default()
                }
            })
            .collect();
        self.extras.set_vec(extras);
        self.set_target(window, target, |key| {
            existing
                .and_then(|profile| profile.models.get(key)?.as_str())
                .unwrap_or_default()
                .into()
        });
        set_errors(window, &FormErrors::default(), &self.extras);
        data.set_saving(false);
        data.set_save_failed(false);
        data.set_form_open(true);
    }

    /// 按目标重建模型行与写入位置。
    fn set_target(
        &mut self,
        window: &MainWindow,
        target: Target,
        value: impl Fn(&str) -> SharedString,
    ) {
        let index = Target::ALL
            .iter()
            .position(|item| *item == target)
            .expect("目标列表包含全部目标");
        let rows: Vec<ProfileModelField> = target
            .model_keys()
            .iter()
            .map(|&key| ProfileModelField {
                key: key.into(),
                value: value(key),
            })
            .collect();
        self.models.set_vec(rows);
        let data = window.global::<ProfilesData>();
        data.set_client_index(index as i32);
        data.set_config_path(self.loaded.paths[index].display().to_string().into());
    }

    fn select_client(&mut self, window: &MainWindow, index: usize) {
        let Some(form) = &mut self.form else {
            return;
        };
        let target = Target::ALL[index];
        form.target = target;
        let filled: Vec<ProfileModelField> = self.models.iter().collect();
        self.set_target(window, target, |key| {
            filled
                .iter()
                .find(|row| row.key == key)
                .map(|row| row.value.clone())
                .unwrap_or_default()
        });
    }

    fn save(&mut self, window: &MainWindow) {
        let data = window.global::<ProfilesData>();
        let Some(form) = &self.form else {
            return;
        };
        if data.get_saving() {
            return;
        }
        let input = FormInput {
            id: form.id,
            target: form.target,
            name: data.get_name_text().into(),
            base_url: data.get_url_text().into(),
            secret: data.get_secret_text().into(),
            secret_stored: form.secret_stored,
            models: self
                .models
                .iter()
                .map(|row| (row.key.into(), row.value.into()))
                .collect(),
            extras: self
                .extras
                .iter()
                .map(|row| ExtraInput {
                    name: row.name.into(),
                    value: row.value.into(),
                    json: row.json,
                })
                .collect(),
            multiplier: data.get_multiplier_text().into(),
        };
        data.set_save_failed(false);
        match form::submit(&input) {
            Ok(form) => {
                set_errors(window, &FormErrors::default(), &self.extras);
                data.set_saving(true);
                self.send(Command::Save(Box::new(form)));
            }
            Err(errors) => set_errors(window, &errors, &self.extras),
        }
    }

    fn saved(&mut self, window: &MainWindow, result: Result<Option<SecretError>, ProfileError>) {
        let data = window.global::<ProfilesData>();
        data.set_saving(false);
        match result {
            Ok(stale) => {
                if self.form.is_some() {
                    self.close_form_to_list(window);
                }
                if let Some(error) = stale {
                    eprintln!("删除旧密钥条目失败：{error}");
                    data.set_list_error(ProfilesListError::StaleSecret);
                }
            }
            Err(error) => {
                eprintln!("保存配置失败：{error}");
                if self.form.is_some() {
                    data.set_save_failed(true);
                    data.set_save_error(error.to_string().into());
                } else {
                    data.set_list_error(ProfilesListError::Save);
                }
            }
        }
    }

    fn close_form(&mut self, window: &MainWindow) {
        self.form = None;
        let data = window.global::<ProfilesData>();
        data.set_form_open(false);
        data.set_secret_text(SharedString::new());
        data.set_saving(false);
        self.extras.set_vec(Vec::new());
    }

    fn close_form_to_list(&mut self, window: &MainWindow) {
        self.close_form(window);
        let data = window.global::<ProfilesData>();
        data.set_focus_add_seq(data.get_focus_add_seq() + 1);
    }
}

impl ViewModule for ProfileSettings {
    fn activate(&mut self) {
        self.send(Command::Load);
    }

    /// 离开设置时丢弃表单（含已填密钥）与待确认的删除。
    fn deactivate(&mut self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        self.close_form(&window);
        set_confirm(&window, 0);
        window
            .global::<ProfilesData>()
            .set_list_error(ProfilesListError::None);
    }
}

/// 配置行 id 在界面中以 `int` 传递；自增主键远小于其上限。
fn row_id(id: i64) -> i32 {
    i32::try_from(id).expect("配置 id 超出界面整数范围")
}

fn set_confirm(window: &MainWindow, id: i32) {
    window.global::<ProfilesData>().set_confirm_id(id);
}

fn update_row<T: Clone + 'static>(model: &VecModel<T>, index: i32, change: impl FnOnce(&mut T)) {
    let index = index as usize;
    if let Some(mut row) = model.row_data(index) {
        change(&mut row);
        model.set_row_data(index, row);
    }
}

fn field_error(error: Option<FieldError>) -> ProfileFieldError {
    match error {
        None => ProfileFieldError::None,
        Some(FieldError::Required) => ProfileFieldError::Required,
        Some(FieldError::Url) => ProfileFieldError::Url,
        Some(FieldError::Number) => ProfileFieldError::Number,
        Some(FieldError::Duplicate) => ProfileFieldError::Duplicate,
        Some(FieldError::Json) => ProfileFieldError::Json,
    }
}

fn set_errors(window: &MainWindow, errors: &FormErrors, extras: &VecModel<ProfileExtraField>) {
    let data = window.global::<ProfilesData>();
    data.set_name_error(field_error(errors.name));
    data.set_url_error(field_error(errors.base_url));
    data.set_secret_error(field_error(errors.secret));
    data.set_multiplier_error(field_error(errors.multiplier));
    for index in 0..extras.row_count() {
        let (name, value) = errors.extras.get(index).copied().unwrap_or_default();
        update_row(extras, index as i32, |row| {
            row.name_error = field_error(name);
            row.value_error = field_error(value);
        });
    }
}

/// 失败原因与补充信息。切换错误不含密钥与文件内容。
fn failure(error: &ProfileError) -> (ProfileFailure, String) {
    let ProfileError::Switch(error) = error else {
        return (ProfileFailure::Other, error.to_string());
    };
    match error {
        SwitchError::ReadOnly(_) => (ProfileFailure::ReadOnly, String::new()),
        SwitchError::ChangedSinceRead(_) => (ProfileFailure::Changed, String::new()),
        SwitchError::Parse { detail, .. } => (ProfileFailure::Parse, detail.clone()),
        SwitchError::Io { source, .. } => (ProfileFailure::Io, source.to_string()),
        SwitchError::MissingSecret => (ProfileFailure::MissingSecret, String::new()),
        SwitchError::InvalidProfile(field) => (ProfileFailure::InvalidField, field.clone()),
        SwitchError::UnknownTarget(_) | SwitchError::TargetMismatch { .. } => {
            (ProfileFailure::Other, error.to_string())
        }
    }
}

fn menu_label(client: &str, name: &str) -> String {
    let label = format!("{client} · {name}");
    if label.chars().count() <= MENU_LABEL_CHARS {
        return label;
    }
    let kept: String = label.chars().take(MENU_LABEL_CHARS - 1).collect();
    format!("{kept}…")
}
