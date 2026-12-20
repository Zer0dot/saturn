use std::collections::HashSet;

use crate::models::{
    HistoryCheckpoint, HistoryEntry, HistoryMode, HistorySyncResponse, HISTORY_BUFFER_HIGH,
};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistorySnapshot {
    pub entries: Vec<HistoryEntry>,
    pub all_loaded: bool,
    pub offset: u32,
    pub sync: Option<HistoryWindow>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryWindow {
    checkpoint: Option<HistoryCheckpoint>,
    cursor: Option<i64>,
    // The provisional rows form a sorted suffix of entries, above checkpoint.
    arrivals: Vec<u64>,
    conflict: Option<u64>,
    leftover: bool,
    overflow: Option<u64>,
}

impl HistorySnapshot {
    pub fn checkpoint(&self) -> Option<HistoryCheckpoint> {
        let sync = self.sync.as_ref()?;
        if sync.overflow.is_some() {
            return None;
        }
        sync.checkpoint.clone()
    }

    pub fn older_cursor(&self) -> Option<i64> {
        let sync = self.sync.as_ref()?;
        sync.cursor.filter(|_| sync.overflow.is_none())
    }

    pub fn needs_check(&self) -> bool {
        self.conflict() || self.sync.as_ref().is_some_and(|sync| sync.leftover)
    }

    pub fn has_overlay(&self) -> bool {
        self.conflict()
            || self
                .sync
                .as_ref()
                .is_some_and(|sync| !sync.arrivals.is_empty())
    }

    pub fn conflict(&self) -> bool {
        self.sync
            .as_ref()
            .is_some_and(|sync| sync.conflict.is_some() || sync.overflow.is_some())
    }

    pub fn retire(&mut self) {
        if let Some(sync) = &mut self.sync {
            self.entries
                .truncate(self.entries.len() - sync.arrivals.len());
            sync.arrivals.clear();
            sync.conflict = None;
            sync.leftover = false;
            // Preserve verified paging and any actual overflow across reconnects.
        }
    }

    pub(super) fn sync_weight(&self) -> usize {
        self.sync.as_ref().map_or(0, |sync| {
            (sync.arrivals.capacity() * size_of::<u64>())
                .saturating_add(sync.checkpoint.as_ref().map_or(0, |c| c.boot.capacity()))
        })
    }

    pub(super) fn provisional(&mut self, row: &HistoryEntry, serial: u64) -> bool {
        let sync = self.sync.get_or_insert_default();
        let Some(seq) = row.seq.filter(|s| *s > 0) else {
            sync.conflict = Some(serial);
            return false;
        };
        let pos = match self.entries.binary_search_by_key(&Some(seq), |e| e.seq) {
            Ok(index) => {
                let start = self.entries.len() - sync.arrivals.len();
                if self.entries[index] != *row {
                    sync.conflict = Some(serial);
                } else if index >= start {
                    let arrival = &mut sync.arrivals[index - start];
                    *arrival = (*arrival).max(serial);
                }
                return false;
            }
            Err(index) => index,
        };
        if sync.checkpoint.as_ref().is_some_and(|c| seq <= c.seq) {
            return false;
        }
        let start = self.entries.len() - sync.arrivals.len();
        if pos < start {
            return false;
        }
        self.entries.insert(pos, row.clone());
        sync.arrivals.insert(pos - start, serial);
        if sync.arrivals.len() > HISTORY_BUFFER_HIGH {
            sync.overflow = Some(serial);
            self.entries.remove(start);
            sync.arrivals.remove(0);
            return pos != start;
        }
        true
    }

    /// Commit a validated response; return whether displayed rows or paging changed.
    pub fn commit(&mut self, response: &HistorySyncResponse, mark: u64) -> bool {
        let sync = self.sync.get_or_insert_default();
        let old_cursor = sync.cursor;
        let all_loaded = self.all_loaded;
        if response.mode == HistoryMode::Older {
            sync.cursor = response.older_cursor;
            self.all_loaded = sync.cursor.is_none();
            self.entries.splice(..0, response.rows.iter().cloned());
            return old_cursor != sync.cursor || !response.rows.is_empty();
        }
        let boot_changed = sync
            .checkpoint
            .as_ref()
            .is_some_and(|c| c.boot != response.checkpoint.boot);
        let base = self.entries.len() - sync.arrivals.len();
        let overlay = self.entries.split_off(base);
        let arrivals = std::mem::take(&mut sync.arrivals);
        if response.mode == HistoryMode::Replace {
            sync.cursor = response.older_cursor;
            if boot_changed || sync.overflow.is_some_and(|s| s <= mark) {
                sync.overflow = None;
            }
        }
        self.all_loaded = sync.cursor.is_none();
        sync.conflict = sync.conflict.filter(|&s| !boot_changed && s > mark);
        sync.checkpoint = Some(response.checkpoint.clone());
        let old = if response.mode == HistoryMode::Replace {
            Some(std::mem::take(&mut self.entries))
        } else {
            None
        };
        self.entries.extend(response.rows.iter().cloned());
        if !boot_changed {
            for (row, serial) in overlay.iter().zip(arrivals) {
                if serial > mark && row.seq > Some(response.checkpoint.seq) {
                    sync.arrivals.push(serial);
                    self.entries.push(row.clone());
                }
            }
        }
        sync.leftover = !sync.arrivals.is_empty();
        all_loaded != self.all_loaded
            || old_cursor != sync.cursor
            || match old {
                Some(verified) => verified.iter().chain(&overlay).ne(&self.entries),
                None => overlay != self.entries[base..],
            }
    }
}

impl HistorySnapshot {
    pub fn from_page(entries: Vec<HistoryEntry>, limit: u32) -> Self {
        Self {
            all_loaded: entries.len() < limit as usize,
            offset: entries.len() as u32,
            entries,
            sync: None,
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
        if self.sync.is_some() {
            return self.older_cursor();
        }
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

#[cfg(test)]
mod sync_tests {
    use super::*;
    use crate::models::{history_now_ms, HistoryMode::*, HistoryStreamState};
    use proptest::prelude::*;

    fn row(seq: i64) -> HistoryEntry {
        serde_json::from_value(serde_json::json!({
            "role": "assistant", "content": "same", "created_at": 1, "seq":seq
        }))
        .unwrap()
    }

    fn page(
        mode: HistoryMode,
        head: i64,
        rows: &[i64],
        older_cursor: Option<i64>,
    ) -> HistorySyncResponse {
        HistorySyncResponse {
            mode,
            checkpoint: HistoryCheckpoint {
                boot: "first".into(),
                seq: head,
            },
            rows: rows.iter().copied().map(row).collect(),
            older_cursor,
            receipts: Default::default(),
        }
    }

    fn seqs(view: &HistorySnapshot) -> Vec<i64> {
        view.entries.iter().map(|row| row.seq.unwrap()).collect()
    }

    #[test]
    fn ordinary_events_do_not_trigger_checks_until_they_outlive_a_validation() {
        let mut view = HistorySnapshot::default();
        view.provisional(&row(7), 1);
        assert!(!view.all_loaded);
        assert!(!view.needs_check());
        view.commit(&page(Replace, 2, &[2], None), 0);
        assert!(!view.conflict());
        assert!(view.needs_check());
        view.commit(&page(Append, 7, &[7], None), 1);
        assert!(!view.needs_check());
        view.provisional(&row(12), 2);
        assert!(!view.needs_check());
    }

    #[test]
    fn corrupt_pages_advance_raw_cursor_without_consuming_live_rows() {
        let mut view = HistorySnapshot::default();
        view.commit(&page(Replace, 91, &[], Some(52)), 0);
        view.provisional(&row(100), 1);
        assert!(view.commit(&page(Older, 91, &[], Some(27)), 1));
        assert_eq!(view.before_seq(), Some(27));
        view.commit(&page(Older, 91, &[1, 12], None), 1);
        assert_eq!(seqs(&view), [1, 12, 100]);
        assert_eq!(view.checkpoint().unwrap().seq, 91);
        assert!(view.all_loaded);
        assert!(!view.commit(&page(Append, 100, &[100], None), 1));
        assert!(!view.needs_check());
        assert!(!view.commit(&page(Same, 100, &[], None), 1));
        assert_eq!(view.checkpoint().unwrap().seq, 100);
    }

    #[test]
    fn warm_cache_replaces_missed_rewrite_and_boot_drops_inflight_overlay() {
        let mut stream = HistoryStreamState::default();
        let mut view = HistorySnapshot::default();
        view.commit(&page(Replace, 40, &[20, 40], Some(20)), 0);
        stream.cache.admit("a", &view, history_now_ms());
        stream.push("a".into(), row(90));
        stream.push("b".into(), row(50));
        view = stream.cache.get("a", history_now_ms()).unwrap();
        let mark = stream.arrival_mark("a");
        assert_eq!(seqs(&view), [20, 40, 90]);
        assert_eq!(view.checkpoint().unwrap().seq, 40);
        stream.push("a".into(), row(120));
        assert_eq!(stream.drain_live("a", &mut view), [row(120)]);
        view.commit(&page(Replace, 20, &[20], None), mark);
        stream.cache.admit("a", &view, history_now_ms());
        view = stream.cache.get("a", history_now_ms()).unwrap();
        assert_eq!(seqs(&view), [20, 120]);
        assert_eq!(view.older_cursor(), None);
        assert!(view.needs_check());
        let mut restore = page(Replace, 30, &[30], None);
        restore.checkpoint.boot = "second".into();
        view.commit(&restore, mark);
        assert_eq!(seqs(&view), [30]);
        assert!(!view.needs_check());
        assert_eq!(stream.assistant_sequence["a"], 120);
        assert!(stream.has_pending("b"));
    }

    #[test]
    fn overflow_during_dispatch_still_requires_a_new_replacement() {
        let mut view = HistorySnapshot::default();
        let replacement = page(Replace, 1, &[1], None);
        view.commit(&replacement, 0);
        for serial in 1..=HISTORY_BUFFER_HIGH as u64 + 1 {
            view.provisional(&row(serial as i64 + 1), serial);
        }
        assert_eq!(view.entries.len(), HISTORY_BUFFER_HIGH + 1);
        view.commit(&replacement, 1);
        assert_eq!(view.checkpoint(), None);
        assert!(view.needs_check());
        view.commit(&replacement, u64::MAX);
        assert_eq!(view.checkpoint(), Some(replacement.checkpoint));
        assert!(!view.needs_check());
        assert_eq!(seqs(&view), [1]);
    }

    #[test]
    fn reconnect_retires_only_provisional_rows_not_verified_pages() {
        let mut view = HistorySnapshot::default();
        view.commit(&page(Replace, 20, &[18, 20], Some(18)), 0);
        view.commit(&page(Older, 20, &[10, 12], Some(10)), 0);
        view.provisional(&row(30), 300);
        view.retire();
        assert_eq!(seqs(&view), [10, 12, 18, 20]);
        assert_eq!(view.older_cursor(), Some(10));
        assert_eq!(view.checkpoint().unwrap().seq, 20);
        assert!(!view.commit(&page(Same, 20, &[], None), 300));
    }

    #[test]
    fn conflicting_duplicates_do_not_mutate_verified_rows() {
        let mut view = HistorySnapshot::default();
        view.commit(&page(Replace, 20, &[10, 20], Some(10)), 0);
        let mut conflict = row(10);
        conflict.content = serde_json::json!("other");
        assert!(!view.provisional(&conflict, 2));
        let same = page(Same, 20, &[], None);
        assert!(!view.commit(&same, 1));
        assert!(view.needs_check());
        assert!(!view.commit(&same, 2));
        assert!(!view.needs_check());
        assert_eq!(view.entries[0], row(10));
        assert_eq!(view.older_cursor(), Some(10));
    }

    proptest! {
        #[test]
        fn sparse_append_keeps_post_dispatch_rows_above_head(
            arrivals in prop::collection::vec(1i64..100, 0..100),
            mark in 0u64..100,
        ) {
            let mut view = HistorySnapshot::default();
            view.commit(&page(Replace, 8, &[2,8], Some(2)), 0);
            let mut expected = std::collections::BTreeSet::from([2,8,13,30]);
            for (serial, seq) in (1u64..).zip(arrivals) {
                view.provisional(&row(seq), serial);
                if serial > mark && seq > 30 { expected.insert(seq); }
            }
            view.commit(&page(Append, 30, &[13,30], None), mark);
            prop_assert_eq!(seqs(&view), expected.into_iter().collect::<Vec<_>>());
            prop_assert_eq!(view.older_cursor(), Some(2));
        }
    }
}
