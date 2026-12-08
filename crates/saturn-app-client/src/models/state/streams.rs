use std::collections::{HashMap, HashSet};

use crate::models::{history_now_ms, HistoryCache, HistoryEntry, HistoryEpoch, InboxMessage};

/// Per-agent history buffer high watermark: drain when exceeded.
pub const HISTORY_BUFFER_HIGH: usize = 200;
/// Per-agent history buffer low watermark: drain down to this many.
pub const HISTORY_BUFFER_LOW: usize = 100;
/// Inbox buffer high watermark: drain when exceeded.
pub const INBOX_BUFFER_HIGH: usize = 200;
/// Inbox buffer low watermark: drain down to this many.
pub const INBOX_BUFFER_LOW: usize = 100;
/// Cap on preserved-evidence user rows per agent (see `lost_fresh`).
const LOST_FRESH_CAP: usize = 100;

/// Per-agent SSE history buffer; partitioned so a chatty agent can't evict
/// another's queued entries. `invalidations` counts structural rewrites
/// (e.g. compaction) that `HistoryView` refetches on, and drains on reopen.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryStreamState {
    pub cache: HistoryCache,
    pub session_epoch: u64,
    pub connected: bool,
    /// High-water assistant sequence learned only from fresh SSE appends.
    /// REST initial loads/refetches/older pages cannot advance a live-turn fence.
    pub assistant_sequence: HashMap<String, i64>,
    user_id: Option<String>,
    pub buffers: HashMap<String, Vec<HistoryEntry>>,
    pub invalidations: HashMap<String, u64>,
    #[cfg(feature = "ui-production")]
    rewind_revisions: HashMap<String, u64>,
    /// User rows evicted or invalidated before any drain: kept as reconcile
    /// evidence (never re-merged) so their pending bubbles can still release.
    pub lost_fresh: HashMap<String, Vec<HistoryEntry>>,
}

impl HistoryStreamState {
    pub fn epoch(&self, agent_id: &str) -> HistoryEpoch {
        HistoryEpoch {
            session: self.session_epoch,
            revision: self.invalidations.get(agent_id).copied().unwrap_or(0),
        }
    }

    pub fn sync_user(&mut self, user_id: Option<&str>) {
        if self.user_id.as_deref() != user_id {
            self.user_id = user_id.map(str::to_string);
            self.clear_session();
            self.lost_fresh.clear();
        }
    }

    pub fn set_connected(&mut self, connected: bool) {
        if self.connected != connected {
            self.connected = connected;
            self.clear_session();
        }
    }

    fn clear_session(&mut self) {
        self.session_epoch += 1;
        self.cache.clear();
        self.assistant_sequence.clear();
        let dropped = std::mem::take(&mut self.buffers);
        for (agent_id, rows) in dropped {
            self.preserve_lost_fresh(agent_id, rows);
        }
    }

    /// Push an entry into the target agent's bucket, applying the per-agent cap.
    pub fn push(&mut self, agent_id: String, entry: HistoryEntry) {
        if entry.role.eq_ignore_ascii_case("assistant") {
            if let Some(seq) = entry.seq {
                let sequence = self.assistant_sequence.entry(agent_id.clone()).or_default();
                *sequence = (*sequence).max(seq);
            }
        }
        self.cache.append(&agent_id, &entry, history_now_ms());
        let bucket = self.buffers.entry(agent_id.clone()).or_default();
        bucket.push(entry);
        if bucket.len() > HISTORY_BUFFER_HIGH {
            let excess = bucket.len() - HISTORY_BUFFER_LOW;
            let evicted: Vec<HistoryEntry> = bucket.drain(..excess).collect();
            if self.cache.peek(&agent_id).is_none() {
                *self.invalidations.entry(agent_id.clone()).or_default() += 1;
            }
            self.preserve_lost_fresh(agent_id, evicted);
        }
    }

    fn preserve_lost_fresh(&mut self, agent_id: String, dropped: Vec<HistoryEntry>) {
        let mut user_rows = dropped;
        user_rows.retain(|e| e.from.as_deref().is_some_and(|f| f.starts_with("user")));
        if user_rows.is_empty() {
            return;
        }
        let bucket = self.lost_fresh.entry(agent_id).or_default();
        bucket.extend(user_rows);
        if bucket.len() > LOST_FRESH_CAP {
            let excess = bucket.len() - LOST_FRESH_CAP;
            bucket.drain(..excess);
        }
    }

