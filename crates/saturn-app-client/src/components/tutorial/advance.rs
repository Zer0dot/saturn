//! Auto-advance condition evaluation. Reads context signals to decide when an
//! `Auto` step should move on. Conditions that depend on the live swarm's
//! message flow are stubbed for Day 3 — they return false until the spawn is
//! wired and we can detect sub-agent ↔ sub-agent edges.

use crate::models::GraphState;

use super::script::AdvanceWhen;

/// True when the step's auto-advance condition is satisfied right now.
pub fn is_satisfied(when: AdvanceWhen, graph: &GraphState) -> bool {
    match when {
        AdvanceWhen::NodesAtLeast(n) => graph.nodes.len() >= n,
        // TODO(day3): detect a message edge between two non-orchestrator nodes.
        AdvanceWhen::SubAgentDebate => false,
        // TODO(day3): detect an orchestrator-emitted message arriving after the
        // last sub-agent contribution.
        AdvanceWhen::OrchestratorVerdict => false,
    }
}
