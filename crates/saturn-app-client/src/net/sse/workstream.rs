use dioxus::prelude::*;

use super::SseSignals;

pub(super) fn handle_workstream_changed(
    mut ctx: SseSignals,
    id: String,
    workstream: Option<String>,
) {
    if let Some(node) = ctx.graph.write().nodes.get_mut(&id) {
        node.workstream = workstream;
    }
}
