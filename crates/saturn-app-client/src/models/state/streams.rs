use std::collections::HashMap;

use super::history_snapshot::drain_candidates;
use crate::models::{
    history_now_ms, HistoryCache, HistoryEntry, HistoryEpoch, HistorySnapshot, InboxMessage,
};

/// Per-agent buffer watermarks: past HIGH, drain down to LOW.
pub const HISTORY_BUFFER_HIGH: usize = 200;
pub const HISTORY_BUFFER_LOW: usize = 100;
pub const INBOX_BUFFER_HIGH: usize = 200;
pub const INBOX_BUFFER_LOW: usize = 100;
/// Cap on preserved-evidence user rows per agent (see `lost_fresh`).
const LOST_FRESH_CAP: usize = 100;

/// Per-agent SSE history buffers, so a chatty agent can't evict another's
/// rows; `invalidations` counts rewrites that force a refetch.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryStreamState {
    pub cache: HistoryCache,
    pub session_epoch: u64,
    pub decode_revision: u64,
    pub connected: bool,
    /// Highest assistant seq seen on fresh SSE; REST loads never advance it.
    pub assistant_sequence: HashMap<String, i64>,
    user_id: Option<String>,
    arrivals: HashMap<String, u64>,
    pub buffers: HashMap<String, Vec<HistoryEntry>>,
    pub invalidations: HashMap<String, u64>,
    #[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
    rewind_revisions: HashMap<String, u64>,
    /// Undrained user rows kept as reconcile evidence, never re-merged.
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

    pub fn push(&mut self, agent_id: String, entry: HistoryEntry) {
        if entry.role.eq_ignore_ascii_case("assistant") {
            if let Some(seq) = entry.seq {
                let sequence = self.assistant_sequence.entry(agent_id.clone()).or_default();
                *sequence = (*sequence).max(seq);
            }
        }
        let serial = self.arrivals.entry(agent_id.clone()).or_default();
        *serial += 1;
        self.cache
            .append(&agent_id, &entry, *serial, history_now_ms());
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

    /// Reconcile-only evidence: never merge these rows into the view.
    pub fn take_lost_fresh(&mut self, agent_id: &str) -> Vec<HistoryEntry> {
        take(&mut self.lost_fresh, agent_id)
    }

    pub fn take(&mut self, agent_id: &str) -> Vec<HistoryEntry> {
        take(&mut self.buffers, agent_id)
    }

    pub fn arrival_mark(&self, agent_id: &str) -> u64 {
        self.arrivals.get(agent_id).copied().unwrap_or_default()
    }

    pub fn drain_live(
        &mut self,
        agent_id: &str,
        snapshot: &mut HistorySnapshot,
    ) -> Vec<HistoryEntry> {
        let pending = self.take(agent_id);
        // Buffers only lose prefixes, so their serials form a contiguous suffix.
        let base = self.arrival_mark(agent_id) - pending.len() as u64;
        pending
            .into_iter()
            .enumerate()
            .filter_map(|(i, row)| {
                snapshot
                    .provisional(&row, base + i as u64 + 1)
                    .then_some(row)
            })
            .collect()
    }

    pub fn take_candidates(
        &mut self,
        agent_id: &str,
        current: &[HistoryEntry],
    ) -> Vec<HistoryEntry> {
        let pending = self.take(agent_id);
        match self.cache.peek(agent_id) {
            Some(cached) => drain_candidates(pending, &cached.entries, current),
            None => pending,
        }
    }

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
        *self.rewind_revisions.entry(agent_id.into()).or_default() += 1;
        self.invalidate(agent_id);
    }

    /// Drops queued pre-rewrite rows and bumps the refetch counter; user rows
    /// survive as `lost_fresh` so their bubbles still reconcile on reopen.
    pub fn invalidate(&mut self, agent_id: &str) {
        self.cache.remove(agent_id);
        if let Some(dropped) = self.buffers.remove(agent_id) {
            self.preserve_lost_fresh(agent_id.to_string(), dropped);
        }
        *self.invalidations.entry(agent_id.to_string()).or_default() += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamingState {
    pub streams: HashMap<String, String>, // agent_id → accumulated answer text
    pub reasoning: HashMap<String, String>, // agent_id → accumulated live reasoning
}

/// Per-agent SSE inbox buffers, capped like `HistoryStreamState`'s.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InboxStreamState {
    pub new_messages: HashMap<String, Vec<InboxMessage>>,
    pub processed_ids: HashMap<String, Vec<String>>,
    pub removed_ids: HashMap<String, Vec<String>>,
    pub invalidations: HashMap<String, u64>,
}

impl InboxStreamState {
    pub fn push_new(&mut self, agent_id: String, msg: InboxMessage) {
        push_inbox_capped(&mut self.new_messages, agent_id, msg);
    }

    pub fn push_processed(&mut self, agent_id: String, id: String) {
        push_inbox_capped(&mut self.processed_ids, agent_id, id);
    }

    pub fn push_removed(&mut self, agent_id: String, id: String) {
        push_inbox_capped(&mut self.removed_ids, agent_id, id);
    }

    pub fn take_new(&mut self, agent_id: &str) -> Vec<InboxMessage> {
        take(&mut self.new_messages, agent_id)
    }

    pub fn take_processed(&mut self, agent_id: &str) -> Vec<String> {
        take(&mut self.processed_ids, agent_id)
    }

    pub fn take_removed(&mut self, agent_id: &str) -> Vec<String> {
        take(&mut self.removed_ids, agent_id)
    }

    pub fn invalidate_agent(&mut self, agent_id: &str) {
        *self.invalidations.entry(agent_id.to_string()).or_default() += 1;
    }
}

