use super::{actions, history::History, projection};
use crate::models::{AgentNode, AskedQuestionStatus, AskedQuestionsState, HistoryEntry};
use crate::net::api;
use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::ConversationIntent;
use saturn_app_client::ui::{ActionButton, ButtonTone, DialogFrame};

#[derive(Clone, Debug, PartialEq)]
enum Action {
    Edit {
        message: String,
        text: String,
    },
    Fork {
        seq: i64,
        prefill: Option<String>,
    },
    ClearQueue,
    DeleteQueued {
        id: String,
        epoch: crate::models::HistoryEpoch,
        generation: u64,
        warning: String,
    },
    Continue {
        callback: String,
        fork: String,
    },
}
#[derive(Clone, PartialEq)]
struct Target {
    agent: String,
    session: super::flow::Session,
    revision: u64,
    action: Action,
}
#[derive(Default)]
struct State {
    owner: Option<(super::flow::Session, Option<String>)>,
    revision: u64,
    target: Option<Target>,
    pending: bool,
    error: Option<String>,
    notice: Option<String>,
    notice_serial: u64,
}
const REWOUND_NOTICE: &str =
    "Conversation rewound. Edit the composer and send when ready; nothing was rerun.";
const REWOUND_NOTICE_MS: u32 = 5_000;
impl State {
    /// Shows `text`; transient notices return the serial to pass to `expire_notice`.
    fn notify(&mut self, text: &str, transient: bool) -> Option<u64> {
        self.notice_serial = self.notice_serial.wrapping_add(1);
        self.notice = Some(text.to_owned());
        transient.then_some(self.notice_serial)
    }

    /// Clears the notice only if no newer notice replaced it.
    fn expire_notice(&mut self, serial: u64) {
        if self.notice_serial == serial {
            self.notice = None;
        }
    }

    fn release(&mut self, target: &Target, error: Option<&str>) {
        if self.revision == target.revision && self.target.as_ref() == Some(target) {
            self.pending = false;
            self.error = error.map(str::to_owned);
        }
    }

    fn observe(&mut self, session: super::flow::Session, selected: Option<String>) {
        let owner = Some((session, selected));
        if self.owner != owner {
            self.owner = owner;
            self.revision = self.revision.wrapping_add(1);
            self.target = None;
            self.pending = false;
            self.error = None;
            self.notice = None;
        }
    }
}

pub(super) struct Controls {
    pub overlays: Element,
    pub feedback: Element,
    pub on_intent: EventHandler<ConversationIntent>,
}

fn current(
    state: Signal<State>,
    history: &History,
    target: &Target,
    asked: Signal<AskedQuestionsState>,
) -> bool {
    let continuation = match &target.action {
        Action::Continue { callback, fork } => asked.try_peek().is_ok_and(|asked| {
            continuation_fork(&asked, &target.agent, callback).as_deref() == Some(fork)
        }),
        Action::DeleteQueued {
            id,
            epoch,
            generation,
            ..
        } => history.queued_delete_current(id, *epoch, *generation),
        _ => true,
    };
    continuation
        && history.actions.session_current(&target.session)
        && history.actions.live()
        && history.actions.send_capable(&target.agent)
        && history
            .actions
            .ui
            .try_peek()
            .is_ok_and(|ui| ui.selected_node.as_deref() == Some(target.agent.as_str()))
        && state.try_peek().is_ok_and(|state| {
            state.revision == target.revision && state.target.as_ref() == Some(target)
        })
}

