use std::collections::HashMap;

/// A remote user's cursor and focus state, received via viz-server WebSocket.
#[derive(Debug, Clone)]
pub struct RemoteCursor {
    pub user_id: String,
    pub display_name: String,
    pub color: String,
    pub world_x: f64,
    pub world_y: f64,
    pub focused_agent: Option<String>,
    pub last_update: f64,
}

/// Info about a remote user currently typing in an agent's chatbox.
#[derive(Debug, Clone)]
pub struct TypingInfo {
    pub display_name: String,
    pub color: String,
    pub expires_at: f64,
}

/// Multiplayer presence state from the viz-server WebSocket.
#[derive(Debug, Clone, Default)]
pub struct PresenceState {
    pub cursors: HashMap<String, RemoteCursor>,
    pub connected: bool,
    /// agent_id → user_id → typing info (with expiry timestamp).
    pub typing: HashMap<String, HashMap<String, TypingInfo>>,
    /// Our own user id, learned from the WS `Welcome`. Used to drop the
    /// server's rebroadcast of our own `PositionUpdate` (the self-echo),
    /// which arrives stale and would fight sim-advanced positions.
    pub local_user_id: Option<String>,
}
