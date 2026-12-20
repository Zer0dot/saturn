use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::super::{
    accepted,
    echo::{self, Echo, Echoes},
    queue::{QueueLedger, Receipt},
    reconciliation,
};
use super::{History, View};
use crate::models::{HistoryEntry, InboxMessage, MessageType, ReceiptStatus};

pub(super) fn use_receipts(mut history: History) {
    let mut previous = use_signal(HashSet::<String>::new);
    use_effect(move || {
        let (new, recorded) = {
            let view = history.view.read();
            let Some(session) = view
                .session
                .as_ref()
                .filter(|session| history.actions.session_current(session))
            else {
                return;
            };
            if !crate::net::api::history_sync_enabled(&history.actions.user.read()) {
                return;
            }
            let user = session.user.as_deref().unwrap_or_default();
            let revision = history.stream.read().rewind_revision(&view.id);
            let accepted = history.actions.accepted.read();
            let echoes = history.actions.echoes.read();
            let mut recorded = vec![];
            let mut new = HashSet::new();
            for source in sources(
                &view,
                user,
                revision,
                accepted.rows(&view.id, revision),
                &echoes,
            ) {
                let Some(id) = source.id() else {
                    continue;
                };
                if source.recorded(&view, user) {
                    recorded.push((id.to_owned(), Receipt::Recorded));
                } else if source.poll_id().is_some() {
                    let state = view
                        .queue_ledgers
                        .get(&view.id)
                        .and_then(|ledger| ledger.receipt(id));
                    if state == Some(Receipt::Recheck)
                        || (!matches!(source, Source::Inbox(_)) && state != Some(Receipt::Unknown))
                    {
                        new.insert(id.to_owned());
                    }
                }
            }
            (new, recorded)
        };
        if !recorded.is_empty() {
            let mut view = history.view.write();
            let id = view.id.clone();
            view.queue_ledgers
                .entry(id)
                .or_default()
                .apply(recorded, crate::models::history_now_ms());
        }
        if !new.is_subset(&previous.peek()) {
            history.sync.trigger();
        }
        if *previous.peek() != new {
            previous.set(new);
        }
    });
}

impl History {
    fn outstanding_ids(&self) -> Vec<String> {
        let view = self.view.peek();
        let Some(session) = view
            .session
            .as_ref()
            .filter(|session| self.actions.session_current(session))
        else {
            return vec![];
        };
        let revision = self.stream.peek().rewind_revision(&view.id);
        let accepted = self.actions.accepted.peek();
        let echoes = self.actions.echoes.peek();
        let user = session.user.as_deref().unwrap_or_default();
        outstanding(
            &view,
            user,
            revision,
            accepted.rows(&view.id, revision),
            &echoes,
        )
        .filter_map(|delivery| delivery.poll_id().map(str::to_owned))
        .collect()
    }

    pub(super) fn receipt_ids(&self, now_ms: f64) -> Vec<String> {
        let ids = self.outstanding_ids();
        if ids.is_empty() {
            return ids;
        }
        let mut view = self.view;
        let agent = view.peek().id.clone();
        if !view.peek().queue_ledgers.contains_key(&agent) {
            view.write().queue_ledgers.entry(agent.clone()).or_default();
        }
        let current = view.peek();
        current.queue_ledgers[&agent].batch(ids, now_ms as u64)
    }

    pub(super) fn apply_receipts(
        &self,
        receipts: &HashMap<String, ReceiptStatus>,
        dispatched_ms: f64,
    ) -> Option<u32> {
        if receipts.is_empty() {
            return None;
        }
        let now = crate::models::history_now_ms();
        let mut view = self.view;
        let changes = {
            let view = view.peek();
            view.queue_ledgers
                .get(&view.id)
                .unwrap_or(&QueueLedger::default())
                .changes(receipts, dispatched_ms as u64, now)
        };
        if !changes.is_empty() {
            let mut view = view.write();
            let id = view.id.clone();
            view.queue_ledgers
                .entry(id)
                .or_default()
                .apply(changes, now);
        }
        let view = view.peek();
        let ledger = view.queue_ledgers.get(&view.id)?;
        self.outstanding_ids()
            .iter()
            .filter_map(|id| match ledger.receipt(id) {
                Some(Receipt::Recheck) => Some(150),
                Some(Receipt::Checking(at)) => Some(at.saturating_sub(now).min(2000) as u32),
                _ => None,
            })
            .min()
    }

