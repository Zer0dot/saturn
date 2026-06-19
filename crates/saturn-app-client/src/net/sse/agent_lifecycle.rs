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
) {
    let SseSignals {
        mut graph,
        mut positions,
        mut sim,
        mut ui,
        ..
    } = ctx;
    let mut g = graph.write();

    let local_match = g
        .nodes
        .iter()
        .find(|(k, n)| k.starts_with("local-") && n.title == title)
        .map(|(k, _)| k.clone());

    if let Some(local_id) = local_match {
        if let Some(mut existing) = g.nodes.remove(&local_id) {
            existing.id = id.clone();
            g.nodes.insert(id.clone(), existing);
        }
        drop(g);
        {
            let mut pos_w = positions.write();
            if let Some(pos) = pos_w.positions.remove(&local_id) {
                pos_w.positions.insert(id.clone(), pos);
            }
        }
        let mut ui_w = ui.write();
        if ui_w.selected_node.as_deref() == Some(&local_id) {
            ui_w.selected_node = Some(id.clone());
        }
        if let Some(card) = ui_w.cards.remove(&local_id) {
            ui_w.cards.insert(id.clone(), card);
        }
    } else {
        let node = AgentNode::new(
            id.clone(),
            title,
            role,
            parent_id.clone(),
            ephemeral_parent_id,
        );

        let hash = id
            .bytes()
            .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
        let angle = (hash % 360) as f64 * std::f64::consts::PI / 180.0;
        let offset = 30.0 + (hash % 40) as f64;

        let pos_r = positions.read();
        let (base_x, base_y) = if let Some(ref pid) = parent_id {
            pos_r.xy(pid).unwrap_or((0.0, 0.0))
        } else {
            let pos_count = pos_r.positions.len() as f64;
            if pos_count > 0.0 {
                let cx = pos_r.positions.values().map(|p| p.x).sum::<f64>() / pos_count;
                let cy = pos_r.positions.values().map(|p| p.y).sum::<f64>() / pos_count;
                (cx, cy)
            } else {
                (0.0, 0.0)
            }
        };
        drop(pos_r);

        let spawn_x = base_x + angle.cos() * offset;
        let spawn_y = base_y + angle.sin() * offset;

        // Ephemerals: skip spawn edge entirely (their parent_id mirrors the
        // *target's* parent, not the asker — drawing a spawn line would be
        // misleading). The orbit relationship + asked-edge convey the actual
        // semantic. For initial placement, anchor at the target so the orbit
        // step's next frame lands the fork in the right ring.
        let is_ephemeral = node.ephemeral_parent_id.is_some();
        let (init_x, init_y) = if let Some(ref eph_pid) = node.ephemeral_parent_id {
            positions.read().xy(eph_pid).unwrap_or((spawn_x, spawn_y))
        } else {
            (spawn_x, spawn_y)
        };
        if !is_ephemeral {
            if let Some(ref pid) = parent_id {
                // Mark it a spawn edge so it renders immediately. Without the
                // flag `should_render()`/`opacity()` keep a traffic-free edge
                // invisible until a reload rebuilds the graph from `/graph`
                // (where `bootstrap` sets it) — the force sim, which ignores the
                // flag, still applies the spring, so the line is felt but unseen.
                g.ensure_edge(pid.clone(), id.clone()).is_spawn = true;
            }
        }
        let inserted = !g.nodes.contains_key(&id);
        g.nodes.entry(id.clone()).or_insert(node);
        drop(g);
        if inserted {
            positions
                .write()
                .insert(id, crate::models::Position::at(init_x, init_y));
        }
    }
    sim.write().running = true;
}

