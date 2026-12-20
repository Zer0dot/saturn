//! Verified read-only-context asks use the existing ephemeral ask API.
use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::{actions::Actions, flow::Session, timeline::Timed};
use crate::models::{
    AgentNode, AskedQuestion, AskedQuestionStatus, AskedQuestionsState, Asker, HistoryEpoch,
    HistoryStreamState, ToastKind, ToastState, ASKED_PAGE_SIZE,
};
use crate::net::api;

struct AskRead {
    target: String,
    session: Session,
    epoch: HistoryEpoch,
    generation: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct ExchangeRequest {
    id: String,
    fork: String,
    connection: u64,
    turns: Vec<DiscoveryTurn>,
}

#[derive(Debug, Clone, PartialEq)]
struct DiscoveryTurn {
    callback: String,
    terminal: bool,
    registered: bool,
}

fn exchange_requests(
    asked: &AskedQuestionsState,
    state: &AskState,
    target: &str,
    connection: u64,
    only: Option<&str>,
) -> Vec<ExchangeRequest> {
    let Some(rows) = asked.by_target.get(target) else {
        return Vec::new();
    };
    let mut indices = std::collections::HashMap::new();
    let mut requests = Vec::new();
    for row in rows {
        let id = row.exchange_id.as_deref().unwrap_or(&row.callback_id);
        if row.invoked_skill().is_some()
            || matches!(row.asker, Asker::System)
            || only.is_some_and(|wanted| wanted != id)
        {
            continue;
        }
        // Follow-up or promotion registers even a legacy Ask. Until then,
        // unregistered agent callbacks only need verification on open.
        if only.is_none()
            && row.exchange_id.is_none()
            && matches!(row.asker, Asker::Agent(_))
            && state.docked.get(target).is_none_or(|open| open != id)
        {
            continue;
        }
        let i = *indices.entry(id).or_insert_with(|| {
            requests.push(ExchangeRequest {
                id: id.to_owned(),
                fork: row.fork_id.clone(),
                connection,
                turns: Vec::new(),
            });
            requests.len() - 1
        });
        requests[i].turns.push(DiscoveryTurn {
            callback: row.callback_id.clone(),
            terminal: row.status.is_terminal(),
            registered: row.exchange_id.is_some(),
        });
    }
    if only.is_none() {
        requests.retain(|request| state.completed.get(&request.id) != Some(request));
    }
    requests
}

fn exchange_pending(exchange: &api::AskExchangeResponse, asked: &AskedQuestionsState) -> bool {
    if exchange
        .turns
        .last()
        .is_none_or(|turn| turn.status == "pending")
    {
        return true;
    }
    // A targeted read can settle a callback before discovery or SSE catches up.
    asked
        .by_target
        .get(&exchange.target_id)
        .is_some_and(|rows| {
            rows.iter().any(|row| {
                row.exchange_id.as_deref() == Some(&exchange.exchange_id)
                    && !row.status.is_terminal()
                    && !exchange.turns.iter().any(|turn| {
                        turn.id == row.callback_id
                            && matches!(turn.status.as_str(), "fulfilled" | "failed")
                    })
            })
        })
}

#[derive(Default)]
pub(super) struct AskState {
    pub docked: std::collections::HashMap<String, String>,
    pub errors: std::collections::HashMap<String, String>,
    loading: std::collections::HashMap<String, u64>,
    history_errors: std::collections::HashMap<String, String>,
    older_errors: std::collections::HashSet<String>,
    selected: Option<String>,
    generation: u64,
    session: Option<Session>,
    exchanges: std::collections::HashMap<String, api::AskExchangeResponse>,
    drafts: std::collections::HashMap<String, String>,
    attempts: std::collections::HashMap<String, (String, String)>,
    continuing: std::collections::HashSet<String>,
    collapsed: std::collections::HashSet<String>,
    exchange_errors: std::collections::HashMap<String, String>,
    exchange_reads: std::collections::HashMap<String, u64>,
    promoted: std::collections::HashMap<String, AskPromotion>,
    completed: std::collections::HashMap<String, ExchangeRequest>,
}

impl AskState {
    fn select(&mut self, selected: Option<String>) {
        self.selected = selected;
        self.generation = self.generation.wrapping_add(1);
        self.loading.clear();
        self.exchange_reads.clear();
        // Promotion elsewhere changes no turn metadata or SSE revision.
        self.completed.retain(|id, _| {
            self.promoted.contains_key(id)
                || self
                    .exchanges
                    .get(id)
                    .is_none_or(|exchange| exchange.promoted_agent_id.is_some())
        });
    }

    fn verified(&self, id: &str) -> bool {
        self.exchanges.contains_key(id)
            && self.completed.contains_key(id)
            && !self.exchange_errors.contains_key(id)
    }

    fn current_read(&self, target: &str, generation: u64) -> bool {
        self.selected.as_deref() == Some(target) && self.generation == generation
    }

    fn request_id(&mut self, exchange: &str, text: &str, candidate: String) -> String {
        let attempt = self
            .attempts
            .entry(exchange.into())
            .or_insert_with(|| (text.into(), candidate.clone()));
        if attempt.0 != text {
            *attempt = (text.into(), candidate);
        }
        attempt.1.clone()
    }

    fn inline_exchange(&self, target: &str, id: &str, rows: &[AskedQuestion]) -> bool {
        rows.iter().any(|row| matches!(row.asker, Asker::User(_)))
            || self.exchanges.get(id).is_some_and(|exchange| {
                exchange.promoted_agent_id.is_some()
                    || exchange.turns.iter().any(|turn| turn.asker.kind == "user")
            })
            || self.docked.get(target).is_some_and(|docked| docked == id)
    }

    fn begin_exchange(&mut self, id: &str) -> u64 {
        let serial = self.exchange_reads.entry(id.to_owned()).or_default();
        *serial = serial.wrapping_add(1);
        *serial
    }

