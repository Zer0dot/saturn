//! Canonical queue ownership and per-session identity tombstones.
use crate::models::ReceiptStatus;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Receipt {
    Inbox,
    Recheck,
    Pending,
    Checking(u64),
    Recorded,
    ProcessedOnly,
    Unknown,
    Dismissed,
}

impl Receipt {
    pub fn terminal(self) -> bool {
        matches!(self, Self::Recorded | Self::ProcessedOnly | Self::Dismissed)
    }
}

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
    negative_valid: RefCell<HashSet<String>>,
    receipts: HashMap<String, (Receipt, Cell<u64>)>,
    removed: HashSet<String>,
}

impl QueueLedger {
    pub fn receipt(&self, id: &str) -> Option<Receipt> {
        self.receipts.get(id).map(|(receipt, _)| *receipt)
    }

    pub fn hidden(&self, id: &str) -> bool {
        !self.accepts(id) || self.receipt(id).is_some_and(Receipt::terminal)
    }

    pub fn dismiss(&mut self, id: &str) {
        if self.receipt(id) == Some(Receipt::Unknown) {
            self.receipts
                .insert(id.to_owned(), (Receipt::Dismissed, Cell::default()));
        }
    }

    fn positive(&mut self, id: &str) {
        self.negative_valid.get_mut().remove(id);
        if self.receipt(id) == Some(Receipt::Unknown) {
            self.receipts
                .insert(id.to_owned(), (Receipt::Recheck, Cell::default()));
        }
    }

    pub fn delivered(&mut self, id: &str) {
        self.positive(id);
        if self.receipt(id).is_none() {
            self.receipts
                .insert(id.to_owned(), (Receipt::Inbox, Cell::default()));
        }
    }

    pub fn batch(&self, mut ids: Vec<String>, now: u64) -> Vec<String> {
        ids.retain(|id| !self.hidden(id) && self.receipt(id) != Some(Receipt::Unknown));
        ids.sort_unstable();
        ids.dedup();
        ids.sort_by_key(|id| {
            let due = self.receipt(id) == Some(Receipt::Recheck)
                || matches!(self.receipt(id), Some(Receipt::Checking(at)) if now >= at);
            let last = self.receipts.get(id).map_or(0, |(_, tick)| tick.get());
            (!due, last)
        });
        ids.truncate(32);
        // One read in flight. Later inbox evidence invalidates only that ID's negative.
        self.negative_valid.replace(ids.iter().cloned().collect());
        ids
    }

    pub fn changes(
        &self,
        receipts: &HashMap<String, ReceiptStatus>,
        dispatched: u64,
        now: u64,
    ) -> Vec<(String, Receipt)> {
        let mut changes = vec![];
        for (id, status) in receipts {
            if self.hidden(id) {
                continue;
            }
            let next = match status {
                ReceiptStatus::Recorded => Receipt::Recorded,
                ReceiptStatus::Unknown if !self.negative_valid.borrow().contains(id) => {
                    Receipt::Recheck
                }
                ReceiptStatus::Unknown => Receipt::Unknown,
                ReceiptStatus::Pending => Receipt::Pending,
                ReceiptStatus::Processed => match self.receipt(id) {
                    Some(Receipt::Checking(at)) if dispatched >= at => Receipt::ProcessedOnly,
                    Some(Receipt::Checking(at)) => Receipt::Checking(at),
                    _ => Receipt::Checking(now.saturating_add(2000)),
                },
            };
            if self.receipt(id) != Some(next) {
                changes.push((id.clone(), next));
            } else if let Some((_, tick)) = self.receipts.get(id) {
                // Rotate without invalidating the display on an unchanged receipt.
                tick.set(now);
            }
        }
        changes
    }

    pub fn apply(&mut self, changes: Vec<(String, Receipt)>, now: u64) {
        for (id, next) in changes {
            self.receipts.insert(id, (next, Cell::new(now)));
        }
    }

    pub fn process(&mut self, id: String) {
        if !self.processed.contains(&id) {
            self.positive(&id);
            self.processed.insert(id);
        }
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

#[cfg(test)]
mod receipt_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn pending_batches_cover_every_id_even_with_duplicates(n in 33..140usize) {
            let mut ledger=QueueLedger::default();
            let all:Vec<_>=(0..n).map(|i| i.to_string()).collect();
            let mut seen=HashSet::new();
            for now in 1..=n.div_ceil(32) {
                let batch=ledger.batch([all.clone(),all.clone()].concat(), now as u64);
                let receipts:HashMap<_,_>=batch.into_iter().map(|id|(id,ReceiptStatus::Pending)).collect();
                prop_assert_eq!(receipts.len(),32);
                seen.extend(receipts.keys().cloned());
                let changes=ledger.changes(&receipts,now as u64, now as u64);
                ledger.apply(changes,now as u64);
            }
            prop_assert_eq!(seen.len(),n);
        }
    }

    #[test]
    fn delivery_during_read_fences_only_its_own_negative_even_in_same_tick() {
        let mut ledger = QueueLedger::default();
        let ids = vec!["late".into(), "missing".into()];
        let unknown = HashMap::from([
            ("late".into(), ReceiptStatus::Unknown),
            ("missing".into(), ReceiptStatus::Unknown),
        ]);
        ledger.batch(ids.clone(), 1);
        ledger.delivered("late");
        let changes = ledger.changes(&unknown, 1, 1);
        ledger.apply(changes, 1);
        assert_eq!(ledger.receipt("missing"), Some(Receipt::Unknown));
        assert_eq!(ledger.batch(ids.clone(), 2), ["late"]);
        let changes = ledger.changes(
            &HashMap::from([("late".into(), ReceiptStatus::Unknown)]),
            2,
            3,
        );
        ledger.apply(changes, 3);
        assert!(ledger.batch(ids, 4).is_empty());
    }

    #[test]
    fn processing_reopens_unknown_only_once_without_claiming_recording() {
        let mut ledger = QueueLedger::default();
        let ids = vec!["send".into()];
        let unknown = HashMap::from([("send".into(), ReceiptStatus::Unknown)]);
        ledger.batch(ids.clone(), 1);
        let changes = ledger.changes(&unknown, 1, 2);
        ledger.apply(changes, 2);
        assert!(ledger.batch(ids.clone(), 3).is_empty());
        ledger.process("send".into());
        assert_eq!(ledger.receipt("send"), Some(Receipt::Recheck));
        assert_eq!(ledger.batch(ids.clone(), 4), ids);
        let changes = ledger.changes(&unknown, 4, 5);
        ledger.apply(changes, 5);
        ledger.process("send".into());
        assert!(ledger.batch(ids, 6).is_empty());
    }

    #[test]
    fn due_processed_receipts_precede_pending_without_waking_a_stable_display() {
        let mut ledger = QueueLedger::default();
        let all: Vec<_> = (0..70).map(|i| i.to_string()).collect();
        let processed = HashMap::from([("69".into(), ReceiptStatus::Processed)]);
        let changes = ledger.changes(&processed, 50, 100);
        ledger.apply(changes, 100);
        assert!(ledger.changes(&processed, 2099, 2101).is_empty());
        assert_eq!(ledger.batch(all, 2102)[0], "69");
        let pending = HashMap::from([("11".into(), ReceiptStatus::Pending)]);
        let changes = ledger.changes(&pending, 2102, 2103);
        ledger.apply(changes, 2103);
        assert!(ledger.changes(&pending, 2104, 2105).is_empty());
    }
}
