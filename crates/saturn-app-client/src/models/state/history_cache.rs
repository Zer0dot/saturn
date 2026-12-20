use std::mem::size_of;

use serde_json::Value;

use super::history_snapshot::{drain_candidates, merge_history_entries, HistorySnapshot};
use crate::models::HistoryEntry;

pub const HISTORY_PAGE_SIZE: u32 = 50;
const MAX_AGENTS: usize = 8;
const MAX_ROWS: usize = 1_000;
const MAX_WEIGHT: usize = 4 * 1024 * 1024;
const IDLE_MS: u64 = 5 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HistoryEpoch {
    pub session: u64,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct RetainedHistory {
    agent_id: String,
    snapshot: HistorySnapshot,
    accessed_at: u64,
    weight: usize,
}

/// Tab-local contiguous snapshots; weight estimates retained allocations, not heap.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryCache {
    retained: Vec<RetainedHistory>,
}

impl HistoryCache {
    pub fn clear(&mut self) {
        self.retained = Vec::new();
    }

    pub fn remove(&mut self, agent_id: &str) {
        self.retained.retain(|slot| slot.agent_id != agent_id);
    }

    pub fn get(&mut self, agent_id: &str, now: u64) -> Option<HistorySnapshot> {
        self.expire(now);
        let index = self
            .retained
            .iter()
            .position(|slot| slot.agent_id == agent_id)?;
        let mut slot = self.retained.remove(index);
        slot.accessed_at = now;
        let snapshot = slot.snapshot.clone();
        self.retained.push(slot);
        Some(snapshot)
    }

    pub fn peek(&self, agent_id: &str) -> Option<&HistorySnapshot> {
        self.retained
            .iter()
            .find(|slot| slot.agent_id == agent_id)
            .map(|slot| &slot.snapshot)
    }

    pub fn admit(&mut self, agent_id: &str, snapshot: &HistorySnapshot, now: u64) {
        self.expire(now);
        if snapshot.entries.len() > MAX_ROWS
            || snapshot.entries.iter().any(|entry| entry.seq.is_none())
            || !snapshot.entries.is_sorted_by_key(|entry| entry.seq)
            || retained_weight(agent_id.len(), snapshot)
                .saturating_add(MAX_AGENTS * size_of::<RetainedHistory>())
                > MAX_WEIGHT
        {
            self.remove(agent_id);
            return;
        }
        let mut snapshot = snapshot.clone();
        if let Some(retained) = self
            .peek(agent_id)
            .filter(|held| held.sync.is_none() && snapshot.sync.is_none())
        {
            let missing = drain_candidates(Vec::new(), &retained.entries, &snapshot.entries);
            let fresh = merge_history_entries(&mut snapshot.entries, missing);
            snapshot.offset = snapshot
                .offset
                .saturating_add(fresh.len() as u32)
                .max(retained.offset);
            snapshot.all_loaded |= retained.all_loaded;
        }
        self.remove(agent_id);
        if snapshot.entries.len() > MAX_ROWS {
            return;
        }
        let mut slot = RetainedHistory {
            agent_id: agent_id.to_string(),
            snapshot,
            accessed_at: now,
            weight: 0,
        };
        slot.weight = snapshot_weight(&slot);
        if slot
            .weight
            .saturating_add(MAX_AGENTS * size_of::<RetainedHistory>())
            > MAX_WEIGHT
        {
            return;
        }
        while self.retained.len() >= MAX_AGENTS
            || self.weight().saturating_add(slot.weight) > MAX_WEIGHT
        {
            self.retained.remove(0);
        }
        self.retained.push(slot);
    }

    pub fn append(&mut self, agent_id: &str, entry: &HistoryEntry, serial: u64, now: u64) {
        self.expire(now);
        let Some(index) = self
            .retained
            .iter()
            .position(|slot| slot.agent_id == agent_id)
        else {
            return;
        };
        let Some(seq) = entry.seq else {
            self.retained.remove(index);
            return;
        };
        let slot = &mut self.retained[index];
        let snapshot = &mut slot.snapshot;
        if snapshot.sync.is_some() {
            snapshot.provisional(entry, serial);
            slot.weight = snapshot_weight(slot);
            if slot.snapshot.entries.len() > MAX_ROWS || slot.weight > MAX_WEIGHT {
                self.retained.remove(index);
            }
            while self.weight() > MAX_WEIGHT && !self.retained.is_empty() {
                self.retained.remove(0);
            }
            return;
        }
        let entries = &mut snapshot.entries;
        let Err(pos) = entries.binary_search_by_key(&Some(seq), |row| row.seq) else {
            return;
        };
        if pos == 0 && !snapshot.all_loaded && !entries.is_empty() {
            return;
        }
        if entries.len() >= MAX_ROWS {
            self.retained.remove(index);
            return;
        }
        let capacity = entries.capacity();
        entries.insert(pos, entry.clone());
        snapshot.offset = snapshot.offset.saturating_add(1);
        // Charge the retained clone, whose string capacities can differ from SSE.
        slot.weight = slot
            .weight
            .saturating_add((entries.capacity() - capacity) * size_of::<HistoryEntry>())
            .saturating_add(entry_weight(&entries[pos]));
        if slot.weight > MAX_WEIGHT {
            self.retained.remove(index);
        }
        while self.weight() > MAX_WEIGHT && !self.retained.is_empty() {
            self.retained.remove(0);
        }
    }

