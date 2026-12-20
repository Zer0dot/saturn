//! Selected-conversation-only stream→history handoff. No global stream retention.
use super::flow::ReadIdentity;
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Handoff {
    key: Option<ReadIdentity>,
    text: String,
    reasoning: Option<String>,
    baseline: i64,
    ended: bool,
    serial: u64,
}
impl Handoff {
    pub fn text_for(&self, agent: &str) -> Option<&str> {
        (self.key.as_ref().is_some_and(|key| key.agent == agent) && !self.text.is_empty())
            .then_some(self.text.as_str())
    }
    // Keep the activity above held prose through the same bounded handoff.
    // Reasoning-only attempts must not keep an extra row alive.
    pub fn hold_reasoning(&mut self, reasoning: Option<&str>) {
        self.reasoning = reasoning
            .filter(|s| !self.text.is_empty() && !s.is_empty() && s.len() <= 256 * 1024)
            .map(str::to_owned);
    }
    pub fn reasoning_for(&self, id: &ReadIdentity) -> Option<&str> {
        if self.key.as_ref() != Some(id) {
            return None;
        }
        self.reasoning.as_deref()
    }
    pub fn replacement_for(&self, agent: &str, sequence: i64) -> Option<i64> {
        self.key
            .as_ref()
            .filter(|key| key.agent == agent && sequence > self.baseline)
            .map(|_| sequence)
    }
    pub fn observe(
        &mut self,
        key: Option<ReadIdentity>,
        live: Option<&str>,
        settled: i64,
        canonical_present: bool,
    ) -> Option<u64> {
        if self.key != key {
            self.text.clear();
            self.reasoning = None;
            self.ended = false;
            self.key = key;
            self.baseline = settled;
            self.serial += 1;
        }
        self.key.as_ref()?;
        if let Some(live) = live.filter(|text| !text.is_empty()) {
            if self.text.is_empty() || self.ended {
                self.baseline = settled;
            }
            self.serial += 1;
            self.ended = false;
            // Large responses use the canonical history path, not unbounded retention.
            self.text = if live.len() <= 256 * 1024 {
                live.to_owned()
            } else {
                String::new()
            };
        } else if canonical_present && settled > self.baseline {
            self.text.clear();
            self.reasoning = None;
            self.ended = false;
            self.serial += 1;
        } else if !self.text.is_empty() && !self.ended {
            self.ended = true;
            self.serial += 1;
            return Some(self.serial);
        }
        None
    }
    pub fn expire(&mut self, serial: u64) -> bool {
        if self.serial == serial && self.ended {
            self.text.clear();
            self.reasoning = None;
            return true;
        }
        false
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn key(generation: u64) -> Option<ReadIdentity> {
        Some(ReadIdentity {
            agent: "a".into(),
            session: 1,
            revision: 0,
            generation,
        })
    }
    #[test]
    fn known_old_sse_with_delayed_initial_get_cannot_retire_current_turn() {
        let mut h = Handoff::default();
        // Existing SSE high water is captured even while current view's GET is pending.
        h.observe(key(1), Some("current reply"), 12, false);
        // Initial GET brings the OLD assistant into the view; not current completion.
        h.observe(key(1), None, 12, true);
        assert_eq!(h.text_for("a"), Some("current reply"));
        // Current append is known before its row has merged into this view.
        h.observe(key(1), None, 14, false);
        assert_eq!(h.text_for("a"), Some("current reply"));
        // Only the new canonical append AND row presence performs takeover.
        h.observe(key(1), None, 14, true);
        assert_eq!(h.text_for("a"), None);
    }
    #[test]
    fn old_pagination_initial_load_and_refetch_do_not_advance_live_sse_fence() {
        let mut h = Handoff::default();
        h.observe(key(1), Some("current reply"), 12, true);
        // REST can add any number of old/initial assistants; the SSE high water
        // remains unchanged, so neither live nor ended text is retired.
        h.observe(key(1), Some("current reply"), 12, true);
        let expiry = h.observe(key(1), None, 12, true).unwrap();
        h.observe(key(1), None, 12, true);
        assert_eq!(h.text_for("a"), Some("current reply"));
        // Current durable assistant arrives once through the real append path.
        h.observe(key(1), None, 14, true);
        assert_eq!(h.text_for("a"), None);
        h.expire(expiry);
        assert_eq!(h.text_for("a"), None);
    }
    #[test]
    fn reasoning_retention_tracks_the_selected_answer_and_its_expiry() {
        let mut state = Handoff::default();
        let id = key(1).unwrap();
        state.observe(key(1), Some("answer"), 12, false);
        state.hold_reasoning(Some("activity"));
        let timer = state.observe(key(1), None, 12, false).unwrap();
        assert_eq!(state.reasoning_for(&id), Some("activity"));
        assert_eq!(state.reasoning_for(&key(2).unwrap()), None);
        let mut expired = state.clone();
        expired.expire(timer);
        assert_eq!(expired.reasoning_for(&id), None);
        state.observe(key(1), None, 13, true);
        assert_eq!(state.reasoning_for(&id), None);
        state.hold_reasoning(Some("no prose"));
        assert_eq!(state.reasoning_for(&id), None);
        state.observe(key(1), Some("answer two"), 13, false);
        state.hold_reasoning(Some(&"x".repeat(256 * 1024 + 1)));
        assert_eq!(state.reasoning_for(&id), None);
    }
    #[test]
    fn end_before_history_holds_once_then_canonical_row_takes_over() {
        let mut state = Handoff::default();
        state.observe(key(1), Some("reply"), 0, true);
        assert!(state.observe(key(1), None, 0, true).is_some());
        assert_eq!(state.text_for("a"), Some("reply"));
        assert!(state.observe(key(1), None, 0, true).is_none());
        state.observe(key(1), None, 1, true);
        assert_eq!(state.text_for("a"), None);
    }
    #[test]
    fn new_canonical_append_replaces_preview_without_hiding_old_history() {
        let mut state = Handoff::default();
        state.observe(key(1), Some("live reply"), 12, true);
        assert_eq!(state.replacement_for("a", 12), None);
        assert_eq!(state.replacement_for("other", 14), None);
        assert_eq!(state.replacement_for("a", 14), Some(14));
        state.observe(key(1), None, 14, true);
        assert_eq!(state.replacement_for("a", 14), Some(14));
        state.observe(key(1), Some("next turn"), 14, true);
        assert_eq!(state.replacement_for("a", 14), None);
        state.observe(key(2), Some("new selection"), 20, true);
        assert_eq!(state.replacement_for("a", 20), None);
    }
    #[test]
    fn stale_timers_and_old_selection_cannot_affect_new_generation() {
        let mut state = Handoff::default();
        state.observe(key(1), Some("old"), 0, true);
        let timer = state.observe(key(1), None, 0, true).unwrap();
        state.observe(key(2), Some("new"), 0, true);
        state.expire(timer);
        assert_eq!(state.text_for("a"), Some("new"));
        state.observe(None, None, 0, true);
        assert_eq!(state.text_for("a"), None);
        state.observe(key(3), Some("bounded"), 0, true);
        let timer = state.observe(key(3), None, 0, true).unwrap();
        state.expire(timer);
        assert_eq!(state.text_for("a"), None);
    }
}
