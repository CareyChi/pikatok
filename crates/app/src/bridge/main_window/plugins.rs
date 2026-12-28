//! 设置的插件分段与授权对话框的数据接入（ui.md §4.6、§4.7；dev-ui.md U08）。
//!
//! 清单、根目录与统计在后台线程读取，文件夹选择器单独占用一个线程；结果经通道送回，
//! 由 `PluginsData.deliver` 在界面线程取走。

mod load;

use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    process::Command,
    rc::{Rc, Weak},
    thread::{self, JoinHandle},
};

use crossbeam_channel::{Receiver, Sender, unbounded};
use jiff::{Timestamp, tz::TimeZone};
use model::{ExtraRoot, PluginPatch, WriteRequest};
use plugin::{Environment, PluginStatus, RootError, parse_manifest};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use store::{ChangeSignal, StreamStats};

use self::load::{Access, Entry, ManualRoot, PathKind};
use super::{
    ledger::format::{format_timestamp, format_u64_commas},
    plugin_meta::insert_plugin,
    ui::{
        MainWindow, PluginAccess, PluginConsent, PluginErrorRow, PluginGroup, PluginHostRow,
        PluginInputRow, PluginOrigin, PluginPathKind, PluginPathRow, PluginRootRow, PluginRow,
        PluginStreamRow, PluginsData,
    },
    views::{SharedSettings, ViewContext, ViewModule},
};
use crate::{platform, resources::builtin_plugins};

/// 插件配置已变化，用量与额度线程需要重新加载插件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginsChanged {
    /// 用户要求重新加载插件。
    Reload,
    /// 启停、授权或根目录的写入已发给写线程；
    /// 该插件的 `ChangeSignal::PluginChanged` 发出后读库可见。
    Saved { id: String },
}

/// 插件分段依赖的外部环境。
pub struct PluginsConfig {
    pub data_dir: PathBuf,
    pub db_path: PathBuf,
    pub writer: Sender<WriteRequest>,
    /// 软件顺序（设置 `[plugins] order`）的读写入口。
    pub settings: Rc<SharedSettings>,
    pub builtins: &'static [(&'static str, &'static str)],
    pub environment: Result<Environment, RootError>,
    /// 阻塞直到用户选定或取消；在独立线程调用。
    pub pick_folder: fn() -> io::Result<Option<PathBuf>>,
    pub open_folder: fn(&Path) -> io::Result<()>,
}

#[derive(PartialEq, Eq)]
enum Job {
    Load(u64),
    Stats(String),
    UsageIds,
    OpenFolder,
}

enum Reply {
    Loaded(u64, Result<(Vec<Entry>, Vec<String>), ()>),
    UsageIds(Result<Vec<String>, ()>),
    Stats(String, Result<Vec<StreamStats>, ()>),
    Picked {
        id: String,
        root_id: Option<String>,
        path: Result<Option<PathBuf>, ()>,
    },
    FolderOpened(bool),
}

type Listener = Box<dyn Fn(PluginsChanged)>;

pub struct PluginSettings {
    window: slint::Weak<MainWindow>,
    writer: Sender<WriteRequest>,
    settings: Rc<SharedSettings>,
    builtins: &'static [(&'static str, &'static str)],
    pick_folder: fn() -> io::Result<Option<PathBuf>>,
    jobs: Option<Sender<Job>>,
    worker: Option<JoinHandle<()>>,
    reply_sender: Sender<Reply>,
    replies: Receiver<Reply>,
    listener: Option<Listener>,

    entries: Vec<Entry>,
    usage_ids: Vec<String>,
    loaded: bool,
    write_seq: u64,
    load_pending: bool,
    expanded: Option<String>,
    /// 展开行的数据流统计；尚未返回时为 `None`。
    stats: Option<Result<Vec<StreamStats>, ()>>,

    /// 主窗口刚打开：下一次读取成功后逐个询问待授权插件。
    ask_on_load: bool,
    consent: Option<String>,
    /// 关闭询问正在等待回答的插件。
    clear_prompt: Option<String>,
    queue: VecDeque<String>,
    /// 已发给写线程、尚未收到提交确认的界面写入，按发出顺序；
    /// `Some(id)` 表示确认后删除该插件声明的用户级环境变量。
    unconfirmed: VecDeque<Option<String>>,

    rows: Rc<VecModel<PluginRow>>,
    quota_rows: Rc<VecModel<PluginRow>>,
    roots: Rc<VecModel<PluginRootRow>>,
    root_ids: Rc<VecModel<SharedString>>,
    streams: Rc<VecModel<PluginStreamRow>>,
    errors: Rc<VecModel<PluginErrorRow>>,
    shown_access: Access,
    shown_consent: Option<(String, String, String, String, Access)>,
}

impl PluginSettings {
    /// 在此注册 `PluginsData` 上的回调。
    pub fn attach(window: &MainWindow, context: ViewContext) -> Rc<RefCell<Self>> {
        let env = context.env;
        Self::new(
            window,
            PluginsConfig {
                data_dir: env.data_dir.clone(),
                db_path: env.db_path.clone(),
                writer: env.writer.clone(),
                settings: Rc::clone(&context.settings),
                builtins: builtin_plugins(),
                environment: platform::root_environment(),
                pick_folder: platform::pick_folder,
                open_folder: open_in_file_manager,
            },
        )
    }

