use dioxus::prelude::*;

use crate::helpers::color::workstream_color;
use crate::models::*;

use super::SseSignals;

pub(super) fn handle_workstream_entered(ctx: SseSignals, id: String, workstream: String) {
    let SseSignals {
        mut graph,
        mut workstreams,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.workstream = Some(workstream.clone());
    }
    drop(g);
    let mut ws = workstreams.write();
    let entry = ws
        .workstreams
        .entry(workstream.clone())
        .or_insert_with(|| WorkstreamInfo {
            id: workstream.clone(),
            agent_count: 0,
            color: workstream_color(&workstream),
        });
    entry.agent_count += 1;
}

pub(super) fn handle_workstream_exited(ctx: SseSignals, id: String, workstream: String) {
    let SseSignals {
        mut graph,
        mut workstreams,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.workstream = None;
    }
    drop(g);
    workstreams.write().decrement(&workstream);
}

pub(super) fn handle_workstream_dissolved(ctx: SseSignals, workstream: String) {
    let SseSignals {
        mut workstreams, ..
    } = ctx;
    workstreams.write().workstreams.remove(&workstream);
}
