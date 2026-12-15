use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

pub(super) fn handle_agent_spawned(
    ctx: SseSignals,
    id: String,
    parent_id: Option<String>,
    title: String,
    role: Option<String>,
    ephemeral_parent_id: Option<String>,
    avatar_path: Option<String>,
) {
    let SseSignals {
        mut graph,
        mut positions,
        mut sim,
        mut ui,
        ws_socket,
        presence,
        mut drafts,
        ..
    } = ctx;
    let peer = {
        let p = presence.peek();
        has_remote_peer(
            p.local_user_id.as_deref(),
            p.cursors.keys().map(String::as_str),
        )
    };
    let mut g = graph.write();

    let local_match = g
        .nodes
        .iter()
        .find(|(k, n)| k.starts_with("local-") && n.title == title)
        .map(|(k, _)| k.clone());

    if let Some(local_id) = local_match {
        if let Some(mut existing) = g.nodes.remove(&local_id) {
            existing.id = id.clone();
            if avatar_path.is_some() {
                existing.avatar_path = avatar_path;
            }
            g.nodes.insert(id.clone(), existing);
        }
        drop(g);
        // Rebroadcast the draft placement as a lost-save-response backup, but
        // only when alone: with a peer connected this echo can fire on a client
        // that merely holds a same-titled draft, clobbering the owner's
        // persisted placement (the owner's save response still broadcasts).
        let placement = positions.write().rekey_for_broadcast(&local_id, &id);
        if let Some((x, y, pinned)) = placement {
            if should_rebroadcast_draft_placement(peer) {
                crate::net::ws::send_position_update(&ws_socket, id.clone(), x, y, pinned);
            }
        }
        ui.write().rekey_node(&local_id, &id);
        drafts.write().rekey_node(&local_id, &id);
    } else {
        let mut node = AgentNode::new(
            id.clone(),
            title,
            role,
            parent_id.clone(),
            ephemeral_parent_id,
        );
        // Own avatar (duplicate spawns): without it, avatar_for falls back to
        // the parent's image with the "inherited" tint until a /graph refetch.
        node.avatar_path = avatar_path;

        // Ephemerals get no spawn edge (parent_id mirrors the target's parent,
        // not the asker); anchor placement at the target so orbit lands the fork right.
        let is_ephemeral = node.ephemeral_parent_id.is_some();
        let eph_pid = node.ephemeral_parent_id.clone();
        if !is_ephemeral {
            if let Some(ref pid) = parent_id {
                // Mark spawn edge so it renders immediately — without the flag a
                // traffic-free edge stays invisible while the sim still springs it.
                g.ensure_edge(pid.clone(), id.clone()).is_spawn = true;
            }
        }
        g.nodes.entry(id.clone()).or_insert(node);
        drop(g);

        let seed = {
            let mut pos_w = positions.write();
            let (init_x, init_y) = spawn_seed_xy(&pos_w, &id, parent_id.as_deref(), eph_pid);
            seed_spawn_position(
                &mut pos_w,
                &id,
                init_x,
                init_y,
                is_ephemeral,
                parent_id.is_some(),
            )
        };
        if let Some((x, y)) = seed {
            if should_broadcast_spawn_seed(positions.peek().authoritative, peer) {
                crate::net::ws::send_position_update(&ws_socket, id, x, y, false);
            }
        }
    }
    sim.write().running = true;
}

/// Deterministic spawn seed: id-hash angle/offset off the parent (else the
/// current centroid) so same-instant spawns fan out instead of stacking;
/// ephemeral forks anchor at their orbit target instead.
fn spawn_seed_xy(
    positions: &NodePositions,
    id: &str,
    parent_id: Option<&str>,
    ephemeral_parent_id: Option<String>,
) -> (f64, f64) {
    let hash = id
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
    let offset = 30.0 + (hash % 40) as f64;

    let (base_x, base_y) = if let Some(pid) = parent_id {
        positions.xy(pid).unwrap_or((0.0, 0.0))
    } else {
        let pos_count = positions.positions.len() as f64;
        if pos_count > 0.0 {
            let cx = positions.positions.values().map(|p| p.x).sum::<f64>() / pos_count;
            let cy = positions.positions.values().map(|p| p.y).sum::<f64>() / pos_count;
            (cx, cy)
        } else {
            (0.0, 0.0)
        }
    };

    let spawn_x = base_x + angle.cos() * offset;
    let spawn_y = base_y + angle.sin() * offset;
    if let Some(ref eph_pid) = ephemeral_parent_id {
        positions.xy(eph_pid).unwrap_or((spawn_x, spawn_y))
    } else {
        (spawn_x, spawn_y)
    }
}

