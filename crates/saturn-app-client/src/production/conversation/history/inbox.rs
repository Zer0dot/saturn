//! Queue/transcript ownership depends on canonical identity, never equal text.
use std::collections::HashSet;

use saturn_app_client::surfaces::conversation::*;

use super::super::{accepted, projection, queue};
use super::transcript::append_transcript_entry;
use super::{deletable, View};
#[cfg(test)]
use super::{entries_with_stream, event_ids, HistorySnapshot};
use crate::models::{HistoryEntry, InboxMessage, InboxMessageSender};

#[derive(Debug, PartialEq)]
enum Placement {
    Hidden,
    Queue,
    Transcript,
}

fn placement(history: &HashSet<&str>, legacy: bool, message: &InboxMessage) -> Placement {
    if legacy || message.processed || history.contains(message.id.as_str()) {
        Placement::Hidden
    } else if message.urgency.is_priority() {
        Placement::Transcript
    } else {
        Placement::Queue
    }
}

/// Modern canonical inbox IDs trump unrelated legacy/import/system notices.
/// Missing identity is conservative only for inbox-derived history of this sender.
pub(super) fn legacy_inbox_sender(
    rows: &[HistoryEntry],
    sender: Option<&InboxMessageSender>,
) -> bool {
    let Some(sender) = sender.filter(|sender| sender.kind == "user") else {
        return false;
    };
    let Some(id) = sender.id.as_deref() else {
        return false;
    };
    let (mut modern, mut old) = (false, false);
    for row in rows.iter().filter(|row| {
        row.role.eq_ignore_ascii_case("user")
            && projection::own_sender(row.from.as_deref(), Some(id))
    }) {
        if row.message_id.is_some() {
            modern = true;
        } else {
            old = true;
        }
    }
    old && !modern
}

pub(super) fn project_accepted(
    view: &View,
    me: &str,
    receipts: &[InboxMessage],
    entries: &mut Vec<TranscriptEntry>,
) {
    let ledger = view.ledger();
    for message in receipts {
        if accepted::owned(message, me)
            && ledger.is_none_or(|ledger| ledger.accepts(&message.id))
            && !entries.iter().any(|entry| entry.id() == message.id)
        {
            entries.push(accepted::own_message(message, me));
        }
    }
}