    pub fn new(window: &MainWindow, config: PluginsConfig) -> Rc<RefCell<Self>> {
        let (jobs, queue) = unbounded();
        let (reply_sender, replies) = unbounded();
        let PluginsConfig {
            data_dir,
            db_path,
            writer,
            settings,
            builtins,
            environment,
            pick_folder,
            open_folder,
        } = config;
        let worker = spawn_worker(
            window.as_weak(),
            WorkerConfig {
                data_dir,
                db_path,
                builtins,
                environment,
                open_folder,
            },
            queue,
            reply_sender.clone(),
        );
        let module = Rc::new(RefCell::new(Self {
            window: window.as_weak(),
            writer,
            settings,
            builtins,
            pick_folder,
            jobs: Some(jobs),
            worker: Some(worker),
            reply_sender,
            replies,
            listener: None,
            entries: Vec::new(),
            usage_ids: Vec::new(),
            loaded: false,
            write_seq: 0,
            load_pending: false,
            expanded: None,
            stats: None,
            ask_on_load: false,
            consent: None,
            clear_prompt: None,
            queue: VecDeque::new(),
            unconfirmed: VecDeque::new(),
            rows: Rc::default(),
            quota_rows: Rc::default(),
            roots: Rc::default(),
            root_ids: Rc::default(),
            streams: Rc::default(),
            errors: Rc::default(),
            shown_access: Access::default(),
            shown_consent: None,
        }));
        register(window, &module);
        module
    }

    /// 订阅插件配置变化；装配时用它通知用量与额度线程。
    pub fn on_changed(&mut self, listener: impl Fn(PluginsChanged) + 'static) {
        self.listener = Some(Box::new(listener));
    }

    /// 写线程提交了一条界面发出的写入；装配层对每个界面写入的 `PluginChanged` 确认调用一次，
    /// 顺序与写入发出的顺序一致。关闭插件的写入确认后，才删除其声明的用户级环境变量。
    pub fn write_confirmed(&mut self) {
        if let Some(id) = self.unconfirmed.pop_front().flatten() {
            self.clear_user_env(&id);
        }
        if self.load_pending && self.unconfirmed.is_empty() {
            self.request_load();
        }
    }

    // 跨过写入的读取由最后一次确认重新发起，保留待授权询问等请求。
    fn request_load(&mut self) {
        self.load_pending = true;
        if self.unconfirmed.is_empty() {
            self.request(Job::Load(self.write_seq));
        }
    }

    fn notify(&self, change: PluginsChanged) {
        if let Some(listener) = &self.listener {
            listener(change);
        }
    }

    fn request(&self, job: Job) {
        let sent = self
            .jobs
            .as_ref()
            .is_some_and(|jobs| jobs.send(job).is_ok());
        if !sent {
            eprintln!("插件设置读取线程已退出");
        }
    }

    fn request_stats(&self) {
        if let Some(entry) = self.expanded_entry()
            && !entry.streams.is_empty()
        {
            self.request(Job::Stats(entry.id.clone()));
        }
    }

    fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    fn entry_mut(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.id == id)
    }

    fn expanded_entry(&self) -> Option<&Entry> {
        self.expanded.as_deref().and_then(|id| self.entry(id))
    }

    fn deliver(&mut self, window: &MainWindow) {
        let data = window.global::<PluginsData>();
        while let Ok(reply) = self.replies.try_recv() {
            if let Reply::Loaded(seq, _) = &reply {
                if *seq != self.write_seq {
                    continue;
                }
                self.load_pending = false;
            }
            match reply {
                Reply::Loaded(_, Ok((entries, usage_ids))) => {
                    self.usage_ids = usage_ids;
                    self.entries = entries;
                    self.loaded = true;
                    data.set_read_failed(false);
                    if self.ask_on_load {
                        self.ask_on_load = false;
                        if self.consent.is_none() {
                            self.queue = self
                                .entries
                                .iter()
                                .filter(|entry| entry.pending() && !entry.declined)
                                .map(|entry| entry.id.clone())
                                .collect();
                        }
                    }
                    self.advance_consent();
                    self.publish(window);
                }
                Reply::Loaded(_, Err(())) => {
                    data.set_read_failed(true);
                    data.set_loading(false);
                }
                Reply::UsageIds(Ok(ids)) => {
                    if data.get_read_failed() {
                        self.request_load();
                    }
                    if ids != self.usage_ids {
                        self.usage_ids = ids;
                        self.publish_rows(&data);
                    }
                }
                Reply::UsageIds(Err(())) => data.set_read_failed(true),
                Reply::Stats(id, stats) => {
                    if self.expanded.as_ref() == Some(&id) {
                        self.stats = Some(stats);
                        self.publish_detail(&data);
                    }
                }
                Reply::Picked { id, root_id, path } => {
                    data.set_picking(false);
                    match path {
                        Ok(Some(path)) => {
                            self.add_root(window, &id, ExtraRoot { id: root_id, path });
                        }
                        Ok(None) => {}
                        Err(()) => data.set_pick_failed(self.expanded.as_ref() == Some(&id)),
                    }
                }
                Reply::FolderOpened(opened) => data.set_open_failed(!opened),
            }
        }
    }

    /// 当前询问项不再待授权时换到队列中的下一个。
    fn advance_consent(&mut self) {
        while !self
            .consent
            .as_deref()
            .and_then(|id| self.entry(id))
            .is_some_and(Entry::pending)
        {
            self.consent = self.queue.pop_front();
            if self.consent.is_none() {
                break;
            }
        }
    }

    fn publish(&mut self, window: &MainWindow) {
        let data = window.global::<PluginsData>();
        data.set_loading(!self.loaded && !data.get_read_failed());
        self.publish_rows(&data);
        self.publish_detail(&data);
        self.publish_consent(&data);
        self.publish_clear_prompt(&data);
    }

    /// 就地更新列表：未换组的行保留其界面实例与键盘焦点。
    fn publish_rows(&self, data: &PluginsData) {
        let order = self.settings.get().plugins.order;
        let (quota, others): (Vec<_>, Vec<_>) =
            self.entries.iter().partition(|entry| quota_only(entry));
        let sorted = |entries: Vec<&Entry>| {
            let mut next: Vec<_> = entries
                .into_iter()
                .map(|entry| row(entry, self.usage_ids.binary_search(&entry.id).is_ok()))
                .collect();
            next.sort_by(|left, right| {
                group_order(left.group)
                    .cmp(&group_order(right.group))
                    .then_with(|| {
                        match (
                            position(&order, left.id.as_str()),
                            position(&order, right.id.as_str()),
                        ) {
                            (Some(left), Some(right)) => left.cmp(&right),
                            (Some(_), None) => Ordering::Less,
                            (None, Some(_)) => Ordering::Greater,
                            (None, None) => left.id.cmp(&right.id),
                        }
                    })
            });
            next
        };
        let mut next = sorted(others);
        let quota = sorted(quota);
        let mut previous = None;
        for row in &mut next {
            row.group_head = previous != Some(row.group);
            previous = Some(row.group);
        }

        Self::sync_rows(data, &self.rows, next);
        Self::sync_rows(data, &self.quota_rows, quota);
    }

    fn sync_rows(data: &PluginsData, model: &VecModel<PluginRow>, next: Vec<PluginRow>) {
        // 行顺序或分组变化会使按下时捕获的索引失效；只刷新文字不打断拖动。
        if (data.get_row_pressed() || !data.get_dragging_id().is_empty())
            && (model.row_count() != next.len()
                || next.iter().enumerate().any(|(i, row)| {
                    model
                        .row_data(i)
                        .is_none_or(|old| old.id != row.id || old.group != row.group)
                }))
        {
            data.invoke_end_drag();
        }
        let mut index = 0;
        while let Some(current) = model.row_data(index) {
            if next
                .iter()
                .any(|row| row.id == current.id && row.group == current.group)
            {
                index += 1;
            } else {
                model.remove(index);
            }
        }
        for (index, row) in next.into_iter().enumerate() {
            match model.row_data(index) {
                Some(current) if current.id == row.id => {
                    if current != row {
                        model.set_row_data(index, row);
                    }
                }
                Some(current) => {
                    // 换位的行仍在模型里：与它交换位置，不新增行
                    let moved = (index + 1..model.row_count())
                        .find(|at| model.row_data(*at).is_some_and(|other| other.id == row.id));
                    match moved {
                        Some(at) => {
                            model.set_row_data(index, row);
                            model.set_row_data(at, current);
                        }
                        None => model.insert(index, row),
                    }
                }
                None => model.insert(index, row),
            }
        }
    }

    fn publish_detail(&mut self, data: &PluginsData) {
        let entry = self
            .expanded
            .as_deref()
            .and_then(|id| self.entries.iter().find(|entry| entry.id == id));
        let Some(entry) = entry else {
            self.expanded = None;
            data.set_expanded_id(SharedString::new());
            data.set_choosing_root_id(false);
            return;
        };

        let manual = entry
            .manual_roots
            .iter()
            .enumerate()
            .map(|(index, manual)| PluginRootRow {
                root_id: manual.root.id.as_deref().unwrap_or_default().into(),
                path: manual.root.path.display().to_string().into(),
                manual: true,
                missing: !manual.exists,
                index: index as i32,
            });
        let auto = entry.auto_roots.iter().map(|(id, path)| PluginRootRow {
            root_id: id.as_deref().unwrap_or_default().into(),
            path: path.into(),
            manual: false,
            missing: false,
            index: 0,
        });
        sync(&self.roots, manual.chain(auto).collect());
        sync(
            &self.root_ids,
            entry.root_ids.iter().map(SharedString::from).collect(),
        );
        sync(
            &self.errors,
            entry
                .errors
                .iter()
                .map(|(line, reason)| PluginErrorRow {
                    line: *line,
                    reason: reason.into(),
                })
                .collect(),
        );

        let stats = self.stats.as_ref();
        let streams = match stats {
            Some(Ok(stats)) => stream_rows(entry, stats),
            _ => Vec::new(),
        };
        data.set_stats_loading(!entry.streams.is_empty() && stats.is_none());
        data.set_stats_failed(matches!(stats, Some(Err(()))));
        sync(&self.streams, streams);

        if self.shown_access != entry.access {
            self.shown_access = entry.access.clone();
            data.set_access(slint_access(&entry.access));
        }
        data.set_root_error(entry.root_error.as_deref().unwrap_or_default().into());
        // 首次授权前没有状态行，写入根目录会使其被记为已拒绝。
        data.set_can_add_root(
            entry.takes_roots && (entry.has_row || entry.status != PluginStatus::NeedsApproval),
        );
        data.set_manifest_path(entry.manifest_path.display().to_string().into());
        data.set_expanded_id(entry.id.as_str().into());
    }

    fn publish_consent(&mut self, data: &PluginsData) {
        let Some(entry) = self.consent.as_deref().and_then(|id| self.entry(id)) else {
            data.set_consent_open(false);
            self.shown_consent = None;
            return;
        };
        let source_dir = entry
            .manifest_path
            .parent()
            .unwrap_or(&entry.manifest_path)
            .display()
            .to_string();
        let shown = (
            entry.id.clone(),
            entry.name.clone(),
            entry.version.clone(),
            source_dir,
            entry.access.clone(),
        );
        if self.shown_consent.as_ref() != Some(&shown) {
            data.set_consent(PluginConsent {
                id: shown.0.as_str().into(),
                name: shown.1.as_str().into(),
                version: shown.2.as_str().into(),
                source_dir: shown.3.as_str().into(),
                access: slint_access(&shown.4),
            });
            self.shown_consent = Some(shown);
        }
        data.set_consent_open(true);
    }

    /// 向写线程发送插件状态；发送失败时显示“保存失败”。
    /// `clears_env` 为真时，写入确认后删除该插件声明的用户级环境变量（见 [`Self::write_confirmed`]）。
    fn save(
        &mut self,
        window: &MainWindow,
        id: &str,
        patch: PluginPatch,
        clears_env: bool,
    ) -> bool {
        let sent = self
            .writer
            .send(WriteRequest::PluginState {
                id: id.to_owned(),
                patch,
            })
            .is_ok();
        if sent {
            self.write_seq += 1;
            self.unconfirmed
                .push_back(clears_env.then(|| id.to_owned()));
        }
        window.global::<PluginsData>().set_save_failed(!sent);
        sent
    }

    /// 写入已发出：更新界面并通知订阅者。
    fn saved(&mut self, window: &MainWindow, id: String) {
        self.publish(window);
        self.notify(PluginsChanged::Saved { id });
    }

    fn reload(&mut self, window: &MainWindow) {
        window.global::<PluginsData>().set_save_failed(false);
        self.request_load();
        self.request_stats();
        self.notify(PluginsChanged::Reload);
    }

    fn toggle_expanded(&mut self, window: &MainWindow, id: &str) {
        let data = window.global::<PluginsData>();
        self.expanded = (self.expanded.as_deref() != Some(id)).then(|| id.to_owned());
        self.stats = None;
        data.set_choosing_root_id(false);
        data.set_pick_failed(false);
        self.request_stats();
        self.publish_detail(&data);
    }

    fn set_enabled(&mut self, window: &MainWindow, id: &str, wanted: bool) {
        if self.clear_prompt.is_some() {
            return;
        }
        let Some(entry) = self.entry(id) else {
            return;
        };
        // 仅额度插件只允许从待授权状态打开既有授权对话框，不改写启停状态。
        if quota_only(entry) && !(entry.pending() && wanted) {
            return;
        }
        // 关闭声明了用户级环境变量的插件：先询问是否同时清除（plugin-spec.md §3.5）。
        if !wanted && entry.status == PluginStatus::Enabled && !entry.clear_prompts.is_empty() {
            self.clear_prompt = Some(id.to_owned());
            self.publish_clear_prompt(&window.global::<PluginsData>());
            return;
        }
        self.save_enabled(window, id, wanted, !wanted);
    }

    /// `clears_env` 为真时，写入确认后删除该插件声明的用户级环境变量（见 [`Self::write_confirmed`]）。
    fn save_enabled(&mut self, window: &MainWindow, id: &str, wanted: bool, clears_env: bool) {
        let Some(status) = self.entry(id).map(|entry| entry.status) else {
            return;
        };
        let status = match (status, wanted) {
            (PluginStatus::NeedsApproval | PluginStatus::NeedsReapproval, true) => {
                self.consent = Some(id.to_owned());
                self.publish_consent(&window.global::<PluginsData>());
                return;
            }
            (PluginStatus::Disabled, true) => PluginStatus::Enabled,
            (PluginStatus::Enabled, false) => PluginStatus::Disabled,
            _ => return,
        };
        let patch = PluginPatch {
            enabled: Some(wanted),
            approved_digest: None,
            approved_access: None,
            extra_roots: None,
            usage_digest: None,
            dedup_digest: None,
        };
        if !self.save(window, id, patch, clears_env) {
            return;
        }
        if let Some(entry) = self.entry_mut(id) {
            entry.status = status;
            entry.has_row = true;
            entry.declined = !wanted;
        }
        self.saved(window, id.to_owned());
    }

    /// 关闭询问的回答：“同时关闭”才删除用户级环境变量，两种回答都停用插件（plugin-spec.md §3.5）。
    fn resolve_clear_prompt(&mut self, window: &MainWindow, clears_env: bool) {
        let Some(id) = self.clear_prompt.take() else {
            return;
        };
        self.publish_clear_prompt(&window.global::<PluginsData>());
        self.save_enabled(window, &id, false, clears_env);
    }

    fn publish_clear_prompt(&mut self, data: &PluginsData) {
        let text = self
            .clear_prompt
            .as_deref()
            .and_then(|id| self.entry(id))
            .map(|entry| {
                entry
                    .clear_prompts
                    .iter()
                    .map(|prompt| crate::tr!(prompt))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        match text {
            Some(text) => {
                data.set_clear_prompt_text(text.into());
                data.set_clear_prompt_open(true);
            }
            None => {
                self.clear_prompt = None;
                data.set_clear_prompt_open(false);
            }
        }
    }

    /// 同一分组内将源行插入目标位置，并写入设置的软件顺序（ui.md §4.6、decisions.md D124）。
    fn reorder(&self, window: &MainWindow, from: &str, to: &str) {
        let (Some(from_entry), Some(to_entry)) = (self.entry(from), self.entry(to)) else {
            return;
        };
        let quota = quota_only(from_entry);
        if from == to || quota != quota_only(to_entry) || group(from_entry) != group(to_entry) {
            return;
        }
        // 补齐全局顺序，只在当前列表原有的位置之间移动。
        let mut order = self.settings.get().plugins.order;
        let mut missing: Vec<_> = self
            .entries
            .iter()
            .filter(|entry| !order.contains(&entry.id))
            .map(|entry| entry.id.clone())
            .collect();
        missing.sort_unstable();
        order.extend(missing);
        let slots: Vec<_> = order
            .iter()
            .enumerate()
            .filter_map(|(index, id)| {
                self.entry(id)
                    .filter(|entry| quota_only(entry) == quota)
                    .map(|_| index)
            })
            .collect();
        let members = slots.iter().map(|&i| order[i].clone()).collect();
        let Some(moved) = insert_plugin(members, std::iter::empty(), from, to) else {
            return;
        };
        for (index, id) in slots.into_iter().zip(moved) {
            order[index] = id;
        }
        let sent = self
            .settings
            .update(|settings| settings.plugins.order = order);
        if let Err(error) = &sent {
            eprintln!("保存软件顺序失败：{error}");
        }
        let data = window.global::<PluginsData>();
        data.set_save_failed(sent.is_err());
        self.publish_rows(&data);
    }

    /// 用户手动关闭插件的写入确认后删除其声明的用户级环境变量，与根目录是否存在无关（plugin-spec.md §3.5）。
    /// 只有内置插件可以声明；启用时的设置由用量线程在重新加载插件时完成。
    fn clear_user_env(&self, id: &str) {
        if self
            .entry(id)
            .is_none_or(|entry| entry.origin != PluginOrigin::Builtin)
        {
            return;
        }
        let Some((_, text)) = self.builtins.iter().find(|(builtin, _)| *builtin == id) else {
            return;
        };
        match parse_manifest(text) {
            Ok(manifest) => {
                for var in &manifest.user_env {
                    platform::user_env::clear(&var.name);
                }
            }
            Err(error) => platform::user_env::report(&format!("读取内置插件 {id} 失败：{error}")),
        }
    }

    fn accept_consent(&mut self, window: &MainWindow) {
        let Some(entry) = self.consent.as_deref().and_then(|id| self.entry(id)) else {
            return;
        };
        let id = entry.id.clone();
        // 批准的是对话框正在展示的这一版声明。
        let Some(digest) = entry.access_digest.clone() else {
            return;
        };
        let access = serde_json::to_string(&entry.access).expect("访问声明可序列化为 JSON");
        let patch = PluginPatch {
            enabled: Some(true),
            approved_digest: Some(Some(digest)),
            approved_access: Some(Some(access)),
            extra_roots: None,
            usage_digest: None,
            dedup_digest: None,
        };
        if !self.save(window, &id, patch, false) {
            return;
        }
        if let Some(entry) = self.entry_mut(&id) {
            entry.status = PluginStatus::Enabled;
            entry.has_row = true;
            entry.declined = false;
            entry.access.clear_added();
        }
        self.consent = None;
        self.advance_consent();
        // 根目录在写入提交后随 `PluginChanged` 或页面激活的整体读取解析。
        self.saved(window, id);
    }

    fn decline_consent(&mut self, window: &MainWindow) {
        let Some(id) = self.consent.clone() else {
            return;
        };
        let patch = PluginPatch {
            enabled: Some(false),
            approved_digest: None,
            approved_access: None,
            extra_roots: None,
            usage_digest: None,
            dedup_digest: None,
        };
        if !self.save(window, &id, patch, false) {
            return;
        }
        if let Some(entry) = self.entry_mut(&id) {
            entry.has_row = true;
            entry.declined = true;
        }
        self.consent = None;
        self.advance_consent();
        self.saved(window, id);
    }

    /// `Esc`：本次不再询问，不写入任何状态。
    fn dismiss_consent(&mut self, window: &MainWindow) {
        let data = window.global::<PluginsData>();
        self.queue.clear();
        self.consent = None;
        data.set_save_failed(false);
        self.publish_consent(&data);
    }

    fn request_root(&mut self, window: &MainWindow) {
        let Some(entry) = self.expanded_entry() else {
            return;
        };
        if entry.root_ids.is_empty() {
            self.pick(window, None);
        } else {
            let data = window.global::<PluginsData>();
            data.set_pick_failed(false);
            data.set_root_id_index(0);
            data.set_choosing_root_id(true);
        }
    }

    fn confirm_root_id(&mut self, window: &MainWindow) {
        let data = window.global::<PluginsData>();
        let index = data.get_root_id_index() as usize;
        let root_id: Option<String> = self
            .expanded_entry()
            .and_then(|entry| entry.root_ids.get(index))
            .cloned();
        data.set_choosing_root_id(false);
        if root_id.is_some() {
            self.pick(window, root_id);
        }
    }

    fn pick(&mut self, window: &MainWindow, root_id: Option<String>) {
        let Some(id) = self.expanded.clone() else {
            return;
        };
        let data = window.global::<PluginsData>();
        data.set_picking(true);
        data.set_pick_failed(false);
        let pick_folder = self.pick_folder;
        let replies = self.reply_sender.clone();
        let window = self.window.clone();
        thread::spawn(move || {
            let path = pick_folder().map_err(|error| eprintln!("打开文件夹选择器失败：{error}"));
            if replies.send(Reply::Picked { id, root_id, path }).is_ok() {
                // 事件循环已结束时没有界面需要通知。
                window
                    .upgrade_in_event_loop(|window| {
                        window.global::<PluginsData>().invoke_deliver();
                    })
                    .ok();
            }
        });
    }

    fn add_root(&mut self, window: &MainWindow, id: &str, root: ExtraRoot) {
        let Some(entry) = self.entry(id) else {
            return;
        };
        let mut manual = entry.manual_roots.clone();
        if manual.iter().any(|existing| existing.root == root) {
            return;
        }
        manual.push(ManualRoot { root, exists: true });
        self.save_roots(window, id, manual);
    }

    fn remove_root(&mut self, window: &MainWindow, index: usize) {
        let Some(entry) = self.expanded_entry() else {
            return;
        };
        let id = entry.id.clone();
        let mut manual = entry.manual_roots.clone();
        if index < manual.len() {
            manual.remove(index);
            self.save_roots(window, &id, manual);
        }
    }

    fn save_roots(&mut self, window: &MainWindow, id: &str, manual: Vec<ManualRoot>) {
        let Some(has_row) = self.entry(id).map(|entry| entry.has_row) else {
            return;
        };
        let patch = PluginPatch {
            // 没有状态行时写线程按停用插入，保持原有的启用状态。
            enabled: (!has_row).then_some(true),
            approved_digest: None,
            approved_access: None,
            extra_roots: Some(manual.iter().map(|manual| manual.root.clone()).collect()),
            usage_digest: None,
            dedup_digest: None,
        };
        if !self.save(window, id, patch, false) {
            return;
        }
        if let Some(entry) = self.entry_mut(id) {
            entry.manual_roots = manual;
            entry.has_row = true;
        }
        self.saved(window, id.to_owned());
    }
}

impl ViewModule for PluginSettings {
    fn activate(&mut self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let data = window.global::<PluginsData>();
        data.set_save_failed(false);
        data.set_open_failed(false);
        data.set_loading(!self.loaded && !data.get_read_failed());
        self.request_load();
        self.request_stats();
    }

    fn deactivate(&mut self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        // 关闭设置时，询问中的对话框等同“保持开启”
        self.resolve_clear_prompt(&window, false);
        let data = window.global::<PluginsData>();
        data.set_choosing_root_id(false);
        data.set_pick_failed(false);
        data.set_save_failed(false);
        data.set_open_failed(false);
    }

    fn data_changed(&mut self, signal: &ChangeSignal) {
        match signal {
            ChangeSignal::PluginChanged { .. } => self.request_load(),
            ChangeSignal::Usage { plugin_id, .. } | ChangeSignal::FileReset { plugin_id, .. } => {
                // “未发现”的插件出现用量说明根目录已经出现。
                if self
                    .entry(plugin_id)
                    .is_some_and(|entry| group(entry) == PluginGroup::Missing)
                {
                    self.request_load();
                } else {
                    self.request(Job::UsageIds);
                }
                if self.expanded.as_ref() == Some(plugin_id) {
                    self.request_stats();
                }
            }
            ChangeSignal::Purged { .. } => {
                self.request(Job::UsageIds);
                self.request_stats();
            }
            ChangeSignal::RollupRebuilt => {
                self.request_load();
                self.request_stats();
            }
            _ => {}
        }
    }

    fn window_shown(&mut self) {
        self.ask_on_load = true;
        self.request_load();
    }
}

impl Drop for PluginSettings {
    fn drop(&mut self) {
        self.jobs = None;
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("插件设置读取线程异常退出");
        }
    }
}

