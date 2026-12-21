//! 会话详情与界面绑定。查询与日志读取均在后台，回填只认当前订阅。
mod projection;
use super::super::ui::{
    MainWindow, SessionData, SessionModelRow, SessionRow, SessionStagger, SessionTurn,
};
use super::{
    BgResponse, Ledger, build_detail_filter, build_request_filter,
    format::{GroupExpandTarget, format_group_cost, format_token_count},
};
use crate::session_detail::{Event, Reader};
use crossbeam_channel::Receiver;
use projection::Projection;
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    ops::Range,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

pub(super) struct Metadata {
    models: Vec<store::SessionModel>,
    sidebar: Option<store::SessionPrimaryModels>,
}
#[derive(Default)]
pub(super) struct Session {
    pub(super) key: Option<String>,
    plugin: Option<String>,
    serial: u64,
    reader: Reader,
    stream: Option<Receiver<Event>>,
    body: Projection,
    associated_plugin: String,
    ready: bool,
    replacement: Option<Vec<crate::session_detail::Item>>,
    full: HashMap<(usize, bool), Receiver<Result<String, ingest::transcript::Error>>>,
}
struct RevealLane {
    range: Range<i32>,
    top: i32,
}
struct RevealWave {
    started: i64,
    lanes: [RevealLane; 2],
}
#[derive(Default)]
struct RevealWaves {
    active: VecDeque<RevealWave>,
    previous: VecDeque<RevealWave>,
}
impl RevealWaves {
    fn push(&mut self, started: i64, span: i64, lanes: [RevealLane; 2]) {
        if lanes.iter().all(|lane| lane.range.is_empty()) {
            return;
        }
        // 每帧内合并批次，过期即移除，最多保留一个错峰时窗。
        self.active
            .retain(|wave| started.saturating_sub(wave.started) < span);
        if let Some(same) = self.active.back_mut().filter(|w| w.started == started) {
            for (prior, next) in same.lanes.iter_mut().zip(lanes) {
                if !next.range.is_empty() {
                    if prior.range.is_empty() {
                        *prior = next;
                    } else {
                        prior.range = prior.range.start.min(next.range.start)
                            ..prior.range.end.max(next.range.end);
                        prior.top = prior.top.min(next.top);
                    }
                }
            }
        } else {
            self.active.push_back(RevealWave { started, lanes });
        }
    }

    fn stagger(&self, index: i32, directory: bool, old: bool) -> SessionStagger {
        let waves = if old { &self.previous } else { &self.active };
        waves
            .iter()
            .rev()
            .find_map(|wave| {
                let lane = &wave.lanes[usize::from(directory)];
                lane.range.contains(&index).then_some(SessionStagger {
                    rank: index - lane.range.start.max(lane.top).min(index),
                    started: wave.started,
                })
            })
            .unwrap_or(SessionStagger {
                rank: -1,
                started: 0,
            })
    }

