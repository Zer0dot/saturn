//! One callback submission owner. Protected values never enter shared drafts/history.
use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::{
    answer_shortcut, HumanRequest, RequestState, TranscriptEntry,
};
use saturn_app_client::ui::{ActionButton, DialogFrame};

use super::{
    actions::{Actions, Delivery, ReservedSend},
    projection,
};
use crate::components::shell::question_answer::{
    build_batched_answer_payload, is_withheld, withheld_options, DECLINE_ANSWER,
};
use crate::models::{AskUserState, GithubCanGrant, PendingQuestion};
use crate::net::api;

#[derive(Default)]
pub(super) struct AnswerState {
    pub drafts: HashMap<String, Vec<String>>,
    pub errors: HashMap<String, String>,
    pub secure: Option<String>,
    declining: HashSet<String>,
}

impl AnswerState {
    fn request(
        &self,
        question: &PendingQuestion,
        pending: &AskUserState,
        can_grant: GithubCanGrant,
    ) -> HumanRequest {
        let id = &question.callback_id;
        let submitting = pending.submitting.contains(id);
        let mut request = projection::request(
            question,
            self.drafts.get(id).map(Vec::as_slice).unwrap_or(&[]),
            submitting,
            self.errors.get(id),
            can_grant,
        );
        if submitting && self.declining.contains(id) {
            request.state = RequestState::Declining;
        } else if submitting && question.purpose.is_none() {
            request.state = RequestState::Delivering;
        } else if !submitting
            && !projection::protected(question)
            && !question.is_tool_approval()
            && pending.deferred.contains(id)
        {
            request.state = RequestState::Minimized;
        }
        request
    }
}

fn answer_payload(
    question: &PendingQuestion,
    answers: &[String],
    decline: bool,
    can_grant: GithubCanGrant,
) -> Option<String> {
    if question.is_tool_approval() {
        return None;
    }
    if decline {
        return Some(DECLINE_ANSWER.into());
    }
    let withheld = withheld_options(question.purpose.as_deref(), &question.options, can_grant);
    if answers.len() != question.sub_questions.len().max(1)
        || answers
            .iter()
            .any(|answer| answer.trim().is_empty() || is_withheld(answer, &withheld))
    {
        return None;
    }
    Some(if question.sub_questions.is_empty() {
        answers[0].clone()
    } else {
        build_batched_answer_payload(&question.sub_questions, answers)
    })
}

