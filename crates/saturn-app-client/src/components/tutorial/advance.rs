//! Auto-advance condition evaluation. Only "the team has assembled" remains —
//! see `script::AdvanceWhen` for why we deliberately don't gate any step on the
//! debate progressing or a verdict landing.

use crate::models::GraphState;

use super::script::AdvanceWhen;

/// True when the step's auto-advance condition is satisfied right now.
pub fn is_satisfied(when: AdvanceWhen, graph: &GraphState) -> bool {
    match when {
        AdvanceWhen::NodesAtLeast(n) => graph.nodes.len() >= n,
    }
}
