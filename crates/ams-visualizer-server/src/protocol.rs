use serde::{Deserialize, Serialize};

/// Messages sent by the client over WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Cursor { x: f64, y: f64 },
    Focus { agent_id: Option<String> },
    Typing { agent_id: String },
    PositionUpdate { node_id: String, x: f64, y: f64 },
}

/// Messages sent by the server over WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome {
        user_id: String,
        positions: Vec<Position>,
        users: Vec<ConnectedUser>,
    },
    UserJoined {
        user_id: String,
    },
    UserLeft {
        user_id: String,
    },
    Cursor {
        user_id: String,
        x: f64,
        y: f64,
    },
    Focus {
        user_id: String,
        agent_id: Option<String>,
    },
    Typing {
        user_id: String,
        agent_id: String,
    },
    PositionUpdate {
        user_id: String,
        node_id: String,
        x: f64,
        y: f64,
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
    pub user_id: String,
}
