//! Single removal path for a node leaving the canvas — shared by the SSE
//! `agent.terminated` handlers, the linger sweep, and both manual-delete
//! surfaces (card header, box-select menu), so the two sides can't drift.

use dioxus::prelude::*;

use crate::models::{
    DraftsState, GraphState, NodePositions, ParticleState, SimState, UiState, WorkstreamState,
};

/// The signals node removal touches. All `Signal`s are `Copy`.
#[derive(Clone, Copy)]
pub struct RemovalCtx {
    pub graph: Signal<GraphState>,
    pub positions: Signal<NodePositions>,
    pub workstreams: Signal<WorkstreamState>,
    pub particles: Signal<ParticleState>,
    pub sim: Signal<SimState>,
    pub ui: Signal<UiState>,
    pub drafts: Signal<DraftsState>,
}

impl RemovalCtx {
    /// Collects the removal signals from the app-level contexts.
    pub fn use_ctx() -> Self {
        Self {
            graph: use_context(),
            positions: use_context(),
            workstreams: use_context(),
            particles: use_context(),
            sim: use_context(),
            ui: use_context(),
            drafts: use_context(),
        }
    }
}

/// Drop a removed node's graph/position/selection state; returns its
/// workstream for count cleanup. `permanent` (ephemerals — never restorable)
/// also drops drafts + card state; restorable persistent agents keep both so
/// a later restore brings the composer back intact.
pub fn drop_node_state(ctx: RemovalCtx, id: &str, permanent: bool) -> Option<String> {
    let RemovalCtx {
        mut graph,
        mut positions,
        mut ui,
        mut drafts,
        ..
    } = ctx;
    let ws = graph.write().remove_node(id);
    positions.write().positions.remove(id);
    if permanent {
        let files = drafts.write().remove_agent(id);
        crate::helpers::dom::revoke_object_urls(&files);
    }
    let mut ui_w = ui.write();
    if permanent {
        ui_w.cards.remove(id);
    }
    if ui_w.selected_node.as_deref() == Some(id) {
        ui_w.selected_node = None;
    }
    ws
}

/// Remove a node with the manual-delete idiom: dust burst at its last
/// position, workstream decrement, sim wake. A missing node no-ops (bar the
/// sim wake), so an optimistic removal and the SSE echo can race either way.
pub fn remove_agent_node(ctx: RemovalCtx, id: &str, permanent: bool, now_ms: f64) {
    let RemovalCtx {
        graph,
        positions,
        mut particles,
        ..
    } = ctx;
    // Snapshot BEFORE removal mutates state; a missing position only skips
    // the burst.
    let burst = graph.read().nodes.get(id).map(|n| {
        (
            positions.read().xy(id),
            crate::helpers::color::burst_color(n),
        )
    });
    drop_node_and_wake(ctx, id, permanent);
    if let Some((Some((bx, by)), color)) = burst {
        particles.write().spawn_burst(bx, by, color, now_ms);
    }
}

/// `drop_node_state` plus workstream decrement and sim wake; no burst.
pub fn drop_node_and_wake(ctx: RemovalCtx, id: &str, permanent: bool) {
    let RemovalCtx {
        mut workstreams,
        mut sim,
        ..
    } = ctx;
    // Bind before `if let` — body writes other signals.
    let ws = drop_node_state(ctx, id, permanent);
    if let Some(ws_id) = ws {
        workstreams.write().decrement(&ws_id);
    }
    sim.write().running = true;
}

/// Undo an optimistic restore: drop the node, its card, and the open panel.
pub fn rollback_restore(ctx: RemovalCtx, id: &str) {
    let mut ui = ctx.ui;
    let was_selected = ui.peek().selected_node.as_deref() == Some(id);
    drop_node_state(ctx, id, false);
    let mut ui_w = ui.write();
    ui_w.cards.remove(id);
    if was_selected {
        ui_w.agent_panel_open = false;
    }
}

/// Terminate server-side, then remove the node when the server confirms it
/// is gone. Returns the raw terminate result for caller-side reporting.
pub async fn delete_and_remove(ctx: RemovalCtx, id: &str, ephemeral: bool) -> Result<(), String> {
    let result = crate::net::api::terminate_agent(id).await;
    if delete_confirms_removal(&result) {
        remove_agent_node(ctx, id, ephemeral, js_sys::Date::now());
    }
    result
}

