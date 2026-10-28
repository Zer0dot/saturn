//! Verified read-only-context asks use the existing ephemeral ask API.
use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::{actions::Actions, flow::Session, timeline::Timed};
use crate::models::{
    AskedQuestion, AskedQuestionStatus, AskedQuestionsState, Asker, HistoryStreamState,
    ASKED_PAGE_SIZE,
};
use crate::net::api;

#[derive(Default)]
pub(super) struct AskState {
    pub docked: std::collections::HashMap<String, String>,
    pub errors: std::collections::HashMap<String, String>,
    loading: std::collections::HashMap<String, u64>,
    history_errors: std::collections::HashMap<String, String>,
    selected: Option<String>,
    generation: u64,
    session: Option<Session>,
}

impl AskState {
    fn current_read(&self, target: &str, generation: u64) -> bool {
        self.selected.as_deref() == Some(target) && self.generation == generation
    }
}

#[derive(Clone, Copy)]
pub(super) struct Asks {
    pub state: Signal<AskState>,
    pub asked: Signal<AskedQuestionsState>,
    pub actions: Actions,
    pub history: Signal<HistoryStreamState>,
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
            && self.actions.ui.peek().selected_node.as_deref() == Some(target)
            && self.state.try_peek().is_ok()
            && self.asked.try_peek().is_ok()
    }

    pub fn submit(mut self, target: String, source: String) {
        let Some(text) = ask_question(&source)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        if !self.actions.live()
            || !self.capable(&target)
            || self.actions.ui.peek().selected_node.as_ref() != Some(&target)
            || !self
                .actions
                .drafts
                .peek()
                .chat
                .get(&target)
                .is_none_or(|draft| draft.files.is_empty())
        {
            return;
        }
        let key = format!("ask:{target}");
        let Some(ticket) = self.actions.flow.write().begin(&key, false) else {
            return;
        };
        self.state.write().errors.remove(&target);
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
                            callback_id: response.callback_id.clone(),
                            asker,
                            fork_id: response.fork_id,
                            question: text.clone(),
                            options: vec![],
                            // AskedQuestionRow hydration and existing SSE both use millis.
                            asked_at: js_sys::Date::now(),
                            status: AskedQuestionStatus::Pending,
                        },
                    );
                    self.state
                        .write()
                        .docked
                        .insert(target.clone(), response.callback_id);
                    if self.actions.drafts.peek().chat_text(&target) == source {
                        self.actions
                            .drafts
                            .write()
                            .set_chat_text(&target, String::new());
                    }
                    self.actions.flow.write().finish(&ticket, None, false);
                }
                Err(_) => {
                    self.state.write().errors.insert(
                        target.clone(),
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
        if self.actions.ui.peek().selected_node.as_deref() != Some(target.as_str())
            || self.state.peek().loading.contains_key(&target)
        {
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
        let generation = self.state.peek().generation;
        self.state
            .write()
            .loading
            .insert(target.clone(), generation);
        self.state.write().history_errors.remove(&target);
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
            if self.state.peek().loading.get(&target) == Some(&generation) {
                self.state.write().loading.remove(&target);
            }
            if self.history.peek().epoch(&target) != epoch
                || !self.state.peek().current_read(&target, generation)
                || self.actions.ui.peek().selected_node.as_deref() != Some(target.as_str())
            {
                return;
            }
            match result {
                Ok(rows) => self.asked.write().hydrate_page(
                    target,
                    rows.into_iter().map(Into::into).collect(),
                    ASKED_PAGE_SIZE,
                ),
                Err(_) => {
                    self.state
                        .write()
                        .history_errors
                        .insert(target, "Could not load older asks.".into());
                }
            }
        });
    }

    pub fn pagination(&self, target: &str, mut cursor: OlderCursor) -> Option<OlderAsksDisplay> {
        let page = self
            .asked
            .read()
            .pages
            .get(target)
            .cloned()
            .unwrap_or_default();
        let state = self.state.read();
        let error = state.history_errors.get(target).cloned();
        let loading = state.loading.contains_key(target);
        if !page.has_more && error.is_none() && !loading {
            return None;
        }
        cursor.before_seq = None;
        cursor.offset = page.next_offset.min(u32::MAX as usize) as u32;
        Some(OlderAsksDisplay {
            cursor,
            has_older: !page.initial_loaded || page.has_more,
            loading,
            error,
        })
    }

    pub fn inline(&self, target: &str) -> Option<(String, AgentAsk)> {
        let state = self.state.read();
        let id = state.docked.get(target)?;
        let asked = self.asked.read();
        let question = asked
            .by_target
            .get(target)?
            .iter()
            .find(|question| &question.callback_id == id)?;
        let respondent = self.actions.graph.read().nodes.get(target)?.title.clone();
        let (answer, failure) = match &question.status {
            AskedQuestionStatus::Pending => (None, None),
            AskedQuestionStatus::Resolved { response, .. } => (Some(response.clone()), None),
            AskedQuestionStatus::Failed { reason, .. } => (
                None,
                Some(crate::helpers::format::friendly_callback_reason(reason).into()),
            ),
        };
        Some((
            id.clone(),
            AgentAsk {
                asker: "You".into(),
                respondent,
                question: question.question.clone(),
                answer,
                failure,
                open_id: None,
                continue_id: (!matches!(question.status, AskedQuestionStatus::Pending))
                    .then(|| id.clone()),
                delivery: AskDelivery::Snapshot,
                presentation: AskPresentation::SeparateAnswer,
            },
        ))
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
            tool_call_id: None,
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
                open_id: Some(question.callback_id.clone()),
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
                    open_id: None,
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
                    open_id: None,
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
    let selected = actions.ui.peek().selected_node.clone();
    if state.peek().selected != selected {
        let mut state = state.write();
        state.selected = selected;
        state.generation = state.generation.wrapping_add(1);
        state.loading.clear();
    }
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
            state.read().generation,
        )
    });
    let mut asks = Asks {
        state,
        asked,
        actions,
        history,
    };
    use_resource(move || {
        let (target, epoch, online, session, generation) = key();
        async move {
            if target.is_empty() || target.starts_with("local-") || !online {
                return;
            }
            let result = api::fetch_asked_questions(&target, ASKED_PAGE_SIZE as u32, 0).await;
            if !actions.session_current(&session)
                || history.peek().epoch(&target) != epoch
                || !state.peek().current_read(&target, generation)
                || actions.ui.peek().selected_node.as_deref() != Some(target.as_str())
            {
                return;
            }
            match result {
                Ok(rows) => {
                    asks.state.write().history_errors.remove(&target);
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
                    asks.state
                        .write()
                        .history_errors
                        .insert(target, "Could not load asks.".into());
                }
            }
        }
    });
    Asks {
        state,
        asked,
        actions,
        history,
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

#[cfg(test)]
mod paging_identity_tests {
    use super::AskState;
    #[test]
    fn old_ask_page_cannot_commit_after_selection_replacement_or_return() {
        let mut state = AskState {
            selected: Some("a".into()),
            generation: 4,
            ..Default::default()
        };
        assert!(state.current_read("a", 4));
        assert!(!state.current_read("b", 4));
        state.selected = Some("b".into());
        state.generation += 1;
        assert!(!state.current_read("a", 4));
        state.selected = Some("a".into());
        state.generation += 1;
        assert!(!state.current_read("a", 4));
        assert!(state.current_read("a", 6));
    }
}
