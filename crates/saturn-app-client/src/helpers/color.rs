use crate::models::{AgentStatus, MessageType};

/// Generate a deterministic HSL color from a workstream ID.
/// Uses a hash to pick a hue, fixed saturation and lightness for dark-theme readability.
pub fn workstream_color(workstream_id: &str) -> String {
    let hash = workstream_id
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    let hue = hash % 360;
    format!("hsl({hue}, 70%, 60%)")
}

/// Color for a message type particle/badge. Saturn palette is amber-dominant
/// — Standard messages stream as amber dots along edges (the visual baseline),
/// with the warm family (amber/gold/hot/cream) carrying most semantic
/// distinctions. Sky + good are the only cool outliers, used for the
/// request/response semantic pair where a meaningful break aids legibility.
pub fn message_type_color(msg_type: &MessageType) -> &'static str {
    match msg_type {
        MessageType::Standard => "#e89a3c",         // amber — workhorse
        MessageType::Priority => "#d4a857",         // gold — denser warm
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
        AgentStatus::Idle => "#ede4c8",       // cream
        AgentStatus::Executing => "#e89a3c",  // amber
        AgentStatus::Errored => "#ff9a3c",    // hot
        AgentStatus::Terminated => "#7c8699", // mute
    }
}

/// Stroke color for a node. Saturn removes per-node strokes — workstream
/// identity is carried by the background hulls, not by stroking each node.
/// Kept as a function (returning "none") so callers can stay structurally
/// the same; the workstream-color stroke override in `NodeCircle` is gone.
pub fn node_stroke(_status: &AgentStatus) -> &'static str {
    "none"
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
    let hash = user_id
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    USER_PALETTE[(hash as usize) % USER_PALETTE.len()]
}
