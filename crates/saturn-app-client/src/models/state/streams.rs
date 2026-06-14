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

/// Per-agent SSE history buffer. Partitioned so a chatty agent can't evict
/// entries belonging to an agent whose chat panel is currently closed — on
/// re-open, the `HistoryView` drains its own bucket alongside the REST refetch
/// (see the backfill pass in `card/history.rs`).
///
/// `invalidations` is a monotonic counter per agent bumped whenever Saturn
/// structurally rewrites that agent's history (compaction today; generalizes
/// to any future "history_replaced" event). `HistoryView` watches its own
/// agent's counter and triggers a fresh REST refetch when it advances.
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

    /// Remove and return all queued entries for an agent. Returns an empty Vec
    /// when the bucket is missing or empty.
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

    /// Mark an agent's cached history as stale. Clears any queued SSE entries
    /// (they'd be pre-rewrite and pollute the fresh REST view) and bumps the
    /// invalidation counter so any mounted `HistoryView` re-fetches.
    pub fn invalidate(&mut self, agent_id: &str) {
        self.buffers.remove(agent_id);
        let counter = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *counter += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamingState {
    pub streams: HashMap<String, String>, // agent_id → accumulated answer text
    pub reasoning: HashMap<String, String>, // agent_id → accumulated live reasoning
}

/// Per-agent SSE inbox buffer. Mirrors `HistoryStreamState`: per-agent
/// partitioning isolates chatty agents from quiet ones, and an
/// `invalidations` counter lets `AgentPanel` subscribe only to its own
/// agent's bumps instead of the global buffer.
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
