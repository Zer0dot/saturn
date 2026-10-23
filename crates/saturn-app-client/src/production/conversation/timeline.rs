//! Canonical history uses seconds; Asked state/SSE uses milliseconds.
//! Stable sort preserves canonical seq order on ties and never moves an old ask
//! after a newer human row or the current (untimestamped) streaming tail.
pub(super) struct Timed<T> {
    pub at_ms: f64,
    pub value: T,
}

impl<T> Timed<T> {
    pub fn millis(at_ms: f64, value: T) -> Self {
        Self { at_ms, value }
    }
    pub fn seconds(at: f64, value: T) -> Self {
        Self::millis(at * 1000.0, value)
    }
}

pub(super) fn chronological<T>(mut entries: Vec<Timed<T>>) -> Vec<T> {
    entries.sort_by(|a, b| a.at_ms.total_cmp(&b.at_ms));
    entries.into_iter().map(|entry| entry.value).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_ask_precedes_current_history_and_streaming_tail() {
        let mut entries = chronological(vec![
            Timed::seconds(20.0, "history"),
            Timed::millis(10_000.0, "ask-cb"),
        ]);
        entries.push("current-stream");
        assert_eq!(entries, ["ask-cb", "history", "current-stream"]);
    }
    #[test]
    fn history_ask_normal_then_terminal_answer_are_distinct_chronological_events() {
        let entries = chronological(vec![
            Timed::seconds(1.0, "history-1"),
            Timed::seconds(3.0, "normal-human"),
            Timed::millis(2_000.0, "ask-cb"),
            Timed::millis(4_000.0, "ask-cb-answer"),
        ]);
        assert_eq!(
            entries,
            ["history-1", "ask-cb", "normal-human", "ask-cb-answer"]
        );
    }
    #[test]
    fn equal_times_preserve_canonical_sequence_and_terminal_keys() {
        let entries = chronological(vec![
            Timed::seconds(1.0, "seq-2"),
            Timed::seconds(1.0, "seq-10"),
            Timed::millis(1_000.0, "ask-cb"),
        ]);
        assert_eq!(entries, ["seq-2", "seq-10", "ask-cb"]);
    }
}