#[derive(Clone, Copy)]
pub(super) struct Answers {
    pub state: Signal<AnswerState>,
    pub pending: Signal<AskUserState>,
    pub can_grant: crate::net::github_grant::GithubGrantStatus,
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
        if projection::protected(&question)
            || question.is_tool_approval()
            || self.pending.peek().submitting.contains(&id)
        {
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

    pub fn set_minimized(mut self, id: String, minimized: bool) {
        if !self.actions.live()
            || self.pending.peek().submitting.contains(&id)
            || !self.questions().iter().any(|question| {
                question.callback_id == id
                    && !projection::protected(question)
                    && !question.is_tool_approval()
            })
        {
            return;
        }
        if minimized {
            self.pending.write().deferred.insert(id);
        } else {
            self.pending.write().deferred.remove(&id);
        }
    }

    pub fn submit(self, id: String, secure_answers: Option<Vec<String>>) -> bool {
        self.send(id, secure_answers, false)
    }

    pub fn decline(self, id: String) -> bool {
        self.send(id, None, true)
    }

    fn send(mut self, id: String, secure_answers: Option<Vec<String>>, decline: bool) -> bool {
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
        if !decline && secure != secure_answers.is_some() {
            return false;
        }
        let answers = if decline {
            Vec::new()
        } else {
            secure_answers.unwrap_or_else(|| {
                self.state
                    .peek()
                    .drafts
                    .get(&id)
                    .cloned()
                    .unwrap_or_default()
            })
        };
        let Some(payload) = answer_payload(&question, &answers, decline, self.can_grant.peek())
        else {
            return false;
        };
        if !self.pending.write().claim_submit(&id) {
            return false;
        }
        self.state.write().errors.remove(&id);
        let session = self.actions.flow.peek().session.clone();
        if decline {
            self.state.write().declining.insert(id.clone());
        }
        let ordinary = !decline && question.purpose.is_none();
        let mut actions = self.actions;
        let serial = if ordinary {
            let serial = actions.flow.write().serial();
            let text = answers.join("\n\n");
            actions.begin_echo(
                serial,
                &session,
                &question.agent_id,
                Some(&id),
                text,
                Vec::new(),
            );
            Some(serial)
        } else {
            None
        };
        spawn(async move {
            let delivery = if let Some(serial) = serial {
                self.actions
                    .reserved_delivery(
                        serial,
                        ReservedSend {
                            agent: &question.agent_id,
                            payload: &payload,
                            attachments: &[],
                            callback: Some(&id),
                        },
                        &session,
                        || self.dispatch_current(&session, &question),
                    )
                    .await
            } else {
                let response = super::dispatch::if_current(
                    || self.dispatch_current(&session, &question),
                    || async {
                        if decline && secure {
                            api::decline_credential(&question.agent_id, &id).await
                        } else {
                            api::send_priority_message(&question.agent_id, &payload, &[], Some(&id))
                                .await
                        }
                    },
                )
                .await;
                let Some(response) = response else {
                    if self.actions.session_current(&session) {
                        if let Ok(mut pending) = self.pending.try_write() {
                            pending.release_submit(&id);
                        }
                        if let Ok(mut state) = self.state.try_write() {
                            state.declining.remove(&id);
                        }
                    }
                    return;
                };
                if response.is_ok() {
                    Delivery::Accepted
                } else {
                    Delivery::Unconfirmed
                }
            };
            if !self.actions.session_current(&session)
                || !self.actions.live()
                || self.pending.try_peek().is_err()
                || self.state.try_peek().is_err()
            {
                return;
            }
            match delivery {
                Delivery::Accepted => {
                    self.pending.write().remove_pending(&id);
                    self.state.write().drafts.remove(&id);
                    self.state.write().errors.remove(&id);
                    self.state.write().declining.remove(&id);
                    if self.state.peek().secure.as_deref() == Some(&id) {
                        self.state.write().secure = None;
                    }
                }
                Delivery::Rejected | Delivery::Unconfirmed | Delivery::UnconfirmedAfterRewind => {
                    self.pending.write().release_submit(&id);
                    self.state.write().declining.remove(&id);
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
                        self.state.write().errors.insert(id, if decline { "Refusal was not confirmed. Check whether another person resolved the request before retrying.".into() }
                            else if secure { "Protected submission was not confirmed. Re-enter the value to retry.".into() }
                            else if delivery == Delivery::Rejected { "Answer could not be submitted. Check whether another person answered before retrying.".into() }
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
        let can_grant = self.can_grant.read();
        self.questions()
            .iter()
            .filter(|question| question.agent_id == agent)
            .map(|question| TranscriptEntry::Request(state.request(question, &pending, can_grant)))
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
    let declining = submitting && owner.state.read().declining.contains(&id);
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
    let decline_id = id.clone();
    let on_decline = use_callback(move |_| {
        if owner.decline(decline_id.clone()) {
            let length = values.peek().len();
            values.set(vec![String::new(); length]);
        }
    });
    let on_submit = use_callback(move |_| {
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
            ActionButton { label: "Submit securely", disabled: !can_submit, busy: submitting && !declining,
                onclick: move |_| on_submit.call(())
            }
            ActionButton { label: "Refuse to answer", disabled: submitting, busy: declining,
                onclick: move |_| on_decline.call(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::SubQuestion;
    use saturn_app_client::surfaces::conversation::RequestContent;

    fn question() -> PendingQuestion {
        PendingQuestion {
            agent_id: "agent".into(),
            agent_title: "Agent".into(),
            callback_id: "callback".into(),
            question: "Choose a path".into(),
            options: vec!["Accept".into()],
            sub_questions: vec![],
            target_user: None,
            purpose: None,
            created_at: 1.0,
        }
    }

    #[test]
    fn tool_approval_ignores_question_options_drafts_and_generic_refusal() {
        let mut question = question();
        question.purpose = Some(crate::models::TOOL_APPROVAL_PURPOSE.into());
        question.question = "Tool preview: [redacted]".into();
        let drafts = vec!["Allow once".into()];
        let can_grant = GithubCanGrant::default();
        assert!(answer_payload(&question, &drafts, false, can_grant).is_none());
        assert!(answer_payload(&question, &[], true, can_grant).is_none());
        let request = projection::request(&question, &drafts, false, None, can_grant);
        assert!(
            matches!(request.content, RequestContent::ToolApproval { ref preview }
            if preview == "Tool preview: [redacted]")
        );
        assert!(!request.can_submit());
        let rows = projection::needs_you(&[question]);
        assert_eq!(rows[0].oldest_request_id, request.id);
        assert_eq!(rows[0].safe_preview, "Tool approval");
    }

    #[test]
    fn repo_grant_approve_is_withheld_only_when_the_server_says_no() {
        let mut question = question();
        question.options = vec!["Approve".into(), "Deny".into()];
        question.purpose = Some("github_repo_grant".into());
        let denied = GithubCanGrant::Denied;
        let approve = |question: &PendingQuestion, answer: &str, can: GithubCanGrant| {
            answer_payload(question, &[answer.into()], false, can)
        };
        assert!(approve(&question, "Approve", denied).is_none());
        assert!(approve(&question, "Approve", GithubCanGrant::Checking).is_none());
        assert_eq!(
            approve(&question, "Deny", GithubCanGrant::Checking).as_deref(),
            Some("Deny")
        );
        assert!(
            approve(&question, "  approve ", denied).is_none(),
            "typed approval is the same answer"
        );
        assert_eq!(approve(&question, "Deny", denied).as_deref(), Some("Deny"));
        assert_eq!(
            answer_payload(&question, &[], true, denied).as_deref(),
            Some(DECLINE_ANSWER)
        );
        assert_eq!(
            approve(&question, "Approve", GithubCanGrant::Allowed).as_deref(),
            Some("Approve")
        );
        assert_eq!(
            approve(&question, "Approve", GithubCanGrant::Unknown).as_deref(),
            Some("Approve")
        );

        let request = AnswerState::default().request(&question, &AskUserState::default(), denied);
        let RequestContent::Questions(shown) = &request.content else {
            panic!("ordinary request")
        };
        assert_eq!(shown[0].options, ["Approve", "Deny"]);
        assert_eq!(shown[0].withheld, ["Approve"]);

        question.purpose = None;
        assert_eq!(
            approve(&question, "Approve", denied).as_deref(),
            Some("Approve")
        );
    }

    #[test]
    fn refusal_uses_the_bare_canonical_payload_not_draft_or_batch_answers() {
        let mut question = question();
        assert_eq!(
            answer_payload(&question, &[], true, GithubCanGrant::default()).as_deref(),
            Some(DECLINE_ANSWER)
        );
        let draft = vec!["An unfinished answer".into()];
        assert_eq!(
            answer_payload(&question, &draft, true, GithubCanGrant::default()).as_deref(),
            Some(DECLINE_ANSWER)
        );
        question.sub_questions = vec![
            SubQuestion {
                question: "First".into(),
                options: vec![],
            },
            SubQuestion {
                question: "Second".into(),
                options: vec![],
            },
        ];
        assert_eq!(
            answer_payload(&question, &draft, true, GithubCanGrant::default()).as_deref(),
            Some(DECLINE_ANSWER)
        );
        assert!(answer_payload(&question, &draft, false, GithubCanGrant::default()).is_none());
        let answers = vec!["One".into(), "Two".into()];
        let payload =
            answer_payload(&question, &answers, false, GithubCanGrant::default()).unwrap();
        let batch: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(batch[0]["answer"], "One");
        assert_eq!(batch[1]["answer"], "Two");
        question.purpose = Some("mcp_credential".into());
        assert_eq!(
            answer_payload(&question, &answers, true, GithubCanGrant::default()).as_deref(),
            Some(DECLINE_ANSWER)
        );
    }

    #[test]
    fn minimizing_preserves_pending_identity_and_draft_until_restore_or_settlement() {
        let question = question();
        let mut pending = AskUserState::default();
        pending.upsert_for_user(question.clone(), Some("person"));
        let mut state = AnswerState::default();
        state
            .drafts
            .insert(question.callback_id.clone(), vec!["Kept draft".into()]);
        let before = state.request(&question, &pending, GithubCanGrant::default());
        pending.deferred.insert(question.callback_id.clone());
        let minimized = state.request(&question, &pending, GithubCanGrant::default());
        assert_eq!(before.id, minimized.id);
        assert!(minimized.state == RequestState::Minimized);
        assert_eq!(
            pending.questions_for_user(Some("person")),
            vec![question.clone()]
        );
        assert_eq!(state.drafts[&question.callback_id], vec!["Kept draft"]);
        let refresh = pending.begin_refresh(Some("person"));
        pending.reconcile_refresh(refresh, vec![question.clone()], Some("person"));
        assert!(
            state
                .request(&question, &pending, GithubCanGrant::default())
                .state
                == RequestState::Minimized
        );
        pending.deferred.remove(&question.callback_id);
        let restored = state.request(&question, &pending, GithubCanGrant::default());
        assert!(restored.state == RequestState::Pending);
        assert!(
            matches!(restored.content, RequestContent::Questions(questions) if questions[0].draft == "Kept draft")
        );
        assert!(pending.claim_submit(&question.callback_id));
        assert!(!pending.claim_submit(&question.callback_id));
        let delivering = state.request(&question, &pending, GithubCanGrant::default());
        assert!(delivering.state == RequestState::Delivering && !delivering.can_submit());
        state.declining.insert(question.callback_id.clone());
        assert!(
            state
                .request(&question, &pending, GithubCanGrant::default())
                .state
                == RequestState::Declining
        );
        pending.release_submit(&question.callback_id);
        state.declining.remove(&question.callback_id);
        state.errors.insert(
            question.callback_id.clone(),
            "Refusal was not confirmed".into(),
        );
        assert!(matches!(
            state
                .request(&question, &pending, GithubCanGrant::default())
                .state,
            RequestState::Failed(_)
        ));
        assert_eq!(state.drafts[&question.callback_id], vec!["Kept draft"]);
        pending.remove_pending(&question.callback_id);
        assert!(pending.questions_for_user(Some("person")).is_empty());
        assert!(!pending.deferred.contains(&question.callback_id));
    }

    #[test]
    fn protected_request_can_decline_but_cannot_minimize() {
        let mut question = question();
        question.purpose = Some("integration_credential".into());
        let mut pending = AskUserState::default();
        pending.deferred.insert(question.callback_id.clone());
        let mut state = AnswerState::default();
        assert!(
            state
                .request(&question, &pending, GithubCanGrant::default())
                .state
                == RequestState::Pending
        );
        pending.claim_submit(&question.callback_id);
        assert!(
            state
                .request(&question, &pending, GithubCanGrant::default())
                .state
                == RequestState::Submitting
        );
        state.declining.insert(question.callback_id.clone());
        assert!(
            state
                .request(&question, &pending, GithubCanGrant::default())
                .state
                == RequestState::Declining
        );
    }
}
