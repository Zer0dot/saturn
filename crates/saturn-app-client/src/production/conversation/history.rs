//! Epoch-scoped, range-coalesced REST + existing SSE buffers, projected to controlled views.
use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::actions::Actions;
use super::echo::{Echo, Evidence};
use super::flow::{ReadIdentity, Session};

use super::queue::QueueLedger;
use super::timeline::{chronological, Timed};
use crate::helpers::files::parse_file_refs;
use crate::models::{
    history_now_ms, FilesState, HistoryEpoch, HistorySnapshot, HistoryStreamState, InboxMessage,
    InboxStreamState, SimState, StreamingState,
};
use crate::net::api;

#[derive(Default)]
pub(super) struct View {
    pub id: String,
    pub epoch: Option<HistoryEpoch>,
    pub generation: u64,
    pub snapshot: HistorySnapshot,
    pub inbox: Vec<InboxMessage>,
    pub loading: bool,
    pub older: bool,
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
    canonical: Memo<Canonical>,
    live: Memo<SelectedStream>,
}

#[derive(Clone, PartialEq)]
struct Canonical {
    rows: Vec<(f64, Option<i64>, TranscriptEntry)>,
    dates: HashMap<String, RecordedMessageDate>,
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
    let rows = use_memo(move || view.read().snapshot.entries.clone());
    use_memo(move || CanonicalInputs {
        identity: identity(),
        rows: rows(),
    })
}

