use dioxus::prelude::*;

use crate::helpers::color::{node_fill, workstream_color};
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
                crate::net::ws::send_message(
                    &ws_socket,
                    &crate::net::ws::ClientMessage::PositionUpdate {
                        node_id: id.clone(),
                        x,
                        y,
                        pinned,
                    },
                );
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
                crate::net::ws::send_message(
                    &ws_socket,
                    &crate::net::ws::ClientMessage::PositionUpdate {
                        node_id: id,
                        x,
                        y,
                        pinned: false,
                    },
                );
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
                .insert(id, crate::models::Position::at(x, y));
        }
    }
    sim.write().running = true;
}

pub(super) fn handle_agent_terminated(ctx: SseSignals, id: String) {
    let SseSignals {
        mut graph,
        mut positions,
        mut particles,
        mut sim,
        mut workstreams,
        mut ui,
        mut asked_edges,
        mut streaming,
        mut drafts,
        ..
    } = ctx;

    // Drop in-flight streaming preview: no `stream_end` follows termination,
    // so a mid-stream terminate would leave a stale pulsing bubble in chat.
    {
        let mut st = streaming.write();
        st.streams.remove(&id);
        st.reasoning.remove(&id);
    }

    // Snapshot color BEFORE mutating status (dust matches the ring just seen);
    // missing position (spawn/terminate race) removes the node, skips only the burst.
    let ephemeral_data: Option<(Option<(f64, f64)>, String)> = {
        let g = graph.read();
        match g.nodes.get(&id) {
            Some(node) if node.is_ephemeral() => {
                let color = node
                    .workstream
                    .as_deref()
                    .map(workstream_color)
                    .unwrap_or_else(|| node_fill(&node.status).to_string());
                let pos = positions.read().xy(&id);
                Some((pos, color))
            }
            _ => None,
        }
    };

    if let Some((pos, color)) = ephemeral_data {
        // Ephemeral fork: remove the node (no dead dot); orbit step's
        // `sync_agent_ids` drops the stale id next tick.
        crate::trace!(
            "[status] terminate id={} path=ephemeral pos={:?} (remove node)",
            id,
            pos
        );
        graph.write().nodes.remove(&id);
        positions.write().positions.remove(&id);
        // Node is gone for good (no restore for ephemerals) — drop its drafts.
        let files = drafts.write().remove_agent(&id);
        crate::helpers::dom::revoke_object_urls(&files);

        if let Some((bx, by)) = pos {
            let dust = generate_dust(BURST_PARTICLE_COUNT);
            let mut pw = particles.write();
            let key = pw.next_key();
            pw.bursts.push(BurstSpawn {
                key,
                x: bx,
                y: by,
                color,
                spawn_at: js_sys::Date::now(),
                dust,
            });
            let burst_count = pw.bursts.len();
            drop(pw);
            crate::trace!(
                "[status] burst spawned id={} key={} at=({:.1},{:.1}) bursts_queue={}",
                id,
                key,
                bx,
                by,
                burst_count
            );

            // Keep the rAF awake so the expiry sweep runs after the burst.
            sim.write().running = true;
        } else {
            crate::trace_warn!(
                "[status] burst SKIPPED id={} — no position recorded (fork removed without poof)",
                id
            );
        }
    } else {
        // Persistent agent: stays on canvas rendered as terminated.
        let ws_to_cleanup = {
            let mut g = graph.write();
            let prev_status = g.nodes.get(&id).map(|n| n.status.label()).unwrap_or("?");
            let node_present = g.nodes.contains_key(&id);
            crate::trace!(
                "[status] terminate id={} path=persistent prev={} node_present={} -> Terminated",
                id,
                prev_status,
                node_present
            );
            g.nodes.get_mut(&id).and_then(|node| {
                let ws = node.workstream.take();
                node.status = AgentStatus::Terminated;
                ws
            })
        };
        if let Some(ws_id) = ws_to_cleanup {
            let mut ws = workstreams.write();
            if let Some(info) = ws.workstreams.get_mut(&ws_id) {
                info.agent_count = info.agent_count.saturating_sub(1);
                if info.agent_count == 0 {
                    ws.workstreams.remove(&ws_id);
                }
            }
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
        // Keep `interrupted` through the post-interrupt idle tick; clear on resume.
        if new_status == AgentStatus::Executing {
            node.interrupted = false;
        }
        // Mirror Saturn's atomic clear: leaving errored drops the banner too.
        if new_status != AgentStatus::Errored {
            node.error_message = None;
        }
        node.status = new_status.clone();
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
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        let prev = node.status.label();
        // Set both regardless of arrival order vs the paired status_changed{errored}.
        node.status = AgentStatus::Errored;
        node.error_message = Some(error_message);
        // Belt-and-braces: compaction always emits a terminal event, but a
        // dropped SSE frame would otherwise leave the ring lit for good.
        node.compacting = false;
        crate::trace!("[status] errored id={} {} -> errored", id, prev);
    } else {
        crate::trace_warn!("[status] errored id={} (node not in graph)", id);
    }
}

/// Provider failures the executor retries never reach `agent.errored`, so
/// without a toast a retried 503 shows only as a blip through `reconnecting`.
pub(super) fn handle_provider_error(ctx: SseSignals, id: String, detail: String, retrying: bool) {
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
        format!("{title}: provider error — {detail}. Retrying.")
    } else {
        format!("{title}: provider error — {detail}. Turn ended.")
    };
    toasts.write().push(ToastKind::Error, msg);
}

pub(super) fn handle_compaction_started(ctx: SseSignals, agent_id: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&agent_id) {
        node.compacting = true;
    }
}

pub(super) fn handle_compaction_completed(ctx: SseSignals, agent_id: String, summary_len: usize) {
    let SseSignals {
        mut graph,
        mut history_stream,
        ..
    } = ctx;
    {
        let mut g = graph.write();
        if let Some(node) = g.nodes.get_mut(&agent_id) {
            node.compacting = false;
        }
    }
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
    history_stream.write().invalidate(&agent_id);
}

/// Clear every compaction ring. Compaction is one LLM call and only its
/// terminal event clears the ring, so a flag that outlived a disconnect is
/// stale — Saturn drops the stream on broadcast lag, which is how it sticks.
pub(super) fn clear_all_compacting(graph: &mut GraphState) {
    for node in graph.nodes.values_mut() {
        node.compacting = false;
    }
}

/// Clear the compaction ring for one node; no-op when the node is gone.
pub(super) fn clear_compacting(graph: &mut GraphState, agent_id: &str) {
    if let Some(node) = graph.nodes.get_mut(agent_id) {
        node.compacting = false;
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
    if let Some(reason) = reason {
        let who = title.unwrap_or(agent_id);
        toasts.write().push(
            ToastKind::Error,
            format!("Compaction failed for {who}: {reason}"),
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
}
