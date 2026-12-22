use crate::models::{
    HistoryCheckpoint, HistoryEntry, HistoryMode, HistorySyncResponse, HISTORY_BUFFER_HIGH,
};

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistorySnapshot {
    pub entries: Vec<HistoryEntry>,
    pub sync: HistoryWindow,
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
        if self.sync.overflow.is_some() {
            return None;
        }
        self.sync.checkpoint.clone()
    }

    pub fn older_cursor(&self) -> Option<i64> {
        self.sync.cursor.filter(|_| self.sync.overflow.is_none())
    }

    /// A verified window that reaches the first row.
    pub fn all_loaded(&self) -> bool {
        self.sync.checkpoint.is_some() && self.sync.cursor.is_none()
    }

    pub fn needs_check(&self) -> bool {
        self.conflict() || self.sync.leftover
    }

    pub fn has_overlay(&self) -> bool {
        self.conflict() || !self.sync.arrivals.is_empty()
    }

    pub fn conflict(&self) -> bool {
        self.sync.conflict.is_some() || self.sync.overflow.is_some()
    }

    pub fn retire(&mut self) {
        // Preserve verified paging and any actual overflow across reconnects.
        let sync = &mut self.sync;
        self.entries
            .truncate(self.entries.len() - sync.arrivals.len());
        sync.arrivals.clear();
        sync.conflict = None;
        sync.leftover = false;
    }

    pub(super) fn sync_weight(&self) -> usize {
        let boot = self.sync.checkpoint.as_ref();
        (self.sync.arrivals.capacity() * size_of::<u64>())
            .saturating_add(boot.map_or(0, |c| c.boot.capacity()))
    }

    pub(super) fn provisional(&mut self, row: &HistoryEntry, serial: u64) -> bool {
        let sync = &mut self.sync;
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
        let all_loaded = self.all_loaded();
        let sync = &mut self.sync;
        let old_cursor = sync.cursor;
        if response.mode == HistoryMode::Older {
            sync.cursor = response.older_cursor;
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
        old_cursor != sync.cursor
            || all_loaded != self.all_loaded()
            || match old {
                Some(verified) => verified.iter().chain(&overlay).ne(&self.entries),
                None => overlay != self.entries[base..],
            }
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
        let rows = rows.iter().copied().map(row).collect();
        HistorySyncResponse::test_page(mode, head, rows, older_cursor)
    }

    fn seqs(view: &HistorySnapshot) -> Vec<i64> {
        view.entries.iter().map(|row| row.seq.unwrap()).collect()
    }

    #[test]
    fn ordinary_events_do_not_trigger_checks_until_they_outlive_a_validation() {
        let mut view = HistorySnapshot::default();
        view.provisional(&row(7), 1);
        assert!(!view.all_loaded());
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
        assert_eq!(view.older_cursor(), None);
        view.commit(&page(Replace, 91, &[], Some(52)), 0);
        view.provisional(&row(100), 1);
        assert!(view.commit(&page(Older, 91, &[], Some(27)), 1));
        assert_eq!(view.older_cursor(), Some(27));
        view.commit(&page(Older, 91, &[1, 12], None), 1);
        assert_eq!(seqs(&view), [1, 12, 100]);
        assert_eq!(view.checkpoint().unwrap().seq, 91);
        assert!(view.all_loaded());
        assert_eq!(view.older_cursor(), None);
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