// Resolve names only for visible priority agent messages, so unrelated graph
// changes do not become reactive dependencies of the conversation display.
pub(super) fn project_inbox(
    view: &View,
    me: &str,
    queue_session_current: bool,
    sync: bool,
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
        if sync && super::receipts::managed(message, me) {
            continue;
        }
        let place = placement(
            &history_ids,
            legacy_inbox_sender(&view.snapshot.entries, message.sender.as_ref()),
            message,
        );
        if place == Placement::Hidden {
            continue;
        }
        let own = accepted::owned(message, me);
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
                .map(|path| projection::uploaded_attachment(path, ""))
                .collect(),
            edit: None,
            can_edit: false,
        };
        if place == Placement::Queue {
            if own && message.msg_type == crate::models::MessageType::CallbackResponse {
                // SSE omits callback ID/purpose; only the validated receipt may echo it.
                continue;
            }
            if !queue::visible_to(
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
                projection::pending_transcript_entry(message, human, sender_name.as_deref()),
            );
        }
    }
    queue
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(id: &str, sender: serde_json::Value, urgency: &str) -> InboxMessage {
        serde_json::from_value(json!({
            "id": id, "sender": sender, "msg_type": "standard",
            "urgency": urgency, "payload": "equal prose", "processed": false,
            "created_at": 2, "attachments": ["/uploads/report.txt", "/uploads/image.png"],
        }))
        .unwrap()
    }

    fn queued_ids(queue: &[QueuedMessage]) -> Vec<&str> {
        queue.iter().map(|row| row.message.id.as_str()).collect()
    }

    #[test]
    fn system_notices_other_senders_and_old_imports_do_not_hide_modern_queues() {
        let sender = InboxMessageSender {
            kind: "user".into(),
            id: Some("u".into()),
        };
        let row = |from: &str, id: Option<&str>| -> HistoryEntry {
            serde_json::from_value(json!({"role":"User", "from":from, "message_id":id,
                "content":"identical text", "created_at":0.0}))
            .unwrap()
        };
        let mut rows = vec![row("system", None), row("user:other:Other", None)];
        assert!(!legacy_inbox_sender(&rows, Some(&sender)));
        rows.push(row("user:u:Person", None));
        assert!(legacy_inbox_sender(&rows, Some(&sender)));
        rows.push(row("user:u:Person", Some("modern-delivered")));
        assert!(!legacy_inbox_sender(&rows, Some(&sender)));
        let history = HashSet::from(["modern-delivered"]);
        let legacy = legacy_inbox_sender(&rows, Some(&sender));
        for id in ["equal-text-first", "equal-text-second"] {
            let queued = message(id, json!({"kind":"user", "id":"u"}), "normal");
            assert_eq!(placement(&history, legacy, &queued), Placement::Queue);
        }
    }

    #[test]
    fn placement_uses_identity_urgency_and_conservative_old_wire_queues() {
        let history = HashSet::from(["first"]);
        for (legacy, id, urgency, processed, expected) in [
            (false, "first", "normal", false, Placement::Hidden),
            (false, "first", "priority", false, Placement::Hidden),
            (false, "second", "normal", false, Placement::Queue),
            (false, "second", "priority", false, Placement::Transcript),
            (false, "second", "normal", true, Placement::Hidden),
            (true, "second", "normal", false, Placement::Hidden),
            (true, "second", "priority", false, Placement::Hidden),
        ] {
            let message = InboxMessage {
                processed,
                ..message(id, serde_json::Value::Null, urgency)
            };
            assert_eq!(placement(&history, legacy, &message), expected);
        }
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
            let queue = project_inbox(&view, viewer, current, false, &mut entries, |_| {
                panic!("normal messages must not read agent names")
            });
            assert!(entries.is_empty());
            assert_eq!(queued_ids(&queue), expected);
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
        let queue = project_inbox(&view, "u", true, false, &mut entries, |_| None);
        assert_eq!(queued_ids(&queue), ["normal"]);
        assert!(
            entries.is_empty(),
            "an uncorrelated callback never echoes its body"
        );
        assert!(project_inbox(&view, "other", true, false, &mut entries, |_| None).is_empty());
        assert!(entries.is_empty());

        view.inbox[0].processed = true;
        let receipts = std::slice::from_ref(&answer);
        project_accepted(&view, "u", receipts, &mut entries);
        project_accepted(&view, "u", receipts, &mut entries);
        assert_eq!(entries.len(), 1);
        let TranscriptEntry::Human(canonical) = &mut entries[0] else {
            panic!("expected human receipt");
        };
        canonical.text = "canonical body".into();
        project_accepted(&view, "u", receipts, &mut entries);
        assert!(
            matches!(&entries[..], [TranscriptEntry::Human(message)] if message.text == "canonical body")
        );
        entries.clear();
        project_accepted(&view, "other", receipts, &mut entries);
        assert!(entries.is_empty());
        view.ledger_mut().remove(answer.id.clone());
        project_accepted(&view, "u", receipts, &mut entries);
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
        let queue = project_inbox(&view, "u", false, false, &mut entries, |_| {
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
        let ids: Vec<_> = humans.iter().map(|message| message.id.as_str()).collect();
        assert_eq!(ids, ["own", "other", "legacy"]);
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
        let peer = json!({"kind":"agent", "id":"peer"});
        let human = json!({"kind":"user", "id":"u"});
        let mut claimed = message("processed", peer.clone(), "priority");
        claimed.processed = true;
        let rows = serde_json::from_value(json!([
            {"role":"User", "from":"user:u:Person", "content":"equal prose", "created_at":1.0},
            {"role":"User", "from":"peer:Peer", "content":"equal prose", "created_at":1.0,
             "message_id":"canonical"}
        ]))
        .unwrap();
        let mut view = View {
            snapshot: HistorySnapshot {
                entries: rows,
                ..Default::default()
            },
            inbox: vec![
                claimed,
                message("canonical", peer, "priority"),
                message("legacy-human", human.clone(), "priority"),
                message("queue-human", human, "normal"),
            ],
            ..Default::default()
        };
        let mut entries = Vec::new();
        let queue = project_inbox(&view, "u", true, false, &mut entries, |_| {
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
        let queue = project_inbox(&view, "u", true, false, &mut entries, |_| {
            panic!("human message lookup")
        });
        assert_eq!(queued_ids(&queue), ["queue-human"]);
        assert!(
            matches!(entries.as_slice(), [TranscriptEntry::Human(message)] if message.id == "legacy-human")
        );
    }

    #[test]
    fn only_priority_agents_resolve_names_and_adjacent_deliveries_retain_activity_identity() {
        let mut system = message("system", json!({"kind":"system"}), "priority");
        system.payload = "[trigger:watcher:test]\nupdate".into();
        let agent = |id: &str, sender: Option<&str>, urgency: &str| {
            message(id, json!({"kind":"agent", "id":sender}), urgency)
        };
        let view = View {
            inbox: vec![
                system,
                agent("named", Some("peer"), "priority"),
                agent("same-id-peer", Some("u"), "priority"),
                agent("missing-name", Some("gone"), "priority"),
                agent("missing-id", None, "priority"),
                agent("queued-agent", Some("queued"), "normal"),
            ],
            ..Default::default()
        };
        let mut looked_up = Vec::new();
        let mut entries = Vec::new();
        let queue = project_inbox(&view, "u", true, false, &mut entries, |id| {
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
            event_ids(block),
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

    fn schedule() -> InboxMessage {
        serde_json::from_value(json!({
            "id":"schedule-delivery", "sender":{"kind":"system"}, "msg_type":"system",
            "urgency":"priority", "payload":"[trigger:schedule:actual-id]\nscheduled body",
            "processed":false, "created_at":2,
        }))
        .unwrap()
    }

    fn peer(urgency: &str) -> InboxMessage {
        serde_json::from_value(json!({
            "id":"peer-delivery", "sender":{"kind":"agent","id":"u"},
            "msg_type":"standard", "urgency":urgency, "payload":"peer body",
            "processed":false, "created_at":2,
        }))
        .unwrap()
    }

    fn schedule_rows() -> Vec<HistoryEntry> {
        serde_json::from_value(json!([
            {"origin":"runtime","role":"User","from":"system","content":"prior runtime event",
             "seq":1,"created_at":1.0},
            {"origin":"schedule","role":"User","from":"system","msg_type":"system",
             "message_id":"schedule-delivery","content":"[trigger:schedule:actual-id]\nscheduled body",
             "seq":2,"created_at":2.0}
        ])).unwrap()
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
        project_inbox(&view, "u", true, false, &mut output, |_| {
            Some("Peer".into())
        });
        output
    }

    #[test]
    fn pending_priority_handoff_stale_inbox_processed_and_reload_keep_one_stable_delivery() {
        for (message, rows, label, origin, detail) in [
            (
                schedule(),
                schedule_rows as fn() -> Vec<HistoryEntry>,
                "Schedule",
                "Schedule",
                "[trigger:schedule:actual-id]\nscheduled body",
            ),
            (
                peer("priority"),
                peer_rows,
                "Agent message",
                "u:Peer",
                "peer body",
            ),
        ] {
            let pending = project(&rows()[..1], std::slice::from_ref(&message));
            let stale = project(&rows(), std::slice::from_ref(&message));
            let processed = InboxMessage {
                processed: true,
                ..message.clone()
            };
            let consumed = project(&rows(), &[processed]);
            let reloaded = project(&rows(), &[]);
            assert!(pending == stale && pending == consumed && pending == reloaded);
            let [TranscriptEntry::Activity(block)] = pending.as_slice() else {
                panic!("pending activity")
            };
            assert_eq!(block.id, "activity-history-1");
            assert_eq!(event_ids(block), ["history-1", message.id.as_str()]);
            assert_eq!(block.events[1].arrival_label, label);
            assert!(
                matches!(&block.events[1].detail, ActivityDetail::System { origin: o, detail: d }
                if o == origin && d == detail)
            );
        }
    }

    #[test]
    fn pending_priority_equal_payloads_keep_distinct_delivery_ids() {
        for first in [schedule(), peer("priority")] {
            let second = InboxMessage {
                id: format!("second-{}", first.id),
                ..first.clone()
            };
            let output = project(&[], &[first.clone(), second.clone()]);
            let [TranscriptEntry::Activity(block)] = output.as_slice() else {
                panic!("pending activity")
            };
            assert_eq!(event_ids(block), [first.id.as_str(), second.id.as_str()]);
        }
    }

    #[test]
    fn pending_peer_normal_urgency_preserves_queue_hiding_until_canonical_delivery() {
        let message = peer("normal");
        assert_eq!(
            placement(&HashSet::new(), false, &message),
            Placement::Queue,
        );
        assert!(!queue::visible_to(
            Some(("agent", Some("u"))),
            Some("u"),
            true,
        ));
        assert!(project(&[], std::slice::from_ref(&message)).is_empty());
        let delivered = project(&peer_rows()[1..], &[message]);
        assert_eq!(delivered.len(), 1);
        assert!(matches!(&delivered[0], TranscriptEntry::Activity(block)
            if block.events.len() == 1 && block.events[0].id == "peer-delivery"
                && block.events[0].arrival_label == "Agent message"));
    }

    #[test]
    fn pending_system_normal_urgency_stays_in_existing_queue_placement() {
        let message = InboxMessage {
            urgency: crate::models::Urgency::Normal,
            ..schedule()
        };
        assert!(project(&[], &[message]).is_empty());
    }
}