/// Insert a spawn seed only when `id` has no position yet — an existing entry
/// (user draft placement, boot fallback, remote update) is authoritative.
/// Returns the seed to persist-broadcast: fresh, parented, non-ephemeral only.
/// Ephemerals are transient; parentless spawns are placed and broadcast by the
/// client that created them, so a seed from any other client would race that.
fn seed_spawn_position(
    positions: &mut NodePositions,
    id: &str,
    x: f64,
    y: f64,
    is_ephemeral: bool,
    has_parent: bool,
) -> Option<(f64, f64)> {
    if positions.positions.contains_key(id) {
        return None;
    }
    positions.insert(id.to_string(), crate::models::Position::at(x, y));
    if is_ephemeral || !has_parent {
        return None;
    }
    Some((x, y))
}

/// Spawn seeds anchor at the parent's *local* position, which drifts per
/// client; broadcast only when alone (peers would each persist divergent
/// coords) and the layout is authoritative (keeps pre-Welcome boot-ring
/// coords off the wire; post-Welcome ring fallbacks are deterministic).
fn should_broadcast_spawn_seed(authoritative: bool, remote_peer_connected: bool) -> bool {
    authoritative && !remote_peer_connected
}

/// The SSE-echo rebroadcast of a draft placement backs up a lost save
/// response; with a peer connected it may fire on a non-owning client whose
/// same-titled draft would clobber the owner's persisted placement.
fn should_rebroadcast_draft_placement(remote_peer_connected: bool) -> bool {
    !remote_peer_connected
}

/// True when any presence cursor belongs to another user. Welcome includes
/// our own session, so match by id rather than testing emptiness.
fn has_remote_peer<'a>(
    local_user_id: Option<&str>,
    mut cursor_ids: impl Iterator<Item = &'a str>,
) -> bool {
    cursor_ids.any(|id| local_user_id != Some(id))
}

/// Agent restored via `POST /agents/{id}/restore`. Idempotent + position-
/// preserving: node present → flip idle, keep position; absent → add at a
/// fallback position (restoring client overwrites with the click position).
pub(super) fn handle_agent_restored(
    ctx: SseSignals,
    id: String,
    title: String,
    role: Option<String>,
    avatar_path: Option<String>,
) {
    let SseSignals {
        mut graph,
        mut positions,
        mut sim,
        ..
    } = ctx;

    let mut g = graph.write();
    if g.nodes.contains_key(&id) {
        g.restore_node(&id);
        // Payload is authoritative — heals the optimistic restore-placement
        // node, which is inserted before this echo arrives.
        if let Some(node) = g.nodes.get_mut(&id) {
            node.avatar_path = avatar_path;
        }
        drop(g);
    } else {
        let mut node = AgentNode::new(id.clone(), title, role, None, None);
        node.status = AgentStatus::Idle;
        node.avatar_path = avatar_path;
        g.nodes.insert(id.clone(), node);
        drop(g);
        if !positions.read().positions.contains_key(&id) {
            let (x, y) = crate::net::api::initial_position_for(&id);
            positions
                .write()
                .insert(id.clone(), crate::models::Position::at(x, y));
        }
    }
    sim.write().running = true;

    // The restored payload carries no lineage, so a node re-added off-canvas
    // (linger-swept or prior-session) comes back parentless with no spawn
    // edge — refetch and re-link.
    let parentless = graph
        .peek()
        .nodes
        .get(&id)
        .is_some_and(|n| n.parent_id.is_none());
    if parentless {
        wasm_bindgen_futures::spawn_local(async move {
            let Ok(resp) = crate::net::api::fetch_agent(&id).await else {
                return;
            };
            let healed = heal_restored_lineage(&mut graph.write(), &id, resp.parent_id);
            if healed {
                sim.write().running = true;
            }
        });
    }
}

/// Re-link a restored node's lineage in both directions; the removal that
/// took it off canvas pruned every edge touching it. Returns true when an
/// edge was (re)created.
fn heal_restored_lineage(g: &mut GraphState, id: &str, parent_id: Option<String>) -> bool {
    if !g.nodes.contains_key(id) {
        return false;
    }
    let mut healed = false;
    if let Some(pid) = parent_id {
        if let Some(node) = g.nodes.get_mut(id) {
            node.parent_id = Some(pid.clone());
        }
        if g.nodes.contains_key(&pid) {
            g.ensure_edge(pid, id.to_string()).is_spawn = true;
            healed = true;
        }
    }
    // Re-adopt still-live children (forks never carry spawn edges).
    let children: Vec<String> = g
        .nodes
        .values()
        .filter(|n| !n.is_ephemeral() && n.parent_id.as_deref() == Some(id))
        .map(|n| n.id.clone())
        .collect();
    for child in children {
        g.ensure_edge(id.to_string(), child).is_spawn = true;
        healed = true;
    }
    healed
}

