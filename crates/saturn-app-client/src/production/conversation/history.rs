//! Epoch-scoped, range-coalesced REST + existing SSE buffers, projected to controlled views.
use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::actions::Actions;
use super::flow::{ReadIdentity, Session};
use super::projection::{history_entries, own_texts};
use super::queue::QueueLedger;
use super::timeline::{chronological, Timed};
use crate::helpers::files::parse_file_refs;
use crate::models::{
    history_now_ms, FilesState, HistoryEpoch, HistorySnapshot, HistoryStreamState, InboxMessage,
    InboxStreamState, StreamingState, HISTORY_PAGE_SIZE,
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

#[derive(Clone)]
pub(super) struct History {
    pub view: Signal<View>,
    pub stream: Signal<HistoryStreamState>,
    pub inbox_stream: Signal<InboxStreamState>,
    pub retry: Signal<u64>,
    pub requests: api::HistoryRequests,
    pub files: Signal<FilesState>,
    pub actions: Actions,
}

impl History {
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
        self.view.write().older = true;
        spawn(async move {
            let result = self
                .requests
                .load(api::HistoryRequest {
                    agent_id: id.clone(),
                    epoch,
                    limit: HISTORY_PAGE_SIZE,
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
                    view.snapshot.all_loaded = batch.len() < HISTORY_PAGE_SIZE as usize;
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
            && self.current(agent, epoch, generation)
            && self.view.try_peek().is_ok_and(|view| {
                view.removing.contains(id)
                    && view.inbox.iter().any(|message| {
                        message.id == id
                            && !message.processed
                            && message.sender.as_ref().is_some_and(|sender| {
                                sender.kind == "user" && sender.id == session.user
                            })
                    })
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
            let user = self
                .actions
                .user
                .peek()
                .user
                .as_ref()
                .map(|user| user.id.clone());
            // Never authorize from display labels. Only an actual user sender id qualifies.
            if view.removing.contains(&id)
                || !view.inbox.iter().any(|message| {
                    message.id == id
                        && !message.processed
                        && message.sender.as_ref().is_some_and(|sender| {
                            sender.kind == "user" && user.is_some() && sender.id == user
                        })
                })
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
    let stream = use_context::<Signal<HistoryStreamState>>();
    let inbox_stream = use_context::<Signal<InboxStreamState>>();
    let retry = use_signal(|| 0);
    let requests = use_context::<api::HistoryRequests>();
    let files = use_context::<Signal<FilesState>>();
    let mut history = History {
        view,
        stream,
        inbox_stream,
        retry,
        requests,
        files,
        actions,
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
                        limit: HISTORY_PAGE_SIZE,
                        offset: 0,
                        before_seq: None,
                    })
                    .await
                    .map(|batch| HistorySnapshot {
                        all_loaded: batch.len() < HISTORY_PAGE_SIZE as usize,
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
                    let lost = initial.stream.write().take_lost_fresh(&id);
                    let me = actions
                        .user
                        .peek()
                        .user
                        .as_ref()
                        .map(|user| user.id.clone());
                    let fresh = own_texts(
                        &buffered
                            .iter()
                            .chain(lost.iter())
                            .cloned()
                            .collect::<Vec<_>>(),
                        me.as_deref(),
                    );
                    let stale = own_texts(&snapshot.entries, me.as_deref());
                    let mut pending = actions.pending;
                    pending.write().reconcile_initial(&id, &fresh, &stale);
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
                let me = actions
                    .user
                    .peek()
                    .user
                    .as_ref()
                    .map(|user| user.id.clone());
                let mut pending = actions.pending;
                pending
                    .write()
                    .reconcile_fresh(&id, &own_texts(&fresh, me.as_deref()));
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
    // Keep the owner returned below; the effect owns only a clone.
    History {
        view,
        stream,
        inbox_stream,
        retry,
        requests: use_context::<api::HistoryRequests>(),
        files,
        actions,
    }
}

fn fold_inbox(
    view: &mut View,
    id: &str,
    mut stream: Signal<InboxStreamState>,
    mut actions: Actions,
    mut incoming: Vec<InboxMessage>,
) {
    incoming.extend(stream.write().take_new(id));
    let processed = stream.write().take_processed(id);
    let removed = stream.write().take_removed(id);
    let ledger = view.queue_ledgers.entry(id.to_owned()).or_default();
    for message in processed {
        ledger.process(message);
    }
    let fresh_removed: HashSet<_> = removed
        .into_iter()
        .filter(|message| ledger.remove(message.clone()))
        .collect();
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
    let me = actions
        .user
        .peek()
        .user
        .as_ref()
        .map(|user| user.id.clone());
    for message in view
        .inbox
        .iter()
        .filter(|message| fresh_removed.contains(&message.id))
    {
        if message
            .sender
            .as_ref()
            .is_some_and(|sender| sender.kind == "user" && sender.id == me)
        {
            let pending = actions
                .pending
                .peek()
                .for_agent(id)
                .into_iter()
                .find(|send| send.queued && send.payload == message.payload);
            if let Some(pending) = pending {
                actions.pending.write().dismiss(pending.id);
            }
        }
    }
    view.inbox.retain(|message| ledger.accepts(&message.id));
}

pub(super) fn display(
    history: &History,
    streaming: Signal<StreamingState>,
    asks: Vec<Timed<TranscriptEntry>>,
) -> ConversationDisplay {
    let view = history.view.read();
    let user = history.actions.user.read();
    let me = user
        .user
        .as_ref()
        .map(|user| user.id.as_str())
        .unwrap_or("");
    let selected = history
        .actions
        .ui
        .read()
        .selected_node
        .clone()
        .unwrap_or_default();
    if view.id != selected {
        return ConversationDisplay {
            id: format!("production-history-{selected}"),
            agent_name: String::new(),
            viewer_id: me.to_owned(),
            entries: vec![],
            queue: vec![],
            history: HistoryState::Loading,
            reconnecting: !history.stream.read().connected,
            scroll: ScrollState::Following,
        };
    }
    let name = history
        .actions
        .graph
        .read()
        .nodes
        .get(&view.id)
        .map(|node| node.title.clone())
        .unwrap_or_default();
    let stream_snapshot = streaming.read();
    let mut entries = entries_with_stream(
        &view.snapshot.entries,
        asks,
        &view.id,
        &name,
        me,
        stream_snapshot.streams.get(&view.id).map(String::as_str),
    );
    drop(stream_snapshot);
    let mut evidence = HashMap::<String, usize>::new();
    for message in view.inbox.iter().filter(|message| {
        message
            .sender
            .as_ref()
            .is_some_and(|sender| sender.kind == "user" && sender.id.as_deref() == Some(me))
    }) {
        *evidence.entry(message.payload.clone()).or_default() += 1;
    }
    let mut optimistic_queue = Vec::new();
    for pending in history.actions.pending.read().for_agent(&view.id) {
        let id = format!("pending-{}", pending.id);
        if pending.failed {
            entries.push(TranscriptEntry::FailedSend {
                id,
                text: pending.payload,
                error:
                    "Send was not confirmed. Draft kept in composer; check history before retrying."
                        .into(),
            });
            continue;
        }
        if let Some(count) = evidence
            .get_mut(&pending.payload)
            .filter(|count| **count > 0)
        {
            *count -= 1;
            continue;
        }
        let message = HumanMessage {
            id,
            sender_id: if pending.queued {
                "unconfirmed-send".into()
            } else {
                me.to_owned()
            },
            sender_name: "You".into(),
            text: pending.payload,
            attachments: pending
                .attachments
                .iter()
                .map(super::projection::pending_attachment)
                .collect(),
            edit: None,
            can_edit: false,
        };
        if pending.queued {
            optimistic_queue.push(QueuedMessage {
                message,
                state: QueueState::Queued,
                can_send_now: false,
            });
        } else {
            entries.push(TranscriptEntry::Human(message));
        }
    }
    let mut queue: Vec<QueuedMessage> =
        view.inbox
            .iter()
            .filter(|message| !message.processed)
            .map(|message| {
                let own = message.sender.as_ref().is_some_and(|sender| {
                    sender.kind == "user" && sender.id.as_deref() == Some(me)
                });
                QueuedMessage {
                    message: HumanMessage {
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
                    },
                    state: QueueState::Queued,
                    can_send_now: false,
                }
            })
            .collect();
    queue.extend(optimistic_queue);
    ConversationDisplay {
        id: format!("production-history-{}", view.id),
        agent_name: name,
        viewer_id: me.to_owned(),
        entries,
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
        reconnecting: !history.stream.read().connected,
        scroll: if view.following.get(&view.id).copied().unwrap_or(true) {
            ScrollState::Following
        } else {
            ScrollState::Reading {
                unseen: view.unseen,
            }
        },
    }
}

fn entries_with_stream(
    rows: &[crate::models::HistoryEntry],
    mut asks: Vec<Timed<TranscriptEntry>>,
    agent: &str,
    name: &str,
    me: &str,
    stream: Option<&str>,
) -> Vec<TranscriptEntry> {
    // A block may collect details from ONE canonical row, never multiple rows
    // across an intervening Ask/answer that has not yet been merged.
    let mut timed: Vec<_> = rows
        .iter()
        .flat_map(|row| {
            history_entries(std::slice::from_ref(row), agent, name, me)
                .into_iter()
                .map(|entry| Timed::seconds(row.created_at, entry))
        })
        .collect();
    timed.append(&mut asks);
    // Group only AFTER the unified chronology is known. Retaining the oldest
    // block id/event ids keeps ActivityView's mounted summary, open state,
    // focus and singleton→group promotion owner intact as live events arrive.
    let mut entries = coalesce_activities(chronological(timed));
    if let Some(text) = stream.filter(|text| !text.is_empty()) {
        entries.push(TranscriptEntry::Assistant {
            id: format!("{agent}-stream"),
            text: text.to_owned(),
            streaming: true,
        });
    }
    entries
}

fn coalesce_activities(entries: Vec<TranscriptEntry>) -> Vec<TranscriptEntry> {
    let mut grouped = Vec::new();
    for entry in entries {
        match (grouped.last_mut(), entry) {
            (Some(TranscriptEntry::Activity(first)), TranscriptEntry::Activity(mut next)) => {
                // Never replace first.id or re-key/reorder its retained events.
                first.events.append(&mut next.events);
            }
            (_, entry) => grouped.push(entry),
        }
    }
    grouped
}

#[cfg(test)]
mod timeline_projection_tests {
    use super::*;
    use crate::models::{AskedQuestion, AskedQuestionStatus, Asker, HistoryEntry};
    fn question(status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            callback_id: "cb".into(),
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
        assert_eq!(
            activity_summary(&block.events),
            ("Called read_file, Completed read_file".into(), 0)
        );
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
        assert_eq!(
            activity_summary(&block.events),
            (
                "Called read_file, Person asked Agent, Agent answered Person".into(),
                0
            )
        );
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
        assert_eq!(
            activity_summary(&promoted.events),
            (
                "Called read_file, Person asked Agent, Completed read_file".into(),
                1
            )
        );
    }
}
