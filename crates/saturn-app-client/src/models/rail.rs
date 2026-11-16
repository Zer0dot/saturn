//! Rail data owned by SSE + production loaders: the canvas wait graph and the
//! user's send-ordered Recent list. Both stay inert until a loader fetches.

use saturn_app_client::work_graph::WorkGraph;

/// Wait graph plus a revision SSE bumps when a `/work` refetch is needed
/// (new callback, ask_agent fork, termination, reconnect).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkState {
    pub graph: WorkGraph,
    pub stale: u64,
}

impl WorkState {
    pub fn invalidate(&mut self) {
        self.stale = self.stale.wrapping_add(1);
    }
}

/// Agents ordered by when `user_id` last *sent* them a message, newest first.
/// Only the user's own sends reorder it; selection and background traffic never do.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecentSendsState {
    pub user_id: Option<String>,
    pub agents: Vec<String>,
    /// Bumped by SSE reconnect so the loader re-reads the server list.
    pub stale: u64,
    fetch: u64,
    /// Sends observed after the in-flight fetch began, replayed over its response.
    sent_since_fetch: Vec<String>,
}

// Fetch half is driven by the opt-in production rail loader.
#[cfg_attr(not(feature = "ui-production"), allow(dead_code))]
impl RecentSendsState {
    /// Start a `/me/recent` read for `user_id`. Returns the ticket to apply with.
    pub fn begin_fetch(&mut self, user_id: &str) -> u64 {
        if self.user_id.as_deref() != Some(user_id) {
            self.user_id = Some(user_id.to_owned());
            self.agents.clear();
        }
        self.fetch += 1;
        self.sent_since_fetch.clear();
        self.fetch
    }

    /// Apply a fetched newest-first list; ignored if superseded or for another user.
    pub fn apply_fetch(&mut self, ticket: u64, user_id: &str, agents: Vec<String>) -> bool {
        if ticket != self.fetch || self.user_id.as_deref() != Some(user_id) {
            return false;
        }
        self.agents = agents;
        for agent in std::mem::take(&mut self.sent_since_fetch) {
            Self::move_to_front(&mut self.agents, &agent);
        }
        true
    }

    /// The signed-in user sent a standard message to `agent_id` (SSE `message.sent`).
    pub fn record_send(&mut self, sender_user_id: &str, agent_id: &str) {
        if self.user_id.as_deref() != Some(sender_user_id) {
            return;
        }
        Self::move_to_front(&mut self.agents, agent_id);
        self.sent_since_fetch.retain(|held| held != agent_id);
        self.sent_since_fetch.push(agent_id.to_owned());
    }

    pub fn invalidate(&mut self) {
        self.stale = self.stale.wrapping_add(1);
    }

    fn move_to_front(agents: &mut Vec<String>, agent_id: &str) {
        agents.retain(|held| held != agent_id);
        agents.insert(0, agent_id.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn sends_move_to_front_for_the_signed_in_user_only() {
        let mut recent = RecentSendsState::default();
        let ticket = recent.begin_fetch("u");
        assert!(recent.apply_fetch(ticket, "u", ids(&["a", "b", "c"])));
        recent.record_send("u", "c");
        assert_eq!(recent.agents, ids(&["c", "a", "b"]));
        recent.record_send("someone-else", "b");
        assert_eq!(recent.agents, ids(&["c", "a", "b"]));
        recent.record_send("u", "new");
        assert_eq!(recent.agents, ids(&["new", "c", "a", "b"]));
    }

    #[test]
    fn sends_racing_a_fetch_survive_its_response() {
        let mut recent = RecentSendsState::default();
        let ticket = recent.begin_fetch("u");
        recent.record_send("u", "b");
        recent.record_send("u", "z");
        assert!(recent.apply_fetch(ticket, "u", ids(&["a", "b"])));
        assert_eq!(recent.agents, ids(&["z", "b", "a"]));
    }

    #[test]
    fn stale_or_foreign_fetches_are_ignored() {
        let mut recent = RecentSendsState::default();
        let old = recent.begin_fetch("u");
        let new = recent.begin_fetch("u");
        assert!(!recent.apply_fetch(old, "u", ids(&["old"])));
        assert!(!recent.apply_fetch(new, "v", ids(&["foreign"])));
        assert!(recent.apply_fetch(new, "u", ids(&["a"])));
        assert_eq!(recent.agents, ids(&["a"]));
        // A different user starts from an empty list.
        recent.begin_fetch("v");
        assert!(recent.agents.is_empty());
    }
}