    /// Drain preserved user rows whose buffer copy died undrained (eviction or
    /// invalidation). Reconcile-only evidence — never merge into the view.
    pub fn take_lost_fresh(&mut self, agent_id: &str) -> Vec<HistoryEntry> {
        self.lost_fresh
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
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

    #[cfg(feature = "ui-production")]
    pub fn rewind_revision(&self, agent_id: &str) -> u64 {
        self.rewind_revisions
            .get(agent_id)
            .copied()
            .unwrap_or_default()
    }

    pub fn rewind(&mut self, agent_id: &str) {
        #[cfg(feature = "ui-production")]
        {
            *self
                .rewind_revisions
                .entry(agent_id.to_owned())
                .or_default() += 1;
        }
        self.invalidate(agent_id);
    }

    /// Marks an agent's cached history stale: clears queued SSE entries (would
    /// be pre-rewrite garbage) and bumps the counter so HistoryView refetches.
    /// Cleared user rows survive as `lost_fresh` — the sends they finalize
    /// still happened, so their bubbles must still reconcile on reopen.
    pub fn invalidate(&mut self, agent_id: &str) {
        self.cache.remove(agent_id);
        if let Some(dropped) = self.buffers.remove(agent_id) {
            self.preserve_lost_fresh(agent_id.to_string(), dropped);
        }
        let counter = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *counter += 1;
    }
}

/// Merge `incoming` into `current`, returning entries actually inserted (insertion order).
///
/// Dedup by `seq` (content-agnostic, so identical same-second messages both
/// survive); `None`-seq entries fall back to full-struct equality. Existing
/// entries never reorder: a seq-bearing entry inserts before the first
/// strictly-greater seq scanning from the end; a `<=` or `None` seq is a
/// barrier that stops the scan, so a low straggler lands after a trailing
/// `None` row instead of jumping it. `None`-seq incoming entries always append.
pub fn merge_history_entries(
    current: &mut Vec<HistoryEntry>,
    incoming: Vec<HistoryEntry>,
) -> Vec<HistoryEntry> {
    // Snapshot is pre-merge only, so identical None-seq entries in one batch both survive.
    let snapshot = incoming
        .iter()
        .any(|entry| entry.seq.is_none())
        .then(|| current.clone());
    let mut known: HashSet<i64> = current.iter().filter_map(|e| e.seq).collect();
    let mut inserted = Vec::new();
    for entry in incoming {
        match entry.seq {
            Some(seq) => {
                if !known.insert(seq) {
                    continue;
                }
                // Move left only across strictly-greater seqs; a `<=` or `None` barrier stops it.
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
                if snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.contains(&entry))
                {
                    continue;
                }
                current.push(entry.clone());
                inserted.push(entry);
            }
        }
    }
    inserted
}

/// Buffered rows followed by cached rows the view doesn't already hold.
/// `None`-seq cached rows pass through for the merge's struct-equality dedup.
pub fn drain_candidates(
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
mod lost_fresh_tests {
    use super::{HistoryStreamState, HISTORY_BUFFER_HIGH, LOST_FRESH_CAP};
    use crate::models::HistoryEntry;

    fn row(from: &str, content: &str, seq: i64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "user".to_string(),
            content: serde_json::Value::String(content.to_string()),
            created_at: 100.0,
            seq: Some(seq),
            from: Some(from.to_string()),
        }
    }

    #[test]
    fn eviction_preserves_user_rows_as_lost_fresh() {
        // Card closed long enough for the cap to evict a user row: its
        // reconcile evidence must survive or its bubble ghosts forever.
        let mut s = HistoryStreamState::default();
        s.push("a".into(), row("user:u1:Alice", "answer", 0));
        for i in 1..=(HISTORY_BUFFER_HIGH as i64) {
            s.push("a".into(), row("self", "agent chatter", i));
        }
        let lost = s.take_lost_fresh("a");
        assert_eq!(lost.len(), 1, "only the evicted user row is preserved");
        assert_eq!(lost[0].from.as_deref(), Some("user:u1:Alice"));
        assert!(s.take_lost_fresh("a").is_empty(), "take drains");
        assert!(s.has_pending("a"), "surviving buffer rows untouched");
    }

    #[test]
    fn invalidate_preserves_user_rows_as_lost_fresh() {
        let mut s = HistoryStreamState::default();
        s.push("a".into(), row("user:u1:Alice", "answer", 1));
        s.push("a".into(), row("self", "reply", 2));
        s.invalidate("a");
        assert!(s.take("a").is_empty(), "buffer cleared by invalidation");
        let lost = s.take_lost_fresh("a");
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].from.as_deref(), Some("user:u1:Alice"));
    }

    #[test]
    fn lost_fresh_is_capped_dropping_oldest() {
        let mut s = HistoryStreamState::default();
        for i in 0..=(HISTORY_BUFFER_HIGH as i64) {
            s.push("a".into(), row("user:u1:Alice", &format!("m{i}"), i));
        }
        let lost = s.take_lost_fresh("a");
        assert_eq!(lost.len(), LOST_FRESH_CAP);
        assert_eq!(
            lost[0].content,
            serde_json::Value::String("m1".into()),
            "oldest evidence row dropped once over the cap"
        );
    }
}