    pub(in crate::production::conversation) fn dismiss_receipt(&mut self, agent: &str, id: &str) {
        let mut view = self.view.write();
        if view.id != agent
            || !view
                .session
                .as_ref()
                .is_some_and(|session| self.actions.session_current(session))
        {
            return;
        }
        if let Some(ledger) = view.queue_ledgers.get_mut(agent) {
            ledger.dismiss(id);
        }
        self.actions.echoes.write().dismiss(agent, id);
    }
}

pub(super) fn canonical(row: &HistoryEntry, message: &InboxMessage, user: &str) -> bool {
    echo::history_matches(
        row,
        &message.id,
        user,
        message.msg_type == MessageType::CallbackResponse,
    )
}

pub(super) fn managed(message: &InboxMessage, user: &str) -> bool {
    accepted::owned(message, user) && accepted::valid_id(&message.id)
}

pub(super) fn matches_delivery(
    row: &InboxMessage,
    accepted: &[InboxMessage],
    echoes: &Echoes,
    agent: &str,
) -> bool {
    if let Some(sent) = accepted.iter().find(|sent| sent.id == row.id) {
        return row.msg_type == sent.msg_type
            && row.urgency == sent.urgency
            && row
                .callback_id
                .as_ref()
                .is_none_or(|id| sent.callback_id.as_ref() == Some(id));
    }
    if let Some((_, echo)) = echoes
        .for_agent(agent)
        .find(|(_, echo)| echo.reserved() == Some(&row.id))
    {
        return echo.inbox_matches(row);
    }
    row.msg_type == MessageType::Standard && row.callback_id.is_none()
}

enum Source<'a> {
    Inbox(&'a InboxMessage),
    Accepted(&'a InboxMessage),
    Echo(&'a Echo),
}

impl<'a> Source<'a> {
    fn id(&self) -> Option<&'a str> {
        match self {
            Self::Inbox(row) | Self::Accepted(row) => Some(&row.id),
            Self::Echo(echo) => echo.reserved(),
        }
    }
    fn recorded(&self, view: &View, user: &str) -> bool {
        view.snapshot.entries.iter().any(|row| match self {
            Self::Inbox(message) | Self::Accepted(message) => canonical(row, message, user),
            Self::Echo(echo) => echo.history_matches(row),
        })
    }

    fn poll_id(&self) -> Option<&'a str> {
        if matches!(self, Self::Echo(echo) if !echo.finished()) {
            return None;
        }
        self.id()
    }

    fn queued(&self, user: &str, ledger: &QueueLedger) -> QueuedMessage {
        let message = match self {
            Self::Inbox(row) | Self::Accepted(row) => accepted::human(row, user),
            Self::Echo(echo) => {
                let mut message = echo.message().clone();
                if let Some(id) = echo.reserved() {
                    message.id = id.to_owned();
                }
                message
            }
        };
        let state = match ledger.receipt(&message.id) {
            Some(Receipt::Unknown) => QueueState::Unconfirmed,
            Some(Receipt::Checking(_)) => QueueState::Checking,
            _ if ledger.processed(&message.id) => QueueState::Checking,
            None if matches!(self, Self::Echo(echo) if echo.finished() && !echo.confirmed()) => {
                QueueState::Unconfirmed
            }
            _ if matches!(self, Self::Inbox(row) if !row.urgency.is_priority()) => {
                QueueState::Queued
            }
            _ => QueueState::Pending,
        };
        QueuedMessage {
            message,
            state,
            can_delete: false,
            can_send_now: false,
        }
    }
}

fn sources<'a>(
    view: &'a View,
    user: &str,
    revision: u64,
    accepted: &'a [InboxMessage],
    echoes: &'a Echoes,
) -> Vec<Source<'a>> {
    let ledger = view.queue_ledgers.get(&view.id);
    let mut deliveries = Vec::new();
    let mut seen = HashSet::new();
    let mut admit = |source: Source<'a>| {
        if let Some(id) = source.id() {
            if !seen.insert(id) || ledger.is_some_and(|ledger| ledger.hidden(id)) {
                return;
            }
        }
        deliveries.push(source);
    };
    for row in accepted.iter().filter(|row| managed(row, user)) {
        admit(Source::Accepted(row));
    }
    for (_, echo) in echoes.for_agent(&view.id) {
        if view.session.as_ref() == Some(&echo.session)
            && echo.rewind == revision
            && echo.has_visible_echo()
        {
            admit(Source::Echo(echo));
        }
    }
    for row in &view.inbox {
        if !managed(row, user) || row.msg_type != MessageType::Standard || row.callback_id.is_some()
        {
            continue;
        }
        // Initial REST may contain every historical delivery, not just the queue.
        if row.processed && ledger.is_none_or(|ledger| ledger.receipt(&row.id).is_none()) {
            continue;
        }
        if reconciliation::legacy_inbox_sender(&view.snapshot.entries, row.sender.as_ref()) {
            continue;
        }
        admit(Source::Inbox(row));
    }
    deliveries
}

