//! Epoch-scoped, range-coalesced REST + existing SSE buffers, projected to controlled views.
use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::actions::Actions;
use super::echo::{Echo, Evidence};
use super::flow::{ReadIdentity, Session};

use super::queue::QueueLedger;
use super::timeline::Timed;
use crate::helpers::files::parse_file_refs;
use crate::helpers::history_repair::{use_history_repair, Repair, Update};
use crate::models::{
    history_now_ms, FilesState, HistoryEpoch, HistorySnapshot, HistoryStreamState, InboxMessage,
    InboxStreamState, SimState, StreamingState,
};
use crate::models::{HistoryMode, HistorySyncError};
use crate::net::api;

mod inbox;
mod transcript;

use inbox::{project_accepted, project_inbox};
#[cfg(test)]
pub(super) use transcript::entries_with_stream;
use transcript::{append_live_entries, entries_from_canonical, project_history, Canonical};

#[derive(Default)]
pub(super) struct View {
    pub id: String,
    pub epoch: Option<HistoryEpoch>,
    pub generation: u64,
    pub snapshot: HistorySnapshot,
    pub inbox: Vec<InboxMessage>,
    pub loading: bool,
    pub older: bool,
    pub older_failed: bool,
    pub repair_failed: bool,
    pub error: Option<String>,
    pub inbox_error: Option<String>,
    pub following: HashMap<String, bool>,
    pub unseen: usize,
    pub loaded: bool,
    pub inbox_loaded: bool,
    pub removing: HashSet<String>,
    session: Option<Session>,
    queue_ledgers: HashMap<String, QueueLedger>,
}

impl View {
    pub fn follow_latest(&mut self) {
        let id = self.id.clone();
        self.following.insert(id, true);
        self.unseen = 0;
    }

    fn reconnecting(&self, id: &str, session: &Session, epoch: HistoryEpoch) -> bool {
        self.id == id
            && self.session.as_ref() == Some(session)
            && self
                .epoch
                .is_some_and(|old| old.session != epoch.session && old.revision == epoch.revision)
    }

    fn on_reconnect(
        &mut self,
        id: &str,
        session: &Session,
        epoch: HistoryEpoch,
    ) -> Option<HistorySnapshot> {
        if !self.reconnecting(id, session, epoch) || !self.loaded || self.snapshot.sync.is_none() {
            return None;
        }
        let mut window = std::mem::take(&mut self.snapshot);
        let before = window.entries.len();
        window.retire();
        self.unseen = self.unseen.saturating_sub(before - window.entries.len());
        Some(window)
    }

    fn open(
        &mut self,
        id: String,
        epoch: HistoryEpoch,
        session: Session,
        cached: Option<HistorySnapshot>,
    ) {
        if self.session.as_ref() != Some(&session) {
            self.queue_ledgers.clear();
            self.following.clear();
        }
        let reconnect = self.reconnecting(&id, &session, epoch)
            && cached
                .as_ref()
                .is_some_and(|snapshot| snapshot.sync.is_some());
        *self = Self {
            unseen: if reconnect { self.unseen } else { 0 },
            generation: self.generation.wrapping_add(1),
            loading: !id.is_empty() && cached.is_none(),
            loaded: cached.is_some(),
            snapshot: cached.unwrap_or_default(),
            id,
            epoch: Some(epoch),
            session: Some(session),
            following: std::mem::take(&mut self.following),
            queue_ledgers: std::mem::take(&mut self.queue_ledgers),
            ..Self::default()
        };
    }

    fn install(&mut self, next: HistorySnapshot, mode: Option<HistoryMode>) {
        if self.loaded
            && !self.following.get(&self.id).copied().unwrap_or(true)
            && mode != Some(HistoryMode::Older)
        {
            let previous = &self.snapshot.entries;
            let head = self.snapshot.checkpoint().map_or(0, |c| c.seq);
            self.unseen += next
                .entries
                .iter()
                .filter_map(|row| row.seq)
                .filter(|seq| {
                    *seq > head
                        && previous
                            .binary_search_by_key(&Some(*seq), |row| row.seq)
                            .is_err()
                })
                .count();
        }
        if mode.is_some() && mode != Some(HistoryMode::Older) {
            self.repair_failed = false;
        }
        self.snapshot = next;
        self.loaded = true;
        self.loading = false;
        self.error = None;
        if matches!(mode, Some(HistoryMode::Older | HistoryMode::Replace)) {
            self.older = false;
            self.older_failed = false;
        }
    }

    fn frontier(&self) -> f64 {
        if self.loaded && self.snapshot.all_loaded {
            return f64::NEG_INFINITY;
        }
        self.snapshot
            .entries
            .first()
            .map_or(f64::INFINITY, |row| row.created_at * 1000.0)
    }

    fn older_cursor(&self) -> Option<OlderCursor> {
        self.epoch.map(|epoch| OlderCursor {
            session: epoch.session,
            revision: epoch.revision,
            generation: self.generation,
            before_seq: self.snapshot.before_seq(),
            offset: self.snapshot.offset,
        })
    }
}

#[derive(Clone)]
pub(super) struct History {
    pub view: Signal<View>,
    pub sync: Repair,
    pub handoff: Signal<super::handoff::Handoff>,
    batch: Signal<SimState>,
    pub stream: Signal<HistoryStreamState>,
    pub inbox_stream: Signal<InboxStreamState>,
    pub retry: Signal<u64>,
    pub requests: api::HistoryRequests,
    pub files: Signal<FilesState>,
    pub actions: Actions,
    identity: Memo<(String, String, String)>,
    selected: Memo<String>,
    canonical_inputs: Memo<CanonicalInputs>,
    canonical: Memo<Canonical>,
    live: Memo<SelectedStream>,
}

#[derive(Clone, PartialEq)]
struct SelectedStream {
    reasoning: Option<String>,
    live: bool,
    sequence: Option<i64>,
    connected: bool,
}

#[derive(Clone, PartialEq)]
struct CanonicalInputs {
    identity: (String, String, String),
    rows: Vec<crate::models::HistoryEntry>,
}

impl CanonicalInputs {
    fn project(&self) -> Canonical {
        crate::render_health::desktop::history(self.rows.len());
        project_history(
            &self.rows,
            &self.identity.0,
            &self.identity.1,
            &self.identity.2,
        )
    }
}

