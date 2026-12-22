//! One cancellable read lane per selected conversation. The UI owns the rendered
//! snapshot; the stream owns the tab cache and the arrival clock.
mod schedule;

use std::collections::HashMap;

use dioxus::prelude::*;
use gloo_timers::future::TimeoutFuture;
use schedule::Schedule;

use crate::helpers::files::parse_file_refs;
use crate::models::*;
use crate::net::api;
use saturn_app_client::dom::{add_listener, document};

#[derive(Clone, Copy)]
pub struct Repair {
    user: Signal<CurrentUserState>,
    schedule: Signal<Schedule>,
}

#[derive(Clone, PartialEq)]
struct Scope {
    canvas: &'static str,
    viewer: String,
    agent: String,
    generation: u64,
    epoch: HistoryEpoch,
}

pub enum Update {
    Live(Vec<HistoryEntry>, HistorySnapshot),
    Synced(HistoryMode, HistorySnapshot, Vec<HistoryEntry>),
    Failed(HistorySyncError),
}

/// Rows to scan for file refs: the whole window when rebuilding the index.
fn file_index_rows<'a>(
    mode: HistoryMode,
    rebuild_files: bool,
    window: &'a [HistoryEntry],
    response: &'a [HistoryEntry],
) -> &'a [HistoryEntry] {
    if rebuild_files {
        window
    } else if mode != HistoryMode::Same {
        response
    } else {
        &[]
    }
}

fn visible() -> bool {
    document().is_some_and(|d| !d.hidden())
}

pub fn use_history_repair() -> Repair {
    let mut schedule = use_signal(Schedule::default);
    let repair = Repair {
        user: use_context(),
        schedule,
    };
    use_hook(move || {
        let mut handles = Vec::new();
        if let Some(window) = web_sys::window() {
            for event in ["focus", "pageshow"] {
                handles.push(add_listener(&window, event, move |_| {
                    schedule.write().visibility(history_now_ms(), visible());
                }));
            }
            if let Some(doc) = window.document() {
                for event in ["visibilitychange", "resume"] {
                    handles.push(add_listener(&doc, event, move |_| {
                        schedule.write().visibility(history_now_ms(), visible());
                    }));
                }
            }
        }
        std::rc::Rc::new(handles)
    });
    repair
}

impl Repair {
    pub fn trigger(mut self) {
        self.schedule.write().trigger(history_now_ms());
    }
    pub fn retry(mut self) {
        self.schedule.write().retry(history_now_ms());
    }
    pub fn older(mut self) {
        self.schedule.write().older(history_now_ms());
    }