fn row<'a>(history: &'a [HistoryEntry], id: &str) -> Option<&'a HistoryEntry> {
    history.iter().find(|row| {
        row.message_id.as_deref() == Some(id)
            || row.seq.is_some_and(|seq| id == format!("history-{seq}"))
    })
}
fn action_for(rows: &[HistoryEntry], me: &str, intent: ConversationIntent) -> Option<Action> {
    match intent {
        ConversationIntent::BeginEdit(id) => {
            let row = row(rows, &id)?;
            (row.message_id.as_deref() == Some(&id) && projection::can_edit(row, me)).then(|| {
                Action::Edit {
                    message: id,
                    text: projection::text(&row.content),
                }
            })
        }
        ConversationIntent::ForkFrom(id) => {
            let row = row(rows, &id)?;
            let seq = row.seq?;
            let human = row.role.eq_ignore_ascii_case("user")
                && row
                    .from
                    .as_deref()
                    .is_some_and(|from| from.starts_with("user:"));
            if !human && !row.role.eq_ignore_ascii_case("assistant") {
                return None;
            }
            Some(Action::Fork {
                seq: if human { seq.saturating_sub(1) } else { seq },
                prefill: human.then(|| projection::text(&row.content)),
            })
        }
        ConversationIntent::ClearQueue => Some(Action::ClearQueue),
        _ => None,
    }
}

fn continuation_fork(asked: &AskedQuestionsState, agent: &str, callback: &str) -> Option<String> {
    let question = asked
        .by_target
        .get(agent)?
        .iter()
        .find(|question| question.callback_id == callback)?;
    matches!(
        question.status,
        AskedQuestionStatus::Resolved { .. } | AskedQuestionStatus::Failed { .. }
    )
    .then(|| question.fork_id.clone())
    .filter(|id| !id.is_empty())
}