fn use_canonical_inputs(
    view: Signal<View>,
    identity: Memo<(String, String, String)>,
) -> Memo<CanonicalInputs> {
    use_memo(move || CanonicalInputs {
        identity: identity(),
        rows: view.read().snapshot.entries.clone(),
    })
}

fn use_selected_stream(
    identity: Memo<(String, String, String)>,
    streaming: Signal<StreamingState>,
    stream: Signal<HistoryStreamState>,
) -> Memo<SelectedStream> {
    use_memo(move || {
        let agent = identity.read().0.clone();
        let id = &agent;
        let streams = streaming.read();
        let history = stream.read();
        SelectedStream {
            reasoning: streams.reasoning.get(id).cloned(),
            live: streams.streams.contains_key(id),
            sequence: history.assistant_sequence.get(id).copied(),
            connected: history.connected,
        }
    })
}

fn use_stream_preview(
    visible_stream: Signal<Option<String>>,
    live: Memo<SelectedStream>,
    identity: Memo<(String, String, String)>,
    handoff: Signal<super::handoff::Handoff>,
) -> Memo<(bool, Option<i64>)> {
    use_memo(move || {
        let present = visible_stream
            .read()
            .as_ref()
            .is_some_and(|text| !text.is_empty());
        let replacement = if present {
            let agent = identity.read().0.clone();
            let sequence = live.read().sequence;
            sequence.and_then(|sequence| handoff.read().replacement_for(&agent, sequence))
        } else {
            None
        };
        (present, replacement)
    })
}

// Inbox management authority matches the existing API and legacy per-item Delete.
fn deletable(message: &InboxMessage) -> bool {
    !message.processed
}

impl History {
    pub fn queued_delete_warning(&self, id: &str) -> Option<String> {
        let view = self.view.peek();
        let message = view
            .inbox
            .iter()
            .find(|message| message.id == id && deletable(message))?;
        if message.msg_type == crate::models::MessageType::CallbackRequest {
            Some("Delete this queued callback request? Its callback will fail, the asker will be notified, and any ephemeral respondent fork may be terminated. This affects only this item, not the rest of the queue.".into())
        } else if message
            .sender
            .as_ref()
            .is_some_and(|sender| sender.kind == "user")
        {
            Some("Delete this queued message from another person? It will not be processed. This affects only this item, not the rest of the queue.".into())
        } else {
            Some("Delete this queued message? It will not be processed. This affects only this item, not the rest of the queue.".into())
        }
    }
    pub fn queued_delete_current(&self, id: &str, epoch: HistoryEpoch, generation: u64) -> bool {
        let view = self.view.peek();
        self.actions.live()
            && self.actions.send_capable(&view.id)
            && self.current(&view.id, epoch, generation)
            && view
                .inbox
                .iter()
                .any(|message| message.id == id && deletable(message))
            && self
                .inbox_stream
                .peek()
                .processed_ids
                .get(&view.id)
                .is_none_or(|ids| !ids.iter().any(|held| held == id))
            && self
                .inbox_stream
                .peek()
                .removed_ids
                .get(&view.id)
                .is_none_or(|ids| !ids.iter().any(|held| held == id))
    }
    fn current(&self, id: &str, epoch: HistoryEpoch, generation: u64) -> bool {
        let (Ok(ui), Ok(stream), Ok(view)) = (
            self.actions.ui.try_peek(),
            self.stream.try_peek(),
            self.view.try_peek(),
        ) else {
            return false;
        };
        let current_epoch = stream.epoch(id);
        ReadIdentity {
            agent: id.to_owned(),
            session: epoch.session,
            revision: epoch.revision,
            generation,
        }
        .current(
            &ReadIdentity {
                agent: view.id.clone(),
                session: current_epoch.session,
                revision: current_epoch.revision,
                generation: view.generation,
            },
            ui.selected_node.as_deref(),
        )
    }

    fn publish(&mut self, update: Update) {
        let (mode, next) = match update {
            Update::Failed(error) => {
                let mut view = self.view.write();
                if view.older {
                    view.older_failed = true;
                    view.older = false;
                } else if view.loaded {
                    view.repair_failed = true;
                }
                if error == HistorySyncError::Denied {
                    *view = View::default();
                } else if !view.loaded {
                    view.loading = false;
                    view.error = Some("Could not load conversation history.".into());
                }
                return;
            }
            Update::Live(_, next) => (None, next),
            Update::Synced(mode, next, _) => (Some(mode), next),
        };
        {
            let view = self.view.peek();
            if next == view.snapshot
                && view.loaded
                && !view.older
                && !view.older_failed
                && !view.repair_failed
                && view.error.is_none()
            {
                return;
            }
        }
        let mut view = self.view.write();
        view.install(next, mode);
    }

    pub fn older(mut self) {
        let (id, epoch, generation, before_seq, offset) = {
            let view = self.view.peek();
            if view.loading || view.older || !view.loaded || view.snapshot.all_loaded {
                return;
            }
            let Some(epoch) = view.epoch else {
                return;
            };
            (
                view.id.clone(),
                epoch,
                view.generation,
                view.snapshot.before_seq(),
                view.snapshot.offset,
            )
        };
        let limit = self.batch.peek().params.history_batch_size.clamp(10, 50);
        crate::render_health::desktop::page();
        if self.view.peek().older_failed && self.sync.enabled() {
            self.sync.retry();
        }
        self.view.write().older_failed = false;
        self.view.write().older = true;
        if self.sync.enabled() {
            self.sync.older();
            return;
        }
        spawn(async move {
            let result = self
                .requests
                .load(api::HistoryRequest {
                    agent_id: id.clone(),
                    epoch,
                    limit,
                    offset,
                    before_seq,
                })
                .await;
            if !self.current(&id, epoch, generation) {
                return;
            }
            self.view.write().older = false;
            match result {
                Ok(batch) => {
                    for row in &batch {
                        for file in parse_file_refs(row, &id) {
                            self.files.write().insert_unique(file);
                        }
                    }
                    let mut view = self.view.write();
                    view.snapshot.prepend_older(batch, limit, offset);
                    self.stream
                        .write()
                        .cache
                        .admit(&id, &view.snapshot, history_now_ms());
                }
                Err(_) => self.view.write().older_failed = true,
            }
        });
    }

