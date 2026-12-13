use dioxus::prelude::*;

use crate::models::*;

use super::SseSignals;

#[allow(clippy::too_many_arguments)]
pub(super) fn handle_message_sent(
    ctx: SseSignals,
    id: String,
    sender: MessageSender,
    to: String,
    msg_type: String,
    urgency: Urgency,
    payload: String,
    created_at: i64,
    attachments: Vec<String>,
) {
    let SseSignals {
        mut graph,
        positions,
        mut sim,
        mut particles,
        mut inbox_stream,
        ..
    } = ctx;
    let inbox_msg = InboxMessage {
        id: id.clone(),
        // Preserve the authenticated sender namespace; a user ID is not an
        // agent ID and presentation ownership must not guess from labels.
        sender: Some(inbox_sender(&sender)),
        from_agent: sender.id.clone(),
        msg_type: MessageType::parse(&msg_type),
        urgency,
        payload,
        processed: false,
        created_at,
        attachments,
        callback_id: None,
    };
    let mut stream = inbox_stream.write();
    stream.push_new(to.clone(), inbox_msg);
    stream.invalidate_agent(&to);
    drop(stream);

    let is_synthetic = sender.kind == "system" || sender.kind == "user";

    let parsed_type = crate::models::MessageType::parse(&msg_type);
    let color = crate::helpers::color::message_color(&parsed_type, urgency).to_string();

    let mut g = graph.write();
    if is_synthetic {
        // Users/system have no graph node — skip edge + particle, bump inbox.
        if let Some(target) = g.nodes.get_mut(&to) {
            target.inbox_count += 1;
        }
        return;
    }
    let from_id = sender.id.unwrap_or_default();
    // Skip edge if either side is an ephemeral fork (would outlive its ~1s life).
    let from_is_ephemeral = g.nodes.get(&from_id).is_some_and(|n| n.is_ephemeral());
    let to_is_ephemeral = g.nodes.get(&to).is_some_and(|n| n.is_ephemeral());
    if !from_is_ephemeral && !to_is_ephemeral {
        let edge = g.ensure_edge(from_id.clone(), to.clone());
        edge.message_count += 1;
        edge.last_message_at = Some(js_sys::Date::now() / 1000.0);
    }
    if let Some(target) = g.nodes.get_mut(&to) {
        target.inbox_count += 1;
    }
    drop(g);

    // Skip particles while tab hidden (avoids a refocus flurry); state's already updated.
    let tab_hidden = web_sys::window()
        .and_then(|w| w.document())
        .map(|d| d.hidden())
        .unwrap_or(false);
    if !tab_hidden && !particles.peek().disabled {
        // Anchor particles to an ephemeral fork's parent — the fork's position
        // vanishes mid-flight on dissolve (~1s). Purely visual; routing unchanged.
        let (particle_from, particle_to) = {
            let g = graph.read();
            let from_via_parent = g
                .nodes
                .get(&from_id)
                .and_then(|n| n.ephemeral_parent_id.clone())
                .unwrap_or_else(|| from_id.clone());
            let to_via_parent = g
                .nodes
                .get(&to)
                .and_then(|n| n.ephemeral_parent_id.clone())
                .unwrap_or_else(|| to.clone());
            (from_via_parent, to_via_parent)
        };
        let endpoints = {
            let pos = positions.read();
            match (pos.xy(&particle_from), pos.xy(&particle_to)) {
                (Some(from_xy), Some(to_xy)) => Some((from_xy, to_xy)),
                _ => None,
            }
        };
        if let Some(((fx, fy), _)) = endpoints {
            let mut pw = particles.write();
            let key = pw.next_key();
            pw.particles.push(ActiveParticle {
                key,
                from_id: particle_from,
                to_id: particle_to,
                from_x: fx,
                from_y: fy,
                color,
                spawn_at: js_sys::Date::now(),
            });
            let len = pw.particles.len();
            if len > crate::models::PARTICLE_CAP_HIGH {
                pw.particles.drain(..len - crate::models::PARTICLE_CAP_LOW);
            }
            drop(pw);
        }
    }

    sim.write().running = true;
}

pub(super) fn handle_message_processed(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut graph,
        mut inbox_stream,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&agent_id) {
        node.inbox_count = node.inbox_count.saturating_sub(1);
    }
    drop(g);

    let mut stream = inbox_stream.write();
    stream.push_processed(agent_id.clone(), id);
    stream.invalidate_agent(&agent_id);
}

/// Inbox row removed before processing; mirrors `handle_message_processed`
/// but pushes to `removed_ids` so the drain effect drops the row entirely.
pub(super) fn handle_message_deleted(ctx: SseSignals, id: String, agent_id: String) {
    let SseSignals {
        mut graph,
        mut inbox_stream,
        ..
    } = ctx;
    let mut g = graph.write();
    if let Some(node) = g.nodes.get_mut(&agent_id) {
        node.inbox_count = node.inbox_count.saturating_sub(1);
    }
    drop(g);

    let mut stream = inbox_stream.write();
    stream.push_removed(agent_id.clone(), id);
    stream.invalidate_agent(&agent_id);
}

fn inbox_sender(sender: &MessageSender) -> InboxMessageSender {
    InboxMessageSender {
        kind: sender.kind.clone(),
        id: sender.id.clone(),
    }
}

#[cfg(test)]
mod typed_sender_tests {
    use super::*;
    #[test]
    fn inbox_sender_preserves_wire_namespace_and_optional_id() {
        for (kind, id) in [
            ("user", Some("same-id")),
            ("agent", Some("same-id")),
            ("system", None),
        ] {
            let sender = inbox_sender(&MessageSender {
                kind: kind.into(),
                id: id.map(str::to_string),
            });
            assert_eq!(sender.kind, kind);
            assert_eq!(sender.id.as_deref(), id);
        }
    }
}
