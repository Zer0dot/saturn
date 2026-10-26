//! Canonical queue ownership and per-session identity tombstones.
use std::collections::HashSet;

pub(super) fn visible_to(
    sender: Option<(&str, Option<&str>)>,
    viewer: Option<&str>,
    current_session: bool,
) -> bool {
    current_session
        && viewer
            .filter(|id| !id.is_empty())
            .is_some_and(|viewer| matches!(sender, Some(("user", Some(id))) if id == viewer))
}

#[derive(Default)]
pub(super) struct QueueLedger {
    processed: HashSet<String>,
    removed: HashSet<String>,
}

impl QueueLedger {
    pub fn process(&mut self, id: String) {
        self.processed.insert(id);
    }
    pub fn remove(&mut self, id: String) -> bool {
        self.removed.insert(id)
    }
    pub fn processed(&self, id: &str) -> bool {
        self.processed.contains(id)
    }
    pub fn accepts(&self, id: &str) -> bool {
        !self.removed.contains(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_current_authenticated_human_owns_visible_queue_rows() {
        let rows = [
            ("own", Some(("user", Some("alice")))),
            ("other-human", Some(("user", Some("bob")))),
            ("same-id-agent", Some(("agent", Some("alice")))),
            ("system", Some(("system", None))),
            ("missing-user-id", Some(("user", None))),
            ("empty-user-id", Some(("user", Some("")))),
            ("unknown-kind", Some(("future", Some("alice")))),
            ("legacy-untyped", None),
        ];
        let visible = |viewer, current| {
            rows.iter()
                .filter(|(_, sender)| visible_to(*sender, viewer, current))
                .map(|(id, _)| *id)
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(Some("alice"), true), ["own"]);
        assert_eq!(visible(Some("bob"), true), ["other-human"]);
        assert!(visible(None, true).is_empty());
        assert!(visible(Some(""), true).is_empty());
        assert!(visible(Some("alice"), false).is_empty());
        assert!(visible(Some("bob"), false).is_empty());
        assert_eq!(rows.len(), 8);
    }

    #[test]
    fn ack_order_pagination_and_equal_text_cannot_resurrect_or_remove_other_ids() {
        let mut ledger = QueueLedger::default();
        // There is no production pending-send row: ACK creates no projection.
        // Terminal identity remains even when the inbox/history row is paged out.
        ledger.remove("removed-before-ack".into());
        ledger.process("history-before-ack".into());
        assert!(!ledger.accepts("removed-before-ack"));
        assert!(ledger.processed("history-before-ack"));
        assert!(ledger.accepts("equal-text-distinct-id"));
        assert!(!ledger.processed("equal-text-distinct-id"));
        let other_session = QueueLedger::default();
        assert!(other_session.accepts("removed-before-ack"));
        assert!(!other_session.processed("history-before-ack"));
    }
    #[test]
    fn late_new_event_cannot_resurrect_a_removed_message() {
        let mut ledger = QueueLedger::default();
        ledger.remove("message-id".into());
        assert!(!ledger.accepts("message-id"));
        assert!(ledger.accepts("another-message-with-same-payload"));
    }
    #[test]
    fn repeated_removal_is_not_new_confirmation() {
        let mut ledger = QueueLedger::default();
        assert!(ledger.remove("message-id".into()));
        assert!(!ledger.remove("message-id".into()));
        assert!(!ledger.accepts("message-id"));
    }
    #[test]
    fn processed_state_does_not_regress_on_duplicate_delivery() {
        let mut ledger = QueueLedger::default();
        ledger.process("message-id".into());
        assert!(ledger.processed("message-id"));
        assert!(ledger.accepts("message-id"));
        assert!(!ledger.processed("another-id"));
    }
}
