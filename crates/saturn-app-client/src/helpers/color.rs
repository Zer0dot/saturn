use crate::models::{AgentNode, AgentStatus, MessageType, Urgency};

/// CSS filter marking an inherited (lineage/fork-mirrored) avatar: a light
/// orange cast, distinct at node size without hiding the picture.
pub const INHERITED_AVATAR_TINT: &str = "sepia(0.55) saturate(1.6) hue-rotate(-18deg)";

/// Removal-burst dust color: the node's workstream hue, else its status fill
/// — the ring the user just saw.
pub fn burst_color(node: &AgentNode) -> String {
    node.workstream
        .as_deref()
        .map(workstream_color)
        .unwrap_or_else(|| node_fill(&node.status).to_string())
}

/// Generate a deterministic HSL color from a workstream ID.
/// Uses a hash to pick a hue, fixed saturation and lightness for dark-theme readability.
pub fn workstream_color(workstream_id: &str) -> String {
    format!("hsl({}, 70%, 60%)", id_hash(workstream_id) % 360)
}

/// Color for a message particle/badge; urgency wins (gold), then warm-toned
/// by type, sky/good breaking out for the callback request/response pair.
pub fn message_color(msg_type: &MessageType, urgency: Urgency) -> &'static str {
    if urgency.is_priority() {
        return "#d4a857"; // gold — denser warm
    }
    match msg_type {
        MessageType::Standard => "#e89a3c",         // amber — workhorse
        MessageType::CallbackRequest => "#7a92b0",  // sky — info request
        MessageType::CallbackResponse => "#5ec27a", // good — answer arrived
        MessageType::CallbackFailed => "#ff9a3c",   // hot — urgent warm
        MessageType::WorkstreamInvite => "#ede4c8", // cream — quiet ceremonial
        MessageType::System => "#7c8699",           // mute — filtered upstream
    }
}

/// Fill color for a node based on status. Saturn nodes are filled dots,
/// no stroke; identity reads from the fill alone.
pub fn node_fill(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "#ede4c8",         // cream
        AgentStatus::Executing => "#e89a3c",    // amber
        AgentStatus::Reconnecting => "#d4a857", // gold
        AgentStatus::Errored => "#ff9a3c",      // hot
        AgentStatus::Terminated => "#7c8699",   // mute
    }
}

/// 10 dark-theme-friendly accent colors for human sender identification.
const USER_PALETTE: [&str; 10] = [
    "#3b82f6", // blue
    "#22c55e", // green
    "#f97316", // orange
    "#a78bfa", // violet
    "#ec4899", // pink
    "#14b8a6", // teal
    "#eab308", // yellow
    "#ef4444", // red
    "#6366f1", // indigo
    "#06b6d4", // cyan
];

/// Deterministic accent color for a human user, derived from their id hash.
pub fn user_color(user_id: &str) -> &'static str {
    USER_PALETTE[(id_hash(user_id) as usize) % USER_PALETTE.len()]
}

/// Deterministic hash behind id-derived colors and seed positions.
pub fn id_hash(id: &str) -> u32 {
    id.bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Golden values: the client's hash must match the sse/graph copies.
    #[test]
    fn id_colors_are_stable() {
        assert_eq!(workstream_color("ws-auth"), "hsl(193, 70%, 60%)");
        assert_eq!(workstream_color("ws-deploy"), "hsl(120, 70%, 60%)");
        assert_eq!(user_color("u1"), "#eab308");
        assert_eq!(user_color("alice"), "#3b82f6");
    }
}