    fn delete_current(
        &self,
        session: &Session,
        agent: &str,
        id: &str,
        epoch: HistoryEpoch,
        generation: u64,
    ) -> bool {
        self.actions.session_current(session)
            && self.actions.live()
            && self.actions.send_capable(agent)
            && self.stream.try_peek().is_ok_and(|stream| stream.connected)
            && self.current(agent, epoch, generation)
            && self.view.try_peek().is_ok_and(|view| {
                view.removing.contains(id)
                    && view
                        .inbox
                        .iter()
                        .any(|message| message.id == id && deletable(message))
            })
            && self.inbox_stream.try_peek().is_ok_and(|stream| {
                stream
                    .processed_ids
                    .get(agent)
                    .is_none_or(|ids| ids.iter().all(|held| held != id))
                    && stream
                        .removed_ids
                        .get(agent)
                        .is_none_or(|ids| ids.iter().all(|held| held != id))
            })
    }

    pub fn remove_queued(mut self, id: String) {
        if !self
            .actions
            .session_current(&self.actions.flow.peek().session)
        {
            return;
        }
        let (agent, epoch, generation) = {
            let view = self.view.peek();
            let Some(epoch) = view.epoch else {
                return;
            };
            if view.removing.contains(&id)
                || !self.queued_delete_current(&id, epoch, view.generation)
            {
                return;
            }
            (view.id.clone(), epoch, view.generation)
        };
        self.view.write().removing.insert(id.clone());
        let session = self.actions.flow.peek().session.clone();
        spawn(async move {
            let Some(result) = super::dispatch::if_current(
                || self.delete_current(&session, &agent, &id, epoch, generation),
                || api::delete_message(&agent, &id),
            )
            .await
            else {
                if !self.actions.session_current(&session)
                    || !self.current(&agent, epoch, generation)
                {
                    return;
                }
                if let Ok(mut view) = self.view.try_write() {
                    view.removing.remove(&id);
                }
                return;
            };
            if !self.actions.session_current(&session)
                || !self.actions.live()
                || !self.current(&agent, epoch, generation)
                || self.inbox_stream.try_peek().is_err()
            {
                return;
            }
            self.view.write().removing.remove(&id);
            match result {
                Ok(()) => {
                    self.inbox_stream.write().push_removed(agent.clone(), id.clone());
                    fold_inbox(&mut self.view.write(), &agent, self.inbox_stream, self.actions, Vec::new());
                },
                Err(_) => self.view.write().inbox_error = Some("Could not remove queued message. It may already be processing; refresh history.".into()),
            }
        });
    }
}

// Resolve upstream memos without subscribing the caller to their changes.
fn use_refresh_context() -> dioxus::dioxus_core::ReactiveContext {
    use_hook(|| {
        dioxus::dioxus_core::ReactiveContext::new_with_callback(
            || {},
            dioxus::dioxus_core::current_scope_id(),
            std::panic::Location::caller(),
        )
    })
}

