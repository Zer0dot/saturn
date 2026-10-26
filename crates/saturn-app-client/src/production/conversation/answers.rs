//! One callback submission owner. Protected values never enter shared drafts/history.
use std::collections::HashMap;

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::{answer_shortcut, TranscriptEntry};
use saturn_app_client::ui::{ActionButton, DialogFrame};

use super::{actions::Actions, projection};
use crate::components::shell::question_answer::build_batched_answer_payload;
use crate::models::{AskUserState, PendingQuestion};
use crate::net::api;

#[derive(Default)]
pub(super) struct AnswerState {
    pub drafts: HashMap<String, Vec<String>>,
    pub errors: HashMap<String, String>,
    pub secure: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) struct Answers {
    pub state: Signal<AnswerState>,
    pub pending: Signal<AskUserState>,
    pub actions: Actions,
}

impl Answers {
    pub fn questions(&self) -> Vec<PendingQuestion> {
        let user = self
            .actions
            .user
            .read()
            .user
            .as_ref()
            .map(|user| user.id.clone());
        self.pending.read().questions_for_user(user.as_deref())
    }

    pub fn change(mut self, id: String, index: usize, text: String) {
        let Some(question) = self
            .questions()
            .into_iter()
            .find(|question| question.callback_id == id)
        else {
            return;
        };
        // An injected/stale ordinary text intent must never handle a credential purpose.
        if projection::protected(&question) || self.pending.peek().submitting.contains(&id) {
            return;
        }
        let length = question.sub_questions.len().max(1);
        if index >= length {
            return;
        }
        self.state
            .write()
            .drafts
            .entry(id)
            .or_insert_with(|| vec![String::new(); length])[index] = text;
    }

    fn dispatch_current(&self, session: &super::flow::Session, question: &PendingQuestion) -> bool {
        self.actions.session_current(session)
            && self.actions.live()
            && self.actions.send_capable(&question.agent_id)
            && self.state.try_peek().is_ok()
            && self.pending.try_peek().is_ok_and(|pending| {
                pending.submitting.contains(&question.callback_id)
                    && pending
                        .questions_for_user(session.user.as_deref())
                        .iter()
                        .any(|current| current == question)
            })
    }

    pub fn submit(mut self, id: String, secure_answers: Option<Vec<String>>) -> bool {
        if !self
            .actions
            .session_current(&self.actions.flow.peek().session)
        {
            return false;
        }
        let Some(question) = self
            .questions()
            .into_iter()
            .find(|question| question.callback_id == id)
        else {
            return false;
        };
        let secure = projection::protected(&question);
        if secure != secure_answers.is_some() {
            return false;
        }
        let answers = secure_answers.unwrap_or_else(|| {
            self.state
                .peek()
                .drafts
                .get(&id)
                .cloned()
                .unwrap_or_default()
        });
        if answers.len() != question.sub_questions.len().max(1)
            || answers.iter().any(|answer| answer.trim().is_empty())
        {
            return false;
        }
        if !self.pending.write().claim_submit(&id) {
            return false;
        }
        self.state.write().errors.remove(&id);
        let session = self.actions.flow.peek().session.clone();
        let payload = if question.sub_questions.is_empty() {
            answers[0].clone()
        } else {
            build_batched_answer_payload(&question.sub_questions, &answers)
        };
        // No pending bubble here: the server's redacted/canonical row is the only
        // transcript source for callback answers. Especially never push credential data.
        spawn(async move {
            let Some(response) = super::dispatch::if_current(
                || self.dispatch_current(&session, &question),
                || api::send_priority_message(&question.agent_id, &payload, &[], Some(&id)),
            )
            .await
            else {
                if !self.actions.session_current(&session) {
                    return;
                }
                if let Ok(mut pending) = self.pending.try_write() {
                    pending.release_submit(&id);
                }
                return;
            };
            if !self.actions.session_current(&session)
                || !self.actions.live()
                || self.pending.try_peek().is_err()
                || self.state.try_peek().is_err()
            {
                return;
            }
            match response {
                Ok(()) => {
                    self.pending.write().remove_pending(&id);
                    self.state.write().drafts.remove(&id);
                    self.state.write().errors.remove(&id);
                    if self.state.peek().secure.as_deref() == Some(&id) {
                        self.state.write().secure = None;
                    }
                }
                Err(_) => {
                    self.pending.write().release_submit(&id);
                    // Reconcile first-answer-wins from the canonical pending route. Its
                    // session revision/tombstones prevent stale callback resurrection.
                    let refresh = self.pending.write().begin_refresh(session.user.as_deref());
                    let callbacks = api::fetch_pending_callbacks().await;
                    if !self.actions.session_current(&session)
                        || !self.actions.live()
                        || self.pending.try_peek().is_err()
                        || self.state.try_peek().is_err()
                    {
                        return;
                    }
                    if let Ok(callbacks) = callbacks {
                        let graph = self.actions.graph.peek();
                        let questions = callbacks
                            .into_iter()
                            .filter_map(|callback| {
                                let title = callback
                                    .asker
                                    .id
                                    .as_ref()
                                    .and_then(|id| graph.nodes.get(id))
                                    .map(|node| node.title.clone())
                                    .unwrap_or_default();
                                callback.into_question(title)
                            })
                            .collect();
                        drop(graph);
                        self.pending.write().reconcile_refresh(
                            refresh,
                            questions,
                            session.user.as_deref(),
                        );
                    }
                    if self
                        .questions()
                        .iter()
                        .any(|question| question.callback_id == id)
                    {
                        self.state.write().errors.insert(id, if secure { "Protected submission was not confirmed. Re-enter the value to retry.".into() }
                            else { "Answer was not confirmed. Check whether another person answered before retrying.".into() });
                    }
                }
            }
        });
        true
    }

