//! Per-session queue identity tombstones. No payloads, callbacks, or ownership inference.
use std::collections::HashSet;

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