pub(super) fn use_history(actions: Actions) -> History {
    let mut view = use_signal(View::default);
    let sync = use_history_repair();
    let mut handoff = use_signal(super::handoff::Handoff::default);
    let streaming = use_context::<Signal<StreamingState>>();
    let mut stream = use_context::<Signal<HistoryStreamState>>();
    let inbox_stream = use_context::<Signal<InboxStreamState>>();
    let retry = use_signal(|| 0);
    let requests = use_context::<api::HistoryRequests>();
    let files = use_context::<Signal<FilesState>>();
    let batch = use_context::<Signal<SimState>>();
    let selected = use_memo(move || actions.ui.read().selected_node.clone().unwrap_or_default());
    let request_key = use_memo(move || {
        let id = selected();
        let stream = stream.read();
        (
            stream.epoch(&id),
            stream.connected,
            id,
            (*retry.read(), sync.enabled()),
            actions.flow.read().session.clone(),
        )
    });
    let key = request_key();
    let mut active = use_signal(|| None);
    if active.peek().as_ref() != Some(&key) {
        active.set(Some(key.clone()));
        let (epoch, online, id, (_, enabled), session) = key;
        // A hit includes SSE appends and indexed files. Publish it before
        // projecting the selected conversation, not after a loading render.
        let cached = if (online || enabled)
            && !id.is_empty()
            && !id.starts_with("local-")
            && actions.session_current(&session)
        {
            let mut stream = stream.write();
            stream.sync_user(session.user.as_deref());
            stream
                .cache
                .get(&id, history_now_ms())
                .filter(|window| window.sync.is_some() == enabled)
                .inspect(|_| {
                    stream.take(&id);
                    stream.take_lost_fresh(&id);
                })
                .or_else(|| {
                    if enabled {
                        view.write().on_reconnect(&id, &session, epoch)
                    } else {
                        None
                    }
                })
        } else {
            None
        };
        view.write().open(id, epoch, session, cached);
    }
    let identity = use_memo(move || {
        let id = view.read().id.clone();
        let name = actions
            .graph
            .read()
            .nodes
            .get(&id)
            .map(|node| node.title.clone())
            .unwrap_or_default();
        let me = actions
            .user
            .read()
            .user
            .as_ref()
            .map(|user| user.id.clone())
            .unwrap_or_default();
        (id, name, me)
    });
    let canonical_inputs = use_canonical_inputs(view, identity);
    let canonical = use_memo(move || canonical_inputs.read().project());
    let live = use_selected_stream(identity, streaming, stream);
    let agent_text = use_memo(move || streaming.read().streams.get(&identity.read().0).cloned());
    let mut history = History {
        view,
        sync,
        handoff,
        batch,
        stream,
        inbox_stream,
        retry,
        requests,
        files,
        actions,
        identity,
        selected,
        canonical_inputs,
        canonical,
        live,
    };
    let mut target = history.clone();
    let ids = history.clone();
    let receipts = history.clone();
    sync.bind(
        move || {
            let view = view.read();
            let session = actions.flow.read();
            let id = selected();
            if view.id == id
                && view.epoch == Some(stream.read().epoch(&id))
                && view.session.as_ref() == Some(&session.session)
                && actions.session_current(&session.session)
            {
                (id, view.generation)
            } else {
                (String::new(), 0)
            }
        },
        view.map(|view| &view.snapshot),
        move |update| target.publish(update),
        move |now| ids.receipt_ids(now),
        move |statuses, now| receipts.apply_receipts(statuses, now),
    );
    let initial = history.clone();
    use_resource(move || {
        let (epoch, online, id, (_, enabled), session) = active().unwrap();
        let generation = view.peek().generation;
        let mut initial = initial.clone();
        async move {
            if id.is_empty()
                || id.starts_with("local-")
                || !online
                || !initial.current(&id, epoch, generation)
            {
                return;
            }
            if !enabled && !initial.view.peek().loaded {
                let limit = batch.peek().params.history_batch_size.clamp(10, 50);
                let result = initial
                    .requests
                    .load(api::HistoryRequest {
                        agent_id: id.clone(),
                        epoch,
                        limit,
                        offset: 0,
                        before_seq: None,
                    })
                    .await
                    .map(|batch| HistorySnapshot::from_page(batch, limit));
                if !actions.session_current(&session) || !initial.current(&id, epoch, generation) {
                    return;
                }
                match result {
                    Ok(mut snapshot) => {
                        let buffered = initial.stream.write().take(&id);
                        initial.stream.write().take_lost_fresh(&id);
                        snapshot.merge_live(buffered);
                        for row in &snapshot.entries {
                            for file in parse_file_refs(row, &id) {
                                initial.files.write().insert_unique(file);
                            }
                        }
                        initial
                            .stream
                            .write()
                            .cache
                            .admit(&id, &snapshot, history_now_ms());
                        let mut view = initial.view.write();
                        view.snapshot = snapshot;
                        view.loaded = true;
                        view.loading = false;
                    }
                    Err(_) => {
                        let mut view = initial.view.write();
                        view.loading = false;
                        view.error = Some("Could not load conversation history.".into());
                    }
                }
            }
            let inbox = api::fetch_inbox(&id).await;
            if !actions.session_current(&session) || !initial.current(&id, epoch, generation) {
                return;
            }
            match inbox {
                Ok(inbox) => {
                    // SSE events that overtake REST are folded before publishing the queue.
                    // Session-scoped identity tombstones survive retries/selection switches.
                    let mut view = initial.view.write();
                    fold_inbox(&mut view, &id, initial.inbox_stream, actions, inbox);
                    view.inbox_loaded = true;
                }
                Err(_) => {
                    initial.view.write().inbox_loaded = true;
                    initial.view.write().inbox_error = Some(
                        "Queued messages could not be loaded. Refresh history to retry.".into(),
                    )
                }
            }
        }
    });
    let ready_key = use_memo(move || {
        let view = view.read();
        (
            view.id.clone(),
            view.epoch,
            view.loaded,
            view.inbox_loaded,
            view.generation,
        )
    });
    use_effect(move || {
        let (id, view_epoch, loaded, inbox_loaded, _) = ready_key();
        let epoch = history.stream.read().epoch(&id);
        let pending = history.stream.read().has_pending(&id);
        let inbox_pending = {
            let inbox = history.inbox_stream.read();
            inbox
                .new_messages
                .get(&id)
                .is_some_and(|rows| !rows.is_empty())
                || inbox
                    .processed_ids
                    .get(&id)
                    .is_some_and(|rows| !rows.is_empty())
                || inbox
                    .removed_ids
                    .get(&id)
                    .is_some_and(|rows| !rows.is_empty())
        };
        if (!loaded && !sync.enabled()) || view_epoch != Some(epoch) {
            return;
        }
        if pending && !sync.enabled() {
            let buffered = history
                .stream
                .write()
                .take_candidates(&id, &history.view.peek().snapshot.entries);
            let fresh = history.view.write().snapshot.merge_live(buffered);
            if !fresh.is_empty() {
                let following = history
                    .view
                    .peek()
                    .following
                    .get(&id)
                    .copied()
                    .unwrap_or(true);
                if !following {
                    history.view.write().unseen += fresh.len();
                }
                for row in fresh {
                    for file in parse_file_refs(&row, &id) {
                        history.files.write().insert_unique(file);
                    }
                }
            }
        }
        if inbox_pending && inbox_loaded {
            fold_inbox(
                &mut history.view.write(),
                &id,
                history.inbox_stream,
                actions,
                Vec::new(),
            );
        }
    });
    let receipt_view = history.view;
    receipts::use_receipts(history.clone());
    let mut accepted = actions.accepted;
    use_effect(move || {
        let view = receipt_view.read();
        let revision = stream.read().rewind_revision(&view.id);
        let ledger = view.queue_ledgers.get(&view.id);
        let user = view
            .session
            .as_ref()
            .and_then(|session| session.user.as_deref())
            .unwrap_or_default();
        let retired = |message: &InboxMessage| {
            ledger.is_some_and(|ledger| ledger.hidden(&message.id))
                || view
                    .snapshot
                    .entries
                    .iter()
                    .any(|row| receipts::canonical(row, message, user))
        };
        if accepted.read().needs_retire(&view.id, revision, retired) {
            accepted.write().retire(&view.id, revision, retired);
        }
    });
    let mut echoes = actions.echoes;
    use_effect(move || {
        let view = receipt_view.read();
        let stream = stream.read();
        let revision = stream.rewind_revision(&view.id);
        let stale = echoes
            .read()
            .stale(|agent, rewind| stream.rewind_revision(agent) != rewind);
        let Some(session) = &view.session else { return };
        if !actions.session_current(session) {
            return;
        }
        let updated: Vec<_> = echoes
            .read()
            .for_agent(&view.id)
            .filter(|(_, echo)| &echo.session == session)
            .filter_map(|(serial, echo)| {
                let next = echo_evidence(&view, echo, revision)?;
                echo.needs_observation(&next).then_some((serial, next))
            })
            .collect();
        if !updated.is_empty() || !stale.is_empty() {
            let mut echoes = echoes.write();
            for serial in stale {
                echoes.remove(serial);
            }
            for (serial, evidence) in updated {
                if let Some(revision) = echoes.observe(serial, evidence) {
                    if !actions.flow.peek().busy(&view.id) {
                        actions.clear_owned_draft(&view.id, revision);
                    }
                }
            }
        }
    });
    let handoff_history = history.clone();
    let refresh = use_refresh_context();
    use_effect(move || {
        let view = handoff_history.view.read();
        refresh.run_in(|| drop(handoff_history.identity.read()));
        let has_text = agent_text.read().is_some();
        let epoch = handoff_history.stream.read().epoch(&view.id);
        let selected = handoff_history.actions.ui.read().selected_node.clone();
        let identity = (has_text || view.loaded).then(|| ReadIdentity {
            agent: view.id.clone(),
            session: epoch.session,
            revision: epoch.revision,
            generation: view.generation,
        });
        let valid = selected.as_deref() == Some(view.id.as_str())
            && view.epoch == Some(epoch)
            && view.error.is_none()
            && handoff_history.stream.read().connected
            && handoff_history
                .actions
                .graph
                .read()
                .nodes
                .get(&view.id)
                .is_some_and(|node| {
                    !matches!(
                        node.status,
                        crate::models::AgentStatus::Errored
                            | crate::models::AgentStatus::Terminated
                    )
                });
        // Only a new canonical SSE append can close the live turn. Loading
        // older pages or the initial REST snapshot must not retire held text.
        let sequence = handoff_history
            .stream
            .read()
            .assistant_sequence
            .get(&view.id)
            .copied()
            .unwrap_or_default();
        let canonical_present = view
            .snapshot
            .entries
            .iter()
            .any(|row| row.seq == Some(sequence) && row.role.eq_ignore_ascii_case("assistant"));
        let mut next = handoff.peek().clone();
        let agent_text = agent_text.read();
        let expire = next.observe(
            if valid { identity } else { None },
            agent_text.as_deref(),
            sequence,
            canonical_present,
        );
        let live_text = agent_text.as_ref().is_some_and(|text| !text.is_empty());
        drop(agent_text);
        if live_text {
            next.hold_reasoning(handoff_history.live.read().reasoning.as_deref());
        }
        if *handoff.peek() != next {
            handoff.set(next);
        }
        if let Some(serial) = expire {
            spawn(async move {
                gloo_timers::future::TimeoutFuture::new(3000).await;
                if handoff.write().expire(serial) {
                    sync.trigger();
                }
            });
        }
    });
    // Keep the owner returned below; the effect owns only a clone.
    History {
        view,
        sync,
        handoff,
        batch,
        stream,
        inbox_stream,
        retry,
        requests: use_context::<api::HistoryRequests>(),
        files,
        actions,
        identity,
        selected,
        canonical_inputs,
        canonical,
        live,
    }
}

