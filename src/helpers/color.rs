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
pub fn message_type_color(msg_type: &str) -> &'static str {
    match msg_type {
        "standard" => "#e2e8f0",
        "user_priority" => "#f97316",
        "callback_request" => "#3b82f6",
        "callback_response" => "#22c55e",
        "callback_failed" => "#ef4444",
        "workstream_invite" => "#a78bfa",
        _ => "#e2e8f0",
    }
}

/// Status color for a node.
pub fn status_color(status: &str) -> &'static str {
    match status {
        "idle" => "#64748b",
        "executing" => "#3b82f6",
        "terminated" => "#4b5563",
        _ => "#64748b",
    }
}

/// Fill color for a node based on status.
pub fn node_fill(status: &str) -> &'static str {
    match status {
        "idle" => "#1e293b",
        "executing" => "#1e3a5f",
        "terminated" => "#1f2937",
        _ => "#1e293b",
    }
}

/// Stroke color for a node based on status.
pub fn node_stroke(status: &str) -> &'static str {
    match status {
        "idle" => "#475569",
        "executing" => "#3b82f6",
        "terminated" => "#374151",
        _ => "#475569",
    }
}