    fn finish_exchange(
        &mut self,
        target: &str,
        request: ExchangeRequest,
        serial: u64,
        result: Result<Option<api::AskExchangeResponse>, String>,
    ) {
        let id = request.id.clone();
        if self.exchange_reads.get(&id) != Some(&serial) {
            return;
        }
        match result {
            Ok(Some(exchange)) if exchange.valid_for(target, &id) => {
                self.completed.insert(id.clone(), request);
                self.accept_exchange(exchange);
                self.exchange_errors.remove(&id);
            }
            result => {
                if matches!(result, Ok(None)) {
                    self.completed.insert(id.clone(), request);
                } else {
                    self.completed.remove(&id);
                }
                self.exchange_errors
                    .insert(id, "Could not load this Ask.".into());
            }
        }
    }

    fn accept_exchange(&mut self, mut incoming: api::AskExchangeResponse) {
        if let Some(old) = self.exchanges.get(&incoming.exchange_id) {
            for row in &old.turns {
                if let Some(new) = incoming.turns.iter_mut().find(|t| t.id == row.id) {
                    if row.status != "pending" && new.status == "pending" {
                        *new = row.clone();
                    }
                } else {
                    incoming.turns.push(row.clone());
                }
            }
            incoming.promoted_agent_id = incoming
                .promoted_agent_id
                .or_else(|| old.promoted_agent_id.clone());
            if let Some(last) = incoming.turns.last() {
                incoming.latest_fork_id = last.to_agent.clone();
            }
        }
        self.exchanges
            .insert(incoming.exchange_id.clone(), incoming);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Asks {
    pub state: Signal<AskState>,
    pub asked: Signal<AskedQuestionsState>,
    pub actions: Actions,
    pub history: Signal<HistoryStreamState>,
    toasts: Signal<ToastState>,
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
                            skill_name: None,
                            callback_id: response.callback_id.clone(),
                            exchange_id: Some(response.exchange_id.clone()),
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
                        .insert(target.clone(), response.exchange_id);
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

    fn resolve(&self, target: &str, id: &str) -> Option<String> {
        self.asked
            .peek()
            .by_target
            .get(target)?
            .iter()
            .find_map(|row| {
                (row.callback_id == id || row.exchange_id.as_deref() == Some(id)).then(|| {
                    row.exchange_id
                        .clone()
                        .unwrap_or_else(|| row.callback_id.clone())
                })
            })
    }

    pub fn open(mut self, id: &str, continuing: bool) {
        let Some(target) = self.actions.ui.peek().selected_node.clone() else {
            return;
        };
        let Some(exchange) = self.resolve(&target, id) else {
            return;
        };
        let mut state = self.state.write();
        state.docked.insert(target, exchange.clone());
        state.collapsed.remove(&exchange);
        if continuing {
            state.continuing.insert(exchange.clone());
        }
        drop(state);
        self.refresh(&exchange);
        super::focus_request(&format!(
            "ask-{}-{exchange}",
            if continuing { "followup" } else { "card" }
        ));
    }

    pub fn toggle(mut self, exchange: &str) {
        let mut state = self.state.write();
        if !state.collapsed.remove(exchange) {
            state.collapsed.insert(exchange.into());
        }
    }

    pub fn draft(mut self, exchange: String, text: String) {
        let Some(target) = self.actions.ui.peek().selected_node.clone() else {
            return;
        };
        if self.resolve(&target, &exchange).is_some() {
            self.state.write().drafts.insert(exchange, text);
        }
    }

    fn read_current(&self, read: &AskRead) -> bool {
        let state = self.state.peek();
        let history = self.history.peek();
        self.actions.session_current(&read.session)
            && state.session.as_ref() == Some(&read.session)
            && history.connected
            && history.epoch(&read.target) == read.epoch
            && state.current_read(&read.target, read.generation)
            && self.actions.ui.peek().selected_node.as_ref() == Some(&read.target)
    }

    async fn load_exchange(mut self, read: &AskRead, request: ExchangeRequest) {
        if !self.read_current(read) {
            return;
        }
        let serial = self.state.write().begin_exchange(&request.id);
        let result = api::fetch_ask_exchange(&request.fork).await;
        if self.read_current(read) {
            self.state
                .write()
                .finish_exchange(&read.target, request, serial, result);
        }
    }

    pub fn refresh(self, id: &str) {
        let Some(target) = self.actions.ui.peek().selected_node.clone() else {
            return;
        };
        if target.is_empty() || target.starts_with("local-") {
            return;
        }
        let read = AskRead {
            epoch: self.history.peek().epoch(&target),
            generation: self.state.peek().generation,
            session: self.actions.flow.peek().session.clone(),
            target,
        };
        let Some(request) = exchange_requests(
            &self.asked.peek(),
            &self.state.peek(),
            &read.target,
            read.epoch.session,
            Some(id),
        )
        .pop() else {
            return;
        };
        // Keep the discovery resource alive while retrying a single card.
        spawn(async move { self.load_exchange(&read, request).await });
    }

    pub fn open_promotion(mut self, id: String) {
        if !self.actions.live() {
            return;
        }
        let known = self.state.peek().promoted.values().any(|p| p.id == id)
            || self
                .state
                .peek()
                .exchanges
                .values()
                .any(|e| e.promoted_agent_id.as_ref() == Some(&id));
        if known
            && self
                .actions
                .graph
                .peek()
                .nodes
                .get(&id)
                .is_some_and(|node| !node.is_ephemeral())
        {
            self.actions.ui.write().selected_node = Some(id);
            super::focus_composer();
        }
    }

    pub fn follow_up(mut self, id: String) {
        let Some(target) = self.actions.ui.peek().selected_node.clone() else {
            return;
        };
        let Some(exchange_id) = self.resolve(&target, &id) else {
            return;
        };
        let Some(exchange) = self.state.peek().exchanges.get(&exchange_id).cloned() else {
            return;
        };
        if !self.actions.live()
            || !self.capable(&target)
            || !self.state.peek().verified(&exchange_id)
            || exchange.promoted_agent_id.is_some()
            || self.state.peek().promoted.contains_key(&exchange_id)
            || exchange_pending(&exchange, &self.asked.peek())
        {
            return;
        }
        let source = self
            .state
            .peek()
            .drafts
            .get(&exchange_id)
            .cloned()
            .unwrap_or_default();
        let text = source.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let key = format!("ask-exchange:{exchange_id}");
        let Some(ticket) = self.actions.flow.write().begin(&key, false) else {
            return;
        };
        let request_id = {
            let mut state = self.state.write();
            let request_id = state.request_id(
                &exchange_id,
                &text,
                format!(
                    "ask-{}-{}-{:x}",
                    js_sys::Date::now() as u64,
                    ticket.serial,
                    (js_sys::Math::random() * u64::MAX as f64) as u64
                ),
            );
            state.exchange_errors.remove(&exchange_id);
            request_id
        };
        spawn(async move {
            let result = super::dispatch::if_current(
                || self.dispatch_current(&ticket, &target),
                || api::follow_up_ask(&exchange.latest_fork_id, &text, &request_id),
            )
            .await;
            if !self.actions.ticket_current(&ticket) || !self.actions.live() {
                return;
            }
            match result {
                Some(Ok(response)) if response.exchange_id == exchange_id => {
                    let asker = ticket
                        .session
                        .user
                        .clone()
                        .map(Asker::User)
                        .unwrap_or(Asker::System);
                    self.asked.write().push(
                        target.clone(),
                        AskedQuestion {
                            skill_name: None,
                            callback_id: response.callback_id,
                            exchange_id: Some(exchange_id.clone()),
                            asker,
                            fork_id: response.fork_id,
                            question: text,
                            options: vec![],
                            asked_at: js_sys::Date::now(),
                            status: AskedQuestionStatus::Pending,
                        },
                    );
                    let mut state = self.state.write();
                    if state.drafts.get(&exchange_id) == Some(&source) {
                        state.drafts.remove(&exchange_id);
                    }
                    state.attempts.remove(&exchange_id);
                }
                _ => {
                    let mut state = self.state.write();
                    state.exchange_errors.insert(
                        exchange_id.clone(),
                        "Follow-up was not confirmed. Draft kept; refresh before retrying.".into(),
                    );
                    drop(state);
                    self.refresh(&exchange_id);
                }
            }
            self.actions.flow.write().finish(&ticket, None, false);
        });
    }

    pub fn promote(mut self, id: String) {
        self.open(&id, false);
        let Some(target) = self.actions.ui.peek().selected_node.clone() else {
            return;
        };
        let Some(exchange_id) = self.resolve(&target, &id) else {
            return;
        };
        let Some(exchange) = self.state.peek().exchanges.get(&exchange_id).cloned() else {
            return;
        };
        if !self.actions.live()
            || !self.capable(&target)
            || !self.state.peek().verified(&exchange_id)
            || exchange.promoted_agent_id.is_some()
            || self.state.peek().promoted.contains_key(&exchange_id)
            || exchange_pending(&exchange, &self.asked.peek())
        {
            return;
        }
        let key = format!("ask-exchange:{exchange_id}");
        let Some(ticket) = self.actions.flow.write().begin(&key, false) else {
            return;
        };
        self.state.write().exchange_errors.remove(&exchange_id);
        spawn(async move {
            let result = super::dispatch::if_current(
                || self.dispatch_current(&ticket, &target),
                || api::continue_conversation(&exchange.latest_fork_id, None),
            )
            .await;
            if !self.actions.ticket_current(&ticket) || !self.actions.live() {
                return;
            }
            match result {
                Some(Ok(response)) => {
                    let title = response.title.unwrap_or_else(|| "Continued agent".into());
                    let mut node = AgentNode::new(
                        response.id.clone(),
                        title.clone(),
                        None,
                        response.parent_id,
                        None,
                    );
                    node.prompt_addendum = response.system_prompt;
                    node.model = response.model;
                    self.actions
                        .graph
                        .write()
                        .nodes
                        .entry(response.id.clone())
                        .or_insert(node);
                    let mut state = self.state.write();
                    state.promoted.insert(
                        exchange_id,
                        AskPromotion {
                            id: response.id,
                            title: title.clone(),
                        },
                    );
                    drop(state);
                    self.toasts.write().push(
                        ToastKind::Success,
                        format!("Created {title}. Original conversation unchanged."),
                    );
                }
                _ => {
                    let mut state = self.state.write();
                    state.exchange_errors.insert(
                        exchange_id.clone(),
                        "New agent was not confirmed. Refresh the Ask before retrying.".into(),
                    );
                    drop(state);
                    self.refresh(&exchange_id);
                }
            }
            self.actions.flow.write().finish(&ticket, None, false);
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
        if self.state.write().history_errors.remove(&target).is_some() {
            *self.asked.write().invalidations.entry(target).or_default() += 1;
            return;
        }
        if !page.initial_loaded || !page.has_more {
            return;
        }
        let generation = self.state.peek().generation;
        self.state
            .write()
            .loading
            .insert(target.clone(), generation);
        self.state.write().older_errors.remove(&target);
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
                    self.state.write().older_errors.insert(target);
                }
            }
        });
    }