mod receipts;

fn fold_inbox(
    view: &mut View,
    id: &str,
    mut stream: Signal<InboxStreamState>,
    actions: Actions,
    mut incoming: Vec<InboxMessage>,
) {
    let user = view
        .session
        .as_ref()
        .and_then(|session| session.user.as_deref())
        .unwrap_or_default();
    let ledger = view.queue_ledgers.entry(id.to_owned()).or_default();
    let live = stream.write().take_new(id);
    if api::history_sync_enabled(&actions.user.peek()) {
        let accepted = actions.accepted.peek();
        let accepted = accepted.rows(id, actions.rewind_revision(id));
        let echoes = actions.echoes.peek();
        for row in incoming.iter().chain(&live) {
            if receipts::managed(row, user)
                && (!row.processed || ledger.receipt(&row.id).is_some())
                && receipts::matches_delivery(row, accepted, &echoes, id)
            {
                ledger.delivered(&row.id);
            }
        }
    }
    incoming.extend(live);
    let processed = stream.write().take_processed(id);
    let removed = stream.write().take_removed(id);
    for message in processed {
        ledger.process(message);
    }
    for message in removed {
        ledger.remove(message);
    }
    // Merge by server identity, never payload. A duplicate `new` event cannot
    // regress processed state, erase a typed sender, or resurrect a tombstone.
    for mut message in incoming {
        if let Some(held) = view.inbox.iter_mut().find(|held| held.id == message.id) {
            message.processed |= held.processed;
            if message.callback_id.is_none() {
                message.callback_id.clone_from(&held.callback_id);
            }
            if message.sender.is_none() {
                message.sender = held.sender.clone();
            }
            *held = message;
        } else {
            view.inbox.push(message);
        }
    }
    for message in &mut view.inbox {
        if message.processed {
            ledger.process(message.id.clone());
        }
        message.processed |= ledger.processed(&message.id);
    }
    view.inbox.retain(|message| ledger.accepts(&message.id));
}

pub(super) fn use_display(
    history: History,
    asks: super::asks::Asks,
    visible_stream: Signal<Option<String>>,
) -> (Memo<ConversationDisplay>, Memo<Option<OlderAsksDisplay>>) {
    let selected = history.selected;
    let view = history.view;
    let frontier = use_memo(move || view.read().frontier());
    let asked = use_memo(move || {
        asks.entries(&selected(), frontier())
            .into_iter()
            .map(|row| (row.at_ms, row.value))
            .collect::<Vec<_>>()
    });
    let live = history.live;
    let identity = history.identity;
    let handoff = history.handoff;
    let preview = use_stream_preview(visible_stream, live, identity, handoff);
    let canonical = history.canonical;
    // Dioxus refreshes a dirty memo on read, but clean descendants can still
    // contain the previous selection until their parents have been read.
    // Resolve parents first and release each guard before the next lazy read.
    // Refresh without widening subscriptions (e.g. live reasoning must not
    // rebuild the transcript). Memo::peek would skip recomputation entirely.
    let refresh = use_refresh_context();
    let prime_rows = move || {
        drop(selected.read());
        drop(identity.read());
        drop(history.canonical_inputs.read());
        drop(canonical.read());
        drop(frontier.read());
        drop(asked.read());
    };
    let pagination = use_memo(move || {
        refresh.run_in(prime_rows);
        let target = selected();
        let mut page = asks.pagination(&target, view.read().older_cursor()?, frontier())?;
        if let Some(at) = asks
            .asked
            .read()
            .pages
            .get(&target)
            .and_then(|p| p.oldest_ms)
        {
            let ask = transcript::boundary(
                asked.read().iter().map(|(time, row)| (*time, row)),
                at as f64,
            );
            page.boundary = canonical.read().boundary(ask, at as f64);
        }
        Some(page)
    });
    let prime_transcript = move || {
        prime_rows();
        drop(live.read());
        drop(preview.read());
    };
    let transcript = use_memo(move || {
        #[cfg(test)]
        selection_tests::TRANSCRIPTS.with(|count| count.set(count.get() + 1));
        refresh.run_in(prime_transcript);
        let preview = preview();
        let asks = asked()
            .into_iter()
            .map(|(at_ms, value)| Timed::millis(at_ms, value))
            .collect();
        entries_from_canonical(&canonical.read(), asks, preview)
    });
    let prime_display = move || {
        prime_transcript();
        drop(transcript.read());
    };
    // Run after typing resets on selection, even if display is still clean.
    refresh.run_in(|| {
        prime_display();
        drop(pagination.read());
    });
    // Only the streaming bubble subscribes to each typewriter tick. Presence
    // and replacement still invalidate the surrounding transcript.
    let display = use_memo(move || {
        // This memo can also run independently of the render above.
        refresh.run_in(prime_display);
        let (present, replacement) = preview();
        let text = if present {
            visible_stream.peek().clone()
        } else {
            None
        };
        // Only bridge the gap between stream_end and canonical insertion.
        // A new live reasoning attempt belongs *after* the previous held answer.
        let between_attempts = live.with(|s| s.connected && !s.live && s.reasoning.is_none());
        let held = if text.is_some() && between_attempts {
            let view = history.view.read();
            let inserted = replacement
                .is_some_and(|seq| view.snapshot.entries.iter().any(|row| row.seq == Some(seq)));
            view.epoch.filter(|_| !inserted).and_then(|epoch| {
                handoff
                    .read()
                    .reasoning_for(&ReadIdentity {
                        agent: view.id.clone(),
                        session: epoch.session,
                        revision: epoch.revision,
                        generation: view.generation,
                    })
                    .map(str::to_owned)
            })
        } else {
            None
        };
        display(&history, text, transcript(), held)
    });
    (display, pagination)
}

