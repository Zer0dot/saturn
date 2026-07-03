//! Auto-advance condition evaluation. See `script::AdvanceWhen` for the gating rule.

use crate::models::GraphState;

use super::script::AdvanceWhen;

/// True when the step's auto-advance condition is satisfied right now.
pub fn is_satisfied(when: AdvanceWhen, graph: &GraphState) -> bool {
    match when {
        AdvanceWhen::NodesAtLeast(n) => graph.nodes.len() >= n,
    }
}
