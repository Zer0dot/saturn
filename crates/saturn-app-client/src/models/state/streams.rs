use std::collections::HashMap;

use super::history_snapshot::drain_candidates;
use crate::models::{
    history_now_ms, HistoryCache, HistoryEntry, HistoryEpoch, HistorySnapshot, InboxMessage,
};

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
    pub decode_revision: u64,
    pub connected: bool,
    /// High-water assistant sequence learned only from fresh SSE appends.
    /// REST initial loads/refetches/older pages cannot advance a live-turn fence.
    pub assistant_sequence: HashMap<String, i64>,
    user_id: Option<String>,
    arrivals: HashMap<String, u64>,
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
mod history_cache_stream_tests {
    use super::*;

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
                ..Default::default()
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

    fn snapshot(first: i64, last: i64) -> HistorySnapshot {
        HistorySnapshot {
            entries: (first..=last).map(row).collect(),
            all_loaded: false,
            offset: (last - first + 1) as u32,
            ..Default::default()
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
        held.prepend_older(page.entries, 50, 50);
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
