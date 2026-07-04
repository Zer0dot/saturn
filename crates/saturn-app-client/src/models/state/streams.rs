use std::collections::HashMap;

use crate::models::{HistoryEntry, InboxMessage};

/// Per-agent history buffer high watermark: drain when exceeded.
pub const HISTORY_BUFFER_HIGH: usize = 200;
/// Per-agent history buffer low watermark: drain down to this many.
pub const HISTORY_BUFFER_LOW: usize = 100;
/// Inbox buffer high watermark: drain when exceeded.
pub const INBOX_BUFFER_HIGH: usize = 200;
/// Inbox buffer low watermark: drain down to this many.
pub const INBOX_BUFFER_LOW: usize = 100;

/// Per-agent SSE history buffer; partitioned so a chatty agent can't evict
/// another's queued entries. `invalidations` counts structural rewrites
/// (e.g. compaction) that `HistoryView` refetches on, and drains on reopen.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryStreamState {
    pub buffers: HashMap<String, Vec<HistoryEntry>>,
    pub invalidations: HashMap<String, u64>,
}

impl HistoryStreamState {
    /// Push an entry into the target agent's bucket, applying the per-agent cap.
    pub fn push(&mut self, agent_id: String, entry: HistoryEntry) {
        let bucket = self.buffers.entry(agent_id).or_default();
        bucket.push(entry);
        if bucket.len() > HISTORY_BUFFER_HIGH {
            let excess = bucket.len() - HISTORY_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    /// Remove and return all queued entries for an agent (empty Vec if none).
    pub fn take(&mut self, agent_id: &str) -> Vec<HistoryEntry> {
        self.buffers
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Non-destructive peek — used to check whether a drain is worth scheduling.
    pub fn has_pending(&self, agent_id: &str) -> bool {
        self.buffers.get(agent_id).is_some_and(|v| !v.is_empty())
    }

    /// Marks an agent's cached history stale: clears queued SSE entries (would
    /// be pre-rewrite garbage) and bumps the counter so HistoryView refetches.
    pub fn invalidate(&mut self, agent_id: &str) {
        self.buffers.remove(agent_id);
        let counter = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *counter += 1;
    }
}

/// Merge `incoming` into `current`, returning the entries actually inserted (in insertion order).
///
/// Dedup by `seq`: a `Some(seq)` entry is a duplicate iff `current` already holds that seq (content-agnostic, so identical same-second messages both survive); `None`-seq entries (older runtimes) fall back to full-struct equality against the pre-merge snapshot.
///
/// Ordering: existing entries never reorder. A seq-bearing entry inserts before the first greater seq, located by scanning from the end past the contiguous greater-seq tail. A `<=` seq or a `None`-seq entry (unknown order) is a hard barrier that stops the scan, so a low-seq straggler lands after trailing `None` rows rather than jumping ahead of them. `None`-seq incoming entries always append.
pub fn merge_history_entries(
    current: &mut Vec<HistoryEntry>,
    incoming: Vec<HistoryEntry>,
) -> Vec<HistoryEntry> {
    // Legacy equality fallback matches only pre-merge state, so identical None-seq entries within one batch are both kept.
    let snapshot = current.clone();
    let mut inserted = Vec::new();
    for entry in incoming {
        match entry.seq {
            Some(seq) => {
                if current.iter().any(|e| e.seq == Some(seq)) {
                    continue;
                }
                // Scan from the end, moving the slot left only across strictly-greater seqs; a `<=` seq or a `None` barrier stops it. Keeps the insert deterministic and never reorders existing rows or jumps a None.
                let mut pos = current.len();
                for i in (0..current.len()).rev() {
                    match current[i].seq {
                        Some(s) if s > seq => pos = i,
                        _ => break,
                    }
                }
                current.insert(pos, entry.clone());
                inserted.push(entry);
            }
            None => {
                if snapshot.contains(&entry) {
                    continue;
                }
                current.push(entry.clone());
                inserted.push(entry);
            }
        }
    }
    inserted
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamingState {
    pub streams: HashMap<String, String>, // agent_id → accumulated answer text
    pub reasoning: HashMap<String, String>, // agent_id → accumulated live reasoning
}

/// Per-agent SSE inbox buffer; mirrors HistoryStreamState's partitioning.
/// `invalidations` lets AgentPanel subscribe to just its own bumps.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InboxStreamState {
    pub new_messages: HashMap<String, Vec<InboxMessage>>,
    pub processed_ids: HashMap<String, Vec<String>>,
    pub removed_ids: HashMap<String, Vec<String>>,
    pub invalidations: HashMap<String, u64>,
}

impl InboxStreamState {
    pub fn push_new(&mut self, agent_id: String, msg: InboxMessage) {
        let bucket = self.new_messages.entry(agent_id).or_default();
        bucket.push(msg);
        if bucket.len() > INBOX_BUFFER_HIGH {
            let excess = bucket.len() - INBOX_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    pub fn push_processed(&mut self, agent_id: String, id: String) {
        let bucket = self.processed_ids.entry(agent_id).or_default();
        bucket.push(id);
        if bucket.len() > INBOX_BUFFER_HIGH {
            let excess = bucket.len() - INBOX_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    pub fn push_removed(&mut self, agent_id: String, id: String) {
        let bucket = self.removed_ids.entry(agent_id).or_default();
        bucket.push(id);
        if bucket.len() > INBOX_BUFFER_HIGH {
            let excess = bucket.len() - INBOX_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    pub fn take_new(&mut self, agent_id: &str) -> Vec<InboxMessage> {
        self.new_messages
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub fn take_processed(&mut self, agent_id: &str) -> Vec<String> {
        self.processed_ids
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub fn take_removed(&mut self, agent_id: &str) -> Vec<String> {
        self.removed_ids
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub fn invalidate_agent(&mut self, agent_id: &str) {
        let n = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *n += 1;
    }
}

#[cfg(test)]
mod merge_history_tests {
    use super::merge_history_entries;
    use crate::models::HistoryEntry;

    fn entry(seq: Option<i64>, content: &str, ts: f64) -> HistoryEntry {
        HistoryEntry {
            role: "user".to_string(),
            content: serde_json::Value::String(content.to_string()),
            created_at: ts,
            seq,
            from: Some("user:u1:User".to_string()),
        }
    }

    fn contents(v: &[HistoryEntry]) -> Vec<&str> {
        v.iter().map(|e| e.content.as_str().unwrap()).collect()
    }

    #[test]
    fn duplicate_seq_is_dropped_regardless_of_content() {
        let mut cur = vec![entry(Some(5), "hello", 100.0)];
        let inserted = merge_history_entries(&mut cur, vec![entry(Some(5), "hello", 100.0)]);
        assert!(inserted.is_empty(), "same seq re-delivered → duplicate");
        assert_eq!(cur.len(), 1);
    }

    #[test]
    fn identical_content_same_second_distinct_seq_both_kept() {
        // The regression: two byte-identical messages in the same epoch
        // second used to collapse under full-struct equality.
        let mut cur = vec![entry(Some(5), "same", 100.0)];
        let inserted = merge_history_entries(&mut cur, vec![entry(Some(6), "same", 100.0)]);
        assert_eq!(inserted.len(), 1);
        assert_eq!(cur.len(), 2);
        assert_eq!(cur[1].seq, Some(6));
    }

    #[test]
    fn out_of_order_arrival_ends_sorted() {
        // seq 7 arrives before seq 6 (e.g. SSE outran a REST backfill row).
        let mut cur = vec![entry(Some(5), "a", 100.0)];
        let inserted = merge_history_entries(
            &mut cur,
            vec![entry(Some(7), "c", 100.0), entry(Some(6), "b", 100.0)],
        );
        assert_eq!(inserted.len(), 2);
        assert_eq!(
            cur.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![Some(5), Some(6), Some(7)]
        );
        assert_eq!(contents(&cur), vec!["a", "b", "c"]);
    }

    #[test]
    fn duplicate_seq_within_one_batch_kept_once() {
        let mut cur = Vec::new();
        let inserted = merge_history_entries(
            &mut cur,
            vec![entry(Some(3), "x", 100.0), entry(Some(3), "x", 100.0)],
        );
        assert_eq!(inserted.len(), 1, "earlier incoming item wins");
        assert_eq!(cur.len(), 1);
    }

    #[test]
    fn none_seq_falls_back_to_struct_equality_and_appends() {
        // Old-runtime compat: no seq → exact-duplicate rows collapse, and a
        // fresh row appends at the end even below a higher-seq entry.
        let legacy = entry(None, "legacy", 100.0);
        let mut cur = vec![legacy.clone(), entry(Some(9), "new", 101.0)];
        let inserted =
            merge_history_entries(&mut cur, vec![legacy.clone(), entry(None, "fresh", 102.0)]);
        assert_eq!(inserted.len(), 1);
        assert_eq!(contents(&cur), vec!["legacy", "new", "fresh"]);
    }

    #[test]
    fn mixed_legacy_and_seq_current_stays_stable() {
        // Existing entries never reorder: a new seq >= the last lands at the end; interleaved None-seq rows keep their positions.
        let mut cur = vec![
            entry(Some(1), "a", 100.0),
            entry(None, "b", 100.0),
            entry(Some(4), "c", 101.0),
        ];
        let before = cur.clone();
        let inserted = merge_history_entries(&mut cur, vec![entry(Some(8), "d", 102.0)]);
        assert_eq!(inserted.len(), 1);
        assert_eq!(cur[..3], before[..]);
        assert_eq!(cur[3].seq, Some(8));
    }

    #[test]
    fn returns_only_actually_inserted_entries() {
        let mut cur = vec![entry(Some(1), "a", 100.0)];
        let inserted = merge_history_entries(
            &mut cur,
            vec![
                entry(Some(1), "a", 100.0), // dup → skipped
                entry(Some(2), "b", 100.0), // inserted
            ],
        );
        assert_eq!(inserted.len(), 1);
        assert_eq!(inserted[0].seq, Some(2));
    }

    #[test]
    fn low_straggler_lands_after_trailing_none_not_ahead_of_it() {
        // A trailing `None`-seq row is a barrier: a straggler whose seq is below
        // the seq-bearing rows must NOT jump ahead of a legacy row whose true
        // order is unknown. It appends after it, deterministically.
        let mut cur = vec![entry(Some(1), "a", 100.0), entry(None, "legacy", 100.0)];
        let inserted = merge_history_entries(&mut cur, vec![entry(Some(0), "straggler", 100.0)]);
        assert_eq!(inserted.len(), 1);
        assert_eq!(
            cur.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![Some(1), None, Some(0)],
            "straggler lands after the trailing None; the None keeps its position"
        );
    }

    #[test]
    fn prepend_older_page_dedups_offset_shift_overlap() {
        // Scroll-up prepend: older page first, held rows merged in by seq. An
        // offset shift (rows appended between page fetches) can repeat a row
        // across pages — the seq dedup drops it rather than double-rendering.
        let mut older_page = vec![
            entry(Some(5), "e5", 100.0),
            entry(Some(6), "e6", 100.0),
            entry(Some(7), "e7", 100.0),
        ];
        let existing = vec![entry(Some(7), "e7", 100.0), entry(Some(8), "e8", 100.0)];
        merge_history_entries(&mut older_page, existing);
        assert_eq!(
            older_page.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![Some(5), Some(6), Some(7), Some(8)],
            "overlapping seq appears once, order preserved older→newer"
        );
    }
}