/// How a terminated persistent node leaves the canvas.
#[derive(Debug, PartialEq, Eq)]
enum TerminatedRemoval {
    /// Manual delete (`POST /terminate` → reason "forced"): vanish now.
    Immediate,
    /// Automatic termination (expiry, terminate-on-callback, …): grey out,
    /// sweep after the linger timer.
    Delayed,
}

fn removal_policy(reason: Option<&str>) -> TerminatedRemoval {
    match reason {
        Some("forced") => TerminatedRemoval::Immediate,
        _ => TerminatedRemoval::Delayed,
    }
}

/// A linger-armed node's deadline, or `None` when disarmed (restored, missing,
/// or never armed).
fn armed_deadline(node: Option<&AgentNode>) -> Option<f64> {
    node.and_then(|n| {
        if n.status == AgentStatus::Terminated {
            n.removal_deadline
        } else {
            None
        }
    })
}

/// Poll interval while a sweep is deferred (selected, re-armed, clock skew).
const SWEEP_RETRY_MS: u32 = 5_000;

#[derive(Debug, PartialEq, Eq)]
enum SweepAction {
    /// Due and unwatched: remove now.
    Remove,
    /// Not removable yet — selected (the user is reading it), re-armed to a
    /// later deadline, or the clock stepped backwards; retry shortly.
    Defer,
    /// Deadline disarmed (restore, node gone): stop.
    Done,
}

/// A future deadline defers rather than stopping: treating it as done would
/// strand the grey node forever after a backwards clock step or a re-arm.
fn sweep_action(node: Option<&AgentNode>, selected: bool, now_ms: f64) -> SweepAction {
    let Some(deadline) = armed_deadline(node) else {
        return SweepAction::Done;
    };
    if selected || now_ms < deadline {
        SweepAction::Defer
    } else {
        SweepAction::Remove
    }
}

/// One linger-sweep attempt; performs the removal when it's due.
fn sweep_step(ctx: SseSignals, id: &str) -> SweepAction {
    let selected = ctx.ui.peek().selected_node.as_deref() == Some(id);
    let action = sweep_action(
        ctx.graph.peek().nodes.get(id),
        selected,
        js_sys::Date::now(),
    );
    match action {
        SweepAction::Remove => {
            crate::trace!("[status] linger sweep id={} (remove node)", id);
            // Workstream is normally already taken at grey-out; defensive.
            crate::helpers::removal::drop_node_and_wake(ctx.removal(), id, false);
        }
        SweepAction::Defer => {
            crate::trace!("[status] linger sweep id={} deferred", id);
        }
        SweepAction::Done => {}
    }
    action
}

