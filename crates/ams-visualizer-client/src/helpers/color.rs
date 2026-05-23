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

/// Color for a message type particle/badge.
pub fn message_type_color(msg_type: &MessageType) -> &'static str {
    match msg_type {
        MessageType::Standard => "#0d9488",
        MessageType::Priority => "#f97316",
        MessageType::CallbackRequest => "#3b82f6",
        MessageType::CallbackResponse => "#22c55e",
        MessageType::CallbackFailed => "#ef4444",
        MessageType::WorkstreamInvite => "#a78bfa",
        MessageType::System => "#475569",
    }
}

/// Status color for a node.
pub fn status_color(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "#64748b",
        AgentStatus::Executing => "#3b82f6",
        AgentStatus::Errored => "#ef4444",
        AgentStatus::Terminated => "#4b5563",
    }
}

/// Fill color for a node based on status.
pub fn node_fill(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "#1e293b",
        AgentStatus::Executing => "#1e3a5f",
        AgentStatus::Errored => "#3a1212",
        AgentStatus::Terminated => "#1f2937",
    }
}

/// Stroke color for a node based on status.
pub fn node_stroke(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "#475569",
        AgentStatus::Executing => "#3b82f6",
        AgentStatus::Errored => "#dc2626",
        AgentStatus::Terminated => "#374151",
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
    let hash = user_id
        .bytes()
        .fold(0u32, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u32));
    USER_PALETTE[(hash as usize) % USER_PALETTE.len()]
}