    pub fn pagination(
        &self,
        target: &str,
        mut cursor: OlderCursor,
        frontier: f64,
    ) -> Option<OlderAsksDisplay> {
        let page = self
            .asked
            .read()
            .pages
            .get(target)
            .cloned()
            .unwrap_or_default();
        let state = self.state.read();
        let error = state.history_errors.get(target).cloned().or_else(|| {
            state
                .older_errors
                .contains(target)
                .then(|| "Could not load older asks.".into())
        });
        let loading = state.loading.contains_key(target);
        let covered = page.oldest_ms.is_some_and(|at| (at as f64) < frontier);
        if (!page.has_more || covered) && error.is_none() && !loading {
            return None;
        }
        cursor.before_seq = None;
        cursor.offset = page.next_offset.min(u32::MAX as usize) as u32;
        Some(OlderAsksDisplay {
            cursor,
            boundary: None,
            has_older: page.has_more && !covered,
            loading,
            error,
        })
    }

    fn card(&self, target: &str, id: &str, fallback: &[AskedQuestion]) -> AskExchangeDisplay {
        let state = self.state.read();
        let graph = self.actions.graph.read();
        let exchange = state.exchanges.get(id);
        let mut turns: Vec<AskedQuestion> = exchange
            .map(|e| e.turns.iter().cloned().map(Into::into).collect())
            .unwrap_or_default();
        for row in fallback {
            if let Some(known) = turns.iter_mut().find(|t| t.callback_id == row.callback_id) {
                if row.status.is_terminal() && !known.status.is_terminal() {
                    known.status = row.status.clone();
                }
            } else {
                turns.push(row.clone());
            }
        }
        let promoted = state.promoted.get(id).cloned().or_else(|| {
            let agent = exchange?.promoted_agent_id.as_ref()?;
            Some(AskPromotion {
                id: agent.clone(),
                title: graph
                    .nodes
                    .get(agent)
                    .map(|n| n.title.clone())
                    .unwrap_or_else(|| "Continued agent".into()),
            })
        });
        AskExchangeDisplay {
            id: format!("ask-{id}"),
            exchange_id: id.into(),
            respondent: graph
                .nodes
                .get(target)
                .map(|n| n.title.clone())
                .unwrap_or_else(|| target.into()),
            turns: turns
                .iter()
                .map(|row| {
                    let (answer, failure) = match &row.status {
                        AskedQuestionStatus::Pending => (None, None),
                        AskedQuestionStatus::Resolved { response, .. } => {
                            (Some(response.clone()), None)
                        }
                        AskedQuestionStatus::Failed { reason, .. } => (
                            None,
                            Some(crate::helpers::format::friendly_callback_reason(reason).into()),
                        ),
                    };
                    AskTurnDisplay {
                        callback_id: row.callback_id.clone(),
                        question: row.question.clone(),
                        answer,
                        failure,
                    }
                })
                .collect(),
            collapsed: state.collapsed.contains(id),
            continuing: state.continuing.contains(id),
            draft: state.drafts.get(id).cloned().unwrap_or_default(),
            busy: self.actions.flow.read().busy(&format!("ask-exchange:{id}")),
            loaded: state.verified(id),
            error: state.exchange_errors.get(id).cloned(),
            promoted,
        }
    }

