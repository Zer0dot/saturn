//! Verified read-only-context asks use the existing ephemeral ask API.
use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;
use saturn_app_client::ui::{ActionButton, DialogFrame};

use super::{actions::Actions, flow::Session, timeline::Timed};
use crate::models::{
    AskedQuestion, AskedQuestionStatus, AskedQuestionsState, Asker, HistoryStreamState,
    ASKED_PAGE_SIZE,
};
use crate::net::api;

#[derive(Default)]
pub(super) struct AskState {
    pub target: Option<String>,
    pub error: Option<String>,
    pub loading: bool,
    pub history_error: Option<String>,
    session: Option<Session>,
}

#[derive(Clone, Copy)]
pub(super) struct Asks {
    pub state: Signal<AskState>,
    pub asked: Signal<AskedQuestionsState>,
    pub actions: Actions,
    pub history: Signal<HistoryStreamState>,
    pub retry: Signal<u64>,
}

impl Asks {
    fn capable(&self, target: &str) -> bool {
        self.actions.graph.try_peek().is_ok_and(|graph| {
            graph
                .nodes
                .get(target)
                .is_some_and(|node| !node.id.starts_with("local-") && !node.is_ephemeral())
        })
    }

    fn dispatch_current(&self, ticket: &super::flow::Ticket, target: &str) -> bool {
        self.actions.ticket_current(ticket)
            && self.actions.live()
            && self.capable(target)
            && self.state.try_peek().is_ok()
            && self.asked.try_peek().is_ok()
    }

    pub fn submit(mut self, target: String) {
        if !self
            .actions
            .session_current(&self.actions.flow.peek().session)
        {
            return;
        }
        if !self
            .actions
            .graph
            .peek()
            .nodes
            .get(&target)
            .is_some_and(|node| !node.id.starts_with("local-") && !node.is_ephemeral())
        {
            return;
        }
        let text = self
            .actions
            .drafts
            .peek()
            .ask_text(&target)
            .trim()
            .to_owned();
        if text.is_empty() {
            return;
        }
        let key = format!("ask:{target}");
        let Some(ticket) = self.actions.flow.write().begin(&key, false) else {
            return;
        };
        self.state.write().error = None;
        spawn(async move {
            let Some(response) = super::dispatch::if_current(
                || self.dispatch_current(&ticket, &target),
                || api::ask_agent(&target, &text, &[]),
            )
            .await
            else {
                if self.actions.ticket_current(&ticket) && self.actions.live() {
                    self.actions.flow.write().finish(
                        &ticket,
                        Some("Ask cancelled because its owner changed. Draft kept.".into()),
                        false,
                    );
                }
                return;
            };
            if !self.actions.ticket_current(&ticket)
                || !self.actions.live()
                || self.state.try_peek().is_err()
                || self.asked.try_peek().is_err()
            {
                return;
            }
            match response {
                Ok(response) => {
                    let asker = ticket
                        .session
                        .user
                        .clone()
                        .map(Asker::User)
                        .unwrap_or(Asker::System);
                    self.asked.write().push(
                        target.clone(),
                        AskedQuestion {
                            callback_id: response.callback_id,
                            asker,
                            fork_id: response.fork_id,
                            question: text.clone(),
                            options: vec![],
                            // AskedQuestionRow hydration and existing SSE both use millis.
                            asked_at: js_sys::Date::now(),
                            status: AskedQuestionStatus::Pending,
                        },
                    );
                    if self.actions.drafts.peek().ask_text(&target).trim() == text {
                        self.actions.drafts.write().clear_ask(&target);
                    }
                    if self.state.peek().target.as_ref() == Some(&target) {
                        self.state.write().target = None;
                    }
                    self.actions.flow.write().finish(&ticket, None, false);
                }
                Err(_) => {
                    self.state.write().error = Some(
                        "Ask was not confirmed. Draft kept; inspect the asks before retrying."
                            .into(),
                    );
                    self.actions.flow.write().finish(
                        &ticket,
                        Some("Ask was not confirmed.".into()),
                        false,
                    );
                }
            }
        });
    }

    pub fn load_older(mut self, target: String) {
        if !self
            .actions
            .session_current(&self.actions.flow.peek().session)
        {
            return;
        }
        if self.state.peek().loading {
            return;
        }
        let page = self
            .asked
            .peek()
            .pages
            .get(&target)
            .cloned()
            .unwrap_or_default();
        if page.initial_loaded && !page.has_more {
            return;
        }
        self.state.write().loading = true;
        self.state.write().history_error = None;
        let session = self.actions.flow.peek().session.clone();
        let epoch = self.history.peek().epoch(&target);
        spawn(async move {
            let result = api::fetch_asked_questions(
                &target,
                ASKED_PAGE_SIZE as u32,
                page.next_offset as u32,
            )
            .await;
            if !self.actions.session_current(&session) {
                return;
            }
            self.state.write().loading = false;
            if self.history.peek().epoch(&target) != epoch {
                return;
            }
            match result {
                Ok(rows) => self.asked.write().hydrate_page(
                    target,
                    rows.into_iter().map(Into::into).collect(),
                    ASKED_PAGE_SIZE,
                ),
                Err(_) => {
                    self.state.write().history_error =
                        Some("Could not load older asks. Retry using Load older asks.".into())
                }
            }
        });
    }