pub(super) fn handle_agent_terminated(ctx: SseSignals, id: String, reason: Option<String>) {
    let SseSignals {
        mut graph,
        positions,
        mut workstreams,
        mut ui,
        mut asked_edges,
        mut streaming,
        ..
    } = ctx;

    // Drop in-flight streaming preview: no `stream_end` follows termination,
    // so a mid-stream terminate would leave a stale pulsing bubble in chat.
    {
        let mut st = streaming.write();
        st.streams.remove(&id);
        st.reasoning.remove(&id);
    }

    let removal = removal_policy(reason.as_deref());
    // (is_ephemeral, position) — position only feeds the traces; a missing
    // one (spawn/terminate race) merely means the removal bursts nothing.
    let node_snapshot = {
        let g = graph.read();
        g.nodes
            .get(&id)
            .map(|node| (node.is_ephemeral(), positions.read().xy(&id)))
    };

    match node_snapshot {
        Some((true, pos)) => {
            // Ephemeral fork: remove the node (no dead dot); orbit step's
            // `sync_agent_ids` drops the stale id next tick. Node is gone for
            // good (no restore for ephemerals) — drop its drafts too. Forks
            // never carry a workstream, so the decrement inside is a no-op.
            crate::trace!(
                "[status] terminate id={} path=ephemeral pos={:?} (remove node)",
                id,
                pos
            );
            if pos.is_none() {
                crate::trace_warn!(
                    "[status] burst SKIPPED id={} — no position recorded (fork removed without poof)",
                    id
                );
            }
            crate::helpers::removal::remove_agent_node(
                ctx.removal(),
                &id,
                true,
                js_sys::Date::now(),
            );
        }
        Some((false, _)) => {
            // Persistent agent: manual deletes vanish now; automatic
            // terminations grey out, then a linger timer sweeps them off.
            match removal {
                TerminatedRemoval::Immediate => {
                    crate::trace!("[status] terminate id={} path=manual (remove node)", id);
                    crate::helpers::removal::remove_agent_node(
                        ctx.removal(),
                        &id,
                        false,
                        js_sys::Date::now(),
                    );
                }
                TerminatedRemoval::Delayed => {
                    let linger_ms =
                        (ui.peek().terminated_linger_secs * 1000.0).clamp(0.0, u32::MAX as f64);
                    let deadline = js_sys::Date::now() + linger_ms;
                    // Bind before the `if let` — its body writes another signal.
                    let ws = graph.write().mark_terminated(&id, deadline);
                    if let Some(ws_id) = ws {
                        workstreams.write().decrement(&ws_id);
                    }
                    crate::trace!(
                        "[status] terminate id={} path=persistent -> Terminated, sweep in {}ms",
                        id,
                        linger_ms
                    );
                    let id_c = id.clone();
                    wasm_bindgen_futures::spawn_local(async move {
                        gloo_timers::future::TimeoutFuture::new(linger_ms as u32).await;
                        while sweep_step(ctx, &id_c) == SweepAction::Defer {
                            gloo_timers::future::TimeoutFuture::new(SWEEP_RETRY_MS).await;
                        }
                    });
                }
            }
        }
        None => {
            crate::trace!("[status] terminate id={} node_present=false", id);
        }
    }

    let mut ui_w = ui.write();
    if ui_w.selected_node.as_deref() == Some(id.as_str()) {
        ui_w.selected_node = None;
    }
    drop(ui_w);

    // Clean asked-edges for this agent: if `agent.terminated` arrives ahead of
    // the matching `callback.fulfilled`/`failed` (cascade), the entry leaks.
    asked_edges
        .write()
        .by_callback
        .retain(|_, ask| ask.asker_id != id && ask.target_id != id);
}

/// Apply committed metadata, then invalidate the authenticated configuration read.
pub(super) fn handle_agent_updated(ctx: SseSignals, id: String, title: String) {
    let mut graph = ctx.graph;
    {
        let mut current = graph.write();
        let Some(node) = current.nodes.get_mut(&id) else {
            return;
        };
        node.title = title;
    }
    let current = graph.peek();
    let mut revisions = super::AGENT_CONFIGURATION_REVISIONS.write();
    revisions.retain(|id, _| current.nodes.contains_key(id));
    let revision = revisions.entry(id).or_default();
    *revision = revision.wrapping_add(1);
}

fn apply_status(node: &mut AgentNode, new_status: AgentStatus) {
    // Keep `interrupted` through the post-interrupt idle tick; clear on resume.
    if new_status == AgentStatus::Executing {
        node.interrupted = false;
    }
    // Mirror Saturn's atomic clear: leaving errored drops the banner too.
    if new_status != AgentStatus::Errored {
        node.error_message = None;
    }
    // A terminated turn never sends its compaction terminal event.
    if new_status == AgentStatus::Terminated {
        node.clear_compaction();
    }
    node.status = new_status;
}

pub(super) fn handle_status_changed(ctx: SseSignals, id: String, status: String) {
    let SseSignals {
        mut graph,
        mut streaming,
        ..
    } = ctx;
    let new_status = match status.as_str() {
        "executing" => AgentStatus::Executing,
        "reconnecting" => AgentStatus::Reconnecting,
        "idle" => AgentStatus::Idle,
        "errored" => AgentStatus::Errored,
        "terminated" => AgentStatus::Terminated,
        _ => AgentStatus::Idle,
    };
    // Leaving Executing means no more chunks arrive — drop stale preview.
    let leaves_executing = new_status != AgentStatus::Executing;

    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        let prev = node.status.label();
        apply_status(node, new_status.clone());
        crate::trace!(
            "[status] status_changed id={} {} -> {}",
            id,
            prev,
            new_status.label()
        );
    } else {
        crate::trace_warn!(
            "[status] status_changed id={} target=Missing -> {} (node not in graph)",
            id,
            new_status.label()
        );
    }
    drop(g);

    if leaves_executing {
        let mut st = streaming.write();
        st.streams.remove(&id);
        st.reasoning.remove(&id);
    }
}

