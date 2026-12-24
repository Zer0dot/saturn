use dioxus::prelude::*;

use super::{
    bump_rev, clear_all_compacting, disconnect, refetch_codex_status, refresh_pending_questions,
    sync_subscriptions, SseSignals,
};
use crate::helpers::removal::drop_node_and_wake;
use crate::models::*;
use crate::net::api;

/// First connect, reconnect and lag alike: events were missed, so every view
/// the stream keeps fresh starts over from REST.
pub(super) fn handle_stream_reset(ctx: SseSignals, connection_id: String) {
    restart(ctx, connection_id);
    sync_subscriptions(ctx);
    // An auth lapse during the gap must close a mounted Settings view.
    refetch_codex_status(ctx.codex_status, ctx.codex_status_revision);

    let mut dispatcher = ctx.dispatcher;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(status) = api::fetch_dispatcher_status().await {
            if let Ok(mut d) = dispatcher.try_write() {
                d.paused = status.paused;
                d.paused_since = status.paused_since;
            }
        }
    });
    wasm_bindgen_futures::spawn_local(async move {
        // After the graph, so new asks route to named chats; a hung read must
        // not hold them back.
        let _ = api::with_timeout(refresh_graph(ctx, true)).await;
        let _ = refresh_pending_questions(
            ctx.ask_user,
            ctx.graph,
            ctx.current_user,
            ctx.github_can_grant,
        )
        .await;
    });

    // merge_refresh dedups and keeps the open Asked tab's scroll position.
    let selected = ctx.ui.peek().selected_node.clone();
    let Some(id) = selected.filter(|id| !is_local(id)) else {
        return;
    };
    let mut asked = ctx.asked_questions;
    wasm_bindgen_futures::spawn_local(async move {
        if let Ok(rows) = api::fetch_asked_questions(&id, ASKED_PAGE_SIZE as u32, 0).await {
            let fetched: Vec<AskedQuestion> = rows.into_iter().map(Into::into).collect();
            if let Ok(mut a) = asked.try_write() {
                a.merge_refresh(id, fetched);
            }
        }
    });
}

/// The state half of a reset: drops what the gap made stale and marks the
/// rest for a refetch. One synchronous step, so no view sees "reconnecting".
pub(super) fn restart(mut ctx: SseSignals, connection_id: String) {
    disconnect(ctx);
    ctx.history_stream.write().set_connected(true);
    {
        let mut conn = ctx.conn.write();
        conn.sse_connected = true;
        conn.reconnect_attempts = 0;
        conn.reconnecting = false;
    }
    ctx.warm.write().reset(connection_id);
    {
        let mut graph = ctx.graph.write();
        clear_all_compacting(&mut graph);
        for node in graph.nodes.values_mut() {
            node.inbox_count = 0;
        }
    }
    ctx.work.write().invalidate();
    ctx.recent_sends.write().invalidate();
    bump_rev(ctx.skill_loadout_rev, |r| r.0 = r.0.wrapping_add(1));
    bump_rev(ctx.host_grants_rev, |r| r.0 = r.0.wrapping_add(1));
    bump_rev(ctx.tool_approval_rev, |r| r.0 = r.0.wrapping_add(1));
}

/// The only `/graph` reader. Events that land during a read win over it, and
/// a second read then fills in what they did not carry.
pub(crate) async fn refresh_graph(mut ctx: SseSignals, nodes_only: bool) -> Result<(), String> {
    for nodes_only in [nodes_only, true] {
        let ticket = ctx.graph_read.write().begin();
        let response = api::fetch_graph(nodes_only).await?;
        if apply_graph(ctx, ticket, response) {
            break;
        }
    }
    Ok(())
}

/// False when events outran the response, so some agents may be stale.
pub(super) fn apply_graph(mut ctx: SseSignals, ticket: u64, response: api::GraphResponse) -> bool {
    let newest = ctx.graph_read.write().finish(ticket);
    let mut complete = true;
    if newest {
        let read = ctx.graph_read.peek();
        let nodes: Vec<AgentNode> = response.nodes.into_iter().map(Into::into).collect();
        // Seed before the graph write; a WS Welcome may overlay later.
        let mut positions = ctx.positions.write();
        for node in nodes
            .iter()
            .filter(|node| !read.touched.contains_key(&node.id))
        {
            let (x, y) = api::initial_position_for(&node.id);
            positions
                .positions
                .entry(node.id.clone())
                .or_insert_with(|| Position::at(x, y));
        }
        let placed = positions.authoritative;
        drop(positions);
        let result = ctx.graph.write().reconcile(nodes, &read.touched);
        complete = !result.outrun && !read.missed_since(ticket);
        // Until the saved layout arrives, a wake would scatter it.
        if result.added && placed {
            ctx.sim.write().running = true;
        }
        for (id, fork) in result.gone {
            drop_node_and_wake(ctx.removal(), &id, fork);
        }
    }
    if !response.edges.is_empty() {
        let mut graph = ctx.graph.write();
        let edges = response.edges.into_iter().map(Edge::from);
        let edges = edges
            .filter(|edge| api::keep_bootstrap_edge(&graph.nodes, &edge.from, &edge.to))
            .collect();
        graph.merge_edges(edges);
    }
    complete
}