    pub fn entries(&self, target: &str, frontier: f64) -> Vec<Timed<TranscriptEntry>> {
        let mut rows = self
            .asked
            .read()
            .by_target
            .get(target)
            .cloned()
            .unwrap_or_default();
        rows.sort_by(|a, b| {
            a.asked_at
                .total_cmp(&b.asked_at)
                .then(a.callback_id.cmp(&b.callback_id))
        });
        let mut entries = Vec::new();
        let mut groups: Vec<(String, Vec<AskedQuestion>)> = Vec::new();
        for question in rows {
            // Skill callbacks are activities regardless of who invoked them;
            // never group them into human Ask cards or local continuations.
            if let Some(skill) = question.invoked_skill() {
                if question.asked_at >= frontier {
                    entries.extend(project_skill(&question, skill));
                }
                continue;
            }
            let id = question
                .exchange_id
                .clone()
                .unwrap_or_else(|| question.callback_id.clone());
            if let Some((_, rows)) = groups.iter_mut().find(|(key, _)| key == &id) {
                rows.push(question);
            } else {
                groups.push((id, vec![question]));
            }
        }
        for (id, rows) in groups {
            let state = self.state.read();
            let exchange = state.exchanges.get(&id);
            let inline = state.inline_exchange(target, &id, &rows);
            let verified = state.verified(&id);
            // A page can contain only a follow-up. Never place it as a new root.
            let root = rows.iter().find(|q| q.callback_id == id);
            if root.is_none()
                && exchange.is_none()
                && !self
                    .asked
                    .read()
                    .pages
                    .get(target)
                    .is_some_and(|page| page.initial_loaded && !page.has_more)
            {
                continue;
            }
            let question = root.unwrap_or(&rows[0]);
            let asked_at = exchange
                .and_then(|exchange| exchange.turns.first())
                .map(|turn| turn.created_at as f64 * 1000.0)
                .unwrap_or(question.asked_at);
            if asked_at < frontier {
                continue;
            }
            drop(state);
            if inline {
                entries.push(Timed::millis(
                    asked_at,
                    TranscriptEntry::Ask(self.card(target, &id, &rows)),
                ));
            } else {
                let graph = self.actions.graph.read();
                let name = match &question.asker {
                    Asker::User(_) => "Person".into(),
                    Asker::Agent(id) => graph
                        .nodes
                        .get(id)
                        .map(|node| node.title.clone())
                        .unwrap_or_else(|| id.clone()),
                    Asker::System => "Schedule".into(),
                };
                let respondent = graph
                    .nodes
                    .get(target)
                    .map(|node| node.title.clone())
                    .unwrap_or_else(|| target.into());
                entries.extend(project_ask_activity(
                    question.clone(),
                    name,
                    respondent,
                    verified,
                ));
            }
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

fn project_skill(question: &AskedQuestion, skill: &str) -> Vec<Timed<TranscriptEntry>> {
    let id = format!("ask-{}", question.callback_id);
    let event = |id, status: &str, detail: String| {
        ask_event(
            id,
            format!("Used {skill}"),
            ActivityDetail::Tool {
                name: format!("Skill · {skill}"),
                status: status.into(),
                detail,
            },
        )
    };
    let mut entries = vec![Timed::millis(
        question.asked_at,
        event(id.clone(), "Started", format!("Used {skill}")),
    )];
    match &question.status {
        AskedQuestionStatus::Resolved { response, at, .. } => entries.push(Timed::millis(
            at.max(question.asked_at),
            event(format!("{id}-answer"), "Completed", response.clone()),
        )),
        AskedQuestionStatus::Failed { at, reason } => entries.push(Timed::millis(
            at.max(question.asked_at),
            event(
                format!("{id}-failed"),
                "Failed",
                crate::helpers::format::friendly_callback_reason(reason).into(),
            ),
        )),
        AskedQuestionStatus::Pending => {}
    }
    entries
}

#[cfg(test)]
pub(super) fn project_ask(
    question: AskedQuestion,
    name: String,
    respondent: String,
) -> Vec<Timed<TranscriptEntry>> {
    project_ask_activity(question, name, respondent, true)
}

fn project_ask_activity(
    question: AskedQuestion,
    name: String,
    respondent: String,
    verified: bool,
) -> Vec<Timed<TranscriptEntry>> {
    if let Some(skill) = question.invoked_skill() {
        return project_skill(&question, skill);
    }
    let action = (!matches!(question.asker, Asker::System)).then(|| question.callback_id.clone());
    let id = format!("ask-{}", question.callback_id);
    let resolved = matches!(&question.status, AskedQuestionStatus::Resolved { .. });
    let mut entries = vec![Timed::millis(
        question.asked_at,
        ask_event(
            id.clone(),
            format!("{name} asked {respondent}"),
            ActivityDetail::Ask(AgentAsk {
                failure: None,
                open_id: action.clone(),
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
                    open_id: action.clone(),
                    continue_id: action.filter(|_| verified),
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
                    open_id: action.clone(),
                    continue_id: action.filter(|_| verified),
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
    let selected = actions.ui.read().selected_node.clone();
    if state.peek().selected != selected {
        state.write().select(selected);
    }
    let asked = use_context::<Signal<AskedQuestionsState>>();
    let history = use_context::<Signal<HistoryStreamState>>();
    let toasts = use_context::<Signal<ToastState>>();
    let key = use_memo(move || {
        let target = state.read().selected.clone().unwrap_or_default();
        let epoch = history.read().epoch(&target);
        let online = history.read().connected;
        (
            target.clone(),
            epoch,
            online,
            actions.flow.read().session.clone(),
            state.read().generation,
            asked
                .read()
                .invalidations
                .get(&target)
                .copied()
                .unwrap_or_default(),
        )
    });
    let mut asks = Asks {
        state,
        asked,
        actions,
        history,
        toasts,
    };
    use_resource(move || {
        let (target, epoch, online, session, generation, revision) = key();
        async move {
            if target.is_empty() || target.starts_with("local-") || !online {
                return;
            }
            let result = api::fetch_asked_questions(&target, ASKED_PAGE_SIZE as u32, 0).await;
            let read = AskRead {
                target: target.clone(),
                epoch,
                session,
                generation,
            };
            if !asks.read_current(&read) {
                return;
            }
            match result {
                Ok(rows) => {
                    asks.state.write().history_errors.remove(&target);
                    let rows = rows.into_iter().map(Into::into).collect();
                    asks.asked.write().apply_discovery(target.clone(), rows);
                    // A newly discovered pending row schedules a repair read.
                    if asks
                        .asked
                        .peek()
                        .invalidations
                        .get(&target)
                        .copied()
                        .unwrap_or_default()
                        != revision
                    {
                        return;
                    }
                    let requests = exchange_requests(
                        &asks.asked.peek(),
                        &asks.state.peek(),
                        &target,
                        epoch.session,
                        None,
                    );
                    for request in requests {
                        // A targeted retry may have finished while this read waited.
                        if asks.state.peek().completed.get(&request.id) != Some(&request) {
                            asks.load_exchange(&read, request).await;
                        }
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
    asks
}

#[cfg(test)]
mod chronology_tests {
    use super::*;
    fn question(status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            skill_name: None,
            callback_id: "stable-callback".into(),
            exchange_id: None,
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
    fn skill_invocation_and_result_use_skill_labels_not_self_ask_labels() {
        for status in [
            AskedQuestionStatus::Pending,
            AskedQuestionStatus::Resolved {
                response: "Build verified".into(),
                options: vec![],
                at: 3_000.0,
            },
            AskedQuestionStatus::Failed {
                reason: "responder_terminated".into(),
                at: 4_000.0,
            },
        ] {
            let mut question = question(status.clone());
            question.skill_name = Some("review-build".into());
            let entries = project_ask(question, "Atlas".into(), "Atlas".into());
            assert_eq!(entries.len(), if status.is_terminal() { 2 } else { 1 });
            for entry in &entries {
                let event = &block(entry).events[0];
                assert_eq!(event.arrival_label, "Used review-build");
                assert!(matches!(event.detail, ActivityDetail::Tool { .. }));
            }
            if let AskedQuestionStatus::Resolved { response, .. } = status {
                let ActivityDetail::Tool { detail, status, .. } =
                    &block(&entries[1]).events[0].detail
                else {
                    panic!("skill result");
                };
                assert_eq!(detail, &response);
                assert_eq!(status, "Completed");
            }
        }
    }

    #[test]
    fn genuine_self_asks_with_skill_like_text_keep_question_and_answer_labels() {
        let mut question = question(AskedQuestionStatus::Resolved {
            response: "Answer".into(),
            options: vec![],
            at: 3_000.0,
        });
        question.question = "skill:review-build".into();
        let entries = project_ask(question, "Atlas".into(), "Atlas".into());
        assert_eq!(
            block(&entries[0]).events[0].arrival_label,
            "Atlas asked Atlas"
        );
        assert_eq!(
            block(&entries[1]).events[0].arrival_label,
            "Atlas answered Atlas"
        );
        assert!(matches!(
            block(&entries[0]).events[0].detail,
            ActivityDetail::Ask(_)
        ));
    }

    #[test]
    fn schedules_have_no_ask_exchange_actions() {
        let mut scheduled = question(AskedQuestionStatus::Resolved {
            response: "Done".into(),
            options: vec![],
            at: 2000.0,
        });
        scheduled.asker = Asker::System;
        let entries = project_ask(scheduled, "Schedule".into(), "Target".into());
        assert_eq!(entries.len(), 2);
        for entry in &entries {
            let ActivityDetail::Ask(ask) = &block(entry).events[0].detail else {
                panic!("ask")
            };
            assert_eq!((&ask.open_id, &ask.continue_id), (&None, &None));
        }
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

#[cfg(test)]
mod exchange_tests {
    use super::*;

    pub(super) fn exchange() -> api::AskExchangeResponse {
        serde_json::from_value(serde_json::json!({
            "exchange_id": "root", "root_callback_id": "root", "target_id": "target",
            "latest_fork_id": "first-fork", "promoted_agent_id": null,
            "turns": [{"id": "root", "to_agent": "first-fork", "asker": {"kind": "agent", "id": "asker"},
                "question": "Original", "created_at": 1, "status": "fulfilled", "response_payload": "First answer"}]
        })).unwrap()
    }

    #[test]
    fn manual_refresh_selects_one_known_exchange_across_pages_without_changing_discovery() {
        let mut asked = AskedQuestionsState::default();
        let root: AskedQuestion = exchange().turns.remove(0).into();
        let mut next = root.clone();
        next.exchange_id = Some("root".into());
        next.callback_id = "next".into();
        next.fork_id = "next-fork".into();
        let mut skill = root.clone();
        skill.callback_id = "skill".into();
        skill.skill_name = Some("review".into());
        let mut legacy = root.clone();
        legacy.callback_id = "legacy".into();
        legacy.fork_id = "legacy-fork".into();
        asked.hydrate_page("target".into(), vec![legacy, skill], 2);
        asked.hydrate_page("target".into(), vec![next, root], 2);
        let page = asked.pages["target"].clone();
        let requests = |target: &str, only: Option<&str>| {
            exchange_requests(&asked, &AskState::default(), target, 1, only)
                .into_iter()
                .map(|r| (r.id, r.fork))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            requests("target", Some("root")),
            [("root".into(), "next-fork".into())]
        );
        assert_eq!(
            requests("target", Some("legacy")),
            [("legacy".into(), "legacy-fork".into())]
        );
        assert!(requests("target", Some("skill")).is_empty());
        assert!(requests("target", Some("missing")).is_empty());
        assert!(requests("other", Some("root")).is_empty());
        assert_eq!(
            requests("target", None),
            [("root".into(), "next-fork".into())]
        );
        assert_eq!(asked.pages["target"], page);
    }

    #[test]
    fn discovery_reuses_verified_and_missing_exchanges_until_changed_or_reconnected() {
        let mut asked = AskedQuestionsState::default();
        let mut state = AskState::default();
        let mut registered: AskedQuestion = exchange().turns.remove(0).into();
        registered.exchange_id = Some("root".into());
        let mut legacy = registered.clone();
        legacy.exchange_id = None;
        legacy.callback_id = "legacy".into();
        legacy.fork_id = "old".into();
        legacy.asker = Asker::User("u".into());
        let mut schedule = legacy.clone();
        schedule.asker = Asker::System;
        schedule.callback_id = "schedule".into();
        asked.hydrate_page("target".into(), vec![registered, legacy, schedule], 3);
        let discover = |asked: &AskedQuestionsState, state: &AskState, connection| {
            exchange_requests(asked, state, "target", connection, None)
        };
        let requests = discover(&asked, &state, 1);
        assert_eq!(requests.len(), 2);
        for request in requests {
            let serial = state.begin_exchange(&request.id);
            let response = (request.id == "root").then(exchange);
            state.finish_exchange("target", request, serial, Ok(response));
        }
        assert!(discover(&asked, &state, 1).is_empty());
        assert_eq!(discover(&asked, &state, 2).len(), 2);
        assert!(exchange_requests(&asked, &state, "target", 1, Some("schedule")).is_empty());
        let retry = exchange_requests(&asked, &state, "target", 1, Some("legacy"))
            .pop()
            .unwrap();
        let serial = state.begin_exchange(&retry.id);
        state.finish_exchange("target", retry, serial, Err("temporary".into()));
        let retry = discover(&asked, &state, 1);
        assert_eq!(retry.len(), 1);
        assert_eq!(retry[0].id, "legacy");
        let serial = state.begin_exchange("legacy");
        state.finish_exchange("target", retry[0].clone(), serial, Ok(None));
        let mut next = asked.by_target["target"][0].clone();
        next.callback_id = "follow-up".into();
        next.status = AskedQuestionStatus::Pending;
        asked.push("target".into(), next);
        let delta = discover(&asked, &state, 1);
        assert_eq!(delta.len(), 1);
        assert_eq!(delta[0].id, "root");
        let serial = state.begin_exchange("root");
        state.finish_exchange("target", delta[0].clone(), serial, Ok(Some(exchange())));
        asked.update_status(
            "follow-up",
            AskedQuestionStatus::Failed {
                reason: "failed".into(),
                at: 2.0,
            },
        );
        assert_eq!(discover(&asked, &state, 1)[0].id, "root");
    }

    #[test]
    fn revisiting_rechecks_unpromoted_exchanges_but_keeps_promotions_and_misses() {
        let mut asked = AskedQuestionsState::default();
        let mut state = AskState::default();
        let mut row: AskedQuestion = exchange().turns.remove(0).into();
        row.exchange_id = Some("root".into());
        let mut missing = row.clone();
        missing.exchange_id = Some("missing".into());
        missing.callback_id = "missing".into();
        asked.hydrate_page("target".into(), vec![row, missing], 2);
        let discover = |state: &AskState| exchange_requests(&asked, state, "target", 1, None);
        state.select(Some("target".into()));
        for request in discover(&state) {
            let serial = state.begin_exchange(&request.id);
            let result = (request.id == "root").then(exchange);
            state.finish_exchange("target", request, serial, Ok(result));
        }
        assert!(discover(&state).is_empty());
        assert!(state.verified("root"));
        state.select(None);
        state.select(Some("target".into()));
        assert!(!state.verified("root"));
        let mut reads = discover(&state);
        assert_eq!(reads.len(), 1);
        let request = reads.pop().unwrap();
        assert_eq!(request.id, "root");
        let mut promoted = exchange();
        promoted.promoted_agent_id = Some("visible".into());
        let serial = state.begin_exchange(&request.id);
        state.finish_exchange("target", request, serial, Ok(Some(promoted)));
        assert!(state.inline_exchange("target", "root", &asked.by_target["target"]));
        state.select(None);
        state.select(Some("target".into()));
        assert!(discover(&state).is_empty());
    }

    #[test]
    fn a_retry_supersedes_only_its_own_exchange_read() {
        let mut state = AskState::default();
        let request = |id: &str| ExchangeRequest {
            id: id.into(),
            fork: "fork".into(),
            connection: 1,
            turns: Vec::new(),
        };
        let old = state.begin_exchange("root");
        let other = state.begin_exchange("other");
        let retry = state.begin_exchange("root");
        state.finish_exchange("target", request("root"), retry, Ok(Some(exchange())));
        state.finish_exchange("target", request("other"), other, Err("offline".into()));
        state.finish_exchange("target", request("root"), old, Err("late failure".into()));
        assert_eq!(state.exchanges["root"], exchange());
        assert!(!state.exchange_errors.contains_key("root"));
        assert!(state.exchange_errors.contains_key("other"));
        let wrong = state.begin_exchange("other");
        state.finish_exchange("target", request("other"), wrong, Ok(Some(exchange())));
        assert!(!state.exchanges.contains_key("other"));
        assert!(state.exchange_errors.contains_key("other"));
    }

    #[test]
    fn retry_settles_only_matching_pending_callbacks_for_followup_and_promotion() {
        let mut response = exchange();
        let mut row: AskedQuestion = response.turns[0].clone().into();
        row.exchange_id = Some("root".into());
        row.status = AskedQuestionStatus::Pending;
        let mut asked = AskedQuestionsState::default();
        asked.push("target".into(), row.clone());
        assert!(!exchange_pending(&response, &asked));
        response.turns[0].status = "pending".into();
        assert!(exchange_pending(&response, &asked));
        response.turns[0].status = "failed".into();
        assert!(!exchange_pending(&response, &asked));
        row.callback_id = "newer".into();
        row.fork_id = "newer-fork".into();
        asked.push("target".into(), row);
        assert!(exchange_pending(&response, &asked));
    }

    #[test]
    fn retries_reuse_request_identity_until_the_question_changes() {
        let mut state = AskState::default();
        assert_eq!(state.request_id("root", "Next", "first".into()), "first");
        assert_eq!(state.request_id("root", "Next", "retry".into()), "first");
        assert_eq!(state.request_id("other", "Next", "other".into()), "other");
        assert_eq!(
            state.request_id("root", "Changed", "changed".into()),
            "changed"
        );
    }

    #[test]
    fn stale_history_cannot_erase_a_round_terminal_answer_or_promotion() {
        let mut state = AskState::default();
        let stale = exchange();
        let mut current = stale.clone();
        let mut second = current.turns[0].clone();
        second.id = "second".into();
        second.to_agent = "second-fork".into();
        second.question = Some("Follow-up".into());
        second.response_payload = Some("Second answer".into());
        current.turns.push(second);
        current.latest_fork_id = "second-fork".into();
        current.promoted_agent_id = Some("persistent".into());
        assert!(current.valid_for("target", "root"));
        state.accept_exchange(current);
        state.accept_exchange(stale);
        let retained = &state.exchanges["root"];
        assert_eq!(retained.turns.len(), 2);
        assert_eq!(retained.latest_fork_id, "second-fork");
        assert_eq!(retained.promoted_agent_id.as_deref(), Some("persistent"));
        let mut pending = retained.clone();
        pending.turns[1].status = "pending".into();
        pending.turns[1].response_payload = None;
        state.accept_exchange(pending);
        assert_eq!(
            state.exchanges["root"].turns[1].response_payload.as_deref(),
            Some("Second answer")
        );
    }

    #[test]
    fn agent_origin_followups_and_promotions_restore_inline_without_local_dock_state() {
        let mut state = AskState::default();
        let mut retained = exchange();
        let original: AskedQuestion = retained.turns[0].clone().into();
        let rows = [original];
        assert!(!state.inline_exchange("target", "root", &rows));
        let mut followup = retained.turns[0].clone();
        followup.id = "followup".into();
        followup.to_agent = "next-fork".into();
        followup.asker.kind = "user".into();
        retained.turns.push(followup);
        retained.latest_fork_id = "next-fork".into();
        state.accept_exchange(retained);
        assert!(state.docked.is_empty());
        assert!(state.inline_exchange("target", "root", &rows));
        let mut state = AskState::default();
        let mut promoted = exchange();
        promoted.promoted_agent_id = Some("visible-agent".into());
        state.accept_exchange(promoted);
        assert!(state.inline_exchange("target", "root", &rows));
    }

    #[test]
    fn history_rejects_foreign_root_target_latest_and_duplicate_callbacks() {
        let original = exchange();
        assert!(original.valid_for("target", "root"));
        assert!(!original.valid_for("other", "root"));
        assert!(!original.valid_for("target", "other"));
        let mut invalid = original.clone();
        invalid.latest_fork_id = "unknown-fork".into();
        assert!(!invalid.valid_for("target", "root"));
        let mut invalid = original.clone();
        invalid.turns.push(invalid.turns[0].clone());
        assert!(!invalid.valid_for("target", "root"));
        let mut invalid = original;
        invalid.turns[0].status = "unknown".into();
        assert!(!invalid.valid_for("target", "root"));
    }
}

#[cfg(test)]
pub(super) mod ask_view_tests {
    use super::*;

    pub(in super::super) fn use_fixture() -> Asks {
        let actions = Actions {
            flow: use_signal(Default::default),
            accepted: use_signal(Default::default),
            echoes: use_signal(Default::default),
            inbox: use_signal(Default::default),
            history: use_signal(Default::default),
            drafts: use_signal(Default::default),
            ui: use_signal(Default::default),
            graph: use_signal(Default::default),
            user: use_signal(Default::default),
            uploads: use_signal(Default::default),
            provider_keys: use_signal(Default::default),
            models: use_signal(Default::default),
            create_resolver: use_signal(|| Callback::new(|_| None)),
            create_committed: use_signal(|| Callback::new(|_| {})),
        };
        Asks {
            state: use_signal(AskState::default),
            actions,
            history: use_signal(Default::default),
            toasts: use_signal(Default::default),
            asked: use_signal(|| {
                let mut state = AskedQuestionsState::default();
                let mut rows = Vec::new();
                for (id, skill) in [("skill", Some("review-build")), ("ordinary", None)] {
                    let row: api::AskedQuestionRow = serde_json::from_value(serde_json::json!({
                        "id": id, "exchange_id": "shared", "skill_name": skill,
                        "to_agent": id, "asker": {"kind": "user", "id": "u"},
                        "question": "skill:review-build", "created_at": 1,
                        "resolved_at": 2, "status": "fulfilled", "response_payload": "Result"
                    }))
                    .unwrap();
                    rows.push(row.into());
                }
                state.hydrate_page("target".into(), rows, ASKED_PAGE_SIZE);
                state
            }),
        }
    }

    #[test]
    fn gated_pending_and_late_answers_reappear_together_at_the_root() {
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        VirtualDom::new_with_props(
            |done: std::rc::Rc<std::cell::Cell<bool>>| {
                let mut asks = use_fixture();
                let mut root: AskedQuestion =
                    super::exchange_tests::exchange().turns.remove(0).into();
                root.asker = Asker::User("u".into());
                root.status = AskedQuestionStatus::Pending;
                let mut next = root.clone();
                next.callback_id = "next".into();
                next.exchange_id = Some("root".into());
                next.asked_at = 3000.0;
                asks.asked.write().hydrate_page("a".into(), vec![next], 1);
                assert!(asks.entries("a", 2000.0).is_empty());
                asks.state
                    .write()
                    .exchange_errors
                    .insert("root".into(), "Unavailable".into());
                assert!(asks.entries("a", 2000.0).is_empty());
                asks.asked.write().hydrate_page("a".into(), vec![root], 1);
                assert!(asks.entries("a", 2000.0).is_empty());
                asks.asked.write().update_status(
                    "root",
                    AskedQuestionStatus::Resolved {
                        response: "Late".into(),
                        options: vec![],
                        at: 4000.0,
                    },
                );
                assert!(asks.entries("a", 2000.0).is_empty());
                let cursor = OlderCursor {
                    session: 1,
                    revision: 1,
                    generation: 1,
                    before_seq: Some(10),
                    offset: 10,
                };
                assert!(asks.pagination("a", cursor.clone(), 2000.0).is_none());
                assert_eq!(
                    asks.pagination("a", cursor, 1000.0).unwrap().cursor.offset,
                    2
                );
                let entries = asks.entries("a", 1000.0);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].at_ms, 1000.0);
                let TranscriptEntry::Ask(card) = &entries[0].value else {
                    panic!("inline Ask")
                };
                assert_eq!(card.turns.len(), 2);
                assert_eq!(card.turns[0].answer.as_deref(), Some("Late"));
                assert!(asks.entries("target", 1500.0).is_empty());
                assert_eq!(asks.entries("target", 1000.0).len(), 3);
                done.set(true);
                rsx! {}
            },
            done.clone(),
        )
        .rebuild_in_place();
        assert!(done.get());
    }

    #[test]
    fn unverified_legacy_answers_offer_view_without_continuation() {
        let mut dom = VirtualDom::new(|| {
            let mut asks = use_fixture();
            let legacy: AskedQuestion = super::exchange_tests::exchange().turns.remove(0).into();
            asks.asked.write().push("legacy-target".into(), legacy);
            let entries = asks.entries("legacy-target", f64::NEG_INFINITY);
            let TranscriptEntry::Activity(block) = &entries[1].value else {
                panic!("answer")
            };
            rsx! { ActivityView {block: block.clone(), on_intent: |_| {}} }
        });
        dom.rebuild_in_place();
        let html = dioxus_ssr::render(&dom);
        assert!(html.contains("View Ask"));
        assert!(!html.contains("Continue in new agent"));
        assert!(!html.contains("Continue here"));
    }

    #[test]
    fn refresh_rejects_changed_selection_generation_epoch_or_session() {
        fn check() -> Element {
            let mut asks = use_fixture();
            asks.actions.user.write().user = Some(crate::models::User {
                id: "u".into(),
                ..Default::default()
            });
            asks.actions.flow.write().sync_user(Some("u".into()));
            asks.actions.ui.write().selected_node = Some("target".into());
            asks.history.write().set_connected(true);
            let mut read = AskRead {
                target: "target".into(),
                session: asks.actions.flow.peek().session.clone(),
                generation: 1,
                epoch: asks.history.peek().epoch("target"),
            };
            asks.state.set(AskState {
                selected: Some(read.target.clone()),
                session: Some(read.session.clone()),
                generation: 1,
                ..Default::default()
            });
            assert!(asks.read_current(&read));
            asks.actions.ui.write().selected_node = None;
            assert!(!asks.read_current(&read));
            asks.actions.ui.write().selected_node = Some("target".into());
            asks.state.write().generation += 1;
            assert!(!asks.read_current(&read));
            read.generation += 1;
            assert!(asks.read_current(&read));
            asks.history.write().invalidate("target");
            assert!(!asks.read_current(&read));
            read.epoch = asks.history.peek().epoch("target");
            assert!(asks.read_current(&read));
            asks.actions.flow.write().sync_user(None);
            assert!(!asks.read_current(&read));
            rsx! {}
        }
        VirtualDom::new(check).rebuild_in_place();
    }

    fn root() -> Element {
        let asks = use_fixture();
        let entries = asks.entries("target", f64::NEG_INFINITY);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries
                .iter()
                .filter(|entry| matches!(entry.value, TranscriptEntry::Ask(_)))
                .count(),
            1
        );
        for entry in entries.iter().filter_map(|entry| match &entry.value {
            TranscriptEntry::Activity(block) => Some(block),
            _ => None,
        }) {
            assert_eq!(entry.events[0].arrival_label, "Used review-build");
            assert!(matches!(
                entry.events[0].detail,
                ActivityDetail::Tool { .. }
            ));
        }
        rsx! {}
    }

    #[test]
    fn user_skill_dispatch_precedes_inline_ask_grouping_even_for_same_exchange() {
        VirtualDom::new(root).rebuild_in_place();
    }
}