pub(super) fn handle_agent_errored(ctx: SseSignals, id: String, error_message: String) {
    let SseSignals {
        mut graph,
        mut toasts,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        let prev = node.status.label();
        // Set both regardless of arrival order vs the paired status_changed{errored}.
        node.status = AgentStatus::Errored;
        node.error_message = Some(error_message);
        toasts.write().push_agent(
            ToastKind::Error,
            format!("{} encountered an error", node.title),
            id.clone(),
        );
        // Belt-and-braces: compaction always emits a terminal event, but a
        // dropped SSE frame would otherwise leave the ring lit for good.
        node.clear_compaction();
        crate::trace!("[status] errored id={} {} -> errored", id, prev);
    } else {
        crate::trace_warn!("[status] errored id={} (node not in graph)", id);
    }
}

/// Provider failures the executor retries never reach `agent.errored`, so
/// without a toast a retried 503 shows only as a blip through `reconnecting`.
pub(super) fn handle_provider_error(ctx: SseSignals, id: String, _detail: String, retrying: bool) {
    let SseSignals {
        graph, mut toasts, ..
    } = ctx;
    let title = graph
        .read()
        .nodes
        .get(&id)
        .map(|n| n.title.clone())
        .unwrap_or_else(|| "Agent".to_string());
    let msg = if retrying {
        format!("{title} encountered an error. Retrying…")
    } else {
        format!("{title} encountered an error")
    };
    toasts.write().push_agent(ToastKind::Error, msg, id);
}

pub(super) fn handle_compaction_started(
    ctx: SseSignals,
    agent_id: String,
    token_count: Option<u64>,
) {
    let SseSignals { mut graph, .. } = ctx;
    start_compacting(&mut graph.write(), &agent_id, token_count);
}

/// Light the compaction ring and keep the reported history size.
pub(super) fn start_compacting(graph: &mut GraphState, agent_id: &str, token_count: Option<u64>) {
    if let Some(node) = graph.nodes.get_mut(agent_id) {
        node.compacting = true;
        node.compaction_tokens = token_count;
    }
}

pub(super) fn handle_compaction_completed(ctx: SseSignals, agent_id: String, summary_len: usize) {
    let SseSignals {
        mut graph,
        mut history_stream,
        ..
    } = ctx;
    clear_compacting(&mut graph.write(), &agent_id);
    // Only a rewrite invalidates: the cached view can't hold stale rows when
    // nothing moved, and resetting it would collapse the reader's open tool
    // calls and scroll position for an attempt that changed nothing.
    if summary_len > 0 {
        history_stream.write().invalidate(&agent_id);
    }
}

/// Rows were deleted server-side — the cached view is unconditionally stale.
pub(super) fn handle_history_reverted(ctx: SseSignals, agent_id: String) {
    let SseSignals {
        mut history_stream, ..
    } = ctx;
    history_stream.write().rewind(&agent_id);
}

/// Clear every compaction ring. Compaction is one LLM call and only its
/// terminal event clears the ring, so a flag that outlived a disconnect is
/// stale — Saturn drops the stream on broadcast lag, which is how it sticks.
pub(super) fn clear_all_compacting(graph: &mut GraphState) {
    for node in graph.nodes.values_mut() {
        node.clear_compaction();
    }
}

/// Clear the compaction ring for one node; no-op when the node is gone.
pub(super) fn clear_compacting(graph: &mut GraphState, agent_id: &str) {
    if let Some(node) = graph.nodes.get_mut(agent_id) {
        node.clear_compaction();
    }
}

/// Compaction attempt ended without rewriting history — clear the ring only.
/// History is untouched, so no cache invalidation (unlike the completed path).
/// Mid-turn and post-turn failures don't halt, so the toast is the only sign
/// the agent is now running on a history nothing could shrink.
pub(super) fn handle_compaction_failed(ctx: SseSignals, agent_id: String, reason: Option<String>) {
    let SseSignals {
        mut graph,
        mut toasts,
        ..
    } = ctx;
    let title = {
        let mut g = graph.write();
        clear_compacting(&mut g, &agent_id);
        g.nodes.get(&agent_id).map(|n| n.title.clone())
    };
    if reason.is_some() {
        let who = title.as_deref().unwrap_or("Agent");
        toasts.write().push_agent(
            ToastKind::Error,
            format!("{who} encountered a compaction error"),
            agent_id,
        );
    }
}