/// Success, the benign already-terminated race, or a not-found all confirm
/// the agent is gone server-side; only a real failure keeps the node.
pub fn delete_confirms_removal(result: &Result<(), String>) -> bool {
    match result {
        Ok(()) => true,
        Err(e) => e.contains("already_terminated") || e.contains("not_found"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AgentNode, Position, WorkstreamInfo};

    #[test]
    fn delete_removal_confirmed_on_success_benign_409_and_404_only() {
        // Error strings mirror the real wire shape: "{name} returned
        // {status}: {json body}" with the runtime's error codes.
        assert!(delete_confirms_removal(&Ok(())));
        assert!(delete_confirms_removal(&Err(
            "terminate_agent returned 409: {\"error\":\"Agent is already terminated\",\"code\":\"already_terminated\"}".to_string()
        )));
        assert!(delete_confirms_removal(&Err(
            "terminate_agent returned 404: {\"error\":\"Agent not found\",\"code\":\"not_found\"}"
                .to_string()
        )));
        assert!(!delete_confirms_removal(&Err(
            "terminate_agent returned 500: boom".to_string()
        )));
    }

    // Signals need a live runtime: seed state, run the removal in a one-shot
    // VirtualDom render, assert on the rendered outcome string. js_sys stays
    // cold off wasm: never settle past `rebuild_in_place`, "a" has no
    // position (no burst) and its draft carries no files (no URL revoke).
    fn run_removal(target: &'static str, permanent: bool) -> String {
        #[component]
        fn Root(target: String, permanent: bool) -> Element {
            let mut graph_state = GraphState::default();
            let mut a = AgentNode::new("a".into(), "Alpha".into(), None, None, None);
            a.workstream = Some("ws".into());
            graph_state.nodes.insert("a".into(), a);
            graph_state.nodes.insert(
                "b".into(),
                AgentNode::new("b".into(), "Beta".into(), None, None, None),
            );
            graph_state.ensure_edge("a".into(), "b".into());

            let mut ws_state = WorkstreamState::default();
            ws_state.workstreams.insert(
                "ws".into(),
                WorkstreamInfo {
                    id: "ws".into(),
                    agent_count: 1,
                    color: "#fff".into(),
                },
            );

            let mut pos_state = NodePositions::default();
            pos_state
                .positions
                .insert("pos-only".into(), Position::at(1.0, 2.0));

            let mut ui_state = UiState {
                selected_node: Some("a".into()),
                ..Default::default()
            };
            ui_state.cards.insert("a".into(), Default::default());

            let mut drafts_state = DraftsState::default();
            drafts_state.chat.entry("a".into()).or_default().text = "draft".into();

            let ctx = RemovalCtx {
                graph: use_signal(move || graph_state),
                positions: use_signal(move || pos_state),
                workstreams: use_signal(move || ws_state),
                particles: use_signal(ParticleState::default),
                sim: use_signal(SimState::default),
                ui: use_signal(move || ui_state),
                drafts: use_signal(move || drafts_state),
            };

            remove_agent_node(ctx, &target, permanent, 5.0);

            let outcome = format!(
                "a={} edges={} ws={} sel={} draft={} card={} sim={} pos_only={}",
                ctx.graph.read().nodes.contains_key("a"),
                ctx.graph.read().edges.len(),
                ctx.workstreams.read().workstreams.contains_key("ws"),
                ctx.ui.read().selected_node.is_some(),
                ctx.drafts.read().chat.contains_key("a"),
                ctx.ui.read().cards.contains_key("a"),
                ctx.sim.read().running,
                ctx.positions.read().positions.contains_key("pos-only"),
            );
            rsx! { "{outcome}" }
        }
        let mut dom = VirtualDom::new_with_props(
            Root,
            RootProps {
                target: target.to_string(),
                permanent,
            },
        );
        dom.rebuild_in_place();
        dioxus_ssr::render(&dom)
    }

    #[test]
    fn removal_drops_node_edges_workstream_and_selection_keeps_drafts() {
        let out = run_removal("a", false);
        assert!(
            out.contains("a=false edges=0 ws=false sel=false draft=true card=true sim=true"),
            "unexpected outcome: {out}"
        );
    }

    #[test]
    fn permanent_removal_purges_drafts_and_card_state() {
        let out = run_removal("a", true);
        assert!(
            out.contains("a=false edges=0 ws=false sel=false draft=false card=false sim=true"),
            "unexpected outcome: {out}"
        );
    }

    #[test]
    fn echo_raced_removal_still_clears_the_position() {
        // Node already gone from the graph (SSE echo won); only its position
        // remains. No burst (nothing to snapshot), position still dropped.
        let out = run_removal("pos-only", false);
        assert!(out.contains("pos_only=false"), "unexpected outcome: {out}");
        assert!(out.contains("a=true"), "unexpected outcome: {out}");
    }

    #[test]
    fn missing_id_removal_is_a_noop_except_the_sim_wake() {
        let out = run_removal("ghost", false);
        assert!(
            out.contains("a=true edges=1 ws=true sel=true draft=true card=true sim=true"),
            "unexpected outcome: {out}"
        );
    }
}
