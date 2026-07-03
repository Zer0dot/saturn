use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Messages sent by the client over WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Cursor {
        x: f64,
        y: f64,
    },
    Focus {
        agent_id: Option<String>,
    },
    Typing {
        agent_id: String,
    },
    PositionUpdate {
        node_id: String,
        x: f64,
        y: f64,
        // Sender's pinned state, mirrored by receivers so the sim doesn't
        // fight live-drag; serde default keeps legacy clients unpinned.
        #[serde(default)]
        pinned: bool,
    },
}

/// Server → client messages. `user_id` is `Arc<str>` so fan-out clones a
/// pointer, not a String; serde serializes it identically to `String`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome {
        user_id: Arc<str>,
        positions: Vec<Position>,
        users: Vec<ConnectedUser>,
    },
    UserJoined {
        user_id: Arc<str>,
    },
    UserLeft {
        user_id: Arc<str>,
    },
    Cursor {
        user_id: Arc<str>,
        x: f64,
        y: f64,
    },
    Focus {
        user_id: Arc<str>,
        agent_id: Option<String>,
    },
    Typing {
        user_id: Arc<str>,
        agent_id: String,
    },
    PositionUpdate {
        user_id: Arc<str>,
        node_id: String,
        x: f64,
        y: f64,
        #[serde(default)]
        pinned: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Position {
    pub node_id: String,
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectedUser {
    pub user_id: Arc<str>,
}