fn display(
    history: &History,
    visible_stream: Option<String>,
    mut entries: Vec<TranscriptEntry>,
    held: Option<String>,
) -> ConversationDisplay {
    let view = history.view.read();
    let (_, name, viewer) = (history.identity)();
    let me = viewer.as_str();
    let selected = (history.selected)();
    if view.id != selected {
        return ConversationDisplay {
            older_cursor: None,
            working: false,
            compacting: None,
            id: format!("production-history-{selected}"),
            agent_name: String::new(),
            viewer_id: viewer,
            entries: vec![],
            recorded_dates: Default::default(),
            queue: vec![],
            history: HistoryState::Loading,
            reconnecting: !history.live.read().connected,
            scroll: ScrollState::Following,
        };
    }
    let stream_snapshot = history.live.read();
    append_live_entries(
        &mut entries,
        &view.id,
        visible_stream.as_deref(),
        stream_snapshot.reasoning.as_deref().or(held.as_deref()),
        stream_snapshot.live || held.is_some(),
    );
    drop(stream_snapshot);
    let queue_session_current = view
        .session
        .as_ref()
        .is_some_and(|session| history.actions.session_current(session));
    let sync = api::history_sync_enabled(&history.actions.user.read());
    let mut queue = project_inbox(&view, me, queue_session_current, sync, &mut entries, |id| {
        history
            .actions
            .graph
            .read()
            .nodes
            .get(id)
            .map(|node| node.title.clone())
    });
    if queue_session_current {
        let revision = history.stream.read().rewind_revision(&view.id);
        if sync {
            receipts::project(history, &view, me, revision, &mut queue);
        } else {
            project_accepted(
                &view,
                me,
                history.actions.accepted.read().rows(&view.id, revision),
                &mut entries,
            );
            if let Some(session) = &view.session {
                for (_, echo) in history.actions.echoes.read().for_agent(&view.id) {
                    if &echo.session != session
                        || echo.rewind != revision
                        || echo
                            .reserved()
                            .is_some_and(|id| entries.iter().any(|entry| entry.id() == id))
                    {
                        continue;
                    }
                    let evidence = echo_evidence(&view, echo, revision);
                    if let Some(entry) = echo.entry(evidence.as_ref()) {
                        entries.push(entry);
                    }
                }
            }
        }
    }
    let recorded_dates = history.canonical.read().dates.clone();
    ConversationDisplay {
        older_cursor: view.older_cursor(),
        working: false,
        compacting: None,
        id: format!("production-history-{}", view.id),
        agent_name: name,
        viewer_id: viewer,
        entries,
        recorded_dates,
        queue,
        history: if let Some(error) = &view.error {
            HistoryState::Failed(error.clone())
        } else if view.loading || !view.loaded {
            HistoryState::Loading
        } else {
            HistoryState::Ready {
                has_older: !view.snapshot.all_loaded
                    && (!history.sync.enabled() || view.snapshot.older_cursor().is_some()),
                loading_older: view.older,
            }
        },
        reconnecting: !history.live.read().connected,
        scroll: if view.following.get(&view.id).copied().unwrap_or(true) {
            ScrollState::Following
        } else {
            ScrollState::Reading {
                unseen: view.unseen,
            }
        },
    }
}

fn echo_evidence(view: &View, echo: &Echo, revision: u64) -> Option<Evidence> {
    // A rewind suppresses the speculative row immediately, but is not delivery
    // evidence; an unrelated rewind must not clear a draft after a failed send.
    if echo.rewind != revision {
        return None;
    }
    let id = echo.reserved()?;
    if view
        .queue_ledgers
        .get(&view.id)
        .is_some_and(|ledger| !ledger.accepts(id))
    {
        return Some(Evidence::Removed);
    }
    if view
        .snapshot
        .entries
        .iter()
        .any(|row| echo.history_matches(row))
    {
        return Some(Evidence::History);
    }
    if view
        .inbox
        .iter()
        .any(|row| row.id == id && !echo.inbox_matches(row))
        || view
            .snapshot
            .entries
            .iter()
            .any(|row| row.message_id.as_deref() == Some(id))
    {
        return None;
    }
    let receipt = view
        .queue_ledgers
        .get(&view.id)
        .and_then(|ledger| ledger.receipt(id));
    use super::queue::Receipt;
    match receipt {
        Some(Receipt::Recorded) => return Some(Evidence::History),
        Some(Receipt::Dismissed) => return Some(Evidence::Removed),
        Some(Receipt::ProcessedOnly) => return Some(Evidence::ProcessedOnly),
        _ => {}
    }
    view.inbox
        .iter()
        .find(|row| echo.inbox_matches(row))
        .cloned()
        .map(Evidence::Inbox)
        .or_else(|| {
            matches!(receipt, Some(Receipt::Checking(_) | Receipt::Pending))
                .then_some(Evidence::Delivered)
        })
}

