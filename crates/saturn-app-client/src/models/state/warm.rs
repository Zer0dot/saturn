use std::collections::BTreeSet;

use saturn_app_client::surfaces::shell::RECENT_VISIBLE;
use serde::Serialize;

use crate::models::{AgentStatus, DraftsState, GraphState};

pub const OPENED_LIMIT: usize = 5;
/// The server's `MAX_SUBSCRIBED_AGENTS`.
pub const SUBSCRIPTION_CAP: usize = 16;

/// The agents whose detail events (chunks, history rows) this window receives.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WarmChats {
    /// Newest first.
    opened: Vec<String>,
    pub wanted: Vec<String>,
    connection: Option<String>,
    /// Never reset, so a late reply cannot pass for a newer request's.
    revision: u64,
    /// Last set sent on this connection; `None` when it may not have applied.
    sent: Option<Vec<String>>,
    /// Confirmed, and part of every request since.
    accepted: BTreeSet<String>,
    /// Agents whose detail may still arrive.
    flowing: BTreeSet<String>,
}

/// Body of `PUT /events/subscriptions`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SubscriptionRequest {
    pub connection_id: String,
    pub revision: u64,
    pub agent_ids: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub struct Settled {
    pub added: bool,
    pub removed: Vec<String>,
}

/// A draft the server does not know yet, or no agent at all.
pub(crate) fn is_local(id: &str) -> bool {
    id.is_empty() || id.starts_with("local-")
}

impl WarmChats {
    pub fn open(&mut self, id: &str) {
        if is_local(id) {
            return;
        }
        self.opened.retain(|held| held != id);
        self.opened.insert(0, id.to_owned());
        self.opened.truncate(OPENED_LIMIT);
    }

    pub fn forget_opened(&mut self) {
        self.opened.clear();
    }