    pub fn entries(&self, agent: &str) -> Vec<TranscriptEntry> {
        let state = self.state.read();
        let pending = self.pending.read();
        self.questions()
            .iter()
            .filter(|question| question.agent_id == agent)
            .map(|question| {
                TranscriptEntry::Request(projection::request(
                    question,
                    state
                        .drafts
                        .get(&question.callback_id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                    pending.submitting.contains(&question.callback_id),
                    state.errors.get(&question.callback_id),
                ))
            })
            .collect()
    }

    pub fn open_secure(mut self, id: String) {
        if self
            .questions()
            .iter()
            .any(|question| question.callback_id == id && projection::protected(question))
        {
            self.state.write().secure = Some(id);
        }
    }
}

#[component]
pub(super) fn SecureForm(question: PendingQuestion, answers: AnswersProps) -> Element {
    let owner = answers.0;
    // Scope-local only; keyed by user revision+callback at the call site. Never
    // copied to DraftsState, AnswerState, PendingSendsState, clipboard or logs.
    let mut values = use_signal(|| vec![String::new(); question.sub_questions.len().max(1)]);
    let id = question.callback_id.clone();
    let submitting = owner.pending.read().submitting.contains(&id);
    let prompts = if question.sub_questions.is_empty() {
        vec![question.question.clone()]
    } else {
        question
            .sub_questions
            .iter()
            .map(|sub| sub.question.clone())
            .collect()
    };
    let error = owner.state.read().errors.get(&id).cloned();
    let can_submit = !submitting && values.read().iter().all(|value| !value.trim().is_empty());
    let mut close = owner;
    let submit = owner;
    let on_submit = EventHandler::new(move |_| {
        if can_submit && submit.submit(id.clone(), Some(values.peek().clone())) {
            let length = values.peek().len();
            values.set(vec![String::new(); length]);
        }
    });
    rsx! {
        DialogFrame { id: "production-protected-request", title: "Protected credential request",
            on_close: move |_| { close.state.write().secure = None; },
            p { "Values are submitted securely to the existing credential callback, never added to the conversation." }
            for (index, prompt) in prompts.iter().enumerate() {
                label { r#for: format!("secure-value-{index}"), "{prompt}" }
                input { id: format!("secure-value-{index}"), r#type: "password", autocomplete: "off", disabled: submitting,
                    value: values.read()[index].clone(),
                    onkeydown: move |event: KeyboardEvent| {
                        if event.key() == Key::Enter && answer_shortcut(event.modifiers().ctrl(), event.modifiers().shift() || event.modifiers().alt() || event.modifiers().meta(), event.is_auto_repeating(), event.is_composing()) {
                            event.prevent_default(); event.stop_propagation();
                            on_submit.call(());
                        }
                    },
                    oninput: move |event| { values.write()[index] = event.value(); }
                }
            }
            if let Some(error) = error { p { role: "alert", "{error}" } }
            ActionButton { label: "Submit securely", disabled: !can_submit, busy: submitting,
                onclick: move |_| on_submit.call(())
            }
        }
    }
}

// Dioxus props compare signal identity, not state values.
#[derive(Clone, Copy)]
pub(super) struct AnswersProps(pub Answers);
impl PartialEq for AnswersProps {
    fn eq(&self, other: &Self) -> bool {
        self.0.state == other.0.state && self.0.pending == other.0.pending
    }
}
