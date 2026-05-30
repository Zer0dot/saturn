//! Auto-advance condition evaluation. Reads the graph (+ the tutorial's known
//! orchestrator id) to decide when an `Auto` step should move on.

use crate::models::{AgentStatus, GraphState};

use super::script::AdvanceWhen;

/// True when the step's auto-advance condition is satisfied right now.
/// `orchestrator_id` is the agent the tutorial spawned; sub-agents are the
/// nodes whose `parent_id` points at it.
pub fn is_satisfied(when: AdvanceWhen, graph: &GraphState, orchestrator_id: Option<&str>) -> bool {
    match when {
        AdvanceWhen::NodesAtLeast(n) => graph.nodes.len() >= n,

        // A real debate edge: a non-spawn message between two sub-agents.
        AdvanceWhen::SubAgentDebate => {
            let Some(oid) = orchestrator_id else {
                return false;
            };
            let is_sub =
                |id: &str| graph.nodes.get(id).and_then(|n| n.parent_id.as_deref()) == Some(oid);
            graph
                .edges
                .values()
                .any(|e| !e.is_spawn && e.message_count > 0 && is_sub(&e.from) && is_sub(&e.to))
        }

        // Verdict ready: every sub-agent has reported back to the orchestrator
        // (a message edge sub→orchestrator) AND the orchestrator has gone idle
        // (done synthesizing). Step 5 also has a manual button + fallback, so a
        // slightly-early/late read is harmless.
        AdvanceWhen::OrchestratorVerdict => {
            let Some(oid) = orchestrator_id else {
                return false;
            };
            let orch_idle = graph
                .nodes
                .get(oid)
                .map(|n| n.status == AgentStatus::Idle)
                .unwrap_or(false);
            if !orch_idle {
                return false;
            }
            let subs: Vec<&str> = graph
                .nodes
                .values()
                .filter(|n| n.parent_id.as_deref() == Some(oid))
                .map(|n| n.id.as_str())
                .collect();
            if subs.is_empty() {
                return false;
            }
            let reported = subs.iter().filter(|sid| {
                graph
                    .edges
                    .values()
                    .any(|e| &e.from == *sid && e.to == oid && e.message_count > 0)
            });
            reported.count() == subs.len()
        }
    }
}