    pub fn entries(&self, target: &str) -> Vec<Timed<TranscriptEntry>> {
        let asked = self.asked.read();
        let graph = self.actions.graph.read();
        let mut rows = asked.by_target.get(target).cloned().unwrap_or_default();
        rows.sort_by(|a, b| {
            a.asked_at
                .total_cmp(&b.asked_at)
                .then(a.callback_id.cmp(&b.callback_id))
        });
        let respondent = graph
            .nodes
            .get(target)
            .map(|node| node.title.clone())
            .unwrap_or_else(|| target.to_owned());
        let mut entries = Vec::new();
        for question in rows {
            let name = match &question.asker {
                Asker::User(_) => "Person".into(),
                Asker::Agent(id) => graph
                    .nodes
                    .get(id)
                    .map(|node| node.title.clone())
                    .unwrap_or_else(|| id.clone()),
                Asker::System => "Schedule".into(),
            };
            entries.extend(project_ask(question, name, respondent.clone()));
        }
        entries
    }
}

fn ask_event(id: String, arrival_label: String, detail: ActivityDetail) -> TranscriptEntry {
    TranscriptEntry::Activity(ActivityBlock {
        id: id.clone(),
        events: vec![ActivityEvent {
            id,
            arrival_label,
            detail,
        }],
    })
}

pub(super) fn project_ask(
    question: AskedQuestion,
    name: String,
    respondent: String,
) -> Vec<Timed<TranscriptEntry>> {
    let id = format!("ask-{}", question.callback_id);
    let resolved = matches!(&question.status, AskedQuestionStatus::Resolved { .. });
    let mut entries = vec![Timed::millis(
        question.asked_at,
        ask_event(
            id.clone(),
            format!("{name} asked {respondent}"),
            ActivityDetail::Ask(AgentAsk {
                failure: None,
                continue_id: None,
                asker: name.clone(),
                respondent: respondent.clone(),
                question: question.question.clone(),
                answer: None,
                delivery: AskDelivery::Snapshot,
                presentation: AskPresentation::SeparateQuestion {
                    answer_follows: resolved,
                },
            }),
        ),
    )];
    // Terminal updates are a NEW event at their canonical terminal timestamp.
    // They never rewrite the original arrival label or fold a later answer back
    // across intervening human/assistant history into the question disclosure.
    match question.status {
        AskedQuestionStatus::Resolved { response, at, .. } => entries.push(Timed::millis(
            at.max(question.asked_at),
            ask_event(
                format!("{id}-answer"),
                format!("{respondent} answered {name}"),
                ActivityDetail::Ask(AgentAsk {
                    failure: None,
                    continue_id: Some(question.callback_id.clone()),
                    asker: name,
                    respondent,
                    question: question.question,
                    answer: Some(response),
                    delivery: AskDelivery::Snapshot,
                    presentation: AskPresentation::SeparateAnswer,
                }),
            ),
        )),
        AskedQuestionStatus::Failed { at, reason } => entries.push(Timed::millis(
            at.max(question.asked_at),
            ask_event(
                format!("{id}-failed"),
                format!("{name}'s ask failed"),
                ActivityDetail::Ask(AgentAsk {
                    failure: Some(
                        crate::helpers::format::friendly_callback_reason(&reason).to_owned(),
                    ),
                    continue_id: Some(question.callback_id.clone()),
                    asker: name,
                    respondent,
                    question: question.question,
                    answer: None,
                    delivery: AskDelivery::Snapshot,
                    presentation: AskPresentation::SeparateFailure,
                }),
            ),
        )),
        AskedQuestionStatus::Pending => {}
    }
    entries
}

pub(super) fn use_asks(actions: Actions) -> Asks {
    let mut state = use_signal(AskState::default);
    let session = actions.flow.peek().session.clone();
    if state.peek().session.as_ref() != Some(&session) {
        state.set(AskState {
            session: Some(session),
            ..AskState::default()
        });
    }
    let retry = use_signal(|| 0_u64);
    let asked = use_context::<Signal<AskedQuestionsState>>();
    let history = use_context::<Signal<HistoryStreamState>>();
    let key = use_memo(move || {
        let target = actions.ui.read().selected_node.clone().unwrap_or_default();
        let epoch = history.read().epoch(&target);
        let online = history.read().connected;
        (
            target,
            epoch,
            online,
            actions.flow.read().session.clone(),
            *retry.read(),
        )
    });
    let mut asks = Asks {
        state,
        asked,
        actions,
        history,
        retry,
    };
    use_resource(move || {
        let (target, epoch, online, session, _) = key();
        async move {
            if target.is_empty() || target.starts_with("local-") || !online {
                return;
            }
            let result = api::fetch_asked_questions(&target, ASKED_PAGE_SIZE as u32, 0).await;
            if !actions.session_current(&session) || history.peek().epoch(&target) != epoch {
                return;
            }
            match result {
                Ok(rows) => {
                    asks.state.write().history_error = None;
                    let rows = rows.into_iter().map(Into::into).collect();
                    let loaded = asks
                        .asked
                        .peek()
                        .pages
                        .get(&target)
                        .is_some_and(|page| page.initial_loaded);
                    if loaded {
                        asks.asked.write().merge_refresh(target, rows);
                    } else {
                        asks.asked
                            .write()
                            .hydrate_page(target, rows, ASKED_PAGE_SIZE);
                    }
                }
                Err(_) => {
                    asks.state.write().history_error =
                        Some("Could not load asks. Retry loading asks.".into())
                }
            }
        }
    });
    Asks {
        state,
        asked,
        actions,
        history,
        retry,
    }
}