pub(super) fn use_controls(history: History) -> Controls {
    let asked = use_context::<Signal<AskedQuestionsState>>();
    let mut state = use_signal(State::default);
    let session = history.actions.flow.read().session.clone();
    let selected = history.actions.ui.read().selected_node.clone();
    if state.peek().owner.as_ref() != Some(&(session.clone(), selected.clone())) {
        state.write().observe(session, selected);
    }
    let event_history = history.clone();
    let on_intent = use_callback(move |intent| {
        let agent = event_history.actions.ui.peek().selected_node.clone();
        let Some(agent) = agent.filter(|agent| event_history.actions.send_capable(agent)) else {
            return;
        };
        if event_history.actions.flow.peek().busy(&agent)
            || state.peek().pending
            || !event_history.stream.peek().connected
        {
            return;
        }
        let Some(me) = event_history.actions.flow.peek().session.user.clone() else {
            return;
        };
        let action = match intent {
            ConversationIntent::RemoveQueued(id) => {
                let view = event_history.view.peek();
                let own = view.inbox.iter().any(|message| {
                    message.id == id
                        && message.sender.as_ref().is_some_and(|sender| {
                            sender.kind == "user" && sender.id.as_deref() == Some(&me)
                        })
                });
                if own {
                    drop(view);
                    event_history.clone().remove_queued(id);
                    return;
                }
                let Some(epoch) = view.epoch else {
                    return;
                };
                let generation = view.generation;
                drop(view);
                let Some(warning) = event_history.queued_delete_warning(&id) else {
                    return;
                };
                if !event_history.queued_delete_current(&id, epoch, generation) {
                    return;
                }
                Some(Action::DeleteQueued {
                    id,
                    epoch,
                    generation,
                    warning,
                })
            }
            ConversationIntent::ContinueAsk(callback) => {
                continuation_fork(&asked.peek(), &agent, &callback)
                    .map(|fork| Action::Continue { callback, fork })
            }
            intent => action_for(&event_history.view.peek().snapshot.entries, &me, intent),
        };
        let Some(action) = action else {
            return;
        };
        let target = Target {
            agent,
            session: event_history.actions.flow.peek().session.clone(),
            revision: state.peek().revision,
            action,
        };
        let mut state = state.write();
        state.target = Some(target);
        state.error = None;
        state.notice = None;
    });
    let request_history = history.clone();
    let execute = use_callback(move |_| {
        let Some(target) = state.peek().target.clone() else {
            return;
        };
        if state.peek().pending || !current(state, &request_history, &target, asked) {
            return;
        }
        if let Action::DeleteQueued { id, .. } = &target.action {
            request_history.clone().remove_queued(id.clone());
            state.write().target = None;
            return;
        }
        state.write().pending = true;
        let mut history = request_history.clone();
        spawn(async move {
            let Some(result) = super::dispatch::if_current(
                || current(state, &history, &target, asked) && history.stream.peek().connected,
                || async {
                    match &target.action {
                        Action::Edit { message, .. } => {
                            api::rewind_owned_message(&target.agent, message)
                                .await
                                .map(|()| None)
                        }
                        Action::Fork { seq, .. } => {
                            api::duplicate_agent(&target.agent, None, Some(*seq))
                                .await
                                .map(Some)
                        }
                        Action::Continue { fork, .. } => {
                            api::continue_conversation(fork, None).await.map(Some)
                        }
                        Action::DeleteQueued { .. } => {
                            unreachable!("queued deletion uses its scoped remover")
                        }
                        Action::ClearQueue => api::clear_inbox(&target.agent).await.map(|_| None),
                    }
                },
            )
            .await
            else {
                if let Ok(mut state) = state.try_write() {
                    state.release(
                        &target,
                        Some("Action not sent. Reconnect or select a live agent, then try again."),
                    );
                }
                return;
            };
            let admitted = current(state, &history, &target, asked);
            if let Ok(mut state) = state.try_write() {
                state.release(&target, (!admitted).then_some("The target changed. The result was not applied here; inspect its current state."));
            }
            if !admitted {
                return;
            }
            match result {
                Err(error) => {
                    state.write().error = Some(match target.action {
                        Action::Edit { .. } => api::revert_error_message(&error),
                        Action::Fork { .. } | Action::Continue { .. } => api::duplicate_error_message(&error),
                        Action::DeleteQueued { .. } => "Could not delete the queued item.".into(),
                        Action::ClearQueue => "Could not clear the queue. Some messages may already be processing; inspect the current queue before retrying.".into(),
                    });
                }
                Ok(response) => {
                    let mut expiry = None;
                    match target.action {
                        Action::Edit { text, .. } => {
                            let removed = history.actions.drafts.write().clear_chat(&target.agent);
                            actions::revoke(&removed);
                            history
                                .actions
                                .uploads
                                .write()
                                .retain(|(owner, _), _| owner != &target.agent);
                            history
                                .actions
                                .drafts
                                .write()
                                .set_chat_text(&target.agent, text);
                            history.actions.flow.write().waiting.remove(&target.agent);
                            expiry = state.write().notify(REWOUND_NOTICE, true);
                            super::focus_composer();
                        }
                        action @ (Action::Fork { .. } | Action::Continue { .. }) => {
                            let prefill = match action {
                                Action::Fork { prefill, .. } => prefill,
                                _ => None,
                            };
                            let Some(response) = response else {
                                return;
                            };
                            let id = response.id;
                            let node = AgentNode::new(
                                id.clone(),
                                response.title.unwrap_or_else(|| "Fork".into()),
                                None,
                                None,
                                None,
                            );
                            history
                                .actions
                                .graph
                                .write()
                                .nodes
                                .entry(id.clone())
                                .or_insert(node);
                            if let Some(text) = prefill {
                                history.actions.drafts.write().set_chat_text(&id, text);
                            }
                            history.actions.ui.write().selected_node = Some(id);
                            super::focus_composer();
                        }
                        Action::DeleteQueued { .. } => {
                            unreachable!("queued deletion uses its scoped remover")
                        }
                        Action::ClearQueue => {
                            state.write().notify(
                                "Queue cleared. Already processing messages are unchanged.",
                                false,
                            );
                        }
                    }
                    state.write().target = None;
                    if let Some(serial) = expiry {
                        gloo_timers::future::TimeoutFuture::new(REWOUND_NOTICE_MS).await;
                        if let Ok(mut state) = state.try_write() {
                            state.expire_notice(serial);
                        }
                    }
                }
            }
        });
    });
    let target = state.read().target.clone();
    let pending = state.read().pending;
    let error = state.read().error.clone();
    let notice = state.read().notice.clone();
    Controls {
        on_intent,
        feedback: rsx! { if let Some(notice) = notice { p { role: "status", "{notice}" } } },
        overlays: rsx! {
            if let Some(target) = target {
                DialogFrame { id: "production-history-action", title: match &target.action {
                    Action::Edit { .. } => "Rewind to edit this message", Action::Fork { .. } => "Fork from this message", Action::ClearQueue => "Clear queued messages", Action::DeleteQueued {..} => "Delete queued message", Action::Continue {..} => "Continue snapshot conversation",
                }, on_close: move |_| if !state.peek().pending { state.write().target = None; },
                    p { match &target.action {
                        Action::Edit { .. } => "This stops the current turn, removes this message and later history, and clears the queue. Your unsent text and staged files are replaced with this message. You can then edit and send; nothing reruns automatically.",
                        Action::Fork { prefill: Some(_), .. } => "Create a separate agent with history before this message and put the message in its composer. The original conversation stays unchanged.",
                        Action::Fork { .. } => "Create a separate agent including history through this message. The original conversation stays unchanged.",
                        Action::Continue {..} => "Create a persistent agent from this completed snapshot conversation. The original agent stays unchanged; nothing is sent automatically.",
                        Action::DeleteQueued { warning, .. } => warning.as_str(),
                        Action::ClearQueue => "Remove all queued messages for this agent, including messages from agents and other people. Pending callbacks may fail. Already processing messages are unchanged.",
                    } }
                    if let Some(error) = error { p { role: "alert", "{error}" } }
                    ActionButton { label: "Cancel", disabled: pending, onclick: move |_| state.write().target = None }
                    ActionButton { label: match &target.action { Action::Edit { .. } => "Rewind and edit", Action::Fork { .. } => "Create fork", Action::ClearQueue => "Clear queue", Action::DeleteQueued {..} => "Delete message", Action::Continue {..} => "Continue conversation" },
                        tone: ButtonTone::Danger, busy: pending, onclick: move |_| execute.call(()) }
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_owned_edit_and_fork_direction_are_distinct() {
        let rows: Vec<HistoryEntry> = serde_json::from_value(serde_json::json!([
            {"role":"User","content":[{"Text":"original"}],"created_at":1,"seq":5,"message_id":"human","msg_type":"standard","from":"user:owner:Person"},
            {"role":"Assistant","content":[{"Text":"reply"}],"created_at":2,"seq":6}
        ])).unwrap();
        assert!(
            matches!(action_for(&rows, "owner", ConversationIntent::BeginEdit("human".into())), Some(Action::Edit {message, text}) if message == "human" && text == "original")
        );
        assert!(action_for(
            &rows,
            "other",
            ConversationIntent::BeginEdit("human".into())
        )
        .is_none());
        assert_eq!(
            action_for(&rows, "owner", ConversationIntent::ForkFrom("human".into())),
            Some(Action::Fork {
                seq: 4,
                prefill: Some("original".into())
            })
        );
        assert_eq!(
            action_for(
                &rows,
                "owner",
                ConversationIntent::ForkFrom("history-6".into())
            ),
            Some(Action::Fork {
                seq: 6,
                prefill: None
            })
        );
        assert!(action_for(
            &rows,
            "owner",
            ConversationIntent::BeginEdit("history-6".into())
        )
        .is_none());
        assert!(action_for(
            &rows,
            "owner",
            ConversationIntent::ForkFrom("unknown".into())
        )
        .is_none());
    }

    #[test]
    fn continue_requires_canonical_terminal_ask_for_current_agent() {
        use crate::models::{AskedQuestion, Asker};
        let mut asked = AskedQuestionsState::default();
        asked.by_target.insert(
            "a".into(),
            vec![AskedQuestion {
                callback_id: "callback".into(),
                exchange_id: None,
                fork_id: "fork".into(),
                asker: Asker::User("u".into()),
                question: "question".into(),
                options: vec![],
                asked_at: 1.0,
                status: AskedQuestionStatus::Pending,
            }],
        );
        assert!(continuation_fork(&asked, "a", "callback").is_none());
        asked.by_target.get_mut("a").unwrap()[0].status = AskedQuestionStatus::Resolved {
            response: "answer".into(),
            options: vec![],
            at: 2.0,
        };
        assert_eq!(
            continuation_fork(&asked, "a", "callback"),
            Some("fork".into())
        );
        asked.by_target.get_mut("a").unwrap()[0].status = AskedQuestionStatus::Failed {
            reason: "failed".into(),
            at: 3.0,
        };
        assert_eq!(
            continuation_fork(&asked, "a", "callback"),
            Some("fork".into())
        );
        assert!(continuation_fork(&asked, "other", "callback").is_none());
        assert!(continuation_fork(&asked, "a", "forged").is_none());
    }

    fn pending_state() -> (State, Target) {
        let session = super::super::flow::Session {
            user: Some("u".into()),
            revision: 1,
        };
        let mut state = State::default();
        state.observe(session.clone(), Some("a".into()));
        let target = Target {
            agent: "a".into(),
            session,
            revision: state.revision,
            action: Action::ClearQueue,
        };
        state.target = Some(target.clone());
        state.pending = true;
        (state, target)
    }
    #[test]
    fn first_poll_disconnect_sends_nothing_and_releases_same_target_for_reconnect() {
        use std::{
            cell::Cell,
            future::Future,
            task::{Context, Poll, Waker},
        };
        let (mut state, target) = pending_state();
        let connected = Cell::new(true);
        let calls = Cell::new(0);
        let mut held = Box::pin(super::super::dispatch::if_current(
            || connected.get(),
            || async {
                calls.set(calls.get() + 1);
            },
        ));
        connected.set(false);
        assert!(matches!(
            held.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(None)
        ));
        assert_eq!(calls.get(), 0);
        state.release(&target, Some("Action not sent"));
        connected.set(true);
        state.observe(target.session.clone(), Some(target.agent.clone()));
        assert!(connected.get());
        assert!(!state.pending);
        assert!(state.target.as_ref() == Some(&target));
    }
    #[test]
    fn invalidated_completion_releases_lock_without_applying_or_unlocking_new_target() {
        let (mut state, target) = pending_state();
        state.release(&target, Some("Target terminated"));
        assert!(!state.pending);
        assert!(state.error.is_some());
        state.observe(target.session.clone(), Some("b".into()));
        let newer = Target {
            agent: "b".into(),
            revision: state.revision,
            ..target.clone()
        };
        state.target = Some(newer);
        state.pending = true;
        state.release(&target, Some("Old result"));
        assert!(state.pending);
        assert!(state.error.is_none());
    }

    #[test]
    fn rewound_notice_expires_without_clearing_newer_or_persistent_notices() {
        let mut state = State::default();
        let serial = state.notify(REWOUND_NOTICE, true).unwrap();
        state.expire_notice(serial);
        assert!(state.notice.is_none());

        let stale = state.notify(REWOUND_NOTICE, true).unwrap();
        assert!(state.notify("Queue cleared.", false).is_none());
        state.expire_notice(stale);
        assert_eq!(state.notice.as_deref(), Some("Queue cleared."));
    }

    #[test]
    fn selection_and_session_aba_invalidate_confirmation() {
        let session = super::super::flow::Session {
            user: Some("u".into()),
            revision: 1,
        };
        let mut state = State::default();
        state.observe(session.clone(), Some("a".into()));
        let revision = state.revision;
        state.observe(session.clone(), Some("b".into()));
        state.observe(session.clone(), Some("a".into()));
        assert_ne!(revision, state.revision);
        state.observe(
            super::super::flow::Session {
                revision: 2,
                ..session
            },
            Some("a".into()),
        );
        assert!(state.target.is_none());
        assert!(!state.pending);
    }
}