fn register(window: &MainWindow, module: &Rc<RefCell<PluginSettings>>) {
    let data = window.global::<PluginsData>();
    {
        let module = module.borrow();
        data.set_rows(ModelRc::from(module.rows.clone()));
        data.set_quota_rows(ModelRc::from(module.quota_rows.clone()));
        data.set_roots(ModelRc::from(module.roots.clone()));
        data.set_root_ids(ModelRc::from(module.root_ids.clone()));
        data.set_streams(ModelRc::from(module.streams.clone()));
        data.set_errors(ModelRc::from(module.errors.clone()));
        data.set_loading(true);
    }

    let weak = Rc::downgrade(module);
    data.on_deliver(move || with(&weak, PluginSettings::deliver));
    let weak = Rc::downgrade(module);
    data.on_reload_requested(move || with(&weak, PluginSettings::reload));
    let weak = Rc::downgrade(module);
    data.on_open_folder_requested(move || {
        with(&weak, |module, window| {
            window.global::<PluginsData>().set_open_failed(false);
            module.request(Job::OpenFolder);
        });
    });
    let weak = Rc::downgrade(module);
    data.on_expand_toggled(move |id| {
        with(&weak, |module, window| module.toggle_expanded(window, &id));
    });
    let weak = Rc::downgrade(module);
    data.on_enable_toggled(move |id, wanted| {
        with(&weak, |module, window| {
            module.set_enabled(window, &id, wanted);
        });
    });
    let weak = Rc::downgrade(module);
    data.on_add_root_requested(move || with(&weak, PluginSettings::request_root));
    let weak = Rc::downgrade(module);
    data.on_add_root_confirmed(move || with(&weak, PluginSettings::confirm_root_id));
    let weak = Rc::downgrade(module);
    data.on_add_root_cancelled(move || {
        with(&weak, |_, window| {
            window.global::<PluginsData>().set_choosing_root_id(false);
        });
    });
    let weak = Rc::downgrade(module);
    data.on_remove_root_requested(move |index| {
        with(&weak, |module, window| {
            module.remove_root(window, index as usize);
        });
    });
    let weak = Rc::downgrade(module);
    data.on_consent_accepted(move || with(&weak, PluginSettings::accept_consent));
    let weak = Rc::downgrade(module);
    data.on_consent_declined(move || with(&weak, PluginSettings::decline_consent));
    let weak = Rc::downgrade(module);
    data.on_consent_dismissed(move || with(&weak, PluginSettings::dismiss_consent));
    let weak = Rc::downgrade(module);
    data.on_reorder_requested(move |from, to| {
        with(&weak, |module, window| module.reorder(window, &from, &to));
    });
    let weak = Rc::downgrade(module);
    data.on_clear_prompt_accepted(move || {
        with(&weak, |module, window| {
            module.resolve_clear_prompt(window, true);
        });
    });
    let weak = Rc::downgrade(module);
    data.on_clear_prompt_kept(move || {
        with(&weak, |module, window| {
            module.resolve_clear_prompt(window, false);
        });
    });
}