#[cfg(test)]
mod view_tests {
    use super::*;
    #[test]
    fn repair_counts_a_missing_append_but_not_a_confirmation_or_older_page() {
        let mut view = View::default();
        view.following.insert(String::new(), false);
        let page = |seqs: &[i64]| {
            HistorySnapshot::from_page(
                seqs.iter()
                    .map(|seq| {
                        serde_json::from_value(serde_json::json!({
                            "seq":seq,"role":"assistant","content":"same","created_at":7
                        }))
                        .unwrap()
                    })
                    .collect(),
                50,
            )
        };
        view.install(page(&[2]), Some(HistoryMode::Replace));
        view.install(page(&[2, 4]), None);
        assert_eq!(view.unseen, 1);
        view.install(page(&[2, 3, 4]), Some(HistoryMode::Append));
        assert_eq!(view.unseen, 2);
        view.install(page(&[1, 2, 3, 4]), Some(HistoryMode::Older));
        assert_eq!(view.unseen, 2);
    }

    #[test]
    fn reconnect_keeps_unseen_verified_rows_without_leaking_across_views() {
        let mut stream = HistoryStreamState::default();
        let mut view = View::default();
        let session = Session {
            user: Some("u".into()),
            revision: 1,
        };
        let mut snapshot = HistorySnapshot::default();
        snapshot.sync.get_or_insert_default();
        view.open(
            "a".into(),
            stream.epoch("a"),
            session.clone(),
            Some(snapshot),
        );
        view.unseen = 2;
        stream.set_connected(true);
        let epoch = stream.epoch("a");
        let cached = view.on_reconnect("a", &session, epoch);
        view.open("a".into(), epoch, session.clone(), cached);
        assert_eq!(view.unseen, 2);
        view.open("b".into(), stream.epoch("b"), session, None);
        assert_eq!(view.unseen, 0);
    }

    #[test]
    fn exact_pages_hold_earlier_asks_until_exhaustion() {
        let mut view = View::default();
        assert_eq!(view.frontier(), f64::INFINITY);
        let rows = serde_json::from_value(serde_json::json!([
            {"seq":2,"role":"user","content":"First","created_at":7},
            {"seq":3,"role":"user","content":"Clock adjustment","created_at":6}
        ]))
        .unwrap();
        view.snapshot = HistorySnapshot::from_page(rows, 2);
        view.loaded = true;
        assert_eq!(view.frontier(), 7000.0);
        view.snapshot.prepend_older(vec![], 2, 2);
        assert_eq!(view.frontier(), f64::NEG_INFINITY);
        view.snapshot = HistorySnapshot::from_page(vec![], 2);
        assert_eq!(view.frontier(), f64::NEG_INFINITY);
    }

    #[test]
    fn warm_switch_publishes_the_retained_page_without_reusing_old_request_state() {
        let mut view = View::default();
        let mut stream = HistoryStreamState::default();
        stream.sync_user(Some("u"));
        stream.set_connected(true);
        let session = Session {
            user: Some("u".into()),
            revision: 1,
        };
        let page = HistorySnapshot::from_page(vec![], 50);
        stream.cache.admit("a", &page, 0);
        view.open(
            "a".into(),
            stream.epoch("a"),
            session.clone(),
            stream.cache.get("a", 1),
        );
        let generation = view.generation;
        view.open(
            "b".into(),
            stream.epoch("b"),
            session.clone(),
            stream.cache.get("b", 2),
        );
        assert!(view.loading && !view.loaded);
        view.error = Some("failed B".into());
        view.inbox_loaded = true;
        view.open(
            "a".into(),
            stream.epoch("a"),
            session.clone(),
            stream.cache.get("a", 3),
        );
        assert!(view.loaded && !view.loading && !view.inbox_loaded);
        assert_eq!(view.snapshot, page);
        assert!(view.error.is_none());
        assert_ne!(view.generation, generation);
        stream.invalidate("a");
        view.open(
            "a".into(),
            stream.epoch("a"),
            session,
            stream.cache.get("a", 4),
        );
        assert!(view.loading && !view.loaded);
    }

