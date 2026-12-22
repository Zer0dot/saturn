use std::collections::{HashMap, HashSet};

use dioxus::prelude::*;
use saturn_app_client::surfaces::conversation::*;

use super::super::{
    accepted,
    echo::{self, Echo, Echoes},
    queue::{QueueLedger, Receipt},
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
                    let state = view.ledger().and_then(|ledger| ledger.receipt(id));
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
            let now = crate::models::history_now_ms();
            history.view.write().ledger_mut().apply(recorded, now);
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
        if let Some(ledger) = view.peek().ledger() {
            return ledger.batch(ids, now_ms as u64);
        }
        let batch = view.write().ledger_mut().batch(ids, now_ms as u64);
        batch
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
            view.ledger().unwrap_or(&QueueLedger::default()).changes(
                receipts,
                dispatched_ms as u64,
                now,
            )
        };
        if !changes.is_empty() {
            view.write().ledger_mut().apply(changes, now);
        }
        let view = view.peek();
        let ledger = view.ledger()?;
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
        QueuedMessage { message, state }
    }
}

fn sources<'a>(
    view: &'a View,
    user: &str,
    revision: u64,
    accepted: &'a [InboxMessage],
    echoes: &'a Echoes,
) -> Vec<Source<'a>> {
    let ledger = view.ledger();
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
        if super::inbox::legacy_inbox_sender(&view.snapshot.entries, row.sender.as_ref()) {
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
) -> Vec<QueuedMessage> {
    let accepted = history.actions.accepted.read();
    let echoes = history.actions.echoes.read();
    let fallback = QueueLedger::default();
    let ledger = view.ledger().unwrap_or(&fallback);
    outstanding(
        view,
        user,
        revision,
        accepted.rows(&view.id, revision),
        &echoes,
    )
    .map(|delivery| delivery.queued(user, ledger))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::super::super::flow::Session;
    use super::super::{echo_evidence, Evidence};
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

    fn apply(view: &mut View, status: ReceiptStatus, dispatched: u64, now: u64) {
        let ledger = view.ledger_mut();
        ledger.batch(vec!["send".into()], dispatched);
        let changes = ledger.changes(&HashMap::from([("send".into(), status)]), dispatched, now);
        ledger.apply(changes, now);
    }

    fn queue_for(
        view: &View,
        user: &str,
        accepted: &[InboxMessage],
        echoes: &Echoes,
    ) -> Vec<QueuedMessage> {
        let fallback = QueueLedger::default();
        let ledger = view.ledger().unwrap_or(&fallback);
        outstanding(view, user, 0, accepted, echoes)
            .map(|source| source.queued(user, ledger))
            .collect()
    }

    fn queue(view: &View, accepted: &[InboxMessage], echoes: &Echoes) -> Vec<QueuedMessage> {
        queue_for(view, "u", accepted, echoes)
    }

    fn ids(queue: &[QueuedMessage]) -> Vec<&str> {
        queue.iter().map(|row| row.message.id.as_str()).collect()
    }

    fn normal(id: &str, sender: serde_json::Value) -> InboxMessage {
        serde_json::from_value(json!({
            "id": id, "sender": sender, "msg_type": "standard", "urgency": "normal",
            "payload": "equal prose", "processed": false, "created_at": 2,
            "attachments": ["/uploads/report.txt", "/uploads/image.png"],
        }))
        .unwrap()
    }

    #[test]
    fn inbox_queues_only_the_current_viewers_rows_with_read_only_attachments() {
        let mut view = view();
        view.inbox = vec![
            normal("own", json!({"kind":"user", "id":"u"})),
            normal("other", json!({"kind":"user", "id":"other"})),
            normal("agent", json!({"kind":"agent", "id":"u"})),
            normal("system", json!({"kind":"system"})),
            normal("unknown", json!(null)),
            normal("no-id", json!({"kind":"user"})),
            normal("empty-id", json!({"kind":"user", "id":""})),
            normal("future", json!({"kind":"future", "id":"u"})),
        ];
        let accepted = [send("sent", "u")];
        for (viewer, expected) in [
            ("u", vec!["sent", "own"]),
            ("other", vec!["other"]),
            ("", vec![]),
        ] {
            let queue = queue_for(&view, viewer, &accepted, &Echoes::default());
            assert_eq!(ids(&queue), expected);
            let Some(row) = queue.last() else { continue };
            assert_eq!(row.message.sender_id, viewer);
            assert_eq!(row.message.sender_name, "You");
            assert_eq!(row.message.text, "equal prose");
            assert!(!row.message.can_edit);
            assert!(row.state == QueueState::Queued);
            let [report, image] = &row.message.attachments[..] else {
                panic!("two attachments")
            };
            assert_eq!(report.id, "file:/uploads/report.txt");
            assert_eq!(report.name, "report.txt");
            assert!(report.image_src.is_none());
            assert_eq!(image.detail, "image/png");
            assert_eq!(image.image_src.as_deref(), Some("/api/v1/files/image.png"));
            assert!([report, image]
                .iter()
                .all(|file| matches!(file.state, AttachmentState::Ready)));
        }
    }

    #[test]
    fn equal_prose_in_delivered_history_does_not_hide_a_modern_queue() {
        let mut view = view();
        let own = json!({"kind":"user", "id":"u"});
        view.inbox = ["equal-text-first", "equal-text-second"]
            .map(|id| normal(id, own.clone()))
            .into();
        let row = |id: Option<&str>| {
            serde_json::from_value(
                json!({"role":"User", "from":"user:u:Person", "message_id":id,
                "content":"equal prose", "created_at":0.0}),
            )
            .unwrap()
        };
        view.snapshot.entries = vec![row(None)];
        assert!(queue(&view, &[], &Echoes::default()).is_empty());
        view.snapshot.entries.push(row(Some("modern-delivered")));
        assert_eq!(
            ids(&queue(&view, &[], &Echoes::default())),
            ["equal-text-first", "equal-text-second"]
        );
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
        assert!(echo_evidence(&view, echo, 0).is_none());
        view.inbox.clear();
        view.snapshot.entries.push(
            serde_json::from_value(json!({
                "origin":"user","role":"User", "from":"user:other:Peer", "content":"same text",
                "msg_type":"callback_response","message_id":"send","created_at":1,
            }))
            .unwrap(),
        );
        assert!(echo_evidence(&view, echo, 0).is_none());
        view.snapshot.entries[0].from = Some("user:u:Viewer".into());
        assert!(matches!(
            echo_evidence(&view, echo, 0),
            Some(Evidence::History)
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
        assert_eq!(ids(&pending), ["send", "equal"]);
        assert!(pending.iter().all(|row| row.state == QueueState::Pending));
        apply(&mut view, ReceiptStatus::Recorded, 1, 3);
        view.ledger_mut().delivered("send");
        let remaining = queue(&view, &accepted, &echoes);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].message.id, "equal");
        view.ledger_mut().remove("equal".into());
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
            view.ledger_mut().receipt("send"),
            Some(Receipt::Checking(7000))
        );
        apply(&mut view, ReceiptStatus::Processed, 9001, 9002);
        assert!(queue(&view, &accepted, &echoes).is_empty());
        assert_eq!(
            view.ledger_mut().receipt("send"),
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
        let unconfirmed = queue(&view, &[], &echoes);
        assert_eq!(ids(&unconfirmed), ["send"]);
        assert!(unconfirmed[0].state == QueueState::Unconfirmed);
        assert!(view.ledger_mut().batch(vec!["send".into()], 3).is_empty());
        assert!(echo_evidence(&view, echoes.get(1).unwrap(), 0).is_none());
        view.inbox.push(send("send", "u"));
        view.ledger_mut().delivered("send");
        let evidence = echo_evidence(&view, echoes.get(1).unwrap(), 0).unwrap();
        assert_eq!(echoes.observe(1, evidence), Some(12));
        let confirmed = queue(&view, &[], &echoes);
        assert_eq!(ids(&confirmed), ["send"]);
        assert!(confirmed[0].state == QueueState::Pending);
        apply(&mut view, ReceiptStatus::Recorded, 3, 5);
        let evidence = echo_evidence(&view, echoes.get(1).unwrap(), 0).unwrap();
        assert_eq!(echoes.observe(1, evidence), None);
        assert!(echoes.get(1).is_none());
    }

    #[test]
    fn unknown_is_dismissible_without_claiming_recording_or_restarting_polling() {
        let mut view = view();
        view.inbox.push(send("send", "u"));
        apply(&mut view, ReceiptStatus::Unknown, 1, 2);
        view.ledger_mut().dismiss("send");
        view.ledger_mut().delivered("send");
        assert!(queue(&view, &[], &Echoes::default()).is_empty());
        assert_eq!(view.ledger_mut().receipt("send"), Some(Receipt::Dismissed));
    }
}