/// 在模块与窗口仍存在时执行界面回调。
fn with(
    module: &Weak<RefCell<PluginSettings>>,
    action: impl FnOnce(&mut PluginSettings, &MainWindow),
) {
    let Some(module) = module.upgrade() else {
        return;
    };
    let mut module = module.borrow_mut();
    if let Some(window) = module.window.upgrade() {
        action(&mut module, &window);
    }
}

/// 读取线程用到的配置；软件顺序的读写留在界面线程。
struct WorkerConfig {
    data_dir: PathBuf,
    db_path: PathBuf,
    builtins: &'static [(&'static str, &'static str)],
    environment: Result<Environment, RootError>,
    open_folder: fn(&Path) -> io::Result<()>,
}

fn spawn_worker(
    window: slint::Weak<MainWindow>,
    config: WorkerConfig,
    queue: Receiver<Job>,
    replies: Sender<Reply>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("pikatok-plugin-settings".into())
        .spawn(move || {
            while let Ok(first) = queue.recv() {
                // 合并积压的相同请求。
                let mut jobs = vec![first];
                for job in queue.try_iter() {
                    if !jobs.contains(&job) {
                        jobs.push(job);
                    }
                }
                for job in jobs {
                    if replies.send(run_job(job, &config)).is_err() {
                        return;
                    }
                    let delivered = window.upgrade_in_event_loop(|window| {
                        window.global::<PluginsData>().invoke_deliver();
                    });
                    if delivered.is_err() {
                        return;
                    }
                }
            }
        })
        .expect("启动插件设置读取线程失败")
}

