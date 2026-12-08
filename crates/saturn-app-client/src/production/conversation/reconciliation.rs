//! Queue/transcript ownership depends on canonical identity, never equal text.
use std::collections::HashSet;
#[derive(Debug, PartialEq)]
pub(super) enum Placement {
    Hidden,
    Queue,
    Transcript,
}

pub(super) fn placement(
    history: &HashSet<&str>,
    legacy: bool,
    id: &str,
    urgency: &str,
    processed: bool,
) -> Placement {
    if legacy || processed || history.contains(id) {
        Placement::Hidden
    } else if urgency == "normal" {
        Placement::Queue
    } else if urgency == "priority" {
        Placement::Transcript
    } else {
        Placement::Hidden
    }
}

/// Modern canonical inbox IDs trump unrelated legacy/import/system notices.
/// Missing identity is conservative only for inbox-derived history of this sender.
pub(super) fn legacy_inbox_sender(
    rows: &[crate::models::HistoryEntry],
    sender: Option<&crate::models::InboxMessageSender>,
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
            && super::projection::own_sender(row.from.as_deref(), Some(id))
    }) {
        if row.message_id.is_some() {
            modern = true;
        } else {
            old = true;
        }
    }
    old && !modern
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn system_notices_other_senders_and_old_imports_do_not_hide_modern_queues() {
        let sender = crate::models::InboxMessageSender {
            kind: "user".into(),
            id: Some("u".into()),
        };
        let row = |from: &str, id: Option<&str>| crate::models::HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            role: "User".into(),
            from: Some(from.into()),
            message_id: id.map(str::to_owned),
            content: serde_json::json!("identical text"),
            seq: None,
            created_at: 0.0,
        };
        let mut rows = vec![row("system", None), row("user:other:Other", None)];
        assert!(!legacy_inbox_sender(&rows, Some(&sender)));
        rows.push(row("user:u:Person", None));
        assert!(legacy_inbox_sender(&rows, Some(&sender))); // genuine old inbox wire
        rows.push(row("user:u:Person", Some("modern-delivered")));
        assert!(!legacy_inbox_sender(&rows, Some(&sender)));
        let history = HashSet::from(["modern-delivered"]);
        for id in ["equal-text-first", "equal-text-second"] {
            assert_eq!(
                placement(
                    &history,
                    legacy_inbox_sender(&rows, Some(&sender)),
                    id,
                    "normal",
                    false
                ),
                Placement::Queue
            );
        }
    }
    #[test]
    fn source_order_does_not_duplicate_or_remove_distinct_identical_messages() {
        let mut history = HashSet::new();
        assert_eq!(
            placement(&history, false, "first", "normal", false),
            Placement::Queue
        );
        history.insert("first");
        assert_eq!(
            placement(&history, false, "first", "normal", false),
            Placement::Hidden
        );
        // Payload is intentionally not an input: two equal texts stay distinct.
        assert_eq!(
            placement(&history, false, "second", "normal", false),
            Placement::Queue
        );
        assert_eq!(
            placement(&history, false, "second", "priority", false),
            Placement::Transcript
        );
        history.insert("second");
        assert_eq!(
            placement(&history, false, "second", "priority", false),
            Placement::Hidden
        );
    }
    #[test]
    fn processed_and_old_wire_queues_are_conservative() {
        assert_eq!(
            placement(&HashSet::new(), false, "first", "normal", true),
            Placement::Hidden
        );
        assert_eq!(
            placement(&HashSet::new(), true, "first", "normal", false),
            Placement::Hidden
        );
        assert_eq!(
            placement(&HashSet::new(), true, "first", "priority", false),
            Placement::Hidden
        );
    }
}