    #[test]
    fn management_deletes_all_actual_unprocessed_senders_and_unknown_metadata_but_not_claimed() {
        let make = |sender, kind, callback| {
            serde_json::from_value::<InboxMessage>(serde_json::json!({
                "id":"canonical-id", "sender":{"kind":sender,"id":"other"}, "msg_type":kind,
                "urgency":"normal", "payload":"identical payload", "processed":false,
                "created_at":1, "callback_id":callback,
            }))
            .unwrap()
        };
        let agent = make("agent", "standard", serde_json::Value::Null);
        let callback = make("agent", "callback_request", serde_json::json!("cb"));
        let unknown = InboxMessage {
            sender: None,
            from_agent: None,
            ..agent.clone()
        };
        assert!(deletable(&unknown));
        assert!(deletable(&agent));
        assert!(deletable(&callback));
        assert!(deletable(&make(
            "user",
            "standard",
            serde_json::Value::Null
        )));
        assert!(!deletable(&InboxMessage {
            processed: true,
            ..callback
        }));
        assert!(deletable(&make(
            "system",
            "system",
            serde_json::Value::Null
        )));
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;
    use crate::models::HistoryEntry;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::{Cell, RefCell};

    #[derive(Clone, Copy)]
    struct Inputs {
        view: Signal<View>,
        identity: Signal<(String, String, String)>,
        streaming: Signal<StreamingState>,
        stream: Signal<HistoryStreamState>,
        visible: Signal<Option<String>>,
        draft: Signal<String>,
    }
    thread_local! {
        static INPUTS: RefCell<Option<Inputs>> = const { RefCell::new(None) };
        static COUNTS: Cell<(usize, usize, usize)> = const { Cell::new((0, 0, 0)) };
        static OUTPUT: RefCell<(Vec<TranscriptEntry>, Option<SelectedStream>)> = const { RefCell::new((Vec::new(), None)) };
    }

    fn root() -> Element {
        let view = use_signal(|| View {
            id: "a".into(),
            snapshot: HistorySnapshot {
                entries: vec![
                    HistoryEntry {
                        integration_ids: Vec::new(),
                        origin: None,
                        msg_type: None,
                        message_id: None,
                        seq: Some(1),
                        role: "assistant".into(),
                        content: serde_json::json!("history"),
                        created_at: 1.0,
                        from: None,
                    },
                    HistoryEntry {
                        integration_ids: Vec::new(),
                        origin: Some(crate::models::HistoryOrigin::User),
                        msg_type: Some(crate::models::HistorySourceType::Standard),
                        message_id: Some("own-message".into()),
                        seq: Some(2),
                        role: "user".into(),
                        content: serde_json::json!("own question"),
                        created_at: 2.0,
                        from: Some("user:u:Original".into()),
                    },
                ],
                ..Default::default()
            },
            ..Default::default()
        });
        let identity = use_signal(|| ("a".into(), "A".into(), "u".into()));
        let streaming = use_signal(StreamingState::default);
        let stream = use_signal(HistoryStreamState::default);
        let visible = use_signal(|| None);
        let draft = use_signal(String::new);
        let handoff = use_signal(super::super::handoff::Handoff::default);
        INPUTS.with(|slot| {
            *slot.borrow_mut() = Some(Inputs {
                view,
                identity,
                streaming,
                stream,
                visible,
                draft,
            })
        });
        let identity = use_memo(move || identity.read().clone());
        let inputs = use_canonical_inputs(view, identity);
        let canonical = use_memo(move || {
            COUNTS.with(|count| {
                let (a, b, c) = count.get();
                count.set((a + 1, b, c));
            });
            inputs.read().project()
        });
        let live = use_selected_stream(identity, streaming, stream);
        let selected = use_memo(move || {
            COUNTS.with(|count| {
                let (a, b, c) = count.get();
                count.set((a, b, c + 1));
            });
            live()
        });
        let preview = use_stream_preview(visible, live, identity, handoff);
        let transcript = use_memo(move || {
            COUNTS.with(|count| {
                let (a, b, c) = count.get();
                count.set((a, b + 1, c));
            });
            let preview = preview();
            entries_from_canonical(&canonical.read(), vec![], preview)
        });
        OUTPUT.with(|output| *output.borrow_mut() = (transcript(), Some(selected())));
        let _ = visible();
        let _ = draft();
        rsx! {}
    }

    #[test]
    fn draft_typewriter_and_foreign_streams_skip_history_projection() {
        COUNTS.with(|count| count.set((0, 0, 0)));
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        OUTPUT.with(|output| {
            assert!(output.borrow().0.iter().any(|entry| matches!(entry,
                TranscriptEntry::Human(message) if message.id == "own-message"
                    && message.sender_id == "u" && message.sender_name == "You"
                    && message.can_edit)));
        });
        dom.in_runtime(|| {
            let mut input = INPUTS.with(|slot| slot.borrow().unwrap());
            input.visible.set(Some("s".into()));
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(COUNTS.with(Cell::get), (1, 2, 1));
        for n in 2..5 {
            dom.in_runtime(|| {
                let mut input = INPUTS.with(|slot| slot.borrow().unwrap());
                input.visible.set(Some("界".repeat(n)));
                input.draft.set(format!("draft {n}"));
                input
                    .streaming
                    .write()
                    .streams
                    .insert("foreign".into(), "text".repeat(n));
                input
                    .streaming
                    .write()
                    .reasoning
                    .insert("foreign".into(), "thinking".repeat(n));
                input
                    .stream
                    .write()
                    .assistant_sequence
                    .insert("foreign".into(), n as i64);
                input.view.write().unseen += 1;
            });
            dom.render_immediate(&mut NoOpMutations);
        }
        assert_eq!(COUNTS.with(Cell::get), (1, 2, 1));
        dom.in_runtime(|| {
            let mut input = INPUTS.with(|slot| slot.borrow().unwrap());
            input
                .streaming
                .write()
                .streams
                .insert("a".into(), "selected".into());
            input
                .streaming
                .write()
                .reasoning
                .insert("a".into(), "selected reasoning".into());
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(COUNTS.with(Cell::get), (1, 2, 2));
        OUTPUT.with(|output| {
            let output = output.borrow();
            let selected = output.1.as_ref().unwrap();
            assert!(selected.live);
            assert_eq!(selected.reasoning.as_deref(), Some("selected reasoning"));
        });
        dom.in_runtime(|| {
            let mut input = INPUTS.with(|slot| slot.borrow().unwrap());
            input.view.write().snapshot.entries[0].content = serde_json::json!("changed");
        });
        dom.render_immediate(&mut NoOpMutations);
        assert_eq!(COUNTS.with(Cell::get), (2, 3, 2));
        dom.in_runtime(|| {
            let mut input = INPUTS.with(|slot| slot.borrow().unwrap());
            input
                .identity
                .set(("b".into(), "B".into(), "other-user".into()));
        });
        dom.render_immediate(&mut NoOpMutations);
        let (canonical, transcript, _) = COUNTS.with(Cell::get);
        assert_eq!((canonical, transcript), (3, 4));
        OUTPUT.with(|output| {
            let output = output.borrow();
            assert!(output.0.iter().any(|entry| matches!(entry,
                TranscriptEntry::Human(message) if message.id == "own-message"
                    && message.sender_id == "user:u:Original"
                    && message.sender_name == "Original" && !message.can_edit)));
            let selected = output.1.as_ref().unwrap();
            assert!(!selected.live);
            assert!(selected.reasoning.is_none());
        });
    }
}

#[cfg(test)]
mod follow_latest_tests {
    use super::View;

    #[test]
    fn sending_while_scrolled_up_resumes_following_and_clears_unseen() {
        let mut view = View {
            id: "a".into(),
            unseen: 3,
            ..View::default()
        };
        view.following.insert("a".into(), false);
        view.follow_latest();
        assert_eq!(view.following.get("a"), Some(&true));
        assert_eq!(view.unseen, 0);
    }
}

#[cfg(test)]
mod selection_tests;
