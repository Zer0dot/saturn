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

        // Ephemerals get no spawn edge (parent_id mirrors the target's parent,
        // not the asker); anchor placement at the target so orbit lands the fork right.
        let is_ephemeral = node.ephemeral_parent_id.is_some();
        let (init_x, init_y) = if let Some(ref eph_pid) = node.ephemeral_parent_id {
            positions.read().xy(eph_pid).unwrap_or((spawn_x, spawn_y))
        } else {
            (spawn_x, spawn_y)
        };
        if !is_ephemeral {
            if let Some(ref pid) = parent_id {
                // Mark spawn edge so it renders immediately — without the flag a
                // traffic-free edge stays invisible while the sim still springs it.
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

/// Agent restored via `POST /agents/{id}/restore`. Idempotent + position-
/// preserving: node present → flip idle, keep position; absent → add at a
/// fallback position (restoring client overwrites with the click position).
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
    if g.nodes.contains_key(&id) {
        g.restore_node(&id);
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
    // History was rewritten (N entries → 1 summary); invalidate the cached view
    // so stale pre-compaction entries don't merge back in.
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