fn run_job(job: Job, config: &WorkerConfig) -> Reply {
    match job {
        Job::Load(seq) => Reply::Loaded(
            seq,
            load::load(
                &config.data_dir,
                &config.db_path,
                config.builtins,
                &config.environment,
            )
            .and_then(|entries| Ok((entries, load::usage_ids(&config.db_path)?)))
            .map_err(|error| eprintln!("读取插件失败：{error}")),
        ),
        Job::UsageIds => Reply::UsageIds(
            load::usage_ids(&config.db_path)
                .map_err(|error| eprintln!("读取有数据的插件失败：{error}")),
        ),
        Job::Stats(id) => {
            let stats = load::stream_stats(&config.db_path, &id)
                .map_err(|error| eprintln!("读取数据流统计失败：{error}"));
            Reply::Stats(id, stats)
        }
        Job::OpenFolder => {
            let path = config.data_dir.join("plugins");
            let opened = std::fs::create_dir_all(&path).and_then(|()| (config.open_folder)(&path));
            if let Err(error) = &opened {
                eprintln!("打开插件文件夹失败：{error}");
            }
            Reply::FolderOpened(opened.is_ok())
        }
    }
}

fn open_in_file_manager(path: &Path) -> io::Result<()> {
    let program = if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let mut child = Command::new(program).arg(path).spawn()?;
    thread::spawn(move || child.wait());
    Ok(())
}