#[derive(Clone, Copy)]
pub(super) struct AsksProps(pub Asks);
impl PartialEq for AsksProps {
    fn eq(&self, other: &Self) -> bool {
        self.0.state == other.0.state
    }
}

#[component]
pub(super) fn AskForm(target: String, asks: AsksProps) -> Element {
    let mut owner = asks.0;
    let busy = owner.actions.flow.read().busy(&format!("ask:{target}"));
    let text = owner.actions.drafts.read().ask_text(&target).to_owned();
    let error = owner.state.read().error.clone();
    let title = owner
        .actions
        .graph
        .read()
        .nodes
        .get(&target)
        .map(|node| format!("Ask {}", node.title))
        .unwrap_or_else(|| "Ask agent".into());
    let change_target = target.clone();
    rsx! {
        DialogFrame { id: "production-ask-agent", title,
            on_close: move |_| { owner.state.write().target = None; },
            p { "Ask a read-only snapshot of this agent's context. This does not interrupt its work." }
            label { r#for: "production-ask-text", "Question" }
            textarea { id: "production-ask-text", value: text.clone(), disabled: busy,
                oninput: move |event| { owner.actions.drafts.write().set_ask_text(&change_target, event.value()); }
            }
            if let Some(error) = error { p { role: "alert", "{error}" } }
            ActionButton { label: "Ask", disabled: busy || text.trim().is_empty(), busy,
                onclick: move |_| owner.submit(target.clone()) }
        }
    }
}

#[cfg(test)]
mod chronology_tests {
    use super::*;
    fn question(status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            callback_id: "stable-callback".into(),
            asker: Asker::Agent("asker".into()),
            fork_id: "fork".into(),
            question: "Question".into(),
            options: vec![],
            asked_at: 1_000.0,
            status,
        }
    }
    fn block(entry: &Timed<TranscriptEntry>) -> &ActivityBlock {
        let TranscriptEntry::Activity(block) = &entry.value else {
            panic!("activity")
        };
        block
    }
    #[test]
    fn terminal_updates_preserve_question_identity_and_arrival_label() {
        let pending = project_ask(
            question(AskedQuestionStatus::Pending),
            "Asker".into(),
            "Target".into(),
        );
        let resolved = project_ask(
            question(AskedQuestionStatus::Resolved {
                response: "Answer".into(),
                options: vec![],
                at: 3_000.0,
            }),
            "Asker".into(),
            "Target".into(),
        );
        let failed = project_ask(
            question(AskedQuestionStatus::Failed {
                reason: "responder_terminated".into(),
                at: 4_000.0,
            }),
            "Asker".into(),
            "Target".into(),
        );
        assert_eq!(block(&pending[0]).id, block(&resolved[0]).id);
        assert_eq!(
            block(&pending[0]).events[0].arrival_label,
            block(&resolved[0]).events[0].arrival_label
        );
        assert_eq!(
            block(&pending[0]).events[0].arrival_label,
            block(&failed[0]).events[0].arrival_label
        );
        assert_eq!(block(&resolved[1]).id, "ask-stable-callback-answer");
        assert_eq!(resolved[1].at_ms, 3_000.0);
        assert_eq!(block(&failed[1]).id, "ask-stable-callback-failed");
        assert_eq!(failed[1].at_ms, 4_000.0);
        let ActivityDetail::Ask(ask) = &block(&failed[1]).events[0].detail else {
            panic!("failed Ask");
        };
        assert_eq!(ask.continue_id.as_deref(), Some("stable-callback"));
        assert_eq!(ask.presentation, AskPresentation::SeparateFailure);
        assert_eq!(
            ask.failure.as_deref(),
            Some(crate::helpers::format::friendly_callback_reason(
                "responder_terminated"
            ))
        );
        assert!(ask.answer.is_none());
        let ActivityDetail::Ask(pending) = &block(&pending[0]).events[0].detail else {
            panic!("pending Ask");
        };
        assert!(pending.continue_id.is_none());
    }
}
