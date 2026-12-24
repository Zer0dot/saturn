use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConnectionState {
    pub source: Option<web_sys::EventSource>,
    pub generation: u64,
    pub sse_connected: bool,
    pub last_event_at: Option<f64>,
    pub reconnect_attempts: u32,
    pub reconnecting: bool,
}

/// Dispatcher pause state: seeded via `GET /dispatcher/status` on `stream.reset`,
/// updated live by `dispatcher.paused`/`resumed`. Re-fetched each reconnect —
/// pause is Saturn-in-memory-only and can flip during a disconnect.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DispatcherState {
    pub paused: bool,
    /// Unix seconds; `None` when not paused. Feeds the paused banner's counter.
    pub paused_since: Option<u64>,
}

/// Orders overlapping `/graph` reads and the SSE events that outrun them.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphReadState {
    started: u64,
    pub applied: u64,
    /// Agents an event changed, with the newest read begun before it.
    pub touched: HashMap<String, u64>,
    /// The same read for the last event about an agent the graph lacked.
    missed: u64,
}

impl GraphReadState {
    pub fn begin(&mut self) -> u64 {
        self.started += 1;
        self.started
    }

    /// Notes the agent of an event; `held` when the graph took the change.
    pub fn touch(&mut self, id: &str, held: bool) {
        if self.started == self.applied {
            return;
        }
        if held {
            self.touched.insert(id.to_owned(), self.started);
        } else {
            self.missed = self.started;
        }
    }

    /// Takes an answered read; false when a newer one already applied. Only
    /// the events that landed after it began stay in `touched`.
    pub fn finish(&mut self, ticket: u64) -> bool {
        let newest = ticket > self.applied;
        if newest {
            self.applied = ticket;
            self.touched.retain(|_, read| *read >= ticket);
        }
        newest
    }

    pub fn missed_since(&self, ticket: u64) -> bool {
        self.missed >= ticket
    }
}

#[cfg(test)]
mod tests {
    use super::GraphReadState;

    fn touched(state: &GraphReadState) -> Vec<&str> {
        let mut ids: Vec<_> = state.touched.keys().map(String::as_str).collect();
        ids.sort();
        ids
    }

    #[test]
    fn only_the_newest_graph_read_applies_and_overlapping_events_are_kept() {
        let mut state = GraphReadState::default();
        state.touch("before", true);
        state.touch("before", false);
        let (first, second) = (state.begin(), state.begin());
        state.touch("during", true);
        assert!(!state.missed_since(first));
        state.touch("unknown", false);
        assert!(state.finish(second));
        assert!(!state.finish(first), "an older read lost the race");
        assert_eq!(touched(&state), ["during"]);
        assert!(state.missed_since(second));
        state.touch("between reads", true);
        let next = state.begin();
        assert!(state.finish(next));
        assert!(touched(&state).is_empty() && !state.missed_since(next));
    }

    #[test]
    fn a_later_read_overrides_events_older_than_itself() {
        // A second reset can lose the event that follows one already applied.
        let mut state = GraphReadState::default();
        let hung = state.begin();
        for id in ["old", "both"] {
            state.touch(id, true);
        }
        state.touch("unknown", false);
        let resync = state.begin();
        for id in ["new", "both"] {
            state.touch(id, true);
        }
        let mut hung_first = state.clone();
        assert!(hung_first.finish(hung));
        assert_eq!(touched(&hung_first), ["both", "new", "old"]);
        assert!(hung_first.missed_since(hung));
        for state in [&mut hung_first, &mut state] {
            assert!(state.finish(resync));
            assert_eq!(touched(state), ["both", "new"]);
            assert!(!state.missed_since(resync));
        }
    }
}