fn push_inbox_capped<T>(buffers: &mut HashMap<String, Vec<T>>, agent_id: String, item: T) {
    let bucket = buffers.entry(agent_id).or_default();
    bucket.push(item);
    if bucket.len() > INBOX_BUFFER_HIGH {
        bucket.drain(..bucket.len() - INBOX_BUFFER_LOW);
    }
}

fn take<T>(buffers: &mut HashMap<String, Vec<T>>, agent_id: &str) -> Vec<T> {
    buffers
        .get_mut(agent_id)
        .map(std::mem::take)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(seq: i64) -> HistoryEntry {
        HistoryEntry::test_row(seq, "assistant", "self")
    }

    fn user_row(seq: i64) -> HistoryEntry {
        HistoryEntry::test_row(seq, "user", "user:u1:Alice")
    }

    fn seqs(rows: &[HistoryEntry]) -> Vec<i64> {
        rows.iter().map(|row| row.seq.unwrap()).collect()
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
                ..Default::default()
            },
            history_now_ms(),
        );
        stream
    }

    #[test]
    fn eviction_and_invalidation_preserve_user_rows_as_capped_lost_fresh() {
        // A closed card's evicted user row must survive as reconcile evidence
        // or its bubble ghosts forever. Selection is by sender, not role.
        let not_user_sent = |seq| HistoryEntry::test_row(seq, "user", "self");
        let mut s = HistoryStreamState::default();
        s.push("a".into(), user_row(0));
        for i in 1..=(HISTORY_BUFFER_HIGH as i64) {
            s.push("a".into(), not_user_sent(i));
        }
        assert_eq!(seqs(&s.take_lost_fresh("a")), [0]);
        assert!(s.take_lost_fresh("a").is_empty(), "take drains");
        assert!(s.has_pending("a"), "surviving buffer rows untouched");

        s.push("b".into(), user_row(1));
        s.push("b".into(), not_user_sent(2));
        s.invalidate("b");
        assert!(s.take("b").is_empty(), "buffer cleared by invalidation");
        assert_eq!(seqs(&s.take_lost_fresh("b")), [1]);

        for i in 0..=(HISTORY_BUFFER_HIGH as i64) {
            s.push("c".into(), user_row(i));
        }
        let lost = s.take_lost_fresh("c");
        assert_eq!(lost.len(), LOST_FRESH_CAP);
        assert_eq!(lost[0].seq, Some(1), "oldest evidence dropped over the cap");
    }

    #[test]
    fn retained_snapshot_survives_closed_agent_buffer_eviction_without_holes() {
        let mut stream = admitted();
        let epoch = stream.epoch("a");
        for seq in 2..=350 {
            stream.push("a".into(), row(seq));
        }
        assert!(stream.buffers["a"].len() < 350);
        assert_eq!(
            seqs(&stream.cache.peek("a").unwrap().entries),
            (1..=350).collect::<Vec<_>>()
        );
        assert_eq!(stream.epoch("a"), epoch);
    }

    #[test]
    fn drain_recovers_evicted_rows_without_replaying_held_or_buffered_entries() {
        let mut stream = admitted();
        let mut view = stream.cache.peek("a").unwrap().clone();
        for seq in 2..=350 {
            stream.push("a".into(), row(seq));
        }
        let candidates = stream.take_candidates("a", &view.entries);
        assert_eq!(candidates.len(), 349);
        assert!(!stream.has_pending("a"));
        view.merge_live(candidates);
        assert_eq!(view, *stream.cache.peek("a").unwrap());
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
        stream.push("a".into(), user_row(2));
        stream.set_connected(false);
        assert_eq!(stream.lost_fresh["a"].len(), 1);
        stream.sync_user(None);
        assert!(stream.lost_fresh.is_empty());
    }

    #[test]
    fn older_page_admission_preserves_undrained_live_rows_after_buffer_overflow() {
        let snapshot = |first: i64, last: i64| HistorySnapshot {
            entries: (first..=last).map(row).collect(),
            all_loaded: false,
            offset: (last - first + 1) as u32,
            ..Default::default()
        };
        let mut stream = HistoryStreamState::default();
        let mut held = snapshot(191, 240);
        stream.cache.admit("a", &held, history_now_ms());
        let epoch = stream.epoch("a");
        stream.push("a".into(), row(241));
        held.prepend_older(snapshot(141, 190).entries, 50, 50);
        stream.cache.admit("a", &held, history_now_ms());
        for seq in 242..=450 {
            stream.push("a".into(), row(seq));
        }
        let mut reopened = stream.cache.get("a", history_now_ms()).unwrap();
        reopened.merge_live(stream.take("a"));
        assert_eq!(seqs(&reopened.entries), (141..=450).collect::<Vec<_>>());
        assert_eq!(reopened.offset, 310);
        assert_eq!(stream.epoch("a"), epoch);
    }

    #[test]
    fn inbox_buffers_cap_per_agent_and_drain_on_take() {
        let mut s = InboxStreamState::default();
        for i in 0..=INBOX_BUFFER_HIGH {
            s.push_processed("a".into(), i.to_string());
        }
        s.push_removed("b".into(), "m".into());
        let processed = s.take_processed("a");
        assert_eq!(processed.len(), INBOX_BUFFER_LOW);
        assert_eq!(
            processed[0],
            (INBOX_BUFFER_HIGH + 1 - INBOX_BUFFER_LOW).to_string()
        );
        assert!(s.take_processed("a").is_empty());
        assert_eq!(s.take_removed("b"), ["m"]);
    }
}