/// 只有额度能力、没有用量能力且未加载失败的插件归入“账户”分段。
fn quota_only(entry: &Entry) -> bool {
    entry.quota && !entry.usage && entry.status != PluginStatus::LoadFailed
}

/// 失败优先，语言包独立成组；客户端按安装证据分组，与是否启用无关。
fn group(entry: &Entry) -> PluginGroup {
    if entry.status == PluginStatus::LoadFailed {
        return PluginGroup::Failed;
    }
    if entry.language {
        return PluginGroup::Language;
    }
    if quota_only(entry) {
        return PluginGroup::Found;
    }
    let found = entry.installed.unwrap_or_else(|| {
        !entry.auto_roots.is_empty() || entry.manual_roots.iter().any(|manual| manual.exists)
    });
    if found {
        PluginGroup::Found
    } else {
        PluginGroup::Missing
    }
}

fn group_order(group: PluginGroup) -> u8 {
    match group {
        PluginGroup::Found => 0,
        PluginGroup::Missing => 1,
        PluginGroup::Language => 2,
        PluginGroup::Failed => 3,
    }
}

/// 插件在设置顺序中的位置；未列出的排在最后，按插件标识排序（ui.md §4.6）。
fn position(order: &[String], id: &str) -> Option<usize> {
    order.iter().position(|listed| listed == id)
}

