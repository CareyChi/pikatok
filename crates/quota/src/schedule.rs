//! 刷新计划与额度线程的循环。

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError},
    },
    time::Duration,
};

use jiff::Timestamp;
use model::{Account, QuotaErrorKind, QuotaReport};

use crate::{CredentialReader, FetchCtx, HttpClient, QuotaEngine, QuotaError, SecretStore};

const MIN_INTERVAL_SECS: u64 = 60;
const MANUAL_INTERVAL: Duration = Duration::from_secs(5);
const PANEL_FRESH: Duration = Duration::from_secs(60);

pub trait AttemptLog: Send + Sync {
    fn record(&self, at: Timestamp);
}

pub trait Clock {
    fn now(&self) -> Timestamp;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}

pub struct ScheduledAccount {
    pub account: Account,
    /// 已保存数据的获取时间；仅在账户首次进入计划时采用。
    pub fetched_at: Option<Timestamp>,
}

type TrialDone = Box<dyn FnOnce(Result<QuotaReport, QuotaError>) + Send>;

pub enum QuotaCommand {
    /// 一次性查询，直接回传结果，不进入刷新计划。
    Trial {
        account: Account,
        secrets: BTreeMap<String, String>,
        done: TrialDone,
    },
    /// 替换全部账户与缺省间隔；仍在列表中的账户保留计时状态。
    Configure {
        accounts: Vec<ScheduledAccount>,
        default_refresh_secs: u64,
    },
    /// 手动刷新一个账户。
    Refresh(i64),
    /// 手动刷新全部账户。
    RefreshAll,
    AccountChanged(i64),
    PanelOpened,
    Stop,
}

/// 结果通道上的事件；每次查询先发 `Started`，完成后发 `Finished`。
pub enum QuotaOutcome {
    Refreshing(bool),
    Started {
        account_id: i64,
    },
    Finished {
        account_id: i64,
        result: Result<QuotaReport, QuotaError>,
    },
}

/// 刷新循环使用的外部访问与时钟。
pub struct RefreshIo<'a> {
    pub http: &'a dyn HttpClient,
    pub secrets: &'a dyn SecretStore,
    pub fs: &'a dyn CredentialReader,
    pub clock: &'a dyn Clock,
}

impl QuotaEngine {
    /// 兼容原调用方，所有刷新共用 60 秒下限，只通知单次查询的开始与结果。
    /// 收到 `Stop`、命令发送端全部关闭或结果接收端关闭时返回；进行中的查询先完成。
    pub fn run(
        &self,
        io: &RefreshIo<'_>,
        commands: &Receiver<QuotaCommand>,
        outcomes: &Sender<QuotaOutcome>,
    ) {
        self.run_loop(io, commands, outcomes, false);
    }

    /// 手动请求使用独立下限，并在排队和结束时通知界面。
    pub fn run_with_refresh_status(
        &self,
        io: &RefreshIo<'_>,
        commands: &Receiver<QuotaCommand>,
        outcomes: &Sender<QuotaOutcome>,
    ) {
        self.run_loop(io, commands, outcomes, true);
    }