    fn expire(&mut self, now: u64) {
        self.retained
            .retain(|slot| now.saturating_sub(slot.accessed_at) < IDLE_MS);
    }

    pub fn weight(&self) -> usize {
        self.retained
            .iter()
            .fold(MAX_AGENTS * size_of::<RetainedHistory>(), |total, slot| {
                total.saturating_add(slot.weight)
            })
    }
}

fn snapshot_weight(slot: &RetainedHistory) -> usize {
    retained_weight(slot.agent_id.capacity(), &slot.snapshot)
}

fn retained_weight(agent_capacity: usize, snapshot: &HistorySnapshot) -> usize {
    snapshot.entries.iter().fold(
        agent_capacity
            .saturating_add(snapshot.sync_weight())
            .saturating_add(
                snapshot
                    .entries
                    .capacity()
                    .saturating_mul(size_of::<HistoryEntry>()),
            ),
        |total, entry| total.saturating_add(entry_weight(entry)),
    )
}

fn entry_weight(entry: &HistoryEntry) -> usize {
    entry
        .role
        .capacity()
        .saturating_add(entry.message_id.as_ref().map_or(0, String::capacity))
        .saturating_add(entry.from.as_ref().map_or(0, String::capacity))
        .saturating_add(json_weight(&entry.content))
        .saturating_add(
            entry.integration_ids.iter().fold(
                entry
                    .integration_ids
                    .capacity()
                    .saturating_mul(size_of::<String>()),
                |ids, id| ids.saturating_add(id.capacity()),
            ),
        )
}

fn json_weight(value: &Value) -> usize {
    match value {
        Value::String(text) => text.capacity(),
        Value::Array(values) => values.iter().fold(
            values.capacity().saturating_mul(size_of::<Value>()),
            |total, value| total.saturating_add(json_weight(value)),
        ),
        Value::Object(values) => values.iter().fold(0usize, |total, (key, value)| {
            // Charge node slack/pointers as well as recursively retained values.
            total
                .saturating_add(
                    3 * (size_of::<String>() + size_of::<Value>() + 6 * size_of::<usize>()),
                )
                .saturating_add(key.capacity())
                .saturating_add(json_weight(value))
        }),
        _ => 0,
    }
}