fn row(entry: &Entry, has_usage: bool) -> PluginRow {
    PluginRow {
        id: entry.id.as_str().into(),
        name: entry.name.as_str().into(),
        badge: entry.badge.as_str().into(),
        color_index: entry.color_index,
        version: entry.version.as_str().into(),
        origin: entry.origin,
        language: entry.language,
        usage: entry.usage,
        quota: entry.quota,
        enabled: entry.status == PluginStatus::Enabled,
        pending: entry.pending(),
        group: group(entry),
        group_head: false,
        notice: entry
            .notice
            .as_deref()
            .map(|notice| crate::tr!(notice))
            .unwrap_or_default()
            .into(),
        has_usage,
    }
}

/// 按清单中的数据流顺序列出统计；尚无记录的数据流记零。
fn stream_rows(entry: &Entry, stats: &[StreamStats]) -> Vec<PluginStreamRow> {
    let now = Timestamp::now();
    let zone = TimeZone::system();
    entry
        .streams
        .iter()
        .map(|id| {
            let stats = stats.iter().find(|stats| &stats.stream_id == id);
            let count = |value: fn(&StreamStats) -> u64| {
                SharedString::from(format_u64_commas(stats.map_or(0, value)))
            };
            let (read_at, read_at_exact) = stats.and_then(|stats| stats.last_read_at).map_or_else(
                || ("—".to_owned(), String::new()),
                |at| format_timestamp(at, now, &zone),
            );
            let inapplicable = stats.is_some_and(|stats| stats.inapplicable);
            PluginStreamRow {
                id: id.into(),
                files: count(|stats| stats.file_count),
                requests: count(|stats| stats.request_count),
                bad_records: count(|stats| stats.bad_records),
                last_error: stats
                    .filter(|_| !inapplicable)
                    .and_then(|stats| stats.last_error.as_deref())
                    .unwrap_or_default()
                    .into(),
                inapplicable,
                read_at_exact: if read_at_exact.is_empty() {
                    read_at.as_str().into()
                } else {
                    read_at_exact.into()
                },
                read_at: read_at.into(),
            }
        })
        .collect()
}

/// 内容变化时才替换，避免重建行内控件。
fn sync<T: Clone + PartialEq + 'static>(model: &VecModel<T>, next: Vec<T>) {
    if model.row_count() != next.len() || model.iter().zip(&next).any(|(old, new)| old != *new) {
        model.set_vec(next);
    }
}

fn model_of<T: Clone + 'static>(items: impl Iterator<Item = T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items.collect::<Vec<_>>()))
}

fn slint_access(access: &Access) -> PluginAccess {
    PluginAccess {
        paths: model_of(access.paths.iter().filter_map(|path| {
            let kind = match path.kind {
                PathKind::Detection => PluginPathKind::Detection,
                PathKind::Root => PluginPathKind::Root,
                PathKind::Files => PluginPathKind::Files,
                PathKind::Excluded => PluginPathKind::Excluded,
                PathKind::Credential => PluginPathKind::Credential,
                PathKind::Keychain => PluginPathKind::Keychain,
                PathKind::Command => return None,
            };
            Some(PluginPathRow {
                kind,
                value: path.value.as_str().into(),
                added: path.added,
            })
        })),
        hosts: model_of(access.hosts.iter().map(|host| PluginHostRow {
            value: host.name.as_str().into(),
            added: host.added,
        })),
        commands: model_of(
            access
                .paths
                .iter()
                .filter(|path| path.kind == PathKind::Command)
                .map(|path| PluginHostRow {
                    value: path.value.as_str().into(),
                    added: path.added,
                }),
        ),
        inputs: model_of(access.inputs.iter().map(|input| PluginInputRow {
            label: input.label.as_str().into(),
            default_value: input.default.as_str().into(),
            added: input.added,
        })),
    }
}

#[cfg(test)]
mod access_row_tests {
    use super::*;
    use load::{AccessInput, AccessPath};

    #[test]
    fn programs_have_their_own_rows_and_keep_the_consent_marker() {
        let value = r#"example-cli read "two words""#;
        let data = Access {
            paths: vec![AccessPath {
                kind: PathKind::Command,
                value: value.into(),
                added: true,
            }],
            inputs: vec![AccessInput {
                id: "url".into(),
                label: "地址".into(),
                default: "https://example.com".into(),
                added: false,
            }],
            ..Default::default()
        };
        let access = slint_access(&data);
        assert_eq!(access.paths.row_count(), 0);
        assert_eq!(access.commands.row_count(), 1);
        let command = access.commands.row_data(0).unwrap();
        assert_eq!(command.value.as_str(), value);
        assert!(command.added);
        assert_eq!(access.inputs.row_count(), 1);
        let input = access.inputs.row_data(0).unwrap();
        assert_eq!(input.label.as_str(), "地址");
        assert!(!input.added);
    }
}