fn use_selected_stream(
    identity: Memo<(String, String, String)>,
    streaming: Signal<StreamingState>,
    stream: Signal<HistoryStreamState>,
) -> Memo<SelectedStream> {
    use_memo(move || {
        let identity = identity.read();
        let id = &identity.0;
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
            live.read()
                .sequence
                .and_then(|sequence| handoff.read().replacement_for(&identity.read().0, sequence))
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
        self.view.write().older = true;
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
                    view.snapshot.all_loaded = batch.len() < limit as usize;
                    let fresh =
                        crate::models::merge_history_entries(&mut view.snapshot.entries, batch);
                    view.snapshot.offset = view.snapshot.offset.saturating_add(fresh.len() as u32);
                    self.stream
                        .write()
                        .cache
                        .admit(&id, &view.snapshot, history_now_ms());
                }
                Err(_) => {
                    self.view.write().error =
                        Some("Could not load older messages. Retry loading history.".into())
                }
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

pub(super) fn use_history(actions: Actions) -> History {
    let view = use_signal(View::default);
    let mut handoff = use_signal(super::handoff::Handoff::default);
    let streaming = use_context::<Signal<StreamingState>>();
    let stream = use_context::<Signal<HistoryStreamState>>();
    let inbox_stream = use_context::<Signal<InboxStreamState>>();
    let retry = use_signal(|| 0);
    let requests = use_context::<api::HistoryRequests>();
    let files = use_context::<Signal<FilesState>>();
    let batch = use_context::<Signal<SimState>>();
    let selected = use_memo(move || actions.ui.read().selected_node.clone().unwrap_or_default());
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
        canonical,
        live,
    };
    let request_key = use_memo(move || {
        let id = actions.ui.read().selected_node.clone().unwrap_or_default();
        (
            id.clone(),
            stream.read().epoch(&id),
            stream.read().connected,
            *retry.read(),
            actions.flow.read().session.clone(),
        )
    });
    let mut initial = history.clone();
    use_resource(move || {
        let (id, epoch, online, _retry, session) = request_key();
        let requests = initial.requests.clone();
        let limit = batch.peek().params.history_batch_size.clamp(10, 50);
        // State writes are not dependencies of this resource; no fetch-on-render loop.
        let generation = {
            let mut view = initial.view.write();
            if view.session.as_ref() != Some(&session) {
                view.queue_ledgers.clear();
                view.session = Some(session.clone());
            }
            view.generation = view.generation.wrapping_add(1);
            view.id = id.clone();
            view.epoch = Some(epoch);
            view.snapshot = HistorySnapshot::default();
            view.inbox.clear();
            view.removing.clear();
            view.error = None;
            view.inbox_error = None;
            view.older = false;
            view.unseen = 0;
            view.loaded = false;
            view.inbox_loaded = false;
            view.loading = !id.is_empty();
            view.generation
        };
        let mut initial = initial.clone();
        async move {
            if id.is_empty() || id.starts_with("local-") || !online {
                return;
            }
            let cached = initial.stream.write().cache.get(&id, history_now_ms());
            let result = match cached {
                Some(snapshot) => Ok(snapshot),
                None => requests
                    .load(api::HistoryRequest {
                        agent_id: id.clone(),
                        epoch,
                        limit,
                        offset: 0,
                        before_seq: None,
                    })
                    .await
                    .map(|batch| HistorySnapshot {
                        all_loaded: batch.len() < limit as usize,
                        offset: batch.len() as u32,
                        entries: batch,
                    }),
            };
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
        if !loaded || view_epoch != Some(epoch) {
            return;
        }
        if pending {
            let mut buffered = history.stream.write().take(&id);
            if let Some(retained) = history.stream.peek().cache.peek(&id) {
                buffered.extend(retained.entries.iter().cloned());
            }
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
    let mut accepted = actions.accepted;
    use_effect(move || {
        let view = receipt_view.read();
        let revision = stream.read().rewind_revision(&view.id);
        let ledger = view.queue_ledgers.get(&view.id);
        let retired = |message: &InboxMessage| {
            ledger.is_some_and(|ledger| !ledger.accepts(&message.id))
                || view
                    .snapshot
                    .entries
                    .iter()
                    .any(|row| row.message_id.as_deref() == Some(&message.id))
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
    use_effect(move || {
        let view = handoff_history.view.read();
        let agent_text = agent_text.read();
        let epoch = handoff_history.stream.read().epoch(&view.id);
        let selected = handoff_history.actions.ui.read().selected_node.clone();
        let identity = (agent_text.is_some() || view.loaded).then(|| ReadIdentity {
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
        let expire = next.observe(
            if valid { identity } else { None },
            agent_text.as_deref(),
            sequence,
            canonical_present,
        );
        if *handoff.peek() != next {
            handoff.set(next);
        }
        if let Some(serial) = expire {
            spawn(async move {
                gloo_timers::future::TimeoutFuture::new(3000).await;
                handoff.write().expire(serial);
            });
        }
    });
    // Keep the owner returned below; the effect owns only a clone.
    History {
        view,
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
        canonical,
        live,
    }
}

fn fold_inbox(
    view: &mut View,
    id: &str,
    mut stream: Signal<InboxStreamState>,
    _actions: Actions,
    mut incoming: Vec<InboxMessage>,
) {
    incoming.extend(stream.write().take_new(id));
    let processed = stream.write().take_processed(id);
    let removed = stream.write().take_removed(id);
    let ledger = view.queue_ledgers.entry(id.to_owned()).or_default();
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
) -> Memo<ConversationDisplay> {
    let selected = history.selected;
    let asked = use_memo(move || {
        asks.entries(&selected())
            .into_iter()
            .map(|row| (row.at_ms, row.value))
            .collect::<Vec<_>>()
    });
    let live = history.live;
    let identity = history.identity;
    let handoff = history.handoff;
    let preview = use_stream_preview(visible_stream, live, identity, handoff);
    let canonical = history.canonical;
    let transcript = use_memo(move || {
        let asks = asked()
            .into_iter()
            .map(|(at_ms, value)| Timed::millis(at_ms, value))
            .collect();
        entries_from_canonical(&canonical.read(), asks, preview())
    });
    use_memo(move || display(&history, visible_stream(), transcript()))
}

fn display(
    history: &History,
    visible_stream: Option<String>,
    mut entries: Vec<TranscriptEntry>,
) -> ConversationDisplay {
    let view = history.view.read();
    let identity = history.identity.read();
    let me = identity.2.as_str();
    let selected = (history.selected)();
    if view.id != selected {
        return ConversationDisplay {
            older_cursor: None,
            working: false,
            compacting: None,
            id: format!("production-history-{selected}"),
            agent_name: String::new(),
            viewer_id: me.to_owned(),
            entries: vec![],
            recorded_dates: Default::default(),
            queue: vec![],
            history: HistoryState::Loading,
            reconnecting: !history.live.read().connected,
            scroll: ScrollState::Following,
        };
    }
    let name = identity.1.clone();
    let stream_snapshot = history.live.read();
    append_live_entries(
        &mut entries,
        &view.id,
        visible_stream.as_deref(),
        stream_snapshot.reasoning.as_deref(),
        stream_snapshot.live,
    );
    drop(stream_snapshot);
    let queue_session_current = view
        .session
        .as_ref()
        .is_some_and(|session| history.actions.session_current(session));
    let queue = project_inbox(&view, me, queue_session_current, &mut entries, |id| {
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
    ConversationDisplay {
        older_cursor: view.older_cursor(),
        working: false,
        compacting: None,
        id: format!("production-history-{}", view.id),
        agent_name: name,
        viewer_id: me.to_owned(),
        entries,
        recorded_dates: history.canonical.read().dates.clone(),
        queue,
        history: if let Some(error) = &view.error {
            HistoryState::Failed(error.clone())
        } else if view.loading || !view.loaded {
            HistoryState::Loading
        } else {
            HistoryState::Ready {
                has_older: !view.snapshot.all_loaded,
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
    view.inbox
        .iter()
        .find(|row| echo.inbox_matches(row))
        .cloned()
        .map(Evidence::Inbox)
}

fn project_accepted(
    view: &View,
    me: &str,
    receipts: &[InboxMessage],
    entries: &mut Vec<TranscriptEntry>,
) {
    let ledger = view.queue_ledgers.get(&view.id);
    for message in receipts {
        if super::accepted::owned(message, me)
            && ledger.is_none_or(|ledger| ledger.accepts(&message.id))
            && !entries.iter().any(|entry| entry.id() == message.id)
        {
            entries.push(super::accepted::own_message(message, me));
        }
    }
}

// Resolve names only for visible priority agent messages, so unrelated graph
// changes do not become reactive dependencies of the conversation display.
fn project_inbox(
    view: &View,
    me: &str,
    queue_session_current: bool,
    entries: &mut Vec<TranscriptEntry>,
    mut sender_name: impl FnMut(&str) -> Option<String>,
) -> Vec<QueuedMessage> {
    let history_ids: HashSet<_> = view
        .snapshot
        .entries
        .iter()
        .filter_map(|row| row.message_id.as_deref())
        .collect();
    let mut queue = Vec::new();
    for message in &view.inbox {
        use super::reconciliation::{placement, Placement};
        let legacy = super::reconciliation::legacy_inbox_sender(
            &view.snapshot.entries,
            message.sender.as_ref(),
        );
        let place = placement(
            &history_ids,
            legacy,
            &message.id,
            if message.urgency.is_priority() {
                "priority"
            } else {
                "normal"
            },
            message.processed,
        );
        if place == Placement::Hidden {
            continue;
        }
        let own = super::accepted::owned(message, me);
        let human = HumanMessage {
            id: message.id.clone(),
            sender_id: if own {
                me.to_owned()
            } else {
                format!("inbox-sender-{}", message.sender_id().unwrap_or("unknown"))
            },
            sender_name: if own { "You".into() } else { "Message".into() },
            text: message.payload.clone(),
            attachments: message
                .attachments
                .iter()
                .map(|path| super::projection::uploaded_attachment(path, ""))
                .collect(),
            edit: None,
            can_edit: false,
        };
        if place == Placement::Queue {
            if own && message.msg_type == crate::models::MessageType::CallbackResponse {
                // SSE omits callback ID/purpose; only the validated receipt may echo it.
                continue;
            }
            if !super::queue::visible_to(
                message
                    .sender
                    .as_ref()
                    .map(|sender| (sender.kind.as_str(), sender.id.as_deref())),
                (!me.is_empty()).then_some(me),
                queue_session_current,
            ) {
                continue;
            }
            queue.push(QueuedMessage {
                can_delete: !own && deletable(message) && !view.removing.contains(&message.id),
                message: human,
                state: QueueState::Queued,
                can_send_now: false,
            });
        } else {
            let sender_name = message
                .sender
                .as_ref()
                .filter(|sender| sender.kind == "agent")
                .and_then(|sender| sender.id.as_deref())
                .and_then(&mut sender_name);
            append_transcript_entry(
                entries,
                super::projection::pending_transcript_entry(message, human, sender_name.as_deref()),
            );
        }
    }
    queue
}

#[cfg(test)]
pub(super) fn entries_with_stream(
    rows: &[crate::models::HistoryEntry],
    asks: Vec<Timed<TranscriptEntry>>,
    agent: &str,
    name: &str,
    me: &str,
    stream: Option<&str>,
) -> Vec<TranscriptEntry> {
    entries_with_stream_replacement(rows, asks, agent, name, me, (stream, None))
}

#[cfg(test)]
fn entries_with_stream_replacement(
    rows: &[crate::models::HistoryEntry],
    asks: Vec<Timed<TranscriptEntry>>,
    agent: &str,
    name: &str,
    me: &str,
    preview: (Option<&str>, Option<i64>),
) -> Vec<TranscriptEntry> {
    let (stream, replacement) = preview;
    let stream = stream.filter(|text| !text.is_empty());
    let canonical = project_history(rows, agent, name, me);
    let mut entries = entries_from_canonical(&canonical, asks, (stream.is_some(), replacement));
    if let Some(text) = stream {
        entries.push(stream_entry(agent, text.to_owned()));
    }
    entries
}

fn project_history(
    rows: &[crate::models::HistoryEntry],
    agent: &str,
    name: &str,
    me: &str,
) -> Canonical {
    let names = super::projection::tool_names(rows);
    let rows_projected = rows
        .iter()
        .flat_map(|row| {
            super::projection::history_entries_named(
                std::slice::from_ref(row),
                agent,
                name,
                me,
                &names,
            )
            .into_iter()
            .map(|entry| (row.created_at, row.seq, entry))
        })
        .collect();
    Canonical {
        rows: rows_projected,
        dates: super::projection::recorded_dates(rows),
    }
}

fn entries_from_canonical(
    canonical: &Canonical,
    mut asks: Vec<Timed<TranscriptEntry>>,
    preview: (bool, Option<i64>),
) -> Vec<TranscriptEntry> {
    let (stream, replacement) = preview;
    let mut timed: Vec<_> = canonical
        .rows
        .iter()
        .filter(|(_, seq, entry)| {
            !(stream
                && replacement.is_some()
                && *seq == replacement
                && matches!(entry, TranscriptEntry::Assistant { .. }))
        })
        .map(|(at, _, entry)| Timed::seconds(*at, entry.clone()))
        .collect();
    timed.append(&mut asks);
    // Coalesce only after Ask events and canonical rows share one chronology.
    coalesce_activities(chronological(timed))
}

fn append_live_entries(
    entries: &mut Vec<TranscriptEntry>,
    agent: &str,
    text: Option<&str>,
    reasoning: Option<&str>,
    text_streaming: bool,
) {
    let mut text = text.filter(|text| !text.is_empty());
    // An ended attempt's held prose is a real separator before new reasoning.
    // A raw stream with no visible text is not a separator.
    if !text_streaming {
        if let Some(text) = text.take() {
            entries.push(stream_entry(agent, text.to_owned()));
        }
    }
    if let Some(reasoning) = reasoning.filter(|text| !text.is_empty()) {
        // Live reasoning has the same chronology and grouping as its durable
        // activity, including when a stream exists but has not emitted text.
        append_transcript_entry(
            entries,
            TranscriptEntry::Activity(ActivityBlock {
                id: format!("stream-reasoning-{agent}"),
                events: vec![ActivityEvent {
                    tool_call_id: None,
                    id: format!("stream-reasoning-{agent}"),
                    arrival_label: "Thinking".into(),
                    detail: ActivityDetail::System {
                        origin: "Reasoning".into(),
                        detail: reasoning.to_owned(),
                    },
                }],
            }),
        );
    }
    if let Some(text) = text {
        entries.push(stream_entry(agent, text.to_owned()));
    }
}

fn stream_entry(agent: &str, text: String) -> TranscriptEntry {
    TranscriptEntry::Assistant {
        id: format!("{agent}-stream"),
        text,
        attachments: vec![],
        streaming: true,
    }
}

fn complete_tool(events: &mut Vec<ActivityEvent>, event: ActivityEvent) {
    if let (
        Some(call_id),
        ActivityDetail::Tool {
            name,
            status,
            detail,
        },
    ) = (&event.tool_call_id, &event.detail)
    {
        if status != "Called" {
            if let Some(pending) = events.iter_mut().rev().find(|pending| {
                pending.tool_call_id.as_ref() == Some(call_id)
                    && matches!(&pending.detail, ActivityDetail::Tool { status, .. } if status == "Called")
            }) {
                if let ActivityDetail::Tool { detail: arguments, .. } = &pending.detail {
                    pending.detail = ActivityDetail::Tool {
                        name: name.clone(), status: status.clone(),
                        detail: format!("Arguments\n{arguments}\n\nResult\n{detail}"),
                    };
                    pending.arrival_label = event.arrival_label;
                    return;
                }
            }
        }
    }
    events.push(event);
}

fn append_transcript_entry(entries: &mut Vec<TranscriptEntry>, entry: TranscriptEntry) {
    match (entries.last_mut(), entry) {
        (Some(TranscriptEntry::Activity(first)), TranscriptEntry::Activity(mut next)) => {
            // Pending System activity and canonical history use the same promotion
            // path: retain the existing block key and each delivery's event key.
            for event in next.events.drain(..) {
                complete_tool(&mut first.events, event);
            }
        }
        (_, entry) => entries.push(entry),
    }
}

fn coalesce_activities(entries: Vec<TranscriptEntry>) -> Vec<TranscriptEntry> {
    let mut grouped = Vec::new();
    for entry in entries {
        append_transcript_entry(&mut grouped, entry);
    }
    grouped
}

#[cfg(test)]
mod timeline_projection_tests {
    use super::*;
    use crate::models::{AskedQuestion, AskedQuestionStatus, Asker, HistoryEntry};
    fn question(status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            skill_name: None,
            callback_id: "cb".into(),
            exchange_id: None,
            asker: Asker::User("u".into()),
            fork_id: "ephemeral-fork".into(),
            question: "snapshot question".into(),
            options: vec![],
            asked_at: 2_000.0,
            status,
        }
    }
    fn row(seq: i64, at: f64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".into(),
            content: serde_json::Value::String(format!("message-{seq}")),
            from: Some("user:u:Person".into()),
            seq: Some(seq),
            created_at: at,
        }
    }
    fn id(entry: &TranscriptEntry) -> &str {
        match entry {
            TranscriptEntry::Human(message) => &message.id,
            TranscriptEntry::Activity(block) => &block.id,
            TranscriptEntry::Assistant { id, .. } => id,
            _ => "other",
        }
    }
    #[test]
    fn live_reasoning_extends_the_existing_tool_group_before_any_text() {
        let tool = TranscriptEntry::Activity(ActivityBlock {
            id: "first-tool".into(),
            events: vec![ActivityEvent {
                id: "call-1".into(),
                tool_call_id: Some("call-1".into()),
                arrival_label: "Read file".into(),
                detail: ActivityDetail::Tool {
                    name: "read_file".into(),
                    status: "Done".into(),
                    detail: "result".into(),
                },
            }],
        });
        for text in [None, Some(""), Some("Actual reply")] {
            let mut entries = vec![tool.clone()];
            append_live_entries(&mut entries, "agent", text, Some("Inspect next file"), true);
            let TranscriptEntry::Activity(block) = &entries[0] else {
                panic!("existing group moved");
            };
            assert_eq!(block.id, "first-tool");
            assert_eq!(block.events.len(), 2);
            assert_eq!(block.events[0].id, "call-1");
            let TranscriptEntry::Activity(original) = &tool else {
                unreachable!()
            };
            assert!(block.events[0] == original.events[0]);
            assert!(matches!(&block.events[1].detail,
                ActivityDetail::System { origin, detail }
                if origin == "Reasoning" && detail == "Inspect next file"));
            assert_eq!(
                entries.len(),
                if text == Some("Actual reply") { 2 } else { 1 }
            );
            if text == Some("Actual reply") {
                assert!(
                    matches!(&entries[1], TranscriptEntry::Assistant { text, streaming: true, .. } if text == "Actual reply")
                );
            }
        }
    }

    #[test]
    fn ended_prose_remains_before_the_next_attempts_reasoning() {
        let mut entries = vec![];
        append_live_entries(
            &mut entries,
            "agent",
            Some("Previous reply"),
            Some("Next attempt"),
            false,
        );
        assert!(
            matches!(&entries[0], TranscriptEntry::Assistant { text, .. } if text == "Previous reply")
        );
        assert!(matches!(&entries[1], TranscriptEntry::Activity(block)
            if matches!(&block.events[0].detail, ActivityDetail::System { detail, .. } if detail == "Next attempt")));
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn live_reasoning_never_crosses_a_message_or_an_unrelated_agent() {
        let mut entries = entries_with_stream(&[row(1, 1.0)], vec![], "agent", "Agent", "u", None);
        let first = entries[0].clone();
        append_live_entries(&mut entries, "agent", None, Some("New turn"), false);
        assert!(entries[0] == first);
        assert!(
            matches!(&entries[1], TranscriptEntry::Activity(block) if block.id == "stream-reasoning-agent")
        );
        let unchanged = entries.clone();
        append_live_entries(&mut entries, "other", Some(""), None, false);
        assert!(entries == unchanged);
    }

    #[test]
    fn canonical_append_never_duplicates_its_live_preview_or_removes_old_assistants() {
        let assistant = |seq| HistoryEntry {
            role: "assistant".into(),
            content: serde_json::json!("identical response"),
            ..row(seq, seq as f64)
        };
        let rows = [assistant(1), row(2, 2.0), assistant(3)];
        let live = entries_with_stream_replacement(
            &rows,
            vec![],
            "agent",
            "Agent",
            "u",
            (Some("identical response"), Some(3)),
        );
        assert_eq!(
            live.iter().map(id).collect::<Vec<_>>(),
            ["history-1", "history-2", "agent-stream"]
        );
        let settled =
            entries_with_stream_replacement(&rows, vec![], "agent", "Agent", "u", (None, Some(3)));
        assert_eq!(
            settled.iter().map(id).collect::<Vec<_>>(),
            ["history-1", "history-2", "history-3"]
        );
        assert_eq!(rows.len(), 3);
        let empty = entries_with_stream_replacement(
            &rows,
            vec![],
            "agent",
            "Agent",
            "u",
            (Some(""), Some(3)),
        );
        assert_eq!(empty.len(), settled.len());
        let legacy = HistoryEntry {
            seq: None,
            ..assistant(1)
        };
        let live = entries_with_stream_replacement(
            &[legacy],
            vec![],
            "agent",
            "Agent",
            "u",
            (Some("preview"), None),
        );
        assert_eq!(
            live.len(),
            2,
            "unknown sequence cannot hide an older canonical row"
        );
    }

    #[test]
    fn paging_identity_is_snapshot_cursor_even_when_an_old_ask_stays_first() {
        let asks = || {
            super::super::asks::project_ask(
                question(AskedQuestionStatus::Pending),
                "Person".into(),
                "Agent".into(),
            )
        };
        let mut view = View {
            epoch: Some(HistoryEpoch {
                session: 1,
                revision: 2,
            }),
            generation: 3,
            ..Default::default()
        };
        let mut previous = None;
        for seq in [40, 30, 20] {
            view.snapshot.entries = vec![row(seq, seq as f64)];
            view.snapshot.offset += 10;
            let entries =
                entries_with_stream(&view.snapshot.entries, asks(), "agent", "Agent", "u", None);
            assert_eq!(entries[0].id(), "ask-cb");
            let cursor = view.older_cursor().unwrap();
            assert_eq!(cursor.before_seq, Some(seq));
            assert_ne!(previous, Some(cursor.clone()));
            previous = Some(cursor);
        }
        view.snapshot.entries = vec![];
        assert!(view.older_cursor().unwrap().before_seq.is_none());
        assert_eq!(view.older_cursor().unwrap().offset, 30);
        view.generation += 1;
        assert_ne!(view.older_cursor(), previous);
    }
    #[test]
    fn actual_projectors_merge_history_ask_human_and_later_snapshot_answer() {
        let asks = super::super::asks::project_ask(
            question(AskedQuestionStatus::Resolved {
                response: "answer".into(),
                options: vec![],
                at: 4_000.0,
            }),
            "Person".into(),
            "Agent".into(),
        );
        let entries = entries_with_stream(
            &[row(1, 1.0), row(3, 3.0)],
            asks,
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(
            entries.iter().map(id).collect::<Vec<_>>(),
            ["history-1", "ask-cb", "history-3", "ask-cb-answer"]
        );
        let TranscriptEntry::Activity(question) = &entries[1] else {
            panic!("question")
        };
        let ActivityDetail::Ask(question) = &question.events[0].detail else {
            panic!("ask")
        };
        assert!(question.answer.is_none());
        assert!(question.delivery == AskDelivery::Snapshot);
        let TranscriptEntry::Activity(answer) = &entries[3] else {
            panic!("answer")
        };
        let ActivityDetail::Ask(answer) = &answer.events[0].detail else {
            panic!("answer ask")
        };
        assert_eq!(answer.answer.as_deref(), Some("answer"));
        assert_eq!(answer.presentation, AskPresentation::SeparateAnswer);
        assert!(answer.delivery == AskDelivery::Snapshot);
    }
    #[test]
    fn old_ask_does_not_append_after_current_history_or_stream() {
        let asks = super::super::asks::project_ask(
            question(AskedQuestionStatus::Pending),
            "Person".into(),
            "Agent".into(),
        );
        let entries =
            entries_with_stream(&[row(3, 3.0)], asks, "agent", "Agent", "u", Some("live"));
        assert_eq!(
            entries.iter().map(id).collect::<Vec<_>>(),
            ["ask-cb", "history-3", "agent-stream"]
        );
    }
    fn tool(seq: i64, at: f64, completed: bool) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: if completed { "tool" } else { "assistant" }.into(),
            content: if completed {
                serde_json::json!({ "ToolResponse": { "fn_name": "read_file" } })
            } else {
                serde_json::json!({ "ToolCall": { "fn_name": "read_file" } })
            },
            from: None,
            seq: Some(seq),
            created_at: at,
        }
    }
    fn activity(entry: &TranscriptEntry) -> &ActivityBlock {
        let TranscriptEntry::Activity(block) = entry else {
            panic!("activity")
        };
        block
    }
    fn identified_tool(seq: i64, call_id: &str, completed: bool, failed: bool) -> HistoryEntry {
        let mut row = tool(seq, seq as f64, completed);
        row.content = if completed {
            serde_json::json!([{"ToolResponse": {"call_id": call_id, "content": if failed {"{\"error\":\"test failure\"}"} else {"test output"}}}])
        } else {
            serde_json::json!([{"ToolCall": {"call_id": call_id, "fn_name": "read_file", "fn_arguments": {"path":"test.rs"}}}])
        };
        row
    }

    #[test]
    fn identified_tool_completion_updates_the_same_line_and_retains_both_details() {
        let call = identified_tool(1, "call-a", false, false);
        let pending = entries_with_stream(
            std::slice::from_ref(&call),
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        let done = entries_with_stream(
            &[call, identified_tool(2, "call-a", true, false)],
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        let before = activity(&pending[0]);
        let after = activity(&done[0]);
        assert_eq!(before.id, after.id);
        assert_eq!(after.events.len(), 1);
        assert_eq!(before.events[0].id, after.events[0].id);
        assert_eq!(activity_summary(&after.events), "Completed read_file…");
        let ActivityDetail::Tool { status, detail, .. } = &after.events[0].detail else {
            panic!("tool")
        };
        assert_eq!(status, "Completed");
        assert!(detail.contains("test.rs") && detail.contains("test output"));
    }

    #[test]
    fn extracted_task_prose_cannot_leak_through_expanded_call_or_completion_details() {
        use serde_json::json;
        for (payload, hidden) in [
            (
                json!({"purpose":"mcp_credential", "value":"synthetic-nested-hidden"}),
                "synthetic-nested-hidden",
            ),
            (
                json!({"response_mode":"private_artifact", "body":"synthetic-private-hidden"}),
                "synthetic-private-hidden",
            ),
        ] {
            let label = format!("Use {hidden} to inspect data");
            let arguments = json!({"query":payload.to_string(), "_task_description":label});
            for encoded in [false, true] {
                let arguments = if encoded {
                    json!(arguments.to_string())
                } else {
                    arguments.clone()
                };
                let rows: Vec<HistoryEntry> = serde_json::from_value(json!([
                    {"role":"Assistant", "origin":"agent", "created_at":1.0, "seq":1,
                     "content":[{"ToolCall":{"call_id":"protected-task", "fn_name":"search_agents",
                        "task_description":label, "fn_arguments":arguments}}]},
                    {"role":"Tool", "origin":"agent", "created_at":2.0, "seq":2,
                     "content":[{"ToolResponse":{"call_id":"protected-task", "content":{"results":[]}}}]}
                ])).unwrap();
                let canonical = serde_json::to_vec(&rows[0].content).unwrap();
                for snapshot in [&rows[..1], &rows[..]] {
                    let projected =
                        entries_with_stream(snapshot, vec![], "agent", "Agent", "u", None);
                    let block = activity(&projected[0]);
                    assert_eq!(block.events.len(), 1);
                    let event = &block.events[0];
                    assert!(!event.arrival_label.contains(hidden));
                    let ActivityDetail::Tool { name, detail, .. } = &event.detail else {
                        panic!("tool activity")
                    };
                    assert_eq!(name, "search_agents");
                    assert!(!detail.contains(hidden), "encoded={encoded}: {detail}");
                    assert!(
                        !detail.contains("_task_description"),
                        "encoded={encoded}: {detail}"
                    );
                }
                assert_eq!(serde_json::to_vec(&rows[0].content).unwrap(), canonical);
                assert_eq!(rows[0].content[0]["ToolCall"]["fn_arguments"], arguments);
            }
        }
    }

    #[test]
    fn native_task_named_arguments_remain_visible_without_extracted_ui_metadata() {
        use serde_json::json;
        for task in [None, Some(json!(null)), Some(json!(true))] {
            let arguments =
                json!({"_task_description":"native-argument-value", "query":"ordinary-query"});
            for encoded in [false, true] {
                let arguments = if encoded {
                    json!(arguments.to_string())
                } else {
                    arguments.clone()
                };
                let mut call = json!({"call_id":"native-task", "fn_name":"native_tool", "fn_arguments":arguments});
                if let Some(task) = &task {
                    call["task_description"] = task.clone();
                }
                let rows: Vec<HistoryEntry> = serde_json::from_value(json!([
                    {"role":"Assistant", "created_at":1.0, "seq":1, "content":[{"ToolCall":call}]}
                ]))
                .unwrap();
                let canonical = serde_json::to_vec(&rows[0].content).unwrap();
                let projected = entries_with_stream(&rows, vec![], "agent", "Agent", "u", None);
                let ActivityDetail::Tool { detail, .. } = &activity(&projected[0]).events[0].detail
                else {
                    panic!("tool activity")
                };
                assert!(detail.contains("_task_description"));
                assert!(detail.contains("native-argument-value"));
                assert!(detail.contains("ordinary-query"));
                assert_eq!(serde_json::to_vec(&rows[0].content).unwrap(), canonical);
                assert_eq!(rows[0].content[0]["ToolCall"]["fn_arguments"], arguments);
            }
        }
    }

    #[test]
    fn grouped_tool_results_update_their_own_pending_lines_out_of_order() {
        let rows = [
            identified_tool(1, "a", false, false),
            identified_tool(2, "b", false, false),
            identified_tool(3, "b", true, true),
            identified_tool(4, "a", true, false),
        ];
        let projected = entries_with_stream(&rows, vec![], "agent", "Agent", "u", None);
        let block = activity(&projected[0]);
        assert_eq!(
            block
                .events
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["history-1-tool-0", "history-2-tool-0"]
        );
        assert_eq!(
            block
                .events
                .iter()
                .map(|e| e.arrival_label.as_str())
                .collect::<Vec<_>>(),
            ["Completed read_file", "Failed read_file"]
        );
    }

    #[test]
    fn unpaired_and_reused_call_ids_never_replace_a_completed_invocation() {
        let rows = [
            identified_tool(1, "a", false, false),
            identified_tool(2, "other", true, false),
            identified_tool(3, "a", true, false),
            identified_tool(4, "a", false, false),
            identified_tool(5, "a", true, false),
        ];
        let projected = entries_with_stream(&rows, vec![], "agent", "Agent", "u", None);
        let events = &activity(&projected[0]).events;
        assert_eq!(events.len(), 3);
        assert_eq!(
            events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
            ["history-1-tool-0", "history-2-tool-0", "history-4-tool-0"]
        );
    }

    #[test]
    fn adjacent_tool_call_and_response_share_one_two_event_disclosure() {
        let entries = entries_with_stream(
            &[tool(1, 1.0, false), tool(2, 2.0, true)],
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(entries.len(), 1);
        let block = activity(&entries[0]);
        assert_eq!(block.id, "activity-history-1-tool-0");
        assert_eq!(
            block
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["history-1-tool-0", "history-2-tool-0"]
        );
        assert_eq!(activity_summary(&block.events), "Completed read_file…");
    }
    #[test]
    fn adjacent_tool_question_and_later_answer_share_one_chronological_block() {
        let asks = super::super::asks::project_ask(
            question(AskedQuestionStatus::Resolved {
                response: "answer".into(),
                options: vec![],
                at: 4_000.0,
            }),
            "Person".into(),
            "Agent".into(),
        );
        let entries =
            entries_with_stream(&[tool(1, 1.0, false)], asks, "agent", "Agent", "u", None);
        assert_eq!(entries.len(), 1);
        let block = activity(&entries[0]);
        assert_eq!(block.id, "activity-history-1-tool-0");
        assert_eq!(
            block
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["history-1-tool-0", "ask-cb", "ask-cb-answer"]
        );
        assert_eq!(activity_summary(&block.events), "Agent answered Person…");
    }
    #[test]
    fn normal_content_breaks_adjacent_activity_groups() {
        let entries = entries_with_stream(
            &[tool(1, 1.0, false), row(2, 2.0), tool(3, 3.0, true)],
            vec![],
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(activity(&entries[0]).events.len(), 1);
        assert!(matches!(&entries[1], TranscriptEntry::Human(_)));
        assert_eq!(activity(&entries[2]).events.len(), 1);
        assert_ne!(activity(&entries[0]).id, activity(&entries[2]).id);
    }
    #[test]
    fn arrival_promotion_retains_first_block_event_and_summary_prefix() {
        let before =
            entries_with_stream(&[tool(1, 1.0, false)], vec![], "agent", "Agent", "u", None);
        let first = activity(&before[0]);
        let asks = super::super::asks::project_ask(
            question(AskedQuestionStatus::Resolved {
                response: "answer".into(),
                options: vec![],
                at: 4_000.0,
            }),
            "Person".into(),
            "Agent".into(),
        );
        let after = entries_with_stream(
            &[tool(1, 1.0, false), tool(3, 3.0, true)],
            asks,
            "agent",
            "Agent",
            "u",
            None,
        );
        assert_eq!(after.len(), 1);
        let promoted = activity(&after[0]);
        assert_eq!(first.id, promoted.id); // same keyed ActivityView / mounted outer summary
        assert_eq!(first.events[0].id, promoted.events[0].id); // same singleton promotion target
        assert_eq!(
            first.events[0].arrival_label,
            promoted.events[0].arrival_label
        );
        assert_eq!(
            promoted
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            [
                "history-1-tool-0",
                "ask-cb",
                "history-3-tool-0",
                "ask-cb-answer"
            ]
        );
        assert_eq!(activity_summary(&promoted.events), "Agent answered Person…");
    }
}

#[cfg(test)]
mod queue_delete_tests {
    use super::*;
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
mod inbox_projection_tests {
    use super::*;
    use crate::models::HistoryEntry;
    use serde_json::json;

    fn message(id: &str, sender: serde_json::Value, urgency: &str) -> InboxMessage {
        serde_json::from_value(json!({
            "id": id, "sender": sender, "msg_type": "standard",
            "urgency": urgency, "payload": "equal prose", "processed": false,
            "created_at": 2, "attachments": ["/uploads/report.txt", "/uploads/image.png"],
        }))
        .unwrap()
    }

    #[test]
    fn normal_inbox_projects_only_the_current_viewers_queue_with_read_only_attachments() {
        let view = View {
            inbox: vec![
                message("own", json!({"kind":"user", "id":"u"}), "normal"),
                message("other", json!({"kind":"user", "id":"other"}), "normal"),
                message("agent", json!({"kind":"agent", "id":"u"}), "normal"),
                message("system", json!({"kind":"system"}), "normal"),
                message("unknown", serde_json::Value::Null, "normal"),
                message("no-id", json!({"kind":"user"}), "normal"),
            ],
            ..Default::default()
        };
        for (viewer, current, expected) in [
            ("u", true, vec!["own"]),
            ("other", true, vec!["other"]),
            ("u", false, vec![]),
            ("", true, vec![]),
        ] {
            let mut entries = Vec::new();
            let queue = project_inbox(&view, viewer, current, &mut entries, |_| {
                panic!("normal messages must not read agent names")
            });
            assert!(entries.is_empty());
            assert_eq!(
                queue
                    .iter()
                    .map(|row| row.message.id.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            if let Some(row) = queue.first() {
                assert_eq!(row.message.sender_id, viewer);
                assert_eq!(row.message.sender_name, "You");
                assert_eq!(row.message.text, "equal prose");
                assert!(row.message.edit.is_none());
                assert!(!row.message.can_edit && !row.can_delete && !row.can_send_now);
                assert!(matches!(row.state, QueueState::Queued));
                let attachments = &row.message.attachments;
                assert_eq!(attachments.len(), 2);
                assert_eq!(attachments[0].id, "file:/uploads/report.txt");
                assert_eq!(attachments[0].name, "report.txt");
                assert!(attachments[0].image_src.is_none());
                assert_eq!(attachments[1].detail, "image/png");
                assert_eq!(
                    attachments[1].image_src.as_deref(),
                    Some("/api/v1/files/image.png")
                );
                assert!(attachments
                    .iter()
                    .all(|file| matches!(file.state, AttachmentState::Ready)));
            }
        }
    }

    #[test]
    fn ordinary_receipt_bridges_processed_inbox_until_canonical_history() {
        let mut answer = message("answer", json!({"kind":"user", "id":"u"}), "normal");
        answer.msg_type = crate::models::MessageType::CallbackResponse;
        let normal = message("normal", json!({"kind":"user", "id":"u"}), "normal");
        let mut view = View {
            id: "agent".into(),
            inbox: vec![answer.clone(), normal],
            ..Default::default()
        };
        let mut entries = vec![];
        let queue = project_inbox(&view, "u", true, &mut entries, |_| None);
        assert_eq!(
            queue
                .iter()
                .map(|row| row.message.id.as_str())
                .collect::<Vec<_>>(),
            ["normal"]
        );
        assert!(
            entries.is_empty(),
            "an uncorrelated callback never echoes its body"
        );
        assert!(project_inbox(&view, "other", true, &mut entries, |_| None).is_empty());
        assert!(entries.is_empty());

        view.inbox[0].processed = true;
        project_accepted(&view, "u", std::slice::from_ref(&answer), &mut entries);
        project_accepted(&view, "u", std::slice::from_ref(&answer), &mut entries);
        assert_eq!(entries.len(), 1);
        let TranscriptEntry::Human(canonical) = &mut entries[0] else {
            panic!("expected human receipt");
        };
        canonical.text = "canonical body".into();
        project_accepted(&view, "u", std::slice::from_ref(&answer), &mut entries);
        assert!(
            matches!(&entries[..], [TranscriptEntry::Human(message)] if message.text == "canonical body")
        );
        entries.clear();
        project_accepted(&view, "other", std::slice::from_ref(&answer), &mut entries);
        assert!(entries.is_empty());
        view.queue_ledgers
            .entry(view.id.clone())
            .or_default()
            .remove(answer.id.clone());
        project_accepted(&view, "u", &[answer], &mut entries);
        assert!(entries.is_empty());
    }

    #[test]
    fn priority_humans_keep_typed_ownership_and_legacy_sender_fallback_without_name_reads() {
        let mut legacy = message("legacy", serde_json::Value::Null, "priority");
        legacy.from_agent = Some("legacy-peer".into());
        let view = View {
            inbox: vec![
                message("own", json!({"kind":"user", "id":"u"}), "priority"),
                message("other", json!({"kind":"user", "id":"other"}), "priority"),
                legacy,
            ],
            ..Default::default()
        };
        let mut entries = Vec::new();
        let queue = project_inbox(&view, "u", false, &mut entries, |_| {
            panic!("human and untyped messages must not read agent names")
        });
        assert!(queue.is_empty());
        let humans = entries
            .iter()
            .map(|entry| match entry {
                TranscriptEntry::Human(message) => message,
                _ => panic!("expected human fallback"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            humans
                .iter()
                .map(|message| message.id.as_str())
                .collect::<Vec<_>>(),
            ["own", "other", "legacy"]
        );
        assert_eq!(humans[0].sender_id, "u");
        assert_eq!(humans[0].sender_name, "You");
        assert_eq!(humans[1].sender_id, "inbox-sender-other");
        assert_eq!(humans[1].sender_name, "Message");
        assert_eq!(humans[2].sender_id, "inbox-sender-legacy-peer");
        assert!(humans.iter().all(|message| !message.can_edit
            && message.edit.is_none()
            && message.attachments.len() == 2));
    }

    #[test]
    fn canonical_legacy_and_processed_rows_hide_inbox_deliveries_before_sender_lookup() {
        let mut claimed = message(
            "processed",
            json!({"kind":"agent", "id":"peer"}),
            "priority",
        );
        claimed.processed = true;
        let old_history: HistoryEntry = serde_json::from_value(json!({
            "role":"User", "from":"user:u:Person", "content":"equal prose", "created_at":1.0,
        }))
        .unwrap();
        let delivered: HistoryEntry = serde_json::from_value(json!({
            "role":"User", "from":"peer:Peer", "content":"equal prose", "created_at":1.0,
            "message_id":"canonical",
        }))
        .unwrap();
        let mut view = View {
            snapshot: HistorySnapshot {
                entries: vec![old_history, delivered],
                ..Default::default()
            },
            inbox: vec![
                claimed,
                message(
                    "canonical",
                    json!({"kind":"agent", "id":"peer"}),
                    "priority",
                ),
                message("legacy-human", json!({"kind":"user", "id":"u"}), "priority"),
                message("queue-human", json!({"kind":"user", "id":"u"}), "normal"),
            ],
            ..Default::default()
        };
        let mut entries = Vec::new();
        let queue = project_inbox(&view, "u", true, &mut entries, |_| {
            panic!("hidden message lookup")
        });
        assert!(entries.is_empty() && queue.is_empty());
        view.snapshot.entries.push(
            serde_json::from_value(json!({
                "role":"User", "from":"user:u:Person", "content":"equal prose", "created_at":2.0,
                "message_id":"another-delivery",
            }))
            .unwrap(),
        );
        let queue = project_inbox(&view, "u", true, &mut entries, |_| {
            panic!("human message lookup")
        });
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].message.id, "queue-human");
        assert!(
            matches!(entries.as_slice(), [TranscriptEntry::Human(message)] if message.id == "legacy-human")
        );
    }

    #[test]
    fn only_priority_agents_resolve_names_and_adjacent_deliveries_retain_activity_identity() {
        let mut system = message("system", json!({"kind":"system"}), "priority");
        system.payload = "[trigger:watcher:test]\nupdate".into();
        let view = View {
            inbox: vec![
                system,
                message("named", json!({"kind":"agent", "id":"peer"}), "priority"),
                message(
                    "same-id-peer",
                    json!({"kind":"agent", "id":"u"}),
                    "priority",
                ),
                message(
                    "missing-name",
                    json!({"kind":"agent", "id":"gone"}),
                    "priority",
                ),
                message("missing-id", json!({"kind":"agent"}), "priority"),
                message(
                    "queued-agent",
                    json!({"kind":"agent", "id":"queued"}),
                    "normal",
                ),
            ],
            ..Default::default()
        };
        let mut looked_up = Vec::new();
        let mut entries = Vec::new();
        let queue = project_inbox(&view, "u", true, &mut entries, |id| {
            looked_up.push(id.to_owned());
            match id {
                "peer" => Some("Peer".into()),
                "u" => Some("Same-ID peer".into()),
                _ => None,
            }
        });
        assert_eq!(looked_up, ["peer", "u", "gone"]);
        assert!(queue.is_empty());
        let [TranscriptEntry::Activity(block)] = entries.as_slice() else {
            panic!("adjacent activity block")
        };
        assert_eq!(block.id, "activity-system");
        assert_eq!(
            block
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            [
                "system",
                "named",
                "same-id-peer",
                "missing-name",
                "missing-id"
            ]
        );
        let origins = block
            .events
            .iter()
            .map(|event| match &event.detail {
                ActivityDetail::System { origin, .. } => origin.as_str(),
                _ => panic!("expected pending activity"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            origins,
            ["Watcher", "peer:Peer", "u:Same-ID peer", "gone", "Agent"]
        );
    }
}

#[cfg(test)]
mod pending_system_handoff_tests {
    use super::*;
    use crate::models::HistoryEntry;
    use serde_json::json;

    fn message() -> InboxMessage {
        serde_json::from_value(json!({
            "id":"schedule-delivery", "sender":{"kind":"system"}, "msg_type":"system",
            "urgency":"priority", "payload":"[trigger:schedule:actual-id]\nscheduled body",
            "processed":false, "created_at":2,
        }))
        .unwrap()
    }

    fn project(rows: &[HistoryEntry], inbox: &[InboxMessage]) -> Vec<TranscriptEntry> {
        let mut output = entries_with_stream(rows, vec![], "a", "Agent", "u", None);
        let view = View {
            snapshot: HistorySnapshot {
                entries: rows.to_vec(),
                ..Default::default()
            },
            inbox: inbox.to_vec(),
            ..Default::default()
        };
        project_inbox(&view, "u", true, &mut output, |_| Some("Peer".into()));
        output
    }

    fn rows() -> Vec<HistoryEntry> {
        serde_json::from_value(json!([
            {"origin":"runtime","role":"User","from":"system","content":"prior runtime event",
             "seq":1,"created_at":1.0},
            {"origin":"schedule","role":"User","from":"system","msg_type":"system",
             "message_id":"schedule-delivery","content":"[trigger:schedule:actual-id]\nscheduled body",
             "seq":2,"created_at":2.0}
        ])).unwrap()
    }

    #[test]
    fn pending_system_append_stale_inbox_processed_and_reload_have_one_stable_delivery() {
        let rows = rows();
        let message = message();
        let pending = project(&rows[..1], std::slice::from_ref(&message));
        let stale_inbox = project(&rows, std::slice::from_ref(&message));
        let processed = InboxMessage {
            processed: true,
            ..message
        };
        let consumed = project(&rows, &[processed]);
        let reloaded_rows: Vec<HistoryEntry> = serde_json::from_value(json!([
            {"origin":"runtime","role":"User","from":"system","content":"prior runtime event",
             "seq":1,"created_at":1.0},
            {"origin":"schedule","role":"User","from":"system","msg_type":"system",
             "message_id":"schedule-delivery","content":"[trigger:schedule:actual-id]\nscheduled body",
             "seq":2,"created_at":2.0}
        ])).unwrap();
        let reloaded = project(&reloaded_rows, &[]);
        assert!(pending == stale_inbox && pending == consumed && pending == reloaded);
        assert_eq!(pending.len(), 1);
        let TranscriptEntry::Activity(block) = &pending[0] else {
            panic!("System activity")
        };
        assert_eq!(block.id, "activity-history-1");
        assert_eq!(
            block
                .events
                .iter()
                .map(|event| event.id.as_str())
                .collect::<Vec<_>>(),
            ["history-1", "schedule-delivery"]
        );
        assert!(
            matches!(&block.events[1].detail, ActivityDetail::System{origin,detail}
            if origin == "Schedule" && detail.contains("scheduled body"))
        );
    }

    #[test]
    fn pending_system_distinct_delivery_ids_are_not_deduplicated_by_equal_prose() {
        let message = message();
        let second = InboxMessage {
            id: "second-schedule-delivery".into(),
            ..message.clone()
        };
        let output = project(&[], &[message, second]);
        assert_eq!(output.len(), 1);
        let TranscriptEntry::Activity(block) = &output[0] else {
            panic!("System activity")
        };
        assert_eq!(block.events.len(), 2);
        assert_eq!(block.events[0].id, "schedule-delivery");
        assert_eq!(block.events[1].id, "second-schedule-delivery");
    }

    fn peer(urgency: &str) -> InboxMessage {
        serde_json::from_value(json!({
            "id":"peer-delivery", "sender":{"kind":"agent","id":"u"},
            "msg_type":"standard", "urgency":urgency, "payload":"peer body",
            "processed":false, "created_at":2,
        }))
        .unwrap()
    }

    fn peer_rows() -> Vec<HistoryEntry> {
        serde_json::from_value(json!([
            {"origin":"runtime","role":"User","from":"system","content":"prior runtime event",
             "seq":1,"created_at":1.0},
            {"origin":"agent","role":"User","from":"u:Peer","msg_type":"standard",
             "message_id":"peer-delivery","content":"peer body","seq":2,"created_at":2.0}
        ]))
        .unwrap()
    }

    #[test]
    fn pending_peer_priority_handoff_stale_inbox_and_reload_keep_one_stable_delivery() {
        let rows = peer_rows();
        let message = peer("priority");
        let pending = project(&rows[..1], std::slice::from_ref(&message));
        let stale = project(&rows, std::slice::from_ref(&message));
        let processed = InboxMessage {
            processed: true,
            ..message
        };
        let consumed = project(&rows, &[processed]);
        let reloaded = project(&peer_rows(), &[]);
        assert!(pending == stale && pending == consumed && pending == reloaded);
        assert_eq!(pending.len(), 1);
        let TranscriptEntry::Activity(block) = &pending[0] else {
            panic!("peer activity")
        };
        assert_eq!(block.id, "activity-history-1");
        assert_eq!(block.events.len(), 2);
        assert_eq!(block.events[1].id, "peer-delivery");
        assert_eq!(block.events[1].arrival_label, "Agent message");
        assert!(
            matches!(&block.events[1].detail, ActivityDetail::System { origin, detail }
            if origin == "u:Peer" && detail == "peer body")
        );
    }

    #[test]
    fn pending_peer_normal_urgency_preserves_queue_hiding_until_canonical_delivery() {
        let message = peer("normal");
        assert_eq!(
            super::super::reconciliation::placement(
                &HashSet::new(),
                false,
                &message.id,
                "normal",
                false,
            ),
            super::super::reconciliation::Placement::Queue,
        );
        assert!(!super::super::queue::visible_to(
            Some(("agent", Some("u"))),
            Some("u"),
            true,
        ));
        assert!(project(&[], std::slice::from_ref(&message)).is_empty());
        let rows = peer_rows();
        let delivered = project(&rows[1..], &[message]);
        assert_eq!(delivered.len(), 1);
        assert!(matches!(&delivered[0], TranscriptEntry::Activity(block)
            if block.events.len() == 1 && block.events[0].id == "peer-delivery"
                && block.events[0].arrival_label == "Agent message"));
    }

    #[test]
    fn pending_peer_equal_payloads_keep_distinct_delivery_ids() {
        let first = peer("priority");
        let second = InboxMessage {
            id: "second-peer-delivery".into(),
            ..first.clone()
        };
        let output = project(&[], &[first, second]);
        assert_eq!(output.len(), 1);
        let TranscriptEntry::Activity(block) = &output[0] else {
            panic!("peer activity")
        };
        assert_eq!(block.events.len(), 2);
        assert_eq!(block.events[0].id, "peer-delivery");
        assert_eq!(block.events[1].id, "second-peer-delivery");
    }

    #[test]
    fn pending_system_normal_urgency_stays_in_existing_queue_placement() {
        let message = InboxMessage {
            urgency: crate::models::Urgency::Normal,
            ..message()
        };
        assert!(project(&[], &[message]).is_empty());
        // display() retains the original Queue visibility/delete authority;
        // only its Transcript branch calls pending_transcript_entry().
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
            entries_from_canonical(&canonical.read(), vec![], preview())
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