fn outstanding<'a>(
    view: &'a View,
    user: &str,
    revision: u64,
    accepted: &'a [InboxMessage],
    echoes: &'a Echoes,
) -> impl Iterator<Item = Source<'a>> {
    let mut deliveries = sources(view, user, revision, accepted, echoes);
    deliveries.retain(|source| !source.recorded(view, user));
    deliveries.into_iter()
}

pub(super) fn project(
    history: &History,
    view: &View,
    user: &str,
    revision: u64,
    queue: &mut Vec<QueuedMessage>,
) {
    let accepted = history.actions.accepted.read();
    let echoes = history.actions.echoes.read();
    let fallback = QueueLedger::default();
    let ledger = view.queue_ledgers.get(&view.id).unwrap_or(&fallback);
    queue.extend(
        outstanding(
            view,
            user,
            revision,
            accepted.rows(&view.id, revision),
            &echoes,
        )
        .map(|delivery| delivery.queued(user, ledger)),
    );
}
#[cfg(test)]
mod tests {
    use super::super::super::flow::Session;
    use super::*;
    use serde_json::json;

    fn send(id: &str, user: &str) -> InboxMessage {
        serde_json::from_value(json!({"id":id, "sender":{"kind":"user", "id":user},
            "msg_type":"standard", "urgency":"priority", "payload":"same text",
            "processed":false, "created_at":1}))
        .unwrap()
    }

    fn view() -> View {
        View {
            id: "agent".into(),
            session: Some(Session {
                user: Some("u".into()),
                revision: 1,
            }),
            ..View::default()
        }
    }

    fn ledger(view: &mut View) -> &mut QueueLedger {
        view.queue_ledgers.entry(view.id.clone()).or_default()
    }

    fn apply(view: &mut View, status: ReceiptStatus, dispatched: u64, now: u64) {
        let ledger = ledger(view);
        ledger.batch(vec!["send".into()], dispatched);
        let changes = ledger.changes(&HashMap::from([("send".into(), status)]), dispatched, now);
        ledger.apply(changes, now);
    }

    fn queue(view: &View, accepted: &[InboxMessage], echoes: &Echoes) -> Vec<QueuedMessage> {
        let fallback = QueueLedger::default();
        let ledger = view.queue_ledgers.get(&view.id).unwrap_or(&fallback);
        outstanding(view, "u", 0, accepted, echoes)
            .map(|source| source.queued("u", ledger))
            .collect()
    }

    #[test]
    fn conflicting_callback_or_foreign_history_cannot_clear_a_lost_ack_draft() {
        let mut view = view();
        let mut echoes = Echoes::default();
        echoes.begin(
            1,
            view.session.clone().unwrap(),
            "agent",
            0,
            Some("intended"),
            "same text".into(),
            vec![],
        );
        assert!(echoes.bind(1, "send".into()));
        echoes.finish(1, true, false);
        let mut wrong = send("send", "u");
        wrong.msg_type = MessageType::CallbackResponse;
        wrong.callback_id = Some("other".into());
        assert!(!matches_delivery(&wrong, &[], &echoes, "agent"));
        view.inbox.push(wrong);
        apply(&mut view, ReceiptStatus::Pending, 1, 2);
        let echo = echoes.get(1).unwrap();
        assert!(super::super::echo_evidence(&view, echo, 0).is_none());
        view.inbox.clear();
        view.snapshot.entries.push(
            serde_json::from_value(json!({
                "origin":"user","role":"User", "from":"user:other:Peer", "content":"same text",
                "msg_type":"callback_response","message_id":"send","created_at":1,
            }))
            .unwrap(),
        );
        assert!(super::super::echo_evidence(&view, echo, 0).is_none());
        view.snapshot.entries[0].from = Some("user:u:Viewer".into());
        assert!(matches!(
            super::super::echo_evidence(&view, echo, 0),
            Some(super::super::Evidence::History)
        ));
    }

