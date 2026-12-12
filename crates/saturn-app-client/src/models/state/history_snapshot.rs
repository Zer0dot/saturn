use std::collections::HashSet;

use crate::models::HistoryEntry;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistorySnapshot {
    pub entries: Vec<HistoryEntry>,
    pub all_loaded: bool,
    pub offset: u32,
}

impl HistorySnapshot {
    pub fn from_page(entries: Vec<HistoryEntry>, limit: u32) -> Self {
        Self {
            all_loaded: entries.len() < limit as usize,
            offset: entries.len() as u32,
            entries,
        }
    }

    pub fn prepend_older(
        &mut self,
        mut page: Vec<HistoryEntry>,
        limit: u32,
        requested_offset: u32,
    ) {
        self.all_loaded = page.len() < limit as usize;
        if page.is_empty() {
            return;
        }
        // Offset pages can overlap when SSE rows arrive during the request.
        let page_end = requested_offset.saturating_add(page.len() as u32);
        retain_new(&self.entries, &mut page);
        self.offset = self.offset.saturating_add(page.len() as u32);
        // Legacy offset paging must advance even for a full page of repeats.
        if self.before_seq().is_none() {
            self.offset = self.offset.max(page_end);
        }
        page.append(&mut self.entries);
        self.entries = page;
    }

    pub fn before_seq(&self) -> Option<i64> {
        self.entries.first().and_then(|entry| entry.seq)
    }

    pub fn merge_live(&mut self, mut incoming: Vec<HistoryEntry>) -> Vec<HistoryEntry> {
        if !self.all_loaded {
            if let Some(first) = self.before_seq() {
                incoming.retain(|entry| entry.seq.is_none_or(|seq| seq >= first));
            }
        }
        let fresh = merge_history_entries(&mut self.entries, incoming);
        self.offset = self.offset.saturating_add(fresh.len() as u32);
        fresh
    }
}

fn retain_new(current: &[HistoryEntry], incoming: &mut Vec<HistoryEntry>) {
    let mut known: HashSet<i64> = current.iter().filter_map(|e| e.seq).collect();
    incoming.retain(|entry| match entry.seq {
        Some(seq) => known.insert(seq),
        // Compare only to pre-merge rows: identical legacy siblings both survive.
        None => !current.contains(entry),
    });
}

pub(super) fn merge_history_entries(
    current: &mut Vec<HistoryEntry>,
    mut incoming: Vec<HistoryEntry>,
) -> Vec<HistoryEntry> {
    if incoming.is_empty() {
        return incoming;
    }
    retain_new(current, &mut incoming);
    for entry in &incoming {
        let mut pos = current.len();
        if let Some(seq) = entry.seq {
            // Never move across a legacy row whose order is unknown.
            while pos > 0 && current[pos - 1].seq.is_some_and(|held| held > seq) {
                pos -= 1;
            }
        }
        current.insert(pos, entry.clone());
    }
    incoming
}

/// Buffered rows followed by cached rows the view doesn't already hold.
/// `None`-seq cached rows pass through for the merge's struct-equality dedup.
pub(super) fn drain_candidates(
    mut pending: Vec<HistoryEntry>,
    cached: &[HistoryEntry],
    current: &[HistoryEntry],
) -> Vec<HistoryEntry> {
    let mut known: HashSet<i64> = current
        .iter()
        .chain(pending.iter())
        .filter_map(|e| e.seq)
        .collect();
    for entry in cached {
        if entry.seq.is_none_or(|seq| known.insert(seq)) {
            pending.push(entry.clone());
        }
    }
    pending
}

#[cfg(test)]
mod merge_history_tests {
    use super::{merge_history_entries, HistorySnapshot};
    use crate::models::HistoryEntry;

    fn entry(seq: Option<i64>, content: &str, ts: f64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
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
        // Full-struct equality would collapse byte-identical same-second rows.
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
    fn drain_candidates_skips_cached_rows_already_held_or_buffered() {
        let current = vec![entry(Some(1), "a", 100.0), entry(Some(2), "b", 100.0)];
        let pending = vec![entry(Some(4), "d", 100.0)];
        let cached = vec![
            entry(Some(1), "a", 100.0),
            entry(Some(3), "c", 100.0),
            entry(Some(4), "d", 100.0),
            entry(None, "legacy", 100.0),
        ];
        let out = super::drain_candidates(pending, &cached, &current);
        assert_eq!(contents(&out), vec!["d", "c", "legacy"]);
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
        let older_page = vec![
            entry(Some(5), "e5", 100.0),
            entry(Some(6), "e6", 100.0),
            entry(Some(7), "e7", 100.0),
        ];
        let existing = vec![entry(Some(7), "e7", 100.0), entry(Some(8), "e8", 100.0)];
        let mut snapshot = HistorySnapshot::from_page(existing, 2);
        snapshot.prepend_older(older_page, 3, 2);
        assert_eq!(snapshot.offset, 4);
        assert!(!snapshot.all_loaded);
        assert_eq!(
            snapshot.entries.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![Some(5), Some(6), Some(7), Some(8)],
            "overlapping seq appears once, order preserved older→newer"
        );
    }

    #[test]
    fn older_legacy_page_precedes_current_rows_and_preserves_live_offset() {
        let overlap = entry(None, "held", 100.0);
        let mut snapshot = HistorySnapshot::from_page(vec![overlap.clone()], 1);
        snapshot.merge_live(vec![entry(None, "live", 101.0)]);
        let old = entry(None, "old", 99.0);
        snapshot.prepend_older(vec![old.clone(), old, overlap], 4, 1);
        assert_eq!(contents(&snapshot.entries), ["old", "old", "held", "live"]);
        assert_eq!(snapshot.offset, 4);
        assert!(snapshot.all_loaded);
        assert_eq!(snapshot.before_seq(), None);
    }

    #[test]
    fn live_rows_arriving_after_page_fetch_still_count_towards_next_offset() {
        let mut snapshot = HistorySnapshot::from_page(vec![entry(None, "held", 100.0)], 1);
        snapshot.merge_live(vec![entry(None, "live", 101.0)]);
        snapshot.prepend_older(vec![entry(None, "old", 99.0)], 1, 1);
        assert_eq!(snapshot.offset, 3);
        assert_eq!(contents(&snapshot.entries), ["old", "held", "live"]);
    }

    #[test]
    fn repeated_legacy_page_advances_offset() {
        let row = entry(None, "same", 100.0);
        let mut snapshot = HistorySnapshot::from_page(vec![row.clone()], 1);
        snapshot.prepend_older(vec![row], 1, 1);
        assert_eq!(snapshot.offset, 2);
        assert!(!snapshot.all_loaded);
        assert_eq!(contents(&snapshot.entries), ["same"]);
    }
}
