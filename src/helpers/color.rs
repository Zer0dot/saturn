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
        MessageType::UserPriority => "#f97316",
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
        AgentStatus::Terminated => "#4b5563",
    }
}

/// Fill color for a node based on status.
pub fn node_fill(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "#1e293b",
        AgentStatus::Executing => "#1e3a5f",
        AgentStatus::Terminated => "#1f2937",
    }
}

/// Stroke color for a node based on status.
pub fn node_stroke(status: &AgentStatus) -> &'static str {
    match status {
        AgentStatus::Idle => "#475569",
        AgentStatus::Executing => "#3b82f6",
        AgentStatus::Terminated => "#374151",
    }
}