    /// The sorted set to keep warm. Sources come in truncation order.
    pub fn choose<'a>(
        &'a self,
        selected: Option<&'a str>,
        asks: impl Iterator<Item = &'a str>,
        recent: &'a [String],
        drafts: &'a DraftsState,
        graph: &GraphState,
    ) -> Vec<String> {
        let selected = selected.filter(|id| !is_local(id));
        let live = |id: &str| {
            let node = graph.nodes.get(id)?;
            (node.status != AgentStatus::Terminated && !is_local(id)).then_some(node)
        };
        let opened = self
            .opened
            .iter()
            .map(String::as_str)
            .filter(|id| Some(*id) != selected)
            .take(OPENED_LIMIT - usize::from(selected.is_some()));
        let recent = recent
            .iter()
            .map(String::as_str)
            .filter(|id| live(id).is_some_and(|node| !node.is_ephemeral()))
            .take(RECENT_VISIBLE);
        let others = opened.chain(asks).chain(recent).chain(drafts.unsent());
        let mut set = BTreeSet::new();
        for id in selected
            .into_iter()
            .chain(others.filter(|id| live(id).is_some()))
        {
            if set.len() == SUBSCRIPTION_CAP {
                break;
            }
            set.insert(id);
        }
        set.into_iter().map(str::to_owned).collect()
    }

    /// The request that brings the server to `wanted`, if it is not there yet.
    pub fn next_request(&mut self) -> Option<SubscriptionRequest> {
        let connection_id = self.connection.clone()?;
        if self.sent.as_ref() == Some(&self.wanted) {
            return None;
        }
        self.revision += 1;
        self.sent = Some(self.wanted.clone());
        self.accepted.retain(|id| self.wanted.contains(id));
        self.flowing.extend(self.wanted.iter().cloned());
        Some(SubscriptionRequest {
            connection_id,
            revision: self.revision,
            agent_ids: self.wanted.clone(),
        })
    }

    /// Applies a 200; `None` when a newer request already went out.
    pub fn settle(&mut self, revision: u64, agent_ids: Vec<String>) -> Option<Settled> {
        if revision != self.revision {
            return None;
        }
        let agents = BTreeSet::from_iter(agent_ids);
        let settled = Settled {
            added: !agents.is_subset(&self.accepted),
            removed: self.flowing.difference(&agents).cloned().collect(),
        };
        self.accepted.clone_from(&agents);
        self.flowing = agents;
        Some(settled)
    }

    /// Lets the set go out again after a lost or failed reply.
    pub fn fail(&mut self, revision: u64) {
        if revision == self.revision {
            self.sent = None;
        }
    }

    /// The server announced this connection with an empty set.
    pub fn reset(&mut self, connection_id: String) {
        self.disconnect();
        self.connection = Some(connection_id);
        self.sent = Some(Vec::new());
    }

    pub fn disconnect(&mut self) {
        // The reply to a request in flight describes a set that is gone.
        self.revision += 1;
        self.connection = None;
        self.sent = None;
        self.accepted.clear();
        self.flowing.clear();
    }

    pub fn accepts(&self, id: &str) -> bool {
        self.flowing.contains(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::AgentNode;

    fn node(id: &str) -> AgentNode {
        AgentNode::new(id.into(), id.into(), None, None, None)
    }

    fn graph(ids: &[&str]) -> GraphState {
        GraphState {
            nodes: ids.iter().map(|id| (id.to_string(), node(id))).collect(),
            ..Default::default()
        }
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| id.to_string()).collect()
    }

    fn warm(opened: &[&str]) -> WarmChats {
        let mut warm = WarmChats::default();
        for id in opened {
            warm.open(id);
        }
        warm
    }

    /// Connected, with `set` confirmed by the server.
    fn settled(set: &[&str]) -> WarmChats {
        let mut warm = WarmChats::default();
        warm.reset("c1".into());
        warm.wanted = ids(set);
        let request = warm.next_request().unwrap();
        warm.settle(request.revision, request.agent_ids).unwrap();
        warm
    }

    fn drafts() -> DraftsState {
        let mut drafts = DraftsState::default();
        drafts.set_chat_text("chat", "hello".into());
        drafts.add_file("file", "a".into(), "b".into(), 1, 1.0, None);
        drafts.set_ask_text("ask", "why".into());
        drafts.set_ask_text("blank", String::new());
        drafts
    }

    #[test]
    fn the_cap_is_the_runtimes() {
        let runtime = include_str!("../../../../../saturn/src/events/bus.rs");
        let cap = format!("pub const MAX_SUBSCRIBED_AGENTS: usize = {SUBSCRIPTION_CAP};");
        assert!(runtime.contains(&cap), "{cap}");
    }

    #[test]
    fn five_opened_chats_stay_warm_and_reopening_moves_to_the_front() {
        let graph = graph(&["a", "b", "c", "d", "e", "f", "local-1"]);
        let mut warm = warm(&["a", "b", "c", "d", "e", "", "local-1", "a", "f"]);
        let choose = |warm: &WarmChats, selected| {
            warm.choose(selected, [].into_iter(), &[], &Default::default(), &graph)
        };
        assert_eq!(choose(&warm, None), ids(&["a", "c", "d", "e", "f"]));
        // Selecting replaces the oldest at once, before `open` records it.
        let next = choose(&warm, Some("b"));
        assert_eq!(next, ids(&["a", "b", "d", "e", "f"]));
        warm.open("b");
        assert_eq!(choose(&warm, Some("b")), next);
        // A selection needs no node; a draft node has no server agent.
        assert!(choose(&warm, Some("new")).contains(&"new".to_string()));
        assert!(!choose(&warm, Some("local-1")).contains(&"local-1".to_string()));
        warm.forget_opened();
        assert!(choose(&warm, None).is_empty());
    }

    #[test]
    fn asks_recent_sends_and_unsent_drafts_stay_warm_only_while_live() {
        let mut graph = graph(&[
            "asker", "chat", "file", "ask", "blank", "dead", "fork", "r1", "r2", "r3", "r4", "r5",
            "r6",
        ]);
        graph.nodes.get_mut("dead").unwrap().status = AgentStatus::Terminated;
        graph.nodes.get_mut("fork").unwrap().ephemeral_parent_id = Some("chat".into());
        let recent = ids(&["dead", "gone", "fork", "r1", "r2", "r3", "r4", "r5", "r6"]);
        let mut drafts = drafts();
        for id in ["dead", "new-chat"] {
            drafts.set_chat_text(id, "x".into());
        }
        let set = warm(&["dead", "gone"]).choose(
            None,
            ["asker", "fork", "dead"].into_iter(),
            &recent,
            &drafts,
            &graph,
        );
        let expected = [
            "ask", "asker", "chat", "file", "fork", "r1", "r2", "r3", "r4", "r5",
        ];
        assert_eq!(set, ids(&expected));
    }

    #[test]
    fn the_cap_keeps_the_selection_first_and_drops_drafts_first() {
        let asks: Vec<String> = (0..4).map(|n| format!("ask-{n}")).collect();
        let recent: Vec<String> = (0..5).map(|n| format!("recent-{n}")).collect();
        let mut all = ids(&["o1", "o2", "o3", "o4"]);
        all.extend(asks.iter().chain(&recent).cloned());
        let mut drafts = DraftsState::default();
        for n in (0..5).rev() {
            drafts.set_ask_text(&format!("draft-{n}"), "x".into());
            all.push(format!("draft-{n}"));
        }
        let graph = graph(&all.iter().map(String::as_str).collect::<Vec<_>>());
        let warm = warm(&["o1", "o2", "o3", "o4"]);
        let asks: Vec<&str> = asks.iter().map(String::as_str).collect();
        let choose =
            |asks: Vec<&str>| warm.choose(Some("sel"), asks.into_iter(), &recent, &drafts, &graph);
        let set = choose(asks.clone());
        assert_eq!(set.len(), SUBSCRIPTION_CAP);
        assert!(set.contains(&"draft-1".to_string()) && !set.contains(&"draft-2".to_string()));
        // Repeats take one slot each.
        assert_eq!(choose([asks.clone(), asks].concat()), set);
        let crowd: Vec<&str> = all.iter().rev().map(String::as_str).collect();
        let set = choose(crowd);
        for id in ["sel", "o1", "o2", "o3", "o4"] {
            assert!(set.contains(&id.to_string()), "{id}");
        }
    }

    #[test]
    fn each_change_sends_one_newer_request_and_only_while_connected() {
        let mut warm = WarmChats {
            wanted: ids(&["a"]),
            ..Default::default()
        };
        assert_eq!(warm.next_request(), None);
        warm.reset("c1".into());
        assert!(!warm.accepts("a"));
        let first = warm.next_request().unwrap();
        assert_eq!(first.connection_id, "c1");
        assert_eq!(first.agent_ids, ["a"]);
        // The snapshot can outrun the reply.
        assert!(warm.accepts("a"));
        assert_eq!(warm.next_request(), None);
        // A reset outranks the replies to earlier requests, even with none due.
        warm.reset("c1".into());
        assert_eq!(warm.settle(first.revision, ids(&["a"])), None);
        assert!(!warm.accepts("a"));
        assert!(warm.next_request().unwrap().revision > first.revision);
        warm.wanted.clear();
        warm.reset("c2".into());
        assert_eq!(warm.next_request(), None, "a reset set is already empty");
        warm.disconnect();
        warm.wanted = ids(&["b"]);
        assert_eq!(warm.next_request(), None);
    }

    #[test]
    fn settling_reports_additions_and_evictions_and_ignores_older_replies() {
        let mut warm = settled(&["a", "b"]);
        warm.wanted = ids(&["b", "c", "ghost"]);
        let request = warm.next_request().unwrap();
        assert!(warm.accepts("a"), "queued frames still belong to the set");
        assert_eq!(warm.settle(request.revision - 1, ids(&["a"])), None);
        let settled = warm.settle(request.revision, ids(&["b", "c"])).unwrap();
        assert!(settled.added);
        assert_eq!(settled.removed, ["a", "ghost"]);
        assert!(!warm.accepts("a") && !warm.accepts("ghost") && warm.accepts("c"));
        warm.wanted = ids(&["b"]);
        let request = warm.next_request().unwrap();
        let settled = warm.settle(request.revision, ids(&["b"])).unwrap();
        assert!(!settled.added);
        assert_eq!(settled.removed, ["c"]);
    }

    #[test]
    fn dropping_and_readding_an_agent_before_a_reply_counts_as_an_addition() {
        // The server unregistered it in between, so rows may be missing.
        let mut warm = settled(&["a", "b"]);
        warm.wanted = ids(&["b"]);
        warm.next_request().unwrap();
        warm.wanted = ids(&["a", "b"]);
        let request = warm.next_request().unwrap();
        let settled = warm.settle(request.revision, request.agent_ids).unwrap();
        assert!(settled.added && settled.removed.is_empty());
    }

    #[test]
    fn a_lost_reply_resends_the_set_without_dropping_its_chunks() {
        let mut warm = settled(&["a"]);
        warm.wanted = ids(&["a", "b"]);
        let lost = warm.next_request().unwrap();
        warm.fail(lost.revision - 1);
        assert_eq!(warm.next_request(), None, "an older failure is ignored");
        warm.fail(lost.revision);
        assert!(warm.accepts("a") && warm.accepts("b"));
        let again = warm.next_request().unwrap();
        assert_eq!(again.revision, lost.revision + 1);
        assert_eq!(again.agent_ids, lost.agent_ids);
    }
}