/// A terminated persistent agent came back to life via `POST
/// /agents/{id}/restore`. Idempotent + position-preserving:
/// - Node still present (a lingering "DEAD" render from an in-session
///   terminate, or one the restoring client placed optimistically): just flip
///   it back to idle. Leave its position alone so the user's placement — or its
///   pre-death spot — survives.
/// - Node absent (it terminated before this session, or another client did the
///   restore): add it fresh at a deterministic fallback position. The restoring
///   client overwrites that with the click position right after this runs, so
///   placement still wins on the client that initiated the restore.
pub(super) fn handle_agent_restored(
    ctx: SseSignals,
    id: String,
    title: String,
    role: Option<String>,
) {
    let SseSignals {
        mut graph,
        mut positions,
        mut sim,
        ..
    } = ctx;

    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.status = AgentStatus::Idle;
        node.error_message = None;
        node.interrupted = false;
        drop(g);
    } else {
        let mut node = AgentNode::new(id.clone(), title, role, None, None);
        node.status = AgentStatus::Idle;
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
        ..
    } = ctx;

    // Defensive cleanup: drop any in-flight streaming preview for this
    // agent. Termination is a clean cut — there will be no `stream_end`
    // event to flush this naturally. Without this, an agent that
    // terminates mid-stream leaves a pulsing "streaming" bubble in chat
    // until the next session.
    {
        let mut st = streaming.write();
        st.streams.remove(&id);
        st.reasoning.remove(&id);
    }

    // Detect ephemeral + snapshot color BEFORE mutating status. The dust
    // matches the orbit ring the user just saw: workstream color if any,
    // else the pre-terminated status stroke. Position is captured separately
    // — if it's missing (race between spawn and terminate), we still remove
    // the node but skip the burst rather than leaking a phantom node.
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
        // Ephemeral fork: dissolve, then remove the node so there isn't a
        // static dead dot left behind. `sync_agent_ids` in the orbit step
        // drops the stale id from `ephemeral_ids` on the next tick.
        crate::trace!(
            "[status] terminate id={} path=ephemeral pos={:?} (remove node)",
            id,
            pos
        );
        graph.write().nodes.remove(&id);
        positions.write().positions.remove(&id);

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

            // Keep the rAF awake so the expiry sweep runs once the burst
            // ends. The wake condition already covers
            // `!particles.is_empty()`; this is belt-and-suspenders against
            // any edge case where the rAF was already deep-idle.
            sim.write().running = true;
        } else {
            crate::trace_warn!(
                "[status] burst SKIPPED id={} — no position recorded (fork removed without poof)",
                id
            );
        }
    } else {
        // Persistent agent: existing behavior. Stay on canvas at the
        // terminated rendering so users can see who died.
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

    // Clean asked-edge entries pointing to/from this agent. Normally the edge
    // is removed when its callback resolves, but if SSE delivers
    // `agent.terminated` ahead of the matching `callback.fulfilled` /
    // `callback.failed` (e.g. cascade termination), the entry would leak.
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
        "idle" => AgentStatus::Idle,
        "errored" => AgentStatus::Errored,
        "terminated" => AgentStatus::Terminated,
        _ => AgentStatus::Idle,
    };
    // Drop any in-flight streaming preview when the agent leaves Executing.
    // Same reason as the matching cleanup in `handle_agent_terminated`: a
    // status transition off Executing means no further chunks will arrive
    // for the current stream, so any lingering preview is stale.
    let leaves_executing = new_status != AgentStatus::Executing;

    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        let prev = node.status.label();
        // Keep `interrupted` set across the post-interruption idle tick so the
        // indicator stays visible until the agent resumes work.
        if new_status == AgentStatus::Executing {
            node.interrupted = false;
        }
        // Mirror Saturn's atomic clear: leaving errored (typically via /retry
        // → status_changed{idle}) drops the banner alongside the status flip.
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
        // Both fields set here — the paired `agent.status_changed{errored}`
        // event is idempotent on status. Setting both keeps us correct under
        // either arrival order.
        node.status = AgentStatus::Errored;
        node.error_message = Some(error_message);
        crate::trace!("[status] errored id={} {} -> errored", id, prev);
    } else {
        crate::trace_warn!("[status] errored id={} (node not in graph)", id);
    }
}

pub(super) fn handle_compaction_started(ctx: SseSignals, agent_id: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&agent_id) {
        node.compacting = true;
    }
}

pub(super) fn handle_compaction_completed(ctx: SseSignals, agent_id: String) {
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
    // Saturn rewrote this agent's history (N entries → 1 summary row); invalidate
    // our cached view so the SSE buffer doesn't merge stale pre-compaction
    // entries back in.
    history_stream.write().invalidate(&agent_id);
}

pub(super) fn handle_agent_interrupted(ctx: SseSignals, id: String) {
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.interrupted = true;
    }
}

pub(super) fn handle_agent_stopped(ctx: SseSignals, id: String, was_executing: bool) {
    // Saturn does NOT flip status here — the executor's post-turn cleanup handles
    // Executing→Idle when the interrupted turn unwinds. We mirror the existing
    // interrupted badge if a turn was actually in flight; otherwise (no-op stop
    // on an idle agent) there's nothing to surface from the SSE side. The
    // button's onclick handles toast feedback for the operator who pressed it.
    if !was_executing {
        return;
    }
    let SseSignals { mut graph, .. } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&id) {
        node.interrupted = true;
    }
}
