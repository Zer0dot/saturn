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