    pub fn bind(
        self,
        selected: impl Fn() -> (String, u64) + 'static,
        snapshot: impl Readable<Target = HistorySnapshot> + Clone + 'static,
        update: impl FnMut(Update) + Clone + 'static,
        receipt_ids: impl Fn(f64) -> Vec<String> + Clone + 'static,
        apply: impl Fn(&HashMap<String, ReceiptStatus>, f64) -> Option<u32> + Clone + 'static,
    ) {
        let mut schedule = self.schedule;
        let mut stream = use_context::<Signal<HistoryStreamState>>();
        let batch = use_context::<Signal<SimState>>();
        let mut files = use_context::<Signal<FilesState>>();
        let scope = use_memo(move || {
            let (agent, generation) = selected();
            if agent.is_empty() || agent.starts_with("local-") {
                return None;
            }
            Some(Scope {
                viewer: self.user.read().user.as_ref()?.id.clone(),
                canvas: saturn_app_client::canvas::prefix(),
                epoch: stream.read().epoch(&agent),
                agent,
                generation,
            })
        });
        let mut active = use_signal(|| None);
        use_effect(move || {
            let next = scope();
            schedule
                .write()
                .reset(history_now_ms(), next.is_some() && visible());
            active.set(next);
        });
        let decode = use_memo(move || stream.read().decode_revision);
        use_effect(move || {
            if decode() != 0 {
                self.trigger();
            }
        });
        let live = snapshot.clone();
        let mut publish = update.clone();
        use_effect(move || {
            let Some(key) = scope() else { return };
            let id = &key.agent;
            if stream.read().has_pending(id) {
                let mut window = live.peek().clone();
                let fresh = stream.write().drain_live(id, &mut window);
                schedule
                    .write()
                    .arrival(history_now_ms(), window.conflict());
                publish(Update::Live(fresh, window));
            }
        });
        let alarm = use_memo(move || {
            let clock = schedule.read();
            (active(), clock.deadline(), clock.flight)
        });
        let mut task = use_signal(|| None::<dioxus::dioxus_core::Task>);
        use_effect(move || {
            let (key, deadline, flight) = alarm();
            if let Some(old) = task.write().take() {
                old.cancel();
            }
            let Some(key) = key else {
                return;
            };
            let snapshot = snapshot.clone();
            let mut update = update.clone();
            let receipt_ids = receipt_ids.clone();
            let apply = apply.clone();
            task.set(Some(spawn(async move {
                let current =
                    || scope.read().as_ref() == Some(&key) && schedule.peek().flight == flight;
                if let Some(at) = deadline {
                    while at > history_now_ms() {
                        TimeoutFuture::new(at.saturating_sub(history_now_ms()).min(30_000) as u32)
                            .await;
                    }
                    if current() {
                        if visible() {
                            schedule.write().dispatch(history_now_ms());
                        } else {
                            schedule.write().visibility(history_now_ms(), false);
                        }
                    }
                    return;
                }
                let Some(flight) = flight else { return };
                if !current() {
                    return;
                }
                let id = &key.agent;
                let dispatched = history_now_ms() as f64;
                let ids = receipt_ids(dispatched);
                let request = {
                    let window = snapshot.peek();
                    let checkpoint = window.checkpoint();
                    HistorySyncRequest {
                        before_seq: if flight.older && checkpoint.is_some() {
                            window.older_cursor()
                        } else {
                            None
                        },
                        checkpoint,
                        receipt_ids: ids,
                        limit: batch.peek().params.history_batch_size.clamp(10, 50),
                    }
                };
                let mark = stream.peek().arrival_mark(id);
                let response = api::sync_history(id, &key.viewer, request).await;
                if !current() {
                    return;
                }
                let now = history_now_ms();
                match response {
                    Ok(response) => {
                        if response.mode == HistoryMode::Same
                            && !stream.peek().has_pending(id)
                            && !snapshot.peek().has_overlay()
                            && !schedule.peek().recovering()
                        {
                            if stream.peek().cache.peek(id).is_none() {
                                stream.write().cache.admit(id, &snapshot.peek(), now);
                            }
                            let delay = apply(&response.receipts, dispatched);
                            schedule.write().success(now, false, delay);
                            return;
                        }
                        let mut window = snapshot.peek().clone();
                        // A response can win the race with the live effect. Keep the
                        // drained SSE evidence for legacy optimistic reconciliation.
                        let live = if stream.peek().has_pending(id) {
                            stream.write().drain_live(id, &mut window)
                        } else {
                            vec![]
                        };
                        let rebuild_files = response.mode == HistoryMode::Replace
                            || (response.mode != HistoryMode::Older && window.has_overlay());
                        window.commit(&response, mark);
                        let leftovers = response.mode != HistoryMode::Older && window.needs_check();
                        if response.mode != HistoryMode::Same
                            || stream.peek().cache.peek(id) != Some(&window)
                        {
                            stream.write().cache.admit(id, &window, now);
                        }
                        let rows = file_index_rows(
                            response.mode,
                            rebuild_files,
                            &window.entries,
                            &response.rows,
                        );
                        let refs: Vec<_> = rows
                            .iter()
                            .flat_map(|row| parse_file_refs(row, id))
                            .collect();
                        // Skip the FilesState write when there is nothing to purge or insert.
                        if rebuild_files || !refs.is_empty() {
                            let mut index = files.write();
                            if rebuild_files {
                                index.files.retain(|file| file.agent_id != *id);
                            }
                            for file in refs {
                                index.insert_unique(file);
                            }
                        }
                        update(Update::Synced(response.mode, window, live));
                        let delay = apply(&response.receipts, dispatched);
                        schedule.write().success(now, leftovers, delay);
                    }
                    Err(error) => {
                        schedule.write().failure(now, error, js_sys::Math::random());
                        update(Update::Failed(error));
                        if error == HistorySyncError::Denied {
                            api::history_sync_denied(self.user);
                        }
                    }
                }
            })));
        });
    }
}

#[cfg(all(test, feature = "ui-production"))]
impl Repair {
    pub(crate) fn fixture(user: Signal<CurrentUserState>) -> Self {
        Self {
            user,
            schedule: use_signal(Schedule::default),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_index_rescans_window_on_rebuild_and_skips_same() {
        let window = [1, 2].map(|seq| HistoryEntry::test_row(seq, "user", "user"));
        let response = [HistoryEntry::test_row(3, "user", "user")];
        for (mode, rebuild, expected) in [
            (HistoryMode::Same, false, &[][..]),
            (HistoryMode::Same, true, &[1, 2][..]),
            (HistoryMode::Replace, true, &[1, 2][..]),
            (HistoryMode::Append, false, &[3][..]),
            (HistoryMode::Older, false, &[3][..]),
        ] {
            let rows = file_index_rows(mode, rebuild, &window, &response);
            let seqs: Vec<_> = rows.iter().filter_map(|row| row.seq).collect();
            assert_eq!(seqs, expected, "{mode:?} rebuild={rebuild}");
        }
    }
}