    #[test]
    fn recorded_receipt_outside_window_suppresses_late_duplicate_not_equal_prose() {
        let mut view = view();
        let accepted = [send("send", "u")];
        let echoes = Echoes::default();
        let mut answer = send("uncorrelated", "u");
        answer.msg_type = MessageType::CallbackResponse;
        view.inbox = vec![
            send("foreign", "other"),
            send("send", "u"),
            send("equal", "u"),
            answer,
            InboxMessage {
                processed: true,
                ..send("old", "u")
            },
        ];
        let pending = queue(&view, &accepted, &echoes);
        assert_eq!(
            pending
                .iter()
                .map(|row| row.message.id.as_str())
                .collect::<Vec<_>>(),
            ["send", "equal"]
        );
        assert!(pending.iter().all(|row| row.state == QueueState::Pending));
        apply(&mut view, ReceiptStatus::Recorded, 1, 3);
        ledger(&mut view).delivered("send");
        let remaining = queue(&view, &accepted, &echoes);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].message.id, "equal");
        ledger(&mut view).remove("equal".into());
        assert!(queue(&view, &accepted, &echoes).is_empty());
    }

    #[test]
    fn processed_callback_needs_a_fresh_dispatch_two_seconds_after_observation() {
        let mut view = view();
        let accepted = [InboxMessage {
            msg_type: MessageType::CallbackResponse,
            callback_id: Some("answer".into()),
            ..send("send", "u")
        }];
        let echoes = Echoes::default();
        apply(&mut view, ReceiptStatus::Processed, 1, 5000);
        assert!(queue(&view, &accepted, &echoes)[0].state == QueueState::Checking);
        apply(&mut view, ReceiptStatus::Processed, 6999, 9000);
        assert_eq!(
            ledger(&mut view).receipt("send"),
            Some(Receipt::Checking(7000))
        );
        apply(&mut view, ReceiptStatus::Processed, 9001, 9002);
        assert!(queue(&view, &accepted, &echoes).is_empty());
        assert_eq!(
            ledger(&mut view).receipt("send"),
            Some(Receipt::ProcessedOnly)
        );
    }

    #[test]
    fn uncertain_echo_does_not_poll_before_completion_and_late_delivery_clears_only_owned_draft() {
        let mut view = view();
        let mut echoes = Echoes::default();
        echoes.begin(
            1,
            view.session.clone().unwrap(),
            "agent",
            0,
            None,
            "same text".into(),
            vec![],
        );
        assert!(echoes.bind(1, "send".into()));
        let poll = |view: &View, echoes: &Echoes| {
            outstanding(view, "u", 0, &[], echoes)
                .filter_map(|source| source.poll_id())
                .count()
        };
        assert_eq!(poll(&view, &echoes), 0);
        echoes.finish(1, true, false);
        echoes.track_restored_draft(1, 12);
        assert_eq!(poll(&view, &echoes), 1);
        apply(&mut view, ReceiptStatus::Unknown, 1, 2);
        assert!(queue(&view, &[], &echoes)[0].state == QueueState::Unconfirmed);
        assert!(ledger(&mut view).batch(vec!["send".into()], 3).is_empty());
        assert!(super::super::echo_evidence(&view, echoes.get(1).unwrap(), 0).is_none());
        view.inbox.push(send("send", "u"));
        ledger(&mut view).delivered("send");
        let evidence = super::super::echo_evidence(&view, echoes.get(1).unwrap(), 0).unwrap();
        assert_eq!(echoes.observe(1, evidence), Some(12));
        assert!(queue(&view, &[], &echoes)[0].state == QueueState::Pending);
        apply(&mut view, ReceiptStatus::Recorded, 3, 5);
        let evidence = super::super::echo_evidence(&view, echoes.get(1).unwrap(), 0).unwrap();
        assert_eq!(echoes.observe(1, evidence), None);
        assert!(echoes.get(1).is_none());
    }

    #[test]
    fn unknown_is_dismissible_without_claiming_recording_or_restarting_polling() {
        let mut view = view();
        view.inbox.push(send("send", "u"));
        apply(&mut view, ReceiptStatus::Unknown, 1, 2);
        ledger(&mut view).dismiss("send");
        ledger(&mut view).delivered("send");
        assert!(queue(&view, &[], &Echoes::default()).is_empty());
        assert_eq!(ledger(&mut view).receipt("send"), Some(Receipt::Dismissed));
    }
}