    fn clear(&mut self, snapshot: bool) {
        if snapshot {
            self.previous = std::mem::take(&mut self.active);
        } else {
            self.active.clear();
        }
    }
}
impl Session {
    pub(super) fn attach(win: &MainWindow, ledger: &Rc<RefCell<Ledger>>) {
        let d = win.global::<SessionData>();
        macro_rules! bind {
            ($cb:ident,|$l:ident,$w:ident $(,$p:ident)*|$body:block) => {{
                let weak = Rc::downgrade(ledger);
                d.$cb(move |$($p),*| {
                    if let Some(rc)=weak.upgrade() {
                        let mut borrow=rc.borrow_mut();
                        let $l=&mut *borrow;
                        if let Some($w)=$l.context.window.upgrade() $body
                    }
                });
            }}
        }
        bind!(on_close_requested, |l, _w| {
            l.close_session(false);
        });
        bind!(on_step_session, |l, _w, step| {
            l.step_session(step);
        });
        let waves = Rc::new(RefCell::new(RevealWaves::default()));
        let view = win.as_weak();
        let motion = waves.clone();
        d.on_clear_previous(move || {
            motion.borrow_mut().previous.clear();
            if let Some(window) = view.upgrade() {
                let data = window.global::<SessionData>();
                data.set_previous(ModelRc::default());
                data.set_previous_directory(ModelRc::default());
            }
        });
        let view = win.as_weak();
        let motion = waves.clone();
        d.on_append_wave(move |now, span| {
            let Some(window) = view.upgrade() else { return };
            let data = window.global::<SessionData>();
            motion.borrow_mut().push(
                now,
                span,
                [
                    RevealLane {
                        range: data.get_reveal_row()..data.get_rows().row_count() as i32,
                        top: data.get_top_row(),
                    },
                    RevealLane {
                        range: data.get_reveal_directory()..if data.get_directory_visible() {
                            data.get_directory().row_count() as i32
                        } else {
                            data.get_reveal_directory()
                        },
                        top: data.get_top_directory(),
                    },
                ],
            );
        });
        let motion = waves.clone();
        d.on_clear_append_waves(move |snapshot| motion.borrow_mut().clear(snapshot));
        d.on_append_stagger(move |index, directory, old, _revision| {
            waves.borrow().stagger(index, directory, old)
        });
        bind!(on_poll, |l, w| {
            l.drain_session(&w);
        });
        bind!(on_activate_row, |l, w, kind, turn, item| {
            l.session.body.toggle(kind, turn, item);
            if kind == 2
                && !w
                    .global::<crate::bridge::main_window::ui::Theme>()
                    .get_reduce_motion()
            {
                l.session.body.animating = Some(turn);
                let data = w.global::<SessionData>();
                data.set_fold_turn(turn);
                data.set_fold_target(l.session.body.process.get(&turn).copied().unwrap_or(false));
                data.set_fold_seq(data.get_fold_seq().wrapping_add(1));
            }
            l.session.body.render(&w);
        });
        bind!(on_fold_done, |l, w, turn| {
            if l.session.body.animating == Some(turn) {
                l.session.body.animating = None;
                l.session.body.render(&w);
            }
        });
        bind!(on_set_filter, |l, w, filter| {
            l.session.body.filter = filter;
            w.global::<SessionData>().set_filter(filter);
            l.session.body.render(&w);
        });
        bind!(on_expand_processes, |l, w| {
            let s = &mut l.session.body;
            s.all = !s.all;
            s.process.clear();
            w.global::<SessionData>().set_all_expanded(s.all);
            s.render(&w);
        });
        bind!(on_find, |l, w, text| {
            let s = &mut l.session.body;
            s.find = text.to_lowercase();
            s.hit = 0;
            w.global::<SessionData>().set_find_text(text);
            s.render(&w);
            s.jump_hit(&w);
        });
        bind!(on_next_hit, |l, w, step| {
            let s = &mut l.session.body;
            if !s.matches.is_empty() {
                s.hit = (s.hit as i32 + step).rem_euclid(s.matches.len() as i32) as usize;
                s.jump_hit(&w);
            }
        });
        let weak = Rc::downgrade(ledger);
        d.on_directory_slot(move |turn| {
            weak.upgrade()
                .map_or(-1, |l| l.borrow().session.body.directory_slot(turn))
        });
        bind!(on_jump_turn, |l, w, turn| {
            let body = &mut l.session.body;
            let Some(i) = usize::try_from(turn).ok().filter(|i| *i < body.marks.len()) else {
                return;
            };
            let row = body.marks[i].row;
            if body.rows.row_data(row).is_none_or(|r| r.turn != turn) && body.filter != 0 {
                body.filter = 0;
                w.global::<SessionData>().set_filter(0);
                body.render(&w);
            }
            if let Some(mark) = body.marks.get(i) {
                Projection::jump(&w, mark.row as i32, turn);
            }
        });
        bind!(on_expand_text, |l, w, item| {
            l.full_session_text(&w, item, false);
        });
        bind!(on_copy_item, |l, w, item| {
            l.full_session_text(&w, item, true);
        });
        d.on_copy_text(|text| copy(&text));
        bind!(on_drop_closed, |l, w| {
            if l.session.key.is_none() {
                l.session.clear_view(&w);
            }
        });
    }
    fn clear_view(&mut self, win: &MainWindow) {
        self.body = Projection::default();
        self.full.clear();
        let data = win.global::<SessionData>();
        data.set_rows(ModelRc::default());
        data.set_previous(ModelRc::default());
        data.set_previous_directory(ModelRc::default());
        data.set_presented(false);
        data.set_continue_exit(false);
        data.set_directory(ModelRc::default());
        data.set_status("".into());
        data.set_loading(false);
        data.set_find_text("".into());
        data.set_hits_label("".into());
        data.set_current_turn(0);
        data.set_selected_key("".into());
        data.set_selected_index(-1);
        data.set_model_label("".into());
        data.set_model_rows(ModelRc::default());
        data.set_plugin_id("".into());
        data.set_plugin_name("".into());
        data.set_plugin_badge("".into());
        data.set_cost("".into());
        data.set_tokens("".into());
        data.set_hit_rate("".into());
        data.set_side_models(ModelRc::default());
    }
}
fn copy(text: &str) {
    if let Some(context) = i_slint_core::SlintContext::current() {
        context
            .platform()
            .set_clipboard_text(text, i_slint_core::platform::Clipboard::DefaultClipboard);
    }
}
impl Ledger {
    pub(super) fn close_session(&mut self, release: bool) {
        if self.session.key.take().is_none() && !release {
            return;
        }
        self.session.reader.close();
        self.session.stream = None;
        self.session.replacement = None;
        self.session.full.clear();

        if let Some(win) = self.context.window.upgrade() {
            let d = win.global::<SessionData>();
            d.set_opened(false);
            if release || d.get_progress() == 0.0 {
                self.session.clear_view(&win);
            }
        }
        if release {
            self.session.reader.release();
        }
    }
    pub(super) fn step_session(&mut self, step: i32) {
        let Some(key) = &self.session.key else { return };
        if let Some(pos) = self.groups.iter().position(|g| &g.key == key) {
            self.select_session(
                pos.saturating_add_signed(step as isize)
                    .min(self.groups.len() - 1),
                false,
            );
        }
    }
    pub(super) fn select_session(&mut self, index: usize, refresh: bool) {
        let Some(win) = self.context.window.upgrade() else {
            return;
        };
        let Some(group) = self.groups.get(index) else {
            return;
        };
        let GroupExpandTarget::Session(source_plugin, id) = &group.target else {
            return;
        };
        let ctx_plugin = self.context.plugin();
        let switch =
            self.session.key.as_ref() != Some(&group.key) || self.session.plugin != ctx_plugin;
        if !switch && !refresh {
            return;
        }
        let d = win.global::<SessionData>();
        let had = self.session.key.is_some();
        let sidebar = !had
            || refresh
            || self.session.plugin != ctx_plugin
            || d.get_side_models().row_count() != self.groups.len();
        self.session.key = Some(group.key.clone());
        self.session.plugin = ctx_plugin.clone();
        d.set_selected_key(group.key.as_str().into());
        d.set_selected_index(index as i32);
        let totals = &group.totals;
        let tok = &totals.tokens;
        let input = tok
            .input
            .saturating_add(tok.cache_read)
            .saturating_add(tok.cache_write_5m)
            .saturating_add(tok.cache_write_1h);
        d.set_tokens(format_token_count(input.saturating_add(tok.output)).into());
        d.set_hit_rate(if input == 0 {
            "—".into()
        } else {
            let tenths =
                (u128::from(tok.cache_read) * 1000 + u128::from(input) / 2) / u128::from(input);
            format!("{}.{:01}%", tenths / 10, tenths % 10).into()
        });
        d.set_cost(
            format_group_cost(totals, group.unpriced_requests, self.money.0, self.money.1).into(),
        );
        if switch {
            self.session.ready = false;
            self.session.replacement = None;
            self.session.associated_plugin.clear();
            let reduced = win
                .global::<crate::bridge::main_window::ui::Theme>()
                .get_reduce_motion();
            let snapshot = had && !reduced && d.get_presented();
            let continuing = had
                && !reduced
                && !snapshot
                && (d.get_previous().row_count() != 0
                    || d.get_previous_directory().row_count() != 0);
            if snapshot {
                d.set_previous(d.get_rows());
                d.set_previous_offset(d.get_stream_offset());
                d.set_previous_top(d.get_top_row());
                d.set_previous_bottom(d.get_bottom_row());
                d.set_previous_directory(if d.get_directory_visible() {
                    d.get_directory()
                } else {
                    ModelRc::default()
                });
                d.set_previous_directory_offset(d.get_directory_offset());
                d.set_previous_directory_top(d.get_top_directory());
                d.set_previous_directory_bottom(d.get_bottom_directory());
                d.set_previous_turn(d.get_current_turn());
                d.set_previous_plugin_id(d.get_plugin_id());
                d.set_previous_plugin_name(d.get_plugin_name());
                d.set_previous_plugin_badge(d.get_plugin_badge());
            } else if !continuing {
                d.set_previous(ModelRc::default());
                d.set_previous_directory(ModelRc::default());
            }
            d.set_continue_exit(continuing);
            d.set_reveal_ack(d.get_reveal_seq());
            d.set_presented(false);
            d.set_top_row(0);
            d.set_bottom_row(0);
            d.set_top_directory(0);
            d.set_bottom_directory(0);
            self.session.body = Projection::default();
            d.set_rows(ModelRc::from(self.session.body.rows.clone()));
            d.set_directory(ModelRc::from(self.session.body.toc.clone()));
            d.set_hits_label("".into());
            d.set_find_text("".into());
            d.set_filter(0);
            d.set_all_expanded(false);
            d.set_status("".into());
            d.set_loading(true);
            d.set_model_label("".into());
            d.set_model_rows(ModelRc::default());
            self.session.full.clear();
            let plugin = source_plugin
                .as_deref()
                .or(ctx_plugin.as_deref())
                .unwrap_or("");
            d.set_plugin_id(plugin.into());
            d.set_plugin_badge(if plugin.is_empty() {
                "".into()
            } else {
                self.plugin_metas.get(plugin).badge.into()
            });
            d.set_plugin_name(if plugin.is_empty() {
                "".into()
            } else {
                self.plugin_metas.get(plugin).name.into()
            });
            d.set_current_turn(0);
            d.set_transition(d.get_transition().wrapping_add(1));
            // 同一批只排一次 UI 唤醒，读端背压由 Reader 自带的有界通道负责。
            let weak = win.as_weak();
            let pending = Arc::new(AtomicBool::new(false));
            self.session.stream = Some(self.session.reader.open_notified(
                self.context.env.db_path.clone(),
                self.context.env.data_dir.clone(),
                id.clone(),
                source_plugin.clone().or_else(|| ctx_plugin.clone()),
                move || {
                    if !pending.swap(true, Ordering::AcqRel) {
                        let pending = pending.clone();
                        let _ = weak.upgrade_in_event_loop(move |w| {
                            pending.store(false, Ordering::Release);
                            w.global::<SessionData>().invoke_poll();
                        });
                    }
                },
            ));
        }
        d.set_opened(true);
        let selected = build_detail_filter(
            self.range,
            &self.tz,
            ctx_plugin.clone(),
            &group.target,
            self.filter_status,
        );
        let all = build_request_filter(self.range, &self.tz, ctx_plugin, self.filter_status);
        let path = self.context.env.db_path.clone();
        let queue = Arc::clone(&self.bg_queue);
        let weak = win.as_weak();
        self.session.serial = self.session.serial.wrapping_add(1);
        let serial = self.session.serial;
        self.prune_finished_threads();
        let h = thread::spawn(move || {
            let result = (|| {
                let db = store::open_read_only(&path)?;
                Ok(Metadata {
                    models: store::query_session_models(&db, &selected?)?,
                    sidebar: if sidebar {
                        Some(store::query_session_primary_models(&db, &all?)?)
                    } else {
                        None
                    },
                })
            })();
            if let Ok(mut q) = queue.lock() {
                q.push_back(BgResponse::SessionMetadata { serial, result });
            }
            let _ = weak
                .upgrade_in_event_loop(|w| w.global::<super::LedgerData>().invoke_poll_results());
        });
        self.bg_threads.push(h);
    }
    pub(super) fn apply_session_metadata(
        &self,
        serial: u64,
        result: Result<Metadata, store::StoreError>,
    ) {
        if self.session.serial != serial || self.session.key.is_none() {
            return;
        }
        let Some(win) = self.context.window.upgrade() else {
            return;
        };
        let d = win.global::<SessionData>();
        let Ok(meta) = result else {
            d.set_model_label(crate::tr!("读取失败").into());
            return;
        };
        let rows: Vec<SessionModelRow> = meta
            .models
            .into_iter()
            .map(|m| {
                let label = match m.effort {
                    Some(e) if !e.is_empty() => format!("{} · {e}", m.model),
                    _ => m.model,
                };
                let totals = store::UsageTotals {
                    requests: m.requests,
                    cost: m.cost,
                    ..Default::default()
                };
                SessionModelRow {
                    label: label.into(),
                    cost: format_group_cost(
                        &totals,
                        m.unpriced_requests,
                        self.money.0,
                        self.money.1,
                    )
                    .into(),
                }
            })
            .collect();
        let labels: Vec<String> = rows.iter().map(|r| r.label.to_string()).collect();
        d.set_model_rows(ModelRc::new(VecModel::from(rows)));
        d.set_model_label(match labels.first() {
            Some(name) if labels.len() > 1 => format!("{name} +{}", labels.len() - 1).into(),
            Some(name) => name.as_str().into(),
            None => "—".into(),
        });
        if let Some(names) = meta.sidebar {
            let rows = self
                .groups
                .iter()
                .map(|g| {
                    if let GroupExpandTarget::Session(p, k) = &g.target {
                        names
                            .get(&(p.clone(), k.clone()))
                            .map_or("", String::as_str)
                            .into()
                    } else {
                        "".into()
                    }
                })
                .collect::<Vec<_>>();
            d.set_side_models(ModelRc::from(Rc::new(VecModel::from(rows))));
        }
    }
    fn drain_session(&mut self, win: &MainWindow) {
        if self.session.key.is_none() {
            return;
        }
        let mut modified = false;
        let mut appended = false;
        let d = win.global::<SessionData>();
        let was_at_bottom = d.get_at_bottom();
        let first_row = self.session.body.rows.row_count();
        let first_directory = self.session.body.toc.row_count();
        if let Some(rx) = &self.session.stream {
            // 每次至多取完当前队列；新批次产生新的唤醒，让输入事件可穿插。
            for e in rx.try_iter().take(8) {
                match e {
                    Event::Batch(mut batch) => {
                        if let Some(pending) = &mut self.session.replacement {
                            pending.append(&mut batch);
                            continue;
                        }
                        if self.session.associated_plugin.is_empty()
                            && let Some(id) = batch
                                .iter()
                                .map(|i| i.plugin_id())
                                .find(|id| !id.is_empty())
                        {
                            self.session.associated_plugin = id.to_owned();
                            d.set_plugin_id(id.into());
                            d.set_plugin_badge(self.plugin_metas.get(id).badge.into());
                            d.set_plugin_name(self.plugin_metas.get(id).name.into());
                        }
                        appended |= self.session.ready;
                        self.session.body.items.append(&mut batch);
                        modified = true;
                        d.set_status("".into());
                    }
                    Event::Replace => {
                        // 重读期间保持旧快照，但不能将旧记录的在途全文贴到新下标。
                        self.session.full.clear();
                        self.session.replacement = Some(Vec::new());
                    }
                    Event::Ready => {
                        if let Some(items) = self.session.replacement.take() {
                            self.session.full.clear();
                            appended |= self.session.ready;
                            self.session.body.replace(items, win);
                            modified = false;
                        }
                        self.session.ready = true;
                        d.set_loading(false);
                    }
                    Event::Missing => {
                        self.session.full.clear();
                        self.session.replacement = None;
                        if !self.session.body.items.is_empty() {
                            self.session.body.replace(Vec::new(), win);
                        }
                        d.set_status(crate::tr!("日志文件已不存在").into());
                        d.set_loading(false);
                    }
                    Event::Failed => {
                        self.session.replacement = None;
                        d.set_status(crate::tr!("读取失败").into());
                        d.set_loading(false);
                    }
                }
            }
        }
        if modified {
            self.session.body.append(win);
            if !self.session.body.marks.is_empty() {
                d.set_loading(false);
            }
        }
        if self.session.ready && self.session.body.marks.is_empty() && d.get_status().is_empty() {
            d.set_status(crate::tr!("空会话").into());
        }
        let completed: Vec<_> = self
            .session
            .full
            .iter()
            .filter_map(|(key, rx)| rx.try_recv().ok().map(|r| (*key, r)))
            .collect();
        for ((id, for_copy), result) in completed {
            self.session.full.remove(&(id, for_copy));
            match result {
                Ok(text) if for_copy => {
                    if self.session.body.full_errors.remove(&id).is_some() {
                        self.session.body.render(win);
                    }
                    copy(&text);
                }
                Ok(text) => {
                    self.session.body.full_errors.remove(&id);
                    self.session.body.full.insert(id, text);
                    self.session.body.render(win);
                }
                Err(_) => {
                    if self.session.body.marks.is_empty() {
                        d.set_status(crate::tr!("读取失败").into());
                    } else {
                        self.session
                            .body
                            .full_errors
                            .insert(id, crate::tr!("读取失败"));
                        self.session.body.render(win);
                    }
                }
            }
        }
        if appended {
            d.set_follow_tail(was_at_bottom);
            d.set_append_seq(d.get_append_seq().wrapping_add(1));
        }
        if (first_row > 0 || first_directory > 0)
            && (first_row < self.session.body.rows.row_count()
                || first_directory < self.session.body.toc.row_count())
        {
            // 同一显示帧内收到多批时，保留该帧尚未消费的最早范围。
            let pending = d.get_reveal_ack() != d.get_reveal_seq();
            let row = first_row as i32;
            let directory = first_directory as i32;
            d.set_reveal_row(if pending {
                row.min(d.get_reveal_row())
            } else {
                row
            });
            d.set_reveal_directory(if pending {
                directory.min(d.get_reveal_directory())
            } else {
                directory
            });
            d.set_reveal_seq(d.get_reveal_seq().wrapping_add(1));
        }
    }
    fn full_session_text(&mut self, win: &MainWindow, id: i32, for_copy: bool) {
        let Ok(id) = usize::try_from(id) else {
            return;
        };
        let b = &mut self.session.body;
        let Some(item) = b.items.get(id) else {
            return;
        };
        if let Some(text) = b.full.get(&id) {
            if for_copy {
                copy(text);
            }
            return;
        }
        if !item.message.as_ref().is_some_and(|m| m.truncated) {
            if for_copy {
                copy(&item.text);
            } else {
                b.full.insert(id, item.text.clone());
                b.render(win);
            }
            return;
        }
        if self.session.full.contains_key(&(id, for_copy)) {
            return;
        }
        let future = self.session.reader.full(item);
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.session.full.insert((id, for_copy), rx);
        let weak = win.as_weak();
        thread::spawn(move || {
            if let Ok(text) = future.recv()
                && tx.send(text).is_ok()
            {
                let _ = weak.upgrade_in_event_loop(|w| w.global::<SessionData>().invoke_poll());
            }
        });
    }
}