#[cfg(test)]
mod merge_history_tests {
    use super::merge_history_entries;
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

#[cfg(test)]
mod history_cache_stream_tests {
    use super::*;
    use crate::models::HistorySnapshot;

    fn row(seq: i64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "assistant".into(),
            content: serde_json::json!(seq),
            created_at: 1.0,
            seq: Some(seq),
            from: Some("self".into()),
        }
    }

    fn admitted() -> HistoryStreamState {
        let mut stream = HistoryStreamState::default();
        stream.sync_user(Some("u"));
        stream.set_connected(true);
        stream.cache.admit(
            "a",
            &HistorySnapshot {
                entries: vec![row(1)],
                all_loaded: true,
                offset: 1,
            },
            history_now_ms(),
        );
        stream
    }

    #[test]
    fn retained_snapshot_survives_closed_agent_buffer_eviction_without_holes() {
        let mut stream = admitted();
        let epoch = stream.epoch("a");
        for seq in 2..=350 {
            stream.push("a".into(), row(seq));
        }
        assert!(stream.buffers["a"].len() < 350);
        assert_eq!(stream.cache.peek("a").unwrap().entries.len(), 350);
        assert_eq!(stream.epoch("a"), epoch);
        assert_eq!(
            stream.cache.peek("a").unwrap().entries.last().unwrap().seq,
            Some(350)
        );
    }

    #[test]
    fn missing_cache_overflow_rejects_in_flight_snapshot() {
        let mut stream = admitted();
        stream.cache.remove("a");
        let epoch = stream.epoch("a");
        for seq in 2..=350 {
            stream.push("a".into(), row(seq));
        }
        assert_ne!(stream.epoch("a"), epoch);
        assert!(stream.cache.peek("a").is_none());
    }

    #[test]
    fn rewrite_disconnect_reconnect_and_identity_changes_invalidate_lazily() {
        let mut stream = admitted();
        let epoch = stream.epoch("a");
        stream.invalidate("a");
        assert_ne!(stream.epoch("a"), epoch);
        assert!(stream.cache.peek("a").is_none());
        let revision = stream.epoch("a");
        stream.set_connected(false);
        assert_ne!(stream.epoch("a"), revision);
        let offline = stream.epoch("a");
        stream.set_connected(true);
        assert_ne!(stream.epoch("a"), offline);
        stream = admitted();
        stream.sync_user(Some("other"));
        assert!(stream.cache.peek("a").is_none());
        assert!(stream.buffers.is_empty());
        assert!(stream.lost_fresh.is_empty());
    }

    #[test]
    fn disconnect_keeps_reconcile_evidence_but_identity_change_clears_it() {
        let mut stream = admitted();
        let mut entry = row(2);
        entry.from = Some("user:u:Name".into());
        stream.push("a".into(), entry);
        stream.set_connected(false);
        assert_eq!(stream.lost_fresh["a"].len(), 1);
        stream.sync_user(None);
        assert!(stream.lost_fresh.is_empty());
    }
}

#[cfg(test)]
mod page_admission_race_tests {
    use super::*;
    use crate::models::HistorySnapshot;

    fn snapshot(first: i64, last: i64) -> HistorySnapshot {
        HistorySnapshot {
            entries: (first..=last).map(row).collect(),
            all_loaded: false,
            offset: (last - first + 1) as u32,
        }
    }

    fn row(seq: i64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "Assistant".into(),
            content: serde_json::json!(seq),
            created_at: 1.0,
            seq: Some(seq),
            from: Some("self".into()),
        }
    }

    #[test]
    fn older_page_admission_preserves_undrained_live_rows_after_buffer_overflow() {
        let mut stream = HistoryStreamState::default();
        let mut held = snapshot(191, 240);
        stream.cache.admit("a", &held, history_now_ms());
        let epoch = stream.epoch("a");
        stream.push("a".into(), row(241));
        let page = snapshot(141, 190);
        merge_history_entries(&mut held.entries, page.entries);
        held.offset = 100;
        stream.cache.admit("a", &held, history_now_ms());
        for seq in 242..=450 {
            stream.push("a".into(), row(seq));
        }
        let mut reopened = stream.cache.get("a", history_now_ms()).unwrap();
        reopened.merge_live(stream.take("a"));
        assert_eq!(
            reopened
                .entries
                .iter()
                .map(|entry| entry.seq.unwrap())
                .collect::<Vec<_>>(),
            (141..=450).collect::<Vec<_>>()
        );
        assert_eq!(reopened.offset, 310);
        assert_eq!(stream.epoch("a"), epoch);
    }
}