    fn run_loop(
        &self,
        io: &RefreshIo<'_>,
        commands: &Receiver<QuotaCommand>,
        outcomes: &Sender<QuotaOutcome>,
        interactive: bool,
    ) {
        let mut refreshing = false;
        let mut during_query = VecDeque::new();
        let mut plan = Plan {
            last: self.last_attempt,
            log: self.attempt_log.clone(),
            ..Plan::default()
        };
        loop {
            // 每次查询前先收完已到达的命令，停止请求不必等排队中的账户查完。
            let (command, in_flight) = match during_query
                .pop_front()
                .map(Ok)
                .unwrap_or_else(|| commands.try_recv().map(|command| (command, None)))
            {
                Ok(command) => command,
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {
                    if refreshing && !plan.manual_pending() {
                        plan.manual.clear();
                        refreshing = false;
                        if outcomes.send(QuotaOutcome::Refreshing(false)).is_err() {
                            return;
                        }
                    }
                    let now = io.clock.now();
                    if let Some(account) = plan.take(now) {
                        let started = QuotaOutcome::Started {
                            account_id: account.id,
                        };
                        if outcomes.send(started).is_err() {
                            return;
                        }
                        let result = self.fetch(
                            &account,
                            &FetchCtx {
                                http: io.http,
                                secrets: io.secrets,
                                fs: io.fs,
                                now,
                            },
                        );
                        // 同步查询期间排队的手动触发与当前账户合并，其他账户仍按顺序处理。
                        during_query.extend(commands.try_iter().map(|cmd| (cmd, Some(account.id))));
                        plan.finished(
                            account.id,
                            io.clock.now(),
                            result.as_ref().map(|r| r.fetched_at).map_err(|e| e.kind),
                        );
                        let finished = QuotaOutcome::Finished {
                            account_id: account.id,
                            result,
                        };
                        if outcomes.send(finished).is_err() {
                            return;
                        }
                        continue;
                    }
                    let received = match plan.wait(now) {
                        Some(wait) => commands.recv_timeout(wait),
                        None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    match received {
                        Ok(command) => (command, None),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            };
            match command {
                QuotaCommand::Configure {
                    accounts,
                    default_refresh_secs,
                } => plan.configure(accounts, default_refresh_secs, |plugin_id| {
                    self.suggested_refresh(plugin_id)
                }),
                QuotaCommand::AccountChanged(id) => {
                    if let Some(entry) = plan.entries.get_mut(&id) {
                        entry.rate_limited_at = None;
                        entry.pending = true;
                    }
                }
                QuotaCommand::Refresh(id) if !interactive => plan.enqueue(Some(id)),
                QuotaCommand::RefreshAll if !interactive => plan.enqueue(None),
                QuotaCommand::Refresh(id) => {
                    plan.trigger_except(Some(id), io.clock.now(), in_flight);
                }
                QuotaCommand::RefreshAll => plan.trigger_except(None, io.clock.now(), in_flight),
                QuotaCommand::PanelOpened => plan.panel_opened(io.clock.now()),
                QuotaCommand::Trial {
                    account,
                    secrets,
                    done,
                } => done(self.trial(
                    &account,
                    &secrets,
                    &FetchCtx {
                        http: io.http,
                        secrets: io.secrets,
                        fs: io.fs,
                        now: io.clock.now(),
                    },
                )),
                QuotaCommand::Stop => break,
            }
            if !refreshing && plan.manual_pending() {
                refreshing = true;
                if outcomes.send(QuotaOutcome::Refreshing(true)).is_err() {
                    return;
                }
            }
        }
        if refreshing {
            let _ = outcomes.send(QuotaOutcome::Refreshing(false));
        }
    }
}

/// 账户设置优先于插件建议值，再取设置缺省值；`None` 为仅手动。
fn interval(account: Option<u32>, plugin: Option<u64>, default: u64) -> Option<Duration> {
    let secs = account.map(u64::from).or(plugin).unwrap_or(default);
    (secs != 0).then(|| Duration::from_secs(secs.max(MIN_INTERVAL_SECS)))
}

/// `since` 起的时间窗还剩多久；不在窗内（含系统时间早于 `since`）时为 `None`。
fn remaining(since: Option<Timestamp>, now: Timestamp, window: Duration) -> Option<Duration> {
    let elapsed = Duration::try_from(now.duration_since(since?)).ok()?;
    window.checked_sub(elapsed).filter(|left| !left.is_zero())
}

struct Entry {
    account: Account,
    interval: Option<Duration>,
    attempted_at: Option<Timestamp>,
    fetched_at: Option<Timestamp>,
    last_network_error: bool,
    rate_limited_at: Option<Timestamp>,
    pending: bool,
}

impl Entry {
    fn due_in(&self, now: Timestamp) -> Option<Duration> {
        let interval = self.interval?;
        let interval = if self.last_network_error {
            interval.min(Duration::from_secs(MIN_INTERVAL_SECS))
        } else {
            interval
        };
        Some(remaining(self.attempted_at, now, interval).unwrap_or_default())
    }
}

#[derive(Default)]
struct Plan {
    entries: BTreeMap<i64, Entry>,
    last: Option<Timestamp>,
    log: Option<Arc<dyn AttemptLog>>,
    round: VecDeque<i64>,
    // 本批手动请求涉及的账户，值表示是否仍待完成。
    manual: BTreeMap<i64, bool>,
}

impl Plan {
    fn configure(
        &mut self,
        accounts: Vec<ScheduledAccount>,
        default_refresh_secs: u64,
        suggested: impl Fn(&str) -> Option<Option<u64>>,
    ) {
        let mut previous = std::mem::take(&mut self.entries);
        for ScheduledAccount {
            account,
            fetched_at,
        } in accounts
        {
            if !account.enabled {
                continue;
            }
            // 只有被动额度或插件未启用的账户不查询。
            let Some(plugin) = suggested(&account.plugin_id) else {
                continue;
            };
            let interval = interval(account.refresh_secs, plugin, default_refresh_secs);
            let entry = match previous.remove(&account.id) {
                Some(entry) => Entry {
                    rate_limited_at: if entry.account.inputs != account.inputs
                        || entry.account.secret_refs != account.secret_refs
                        || entry.account.plugin_id != account.plugin_id
                    {
                        None
                    } else {
                        entry.rate_limited_at
                    },
                    account,
                    interval,
                    ..entry
                },
                None => Entry {
                    account,
                    interval,
                    attempted_at: fetched_at,
                    fetched_at,
                    last_network_error: false,
                    rate_limited_at: None,
                    pending: false,
                },
            };
            self.entries.insert(entry.account.id, entry);
        }
        self.manual.retain(|id, _| self.entries.contains_key(id));
        self.round.retain(|id| self.entries.contains_key(id));
    }

    #[cfg(test)]
    fn trigger(&mut self, id: Option<i64>, now: Timestamp) {
        self.trigger_except(id, now, None);
    }

    fn trigger_except(&mut self, id: Option<i64>, now: Timestamp, in_flight: Option<i64>) {
        for (&key, entry) in &self.entries {
            if Some(key) != in_flight
                && id.is_none_or(|id| id == key)
                && (self.manual.get(&key) != Some(&false)
                    || remaining(self.last, now, MANUAL_INTERVAL).is_none())
                && remaining(
                    entry.rate_limited_at,
                    now,
                    Duration::from_secs(MIN_INTERVAL_SECS),
                )
                .is_none()
            {
                self.manual.insert(key, true);
            }
        }
    }

    fn manual_pending(&self) -> bool {
        self.manual.values().any(|&pending| pending)
    }

    fn enqueue(&mut self, id: Option<i64>) {
        for entry in self.entries.values_mut() {
            if id.is_none_or(|id| id == entry.account.id) {
                entry.pending = true;
            }
        }
    }

    /// 仅手动的账户不随面板打开刷新。
    fn panel_opened(&mut self, now: Timestamp) {
        for entry in self.entries.values_mut() {
            if entry.interval.is_some() && remaining(entry.fetched_at, now, PANEL_FRESH).is_none() {
                entry.pending = true;
            }
        }
    }

    /// 取当前轮次的下一个账户；新轮次优先处理触发的账户。
    fn take(&mut self, now: Timestamp) -> Option<Account> {
        while let Some(id) = self.round.pop_front() {
            if let Some(entry) = self.entries.get_mut(&id) {
                entry.attempted_at = Some(now);
                return Some(entry.account.clone());
            }
        }
        let automatic = remaining(self.last, now, Duration::from_secs(MIN_INTERVAL_SECS)).is_none();
        if !automatic && remaining(self.last, now, MANUAL_INTERVAL).is_some() {
            return None;
        }
        let mut due: Vec<_> = self
            .entries
            .values()
            .filter(|entry| {
                self.manual.get(&entry.account.id) == Some(&true)
                    || (automatic && (entry.pending || entry.due_in(now) == Some(Duration::ZERO)))
            })
            .map(|entry| {
                (
                    !entry.pending && self.manual.get(&entry.account.id) != Some(&true),
                    entry.attempted_at,
                    entry.account.sort,
                    entry.account.id,
                )
            })
            .collect();
        due.sort_unstable();
        if due.is_empty() {
            return None;
        }
        for (_, _, _, id) in due {
            self.entries.get_mut(&id).unwrap().pending = false;
            self.round.push_back(id);
        }
        self.last = Some(now);
        if let Some(log) = &self.log {
            log.record(now);
        }
        let id = self.round.pop_front().unwrap();
        let entry = self.entries.get_mut(&id).unwrap();
        entry.attempted_at = Some(now);
        Some(entry.account.clone())
    }

    fn finished(&mut self, id: i64, now: Timestamp, result: Result<Timestamp, QuotaErrorKind>) {
        if let Some(entry) = self.entries.get_mut(&id) {
            if let Some(pending) = self.manual.get_mut(&id) {
                *pending = false;
            }
            entry.rate_limited_at =
                matches!(result, Err(QuotaErrorKind::RateLimited)).then_some(now);
            entry.last_network_error = matches!(result, Err(QuotaErrorKind::Network));
            if let Ok(at) = result {
                entry.fetched_at = Some(at);
            }
        }
    }

    /// 距下一次计划查询的时间；没有计划查询时为 `None`。
    fn wait(&self, now: Timestamp) -> Option<Duration> {
        if !self.round.is_empty() {
            return Some(Duration::ZERO);
        }
        if self.manual_pending() {
            return Some(remaining(self.last, now, MANUAL_INTERVAL).unwrap_or_default());
        }
        let due = self
            .entries
            .values()
            .filter_map(|entry| {
                if entry.pending {
                    Some(Duration::ZERO)
                } else {
                    entry.due_in(now)
                }
            })
            .min()?;
        Some(due.max(
            remaining(self.last, now, Duration::from_secs(MIN_INTERVAL_SECS)).unwrap_or_default(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> Timestamp {
        Timestamp::from_second(1_000_000 + secs).unwrap()
    }

    fn account(id: i64, refresh_secs: Option<u32>) -> ScheduledAccount {
        ScheduledAccount {
            account: Account {
                id,
                plugin_id: "example".into(),
                auto: false,
                label: "示例".into(),
                inputs: BTreeMap::new(),
                secret_refs: BTreeMap::new(),
                refresh_secs,
                enabled: true,
                sort: 0,
            },
            fetched_at: None,
        }
    }

    fn plan(accounts: Vec<ScheduledAccount>) -> Plan {
        let mut plan = Plan::default();
        plan.configure(accounts, 300, |_| Some(None));
        plan
    }

    fn take(plan: &mut Plan, secs: i64) -> Option<i64> {
        plan.take(at(secs)).map(|account| account.id)
    }

    #[test]
    fn interval_priority_floor_and_manual_only() {
        let secs = |value| Some(Duration::from_secs(value));
        assert_eq!(interval(Some(120), Some(600), 900), secs(120));
        assert_eq!(interval(None, Some(600), 900), secs(600));
        assert_eq!(interval(None, None, 900), secs(900));
        assert_eq!(interval(Some(5), Some(600), 900), secs(60));
        assert_eq!(interval(Some(0), Some(600), 900), None);
    }

    #[test]
    fn scheduled_queries_follow_the_interval() {
        let mut stored = account(2, None);
        stored.fetched_at = Some(at(-100));
        let mut plan = plan(vec![account(1, Some(60)), stored, account(3, Some(0))]);
        assert_eq!(take(&mut plan, 0), Some(1));
        assert_eq!(take(&mut plan, 0), None);
        assert_eq!(plan.wait(at(0)), Some(Duration::from_secs(60)));
        assert_eq!(take(&mut plan, 59), None);
        assert_eq!(take(&mut plan, 60), Some(1));
        assert_eq!(take(&mut plan, 199), Some(1));
        assert_eq!(take(&mut plan, 200), None);
        assert_eq!(take(&mut plan, 259), Some(2));
    }

    #[test]
    fn network_retry_uses_attempt_start_and_success_restores_interval() {
        let mut plan = plan(vec![account(1, Some(300))]);
        for start in [0, 60, 120] {
            assert_eq!(take(&mut plan, start), Some(1));
            plan.finished(1, at(0), Err(QuotaErrorKind::Network));
            assert_eq!(plan.wait(at(start + 42)), Some(Duration::from_secs(18)));
            assert_eq!(take(&mut plan, start + 59), None);
        }
        assert_eq!(take(&mut plan, 180), Some(1));
        plan.finished(1, at(198), Ok(at(198)));
        assert_eq!(plan.wait(at(198)), Some(Duration::from_secs(282)));
        assert_eq!(take(&mut plan, 479), None);
        assert_eq!(take(&mut plan, 480), Some(1));
    }

    #[test]
    fn http_errors_end_network_retry_without_discarding_last_success() {
        for kind in [QuotaErrorKind::RateLimited, QuotaErrorKind::HttpStatus] {
            let mut stored = account(1, Some(300));
            stored.fetched_at = Some(at(-600));
            let mut plan = plan(vec![stored]);
            assert_eq!(take(&mut plan, 0), Some(1));
            plan.finished(1, at(0), Err(QuotaErrorKind::Network));
            assert_eq!(take(&mut plan, 60), Some(1));
            plan.finished(1, at(60), Err(kind));
            assert_eq!(plan.entries[&1].fetched_at, Some(at(-600)));
            assert_eq!(take(&mut plan, 120), None);
            assert_eq!(take(&mut plan, 359), None);
            assert_eq!(take(&mut plan, 360), Some(1));
        }
    }

    #[test]
    fn network_error_does_not_enable_manual_or_change_short_interval() {
        let mut plan = plan(vec![account(1, Some(0)), account(2, Some(30))]);
        plan.trigger(Some(1), at(0));
        assert_eq!(take(&mut plan, 0), Some(1));
        plan.finished(1, at(0), Err(QuotaErrorKind::Network));
        assert_eq!(take(&mut plan, 0), Some(2));
        plan.finished(2, at(0), Err(QuotaErrorKind::Network));
        plan.panel_opened(at(59));
        assert_eq!(take(&mut plan, 59), None);
        assert_eq!(take(&mut plan, 60), Some(2));
        plan.finished(2, at(60), Ok(at(60)));
        assert_eq!(take(&mut plan, 60), None);
        assert_eq!(take(&mut plan, 120), Some(2));
        assert_eq!(take(&mut plan, 120), None);
    }

    #[test]
    fn reconfigure_preserves_network_retry_but_removal_clears_it() {
        let mut plan = plan(vec![account(1, Some(300)), account(2, Some(300))]);
        for id in [1, 2] {
            assert_eq!(take(&mut plan, 0), Some(id));
            plan.finished(id, at(0), Err(QuotaErrorKind::Network));
        }
        plan.configure(vec![account(1, Some(600))], 300, |_| Some(None));
        let mut readded = account(2, Some(300));
        readded.fetched_at = Some(at(0));
        plan.configure(vec![account(1, Some(600)), readded], 300, |_| Some(None));
        assert_eq!(take(&mut plan, 59), None);
        assert_eq!(take(&mut plan, 60), Some(1));
        plan.finished(1, at(60), Ok(at(60)));
        assert_eq!(take(&mut plan, 60), None);
        assert_eq!(take(&mut plan, 299), None);
        assert_eq!(take(&mut plan, 300), Some(2));
    }

    #[test]
    fn manual_refresh_skips_rate_limited_accounts_from_result_time() {
        let mut plan = plan(vec![account(1, Some(0)), account(2, Some(0))]);
        plan.trigger(None, at(0));
        assert_eq!(take(&mut plan, 0), Some(1));
        plan.finished(1, at(3), Err(QuotaErrorKind::RateLimited));
        assert_eq!(take(&mut plan, 3), Some(2));
        plan.finished(2, at(3), Err(QuotaErrorKind::Network));
        plan.manual.clear();

        plan.trigger(None, at(5));
        assert_eq!(take(&mut plan, 5), Some(2));
        plan.finished(2, at(5), Ok(at(5)));
        assert!(!plan.manual_pending());
        assert_eq!(take(&mut plan, 5), None);
        plan.manual.clear();

        for time in [8, 62] {
            plan.trigger(Some(1), at(time));
            assert!(plan.manual.is_empty());
            assert_eq!(take(&mut plan, time), None);
            assert_eq!(plan.wait(at(time)), None);
        }
        plan.trigger(Some(1), at(63));
        assert_eq!(take(&mut plan, 63), Some(1));
    }

    #[test]
    fn reconfigure_clears_cooldown_only_for_changed_query_inputs() {
        let mut plan = plan(vec![
            account(1, Some(0)),
            account(2, Some(0)),
            account(3, Some(0)),
        ]);
        plan.trigger(None, at(0));
        for id in 1..=3 {
            assert_eq!(take(&mut plan, 0), Some(id));
            plan.finished(id, at(0), Err(QuotaErrorKind::RateLimited));
        }
        let mut renamed = account(1, Some(0));
        renamed.account.label = "新名称".into();
        renamed.account.sort = 10;
        let mut edited = account(2, Some(0));
        edited.account.inputs.insert("region".into(), "west".into());
        let mut rotated = account(3, Some(0));
        rotated
            .account
            .secret_refs
            .insert("key".into(), "new".into());
        plan.configure(vec![renamed, edited, rotated], 300, |_| Some(None));
        plan.trigger(None, at(5));
        for id in [2, 3] {
            assert_eq!(take(&mut plan, 5), Some(id));
            plan.finished(id, at(5), Ok(at(5)));
        }
        assert!(!plan.manual_pending());
        assert_eq!(take(&mut plan, 10), None);
    }

    #[test]
    fn automatic_success_clears_manual_cooldown() {
        let mut plan = plan(vec![account(1, Some(60))]);
        assert_eq!(take(&mut plan, 0), Some(1));
        plan.finished(1, at(10), Err(QuotaErrorKind::RateLimited));
        assert_eq!(take(&mut plan, 60), Some(1));
        plan.finished(1, at(61), Ok(at(60)));
        plan.trigger(None, at(65));
        assert_eq!(take(&mut plan, 65), Some(1));
    }

    #[test]
    fn longest_waiting_account_goes_first() {
        let mut plan = plan(vec![account(1, Some(60)), account(2, Some(60))]);
        assert_eq!(take(&mut plan, 0), Some(1));
        assert_eq!(take(&mut plan, 90), Some(2));
        assert_eq!(take(&mut plan, 200), Some(1));
    }

    #[test]
    fn panel_refreshes_only_data_older_than_sixty_seconds() {
        let mut plan = plan(vec![account(1, None), account(2, Some(0))]);
        assert_eq!(take(&mut plan, 0), Some(1));
        plan.finished(1, at(0), Ok(at(0)));
        plan.panel_opened(at(59));
        assert_eq!(take(&mut plan, 59), None);
        plan.panel_opened(at(61));
        assert_eq!(take(&mut plan, 61), Some(1));
        // 下限内再次打开保留待处理，数据仍旧时到点再查。
        plan.panel_opened(at(80));
        assert_eq!(take(&mut plan, 80), None);
        plan.panel_opened(at(91));
        assert_eq!(take(&mut plan, 120), None);
        assert_eq!(take(&mut plan, 121), Some(1));
    }

    #[test]
    fn reconfigure_keeps_timing_and_drops_unqueryable_accounts() {
        let mut plan = plan(vec![account(1, Some(60))]);
        assert_eq!(take(&mut plan, 0), Some(1));
        let mut disabled = account(2, None);
        disabled.account.enabled = false;
        let mut passive = account(3, None);
        passive.account.plugin_id = "passive".into();
        plan.configure(vec![account(1, Some(120)), disabled, passive], 300, |id| {
            (id == "example").then_some(None)
        });
        plan.trigger(None, at(0));
        assert_eq!(take(&mut plan, 0), None);
        assert_eq!(take(&mut plan, 60), Some(1));
        plan.finished(1, at(60), Ok(at(60)));
        assert_eq!(plan.wait(at(60)), Some(Duration::from_secs(120)));
    }

    #[derive(Default)]
    struct Attempts(std::sync::Mutex<Vec<Timestamp>>);

    impl AttemptLog for Attempts {
        fn record(&self, at: Timestamp) {
            self.0.lock().unwrap().push(at);
        }
    }

    #[test]
    fn floor_batches_due_accounts_and_preserves_account_intervals() {
        let log = Arc::new(Attempts::default());
        let mut plan = plan(vec![account(1, Some(60)), account(2, Some(120))]);
        plan.last = Some(at(0));
        plan.log = Some(log.clone());
        assert_eq!(plan.wait(at(30)), Some(Duration::from_secs(30)));
        assert_eq!(take(&mut plan, 30), None);
        assert_eq!(take(&mut plan, 59), None);
        assert_eq!(take(&mut plan, 60), Some(1));
        assert_eq!(take(&mut plan, 60), Some(2));
        assert_eq!(take(&mut plan, 60), None);
        assert_eq!(*log.0.lock().unwrap(), vec![at(60)]);
        assert_eq!(plan.wait(at(60)), Some(Duration::from_secs(60)));
        assert_eq!(take(&mut plan, 119), None);
        assert_eq!(take(&mut plan, 120), Some(1));
        assert_eq!(take(&mut plan, 179), None);
        assert_eq!(take(&mut plan, 180), Some(2));
        assert_eq!(take(&mut plan, 180), Some(1));
        assert_eq!(*log.0.lock().unwrap(), vec![at(60), at(120), at(180)]);
    }

    #[test]
    fn expired_floor_queries_immediately_and_pending_triggers_coalesce() {
        let mut plan = plan(vec![account(1, Some(0))]);
        plan.last = Some(at(0));
        assert_eq!(plan.wait(at(20)), None);
        plan.trigger(Some(1), at(0));
        plan.trigger(Some(1), at(0));
        assert_eq!(plan.wait(at(2)), Some(Duration::from_secs(3)));
        assert_eq!(take(&mut plan, 4), None);
        plan.configure(vec![account(1, Some(0))], 300, |_| Some(None));
        assert_eq!(take(&mut plan, 5), Some(1));
        plan.finished(1, at(5), Ok(at(5)));
        plan.manual.clear();
        assert_eq!(take(&mut plan, 60), None);
        plan.trigger(Some(1), at(0));
        assert_eq!(take(&mut plan, 121), Some(1));
        assert_eq!(take(&mut plan, 121), None);
    }

    #[test]
    fn manual_round_keeps_automatic_floor_and_interval() {
        let mut plan = plan(vec![account(1, Some(120)), account(2, Some(300))]);
        plan.last = Some(at(0));
        plan.enqueue(Some(2));
        plan.trigger(Some(1), at(0));
        assert_eq!(take(&mut plan, 5), Some(1));
        plan.finished(1, at(5), Ok(at(5)));
        assert_eq!(plan.wait(at(5)), Some(Duration::from_secs(60)));
        assert_eq!(take(&mut plan, 64), None);
        assert_eq!(take(&mut plan, 65), Some(2));
        assert_eq!(take(&mut plan, 125), Some(1));
    }

    #[test]
    fn repeated_clicks_skip_completed_accounts_and_removal_ends_batch() {
        let mut plan = plan(vec![account(1, Some(0)), account(2, Some(0))]);
        plan.trigger(None, at(0));
        assert_eq!(take(&mut plan, 0), Some(1));
        plan.finished(1, at(0), Err(QuotaErrorKind::Network));
        plan.trigger(None, at(0));
        assert!(plan.manual_pending());
        plan.configure(vec![account(1, Some(0))], 300, |_| Some(None));
        assert!(!plan.manual_pending());
        assert_eq!(take(&mut plan, 60), None);
        plan.configure(vec![], 300, |_| Some(None));
        plan.trigger(None, at(0));
        assert!(!plan.manual_pending());
    }

    #[test]
    fn expired_initial_floor_does_not_delay_due_accounts() {
        let mut plan = plan(vec![account(1, Some(60))]);
        plan.last = Some(at(0));
        assert_eq!(take(&mut plan, 61), Some(1));
    }

    #[test]
    fn clock_moved_back_does_not_block_refresh() {
        let mut plan = plan(vec![account(1, Some(60))]);
        plan.trigger(None, at(0));
        assert_eq!(take(&mut plan, 1000), Some(1));
        plan.trigger(None, at(0));
        assert_eq!(take(&mut plan, 0), Some(1));
    }
}