#[cfg(test)]
mod reveal_tests {
    use super::*;

    fn span(rows: Range<i32>, directory: Range<i32>) -> [RevealLane; 2] {
        [
            RevealLane {
                range: rows,
                top: 0,
            },
            RevealLane {
                range: directory,
                top: 0,
            },
        ]
    }

    #[test]
    fn concurrent_append_waves_keep_independent_start_times_until_scroll_or_expiry() {
        let mut waves = RevealWaves::default();
        waves.push(100, 460, span(4..6, 1..2));
        waves.push(145, 460, span(6..8, 2..3));
        waves.push(145, 460, span(8..9, 3..4));
        let t = waves.stagger(5, false, false);
        assert_eq!((t.rank, t.started), (1, 100));
        let t = waves.stagger(8, false, false);
        assert_eq!((t.rank, t.started), (2, 145));
        let t = waves.stagger(1, true, false);
        assert_eq!((t.rank, t.started), (0, 100));
        assert_eq!(waves.active.len(), 2);

        waves.push(560, 460, span(10..11, 4..5));
        assert_eq!(waves.stagger(5, false, false).rank, -1);
        assert_eq!(waves.stagger(7, false, false).started, 145);
        waves.clear(true); // 新会话不继承入场，旧会话退场仍用快照。
        assert_eq!(waves.stagger(7, false, false).rank, -1);
        assert_eq!(waves.stagger(7, false, true).started, 145);
        waves.push(600, 460, span(2..3, 0..1));
        waves.clear(false); // 滚动或减少动画立即完成当前波；不复活旧读入。
        assert_eq!(waves.stagger(2, false, false).rank, -1);
        assert_eq!(waves.stagger(7, false, true).started, 145);
    }
}