pub fn history_now_ms() -> u64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now() as u64
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(seq: i64) -> HistoryEntry {
        HistoryEntry {
            integration_ids: Vec::new(),
            origin: None,
            msg_type: None,
            message_id: None,
            role: "assistant".into(),
            content: Value::String(seq.to_string()),
            created_at: 1.0,
            seq: Some(seq),
            from: Some("self".into()),
        }
    }

    fn snapshot() -> HistorySnapshot {
        HistorySnapshot {
            entries: vec![row(10), row(20)],
            all_loaded: false,
            offset: 2,
            ..Default::default()
        }
    }

    #[test]
    fn revisit_keeps_range_cursor_and_live_rows_without_duplicates() {
        let mut cache = HistoryCache::default();
        cache.admit("a", &snapshot(), 0);
        cache.append("a", &row(30), 1, 1);
        cache.append("a", &row(30), 1, 2);
        cache.append("a", &row(5), 1, 3);
        let hit = cache.get("a", 4).unwrap();
        assert_eq!(
            hit.entries
                .iter()
                .map(|row| row.seq.unwrap())
                .collect::<Vec<_>>(),
            [10, 20, 30]
        );
        assert_eq!(hit.before_seq(), Some(10));
        assert_eq!(hit.offset, 3);
        assert!(!hit.all_loaded);
        assert!(cache.get("b", 4).is_none());
    }

    #[test]
    fn access_lru_and_expiry_ignore_chatty_streams() {
        let mut cache = HistoryCache::default();
        for i in 0..MAX_AGENTS {
            cache.admit(&i.to_string(), &snapshot(), 0);
        }
        cache.get("0", 1).unwrap();
        cache.append("1", &row(30), 1, 2);
        cache.admit("new", &snapshot(), 3);
        assert!(cache.peek("1").is_none());
        assert!(cache.peek("0").is_some());
        cache.append("0", &row(40), 1, IDLE_MS);
        assert!(cache.get("0", IDLE_MS + 1).is_none());
    }

    #[test]
    fn row_or_weight_oversize_bypasses_without_truncation() {
        let mut cache = HistoryCache::default();
        let mut large = snapshot();
        large.entries = (0..=MAX_ROWS).map(|seq| row(seq as i64)).collect();
        cache.admit("a", &large, 0);
        assert!(cache.peek("a").is_none());
        assert_eq!(large.entries.len(), MAX_ROWS + 1);
        large.entries = vec![row(1)];
        large.entries[0].content =
            serde_json::json!({"ToolResponse": {"nested": ["x".repeat(MAX_WEIGHT)]}});
        cache.admit("a", &large, 0);
        assert!(cache.peek("a").is_none());
        assert!(cache.weight() <= MAX_WEIGHT);
    }

    #[test]
    fn retained_message_ids_count_towards_the_cache_limit() {
        let mut cache = HistoryCache::default();
        let mut oversized = snapshot();
        oversized.entries[0].message_id = Some("a".repeat(MAX_WEIGHT));
        cache.admit("a", &oversized, 0);
        assert!(cache.peek("a").is_none());
        cache.admit("a", &snapshot(), 1);
        oversized.entries[0].seq = Some(30);
        cache.append("a", &oversized.entries[0], 1, 2);
        assert!(cache.peek("a").is_none());
    }

    #[test]
    fn incremental_cache_matches_full_merge_and_weight_after_reallocations() {
        for all_loaded in [false, true] {
            let mut view = HistorySnapshot {
                all_loaded,
                ..snapshot()
            };
            let mut cache = HistoryCache::default();
            cache.admit("a", &view, 0);
            for seq in [5, 10, 15, 25, 24, 24].into_iter().chain(30..100) {
                let mut entry = row(seq);
                entry.content = Value::Array(vec![Value::String(format!("tool result {seq}"))]);
                entry.integration_ids = vec!["integration".into()];
                entry.message_id = Some(seq.to_string());
                cache.append("a", &entry, 1, 1);
                view.merge_live(vec![entry]);
                let held = cache.peek("a").unwrap();
                assert_eq!(held, &view);
                assert_eq!(
                    cache.weight(),
                    MAX_AGENTS * size_of::<RetainedHistory>() + retained_weight(1, held)
                );
            }
        }
    }

    #[test]
    fn streaming_growth_stays_bounded_and_does_not_truncate_view() {
        let mut cache = HistoryCache::default();
        let mut view = snapshot();
        cache.admit("a", &view, 0);
        for seq in 21..=1_100 {
            let entry = row(seq);
            cache.append("a", &entry, 1, 1);
            view.merge_live(vec![entry]);
        }
        assert!(cache.peek("a").is_none());
        assert_eq!(view.entries.len(), 1_082);
        assert!(cache.weight() <= MAX_WEIGHT);
    }

    #[test]
    fn parsed_nested_allocations_and_spare_capacities_are_charged() {
        let mut text = String::with_capacity(10_000);
        text.push('x');
        let value = Value::Array(vec![Value::String(text)]);
        assert!(json_weight(&value) >= 10_000 + size_of::<Value>());
        let object = serde_json::json!({"tool": {"result": ["small"]}});
        assert!(json_weight(&object) > serde_json::to_vec(&object).unwrap().len());
    }

    #[test]
    fn combined_weight_evicts_oldest_and_empty_snapshots_are_cached() {
        let mut cache = HistoryCache::default();
        let mut large = snapshot();
        large.entries[0].content = Value::String("x".repeat(MAX_WEIGHT / 2));
        cache.admit("a", &large, 0);
        cache.admit("b", &large, 1);
        assert!(cache.peek("a").is_none());
        assert!(cache.peek("b").is_some());
        cache.admit(
            "empty",
            &HistorySnapshot {
                all_loaded: true,
                ..Default::default()
            },
            2,
        );
        assert!(cache.get("empty", 3).unwrap().all_loaded);
        assert!(cache.weight() <= MAX_WEIGHT);
    }
}

#[cfg(test)]
mod origin_retention_tests {
    use super::*;
    #[test]
    fn rest_cache_and_live_merge_keep_provenance_without_changing_identity() {
        let row: HistoryEntry = serde_json::from_value(serde_json::json!({"role":"User", "from":"system", "origin":"schedule", "content":"scheduled body", "seq":10, "message_id":"m", "created_at":1.0})).unwrap();
        let mut snapshot = HistorySnapshot {
            entries: vec![row.clone()],
            all_loaded: true,
            offset: 1,
            ..Default::default()
        };
        assert!(snapshot.merge_live(vec![row.clone()]).is_empty());
        let mut cache = HistoryCache::default();
        cache.admit("a", &snapshot, 0);
        let restored = cache.get("a", 0).unwrap();
        assert_eq!(restored.entries, vec![row]);
        assert_eq!(
            restored.entries[0].origin,
            Some(crate::models::HistoryOrigin::Schedule)
        );
    }
}
