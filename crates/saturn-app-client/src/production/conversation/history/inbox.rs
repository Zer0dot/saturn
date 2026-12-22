//! Transcript ownership depends on canonical identity, never equal text.
use std::collections::HashSet;

use saturn_app_client::surfaces::conversation::*;

use super::super::{accepted, projection};
use super::transcript::append_transcript_entry;
use super::View;
#[cfg(test)]
use super::{entries_with_stream, event_ids, HistorySnapshot};
use crate::models::{HistoryEntry, InboxMessage, InboxMessageSender};

/// A priority row shows ahead of its canonical history row; others wait for it.
fn shows_early(delivered: &HashSet<&str>, legacy: bool, message: &InboxMessage) -> bool {
    message.urgency.is_priority()
        && !legacy
        && !message.processed
        && !delivered.contains(message.id.as_str())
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

// The viewer's own rows are queue receipts, projected separately. Resolve names
// only for visible priority agent messages, so unrelated graph changes do not
// become reactive dependencies of the conversation display.
pub(super) fn project_inbox(
    view: &View,
    me: &str,
    entries: &mut Vec<TranscriptEntry>,
    mut sender_name: impl FnMut(&str) -> Option<String>,
) {
    let delivered: HashSet<_> = view
        .snapshot
        .entries
        .iter()
        .filter_map(|row| row.message_id.as_deref())
        .collect();
    for message in &view.inbox {
        let legacy = legacy_inbox_sender(&view.snapshot.entries, message.sender.as_ref());
        if accepted::owned(message, me) || !shows_early(&delivered, legacy, message) {
            continue;
        }
        let human = HumanMessage {
            id: message.id.clone(),
            sender_id: format!("inbox-sender-{}", message.sender_id().unwrap_or("unknown")),
            sender_name: "Message".into(),
            text: message.payload.clone(),
            attachments: accepted::attachments(&message.attachments),
            can_edit: false,
        };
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

    #[test]
    fn only_unidentified_rows_of_the_same_sender_mark_a_legacy_inbox() {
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
    }

    #[test]
    fn early_rows_need_priority_and_an_unseen_modern_identity() {
        let history = HashSet::from(["first"]);
        for (legacy, id, urgency, processed, expected) in [
            (false, "first", "normal", false, false),
            (false, "first", "priority", false, false),
            (false, "second", "normal", false, false),
            (false, "second", "priority", false, true),
            (false, "second", "priority", true, false),
            (true, "second", "normal", false, false),
            (true, "second", "priority", false, false),
        ] {
            let message = InboxMessage {
                processed,
                ..message(id, serde_json::Value::Null, urgency)
            };
            assert_eq!(shows_early(&history, legacy, &message), expected);
        }
    }

    #[test]
    fn priority_humans_leave_own_rows_to_receipts_and_keep_legacy_sender_fallback() {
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
        project_inbox(&view, "u", &mut entries, |_| {
            panic!("human and untyped messages must not read agent names")
        });
        let humans = entries
            .iter()
            .map(|entry| match entry {
                TranscriptEntry::Human(message) => message,
                _ => panic!("expected human fallback"),
            })
            .collect::<Vec<_>>();
        let ids: Vec<_> = humans.iter().map(|message| message.id.as_str()).collect();
        assert_eq!(ids, ["other", "legacy"]);
        assert_eq!(humans[0].sender_id, "inbox-sender-other");
        assert_eq!(humans[0].sender_name, "Message");
        assert_eq!(humans[1].sender_id, "inbox-sender-legacy-peer");
        assert!(humans
            .iter()
            .all(|message| !message.can_edit && message.attachments.len() == 2));
    }

    #[test]
    fn canonical_legacy_and_processed_rows_hide_inbox_deliveries_before_sender_lookup() {
        let peer = json!({"kind":"agent", "id":"peer"});
        let human = json!({"kind":"user", "id":"other"});
        let mut claimed = message("processed", peer.clone(), "priority");
        claimed.processed = true;
        let rows = serde_json::from_value(json!([
            {"role":"User", "from":"user:other:Person", "content":"equal prose", "created_at":1.0},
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
        project_inbox(&view, "u", &mut entries, |_| {
            panic!("hidden message lookup")
        });
        assert!(entries.is_empty());
        view.snapshot.entries.push(
            serde_json::from_value(json!({
                "role":"User", "from":"user:other:Person", "content":"equal prose", "created_at":2.0,
                "message_id":"another-delivery",
            }))
            .unwrap(),
        );
        project_inbox(&view, "u", &mut entries, |_| panic!("human message lookup"));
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
        project_inbox(&view, "u", &mut entries, |id| {
            looked_up.push(id.to_owned());
            match id {
                "peer" => Some("Peer".into()),
                "u" => Some("Same-ID peer".into()),
                _ => None,
            }
        });
        assert_eq!(looked_up, ["peer", "u", "gone"]);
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
        let mut output = entries_with_stream(rows, vec![], "a", "u", None);
        let view = View {
            snapshot: HistorySnapshot {
                entries: rows.to_vec(),
                ..Default::default()
            },
            inbox: inbox.to_vec(),
            ..Default::default()
        };
        project_inbox(&view, "u", &mut output, |_| Some("Peer".into()));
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
    fn pending_peer_normal_urgency_stays_hidden_until_canonical_delivery() {
        let message = peer("normal");
        assert!(project(&[], std::slice::from_ref(&message)).is_empty());
        let delivered = project(&peer_rows()[1..], &[message]);
        assert_eq!(delivered.len(), 1);
        assert!(matches!(&delivered[0], TranscriptEntry::Activity(block)
            if block.events.len() == 1 && block.events[0].id == "peer-delivery"
                && block.events[0].arrival_label == "Agent message"));
    }

    #[test]
    fn pending_system_normal_urgency_stays_hidden() {
        let message = InboxMessage {
            urgency: crate::models::Urgency::Normal,
            ..schedule()
        };
        assert!(project(&[], &[message]).is_empty());
    }
}