pub(super) fn handle_agent_interrupted(ctx: SseSignals, id: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.interrupted = true;
    }
}

pub(super) fn handle_agent_stopped(ctx: SseSignals, id: String, was_executing: bool) {
    // Saturn doesn't flip status here (post-turn cleanup handles Executing→Idle).
    // Badge shows only if a turn was in flight; no-op stops surface nothing here.
    if !was_executing {
        return;
    }
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.interrupted = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{NodePositions, Position};

    #[test]
    fn reconnect_clears_every_stale_compaction_ring() {
        // The terminal event is the only thing that clears a ring, and Saturn
        // drops the stream on broadcast lag — so a reconnect must assume the
        // frame was lost or the indicator stays lit until a page reload.
        let mut graph = GraphState::default();
        for id in ["a", "b"] {
            let mut node = AgentNode::new(id.to_string(), id.to_string(), None, None, None);
            node.compacting = true;
            graph.nodes.insert(id.to_string(), node);
        }

        clear_all_compacting(&mut graph);

        assert!(graph.nodes.values().all(|n| !n.compacting));
    }

    #[test]
    fn seed_respects_existing_position() {
        // A user-placed draft (or boot fallback) already has an entry: the
        // spawn seed must neither overwrite it nor report anything to broadcast.
        let mut np = NodePositions::default();
        np.insert("uuid-1".into(), Position::at(50.0, 60.0));
        assert_eq!(
            seed_spawn_position(&mut np, "uuid-1", 1.0, 2.0, false, true),
            None
        );
        assert_eq!(np.xy("uuid-1"), Some((50.0, 60.0)));
    }

    #[test]
    fn seed_inserts_and_reports_fresh_parented_spawn() {
        let mut np = NodePositions::default();
        let seeded = seed_spawn_position(&mut np, "uuid-1", 1.0, 2.0, false, true);
        assert_eq!(seeded, Some((1.0, 2.0)));
        assert_eq!(np.xy("uuid-1"), Some((1.0, 2.0)));
    }

    #[test]
    fn ephemeral_seed_inserts_but_never_broadcasts() {
        let mut np = NodePositions::default();
        assert_eq!(
            seed_spawn_position(&mut np, "fork-1", 1.0, 2.0, true, true),
            None
        );
        assert_eq!(np.xy("fork-1"), Some((1.0, 2.0)));
    }

    #[test]
    fn parentless_seed_inserts_but_never_broadcasts() {
        // Root/API-created agents are placed and broadcast by their creating
        // client; a hash seed from any other client would race that placement.
        let mut np = NodePositions::default();
        assert_eq!(
            seed_spawn_position(&mut np, "uuid-1", 1.0, 2.0, false, false),
            None
        );
        assert_eq!(np.xy("uuid-1"), Some((1.0, 2.0)));
    }

    #[test]
    fn seed_anchors_at_parent() {
        let mut np = NodePositions::default();
        np.insert("parent".into(), Position::at(100.0, 200.0));
        let (x, y) = spawn_seed_xy(&np, "child", Some("parent"), None);
        let dist = ((x - 100.0).powi(2) + (y - 200.0).powi(2)).sqrt();
        assert!((30.0..70.0).contains(&dist), "offset out of range: {dist}");
    }

    #[test]
    fn seed_anchors_at_centroid_without_parent() {
        let mut np = NodePositions::default();
        np.insert("a".into(), Position::at(0.0, 0.0));
        np.insert("b".into(), Position::at(200.0, 0.0));
        let (x, y) = spawn_seed_xy(&np, "orphan", None, None);
        let dist = ((x - 100.0).powi(2) + y.powi(2)).sqrt();
        assert!((30.0..70.0).contains(&dist), "offset out of range: {dist}");
    }

    #[test]
    fn ephemeral_seed_anchors_at_orbit_target() {
        let mut np = NodePositions::default();
        np.insert("target".into(), Position::at(7.0, 8.0));
        let xy = spawn_seed_xy(&np, "fork", None, Some("target".into()));
        assert_eq!(xy, (7.0, 8.0));
    }

    #[test]
    fn seed_broadcast_requires_authoritative_layout() {
        // Pre-Welcome the parent sits on a boot ring fallback — persisting a
        // seed derived from it would put fallback coords on the wire.
        assert!(!should_broadcast_spawn_seed(false, false));
        assert!(should_broadcast_spawn_seed(true, false));
    }

    #[test]
    fn seed_broadcast_suppressed_with_remote_peer() {
        // Every client sees the same SSE spawn; with a peer connected each
        // would broadcast a seed off its own drifted parent position.
        assert!(!should_broadcast_spawn_seed(true, true));
    }

    #[test]
    fn draft_rebroadcast_suppressed_with_remote_peer() {
        // A same-titled draft on a peer's client must not clobber the owner's
        // persisted placement; alone, the echo backup still fires.
        assert!(should_rebroadcast_draft_placement(false));
        assert!(!should_rebroadcast_draft_placement(true));
    }

    #[test]
    fn own_welcome_cursor_is_not_a_peer() {
        assert!(!has_remote_peer(Some("me"), ["me"].into_iter()));
        assert!(!has_remote_peer(Some("me"), [].into_iter()));
        assert!(has_remote_peer(Some("me"), ["me", "other"].into_iter()));
        // Pre-Welcome (no own id yet) any cursor counts as a peer.
        assert!(has_remote_peer(None, ["other"].into_iter()));
    }

    #[test]
    fn manual_delete_removes_immediately_everything_else_lingers() {
        // "forced" is the only manual path (POST /terminate); every automatic
        // reason — expiry, terminate-on-callback, future ones — greys out first.
        assert_eq!(removal_policy(Some("forced")), TerminatedRemoval::Immediate);
        assert_eq!(removal_policy(Some("expired")), TerminatedRemoval::Delayed);
        assert_eq!(
            removal_policy(Some("ephemeral_completed")),
            TerminatedRemoval::Delayed
        );
        assert_eq!(
            removal_policy(Some("some_future_reason")),
            TerminatedRemoval::Delayed
        );
        assert_eq!(removal_policy(None), TerminatedRemoval::Delayed);
    }

    #[test]
    fn sweep_removes_only_past_the_deadline() {
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.status = AgentStatus::Terminated;
        node.removal_deadline = Some(1_000.0);
        assert_eq!(
            sweep_action(Some(&node), false, 1_000.0),
            SweepAction::Remove
        );
        assert_eq!(
            sweep_action(Some(&node), false, 5_000.0),
            SweepAction::Remove
        );
    }

    #[test]
    fn future_deadline_defers_instead_of_stopping() {
        // Re-arm and backwards clock steps both land here; stopping would
        // strand the grey node forever (nothing refetches /graph mid-session).
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.status = AgentStatus::Terminated;
        node.removal_deadline = Some(2_000.0);
        assert_eq!(
            sweep_action(Some(&node), false, 1_000.0),
            SweepAction::Defer
        );
    }

    #[test]
    fn restored_node_stops_the_sweep() {
        // Restore flips status + clears the deadline — a stale timer must end.
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.status = AgentStatus::Idle;
        node.removal_deadline = None;
        assert_eq!(
            sweep_action(Some(&node), false, f64::MAX),
            SweepAction::Done
        );
        // A bare status flip can leave a stale deadline — status alone disarms.
        node.removal_deadline = Some(1.0);
        assert_eq!(
            sweep_action(Some(&node), false, f64::MAX),
            SweepAction::Done
        );
    }

    #[test]
    fn sweep_tolerates_an_already_removed_node() {
        assert_eq!(sweep_action(None, false, f64::MAX), SweepAction::Done);
    }

    #[test]
    fn due_sweep_defers_while_the_node_is_selected() {
        // The user re-selected the greyed node to read it — don't yank it
        // mid-read; retry until deselected.
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.status = AgentStatus::Terminated;
        node.removal_deadline = Some(1_000.0);
        assert_eq!(sweep_action(Some(&node), true, 2_000.0), SweepAction::Defer);
        assert_eq!(
            sweep_action(Some(&node), false, 2_000.0),
            SweepAction::Remove
        );
    }

    #[test]
    fn disarmed_sweep_finishes_even_while_selected() {
        // Restore during a deferred sweep must end the retry loop, not park it.
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.status = AgentStatus::Idle;
        assert_eq!(sweep_action(Some(&node), true, f64::MAX), SweepAction::Done);
        assert_eq!(sweep_action(None, true, f64::MAX), SweepAction::Done);
    }

    #[test]
    fn terminated_without_deadline_is_never_swept() {
        // A grey node from a pre-linger session (or a dropped event) stays put.
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.status = AgentStatus::Terminated;
        assert_eq!(
            sweep_action(Some(&node), false, f64::MAX),
            SweepAction::Done
        );
    }

    #[test]
    fn lineage_heal_relinks_parent_and_spawn_edge() {
        let mut g = GraphState::default();
        g.nodes.insert(
            "p".into(),
            AgentNode::new("p".into(), "P".into(), None, None, None),
        );
        g.nodes.insert(
            "a".into(),
            AgentNode::new("a".into(), "A".into(), None, None, None),
        );

        assert!(heal_restored_lineage(&mut g, "a", Some("p".into())));
        assert_eq!(g.nodes["a"].parent_id.as_deref(), Some("p"));
        assert!(g.edges[&("p".to_string(), "a".to_string())].is_spawn);
    }

    #[test]
    fn lineage_heal_without_canvas_parent_sets_only_parent_id() {
        // Parent itself may be terminated/swept — record lineage, no edge.
        let mut g = GraphState::default();
        g.nodes.insert(
            "a".into(),
            AgentNode::new("a".into(), "A".into(), None, None, None),
        );
        assert!(!heal_restored_lineage(&mut g, "a", Some("gone".into())));
        assert_eq!(g.nodes["a"].parent_id.as_deref(), Some("gone"));
        assert!(g.edges.is_empty());
    }

    #[test]
    fn lineage_heal_noops_on_roots_and_missing_nodes() {
        let mut g = GraphState::default();
        g.nodes.insert(
            "a".into(),
            AgentNode::new("a".into(), "A".into(), None, None, None),
        );
        assert!(!heal_restored_lineage(&mut g, "a", None));
        // Node deleted again before the fetch returned.
        assert!(!heal_restored_lineage(&mut g, "ghost", Some("a".into())));
        assert!(g.edges.is_empty());
    }

    #[test]
    fn lineage_heal_readopts_live_children() {
        // Removing a parent pruned its downward edges too; restore must
        // re-adopt still-live children, not only re-link upward.
        let mut g = GraphState::default();
        g.nodes.insert(
            "p".into(),
            AgentNode::new("p".into(), "P".into(), None, None, None),
        );
        g.nodes.insert(
            "c".into(),
            AgentNode::new("c".into(), "C".into(), None, Some("p".into()), None),
        );
        g.nodes.insert(
            "f".into(),
            AgentNode::new(
                "f".into(),
                "F".into(),
                None,
                Some("p".into()),
                Some("t".into()),
            ),
        );

        assert!(heal_restored_lineage(&mut g, "p", None));
        assert!(g.edges[&("p".to_string(), "c".to_string())].is_spawn);
        // Forks orbit — they never get spawn edges.
        assert!(!g.edges.contains_key(&("p".to_string(), "f".to_string())));
    }

    #[test]
    fn clear_compacting_clears_the_ring_and_tolerates_a_missing_node() {
        // The amber ring has no other exit: compaction's terminal event is
        // what turns it off, so failing to clear leaves it lit until reload.
        let mut graph = GraphState::default();
        graph.nodes.insert(
            "a1".to_string(),
            AgentNode::new("a1".into(), "A".into(), None, None, None),
        );
        graph.nodes.get_mut("a1").unwrap().compacting = true;

        clear_compacting(&mut graph, "a1");
        assert!(!graph.nodes["a1"].compacting);

        clear_compacting(&mut graph, "gone");
    }

    #[test]
    fn compaction_token_count_lives_only_while_compacting() {
        let mut graph = GraphState::default();
        for id in ["a1", "a2"] {
            graph.nodes.insert(
                id.to_string(),
                AgentNode::new(id.into(), "A".into(), None, None, None),
            );
        }

        start_compacting(&mut graph, "a1", Some(143_263));
        assert!(graph.nodes["a1"].compacting);
        assert_eq!(graph.nodes["a1"].compaction_tokens, Some(143_263));
        clear_compacting(&mut graph, "a1");
        assert_eq!(graph.nodes["a1"].compaction_tokens, None);

        start_compacting(&mut graph, "a2", Some(9));
        clear_all_compacting(&mut graph);
        assert_eq!(graph.nodes["a2"].compaction_tokens, None);

        start_compacting(&mut graph, "gone", Some(1));
        assert!(!graph.nodes.contains_key("gone"));
        assert_eq!(graph.nodes.len(), 2);
    }

    #[test]
    fn terminated_status_clears_a_lit_compaction() {
        let mut node = AgentNode::new("a".into(), "A".into(), None, None, None);
        node.compacting = true;
        node.compaction_tokens = Some(5);
        apply_status(&mut node, AgentStatus::Idle);
        assert!(node.compacting);
        apply_status(&mut node, AgentStatus::Terminated);
        assert!(!node.compacting);
        assert_eq!(node.compaction_tokens, None);
    }
}
