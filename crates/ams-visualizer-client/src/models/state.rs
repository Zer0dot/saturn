use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{AgentNode, Camera, Edge, EffectNode, HistoryEntry, InboxMessage, WorkstreamInfo};

pub type EdgeKey = (String, String);

#[derive(Debug, Clone, PartialEq)]
pub struct Connection {
    pub id: String,
    pub from_node: String,
    pub from_port: &'static str,
    pub to_node: String,
    pub to_port: &'static str,
}

#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct GraphState {
    pub nodes: HashMap<String, AgentNode>,
    pub edges: HashMap<EdgeKey, Edge>,
    pub connections: Vec<Connection>,
    pub effects: HashMap<String, EffectNode>,
}


impl GraphState {
    pub fn agent_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn message_count(&self) -> u32 {
        self.edges.values().map(|e| e.message_count).sum()
    }

    pub fn find_edge_mut(&mut self, from: &str, to: &str) -> Option<&mut Edge> {
        self.edges.get_mut(&(from.to_string(), to.to_string()))
    }

    pub fn ensure_edge(&mut self, from: String, to: String) -> &mut Edge {
        self.edges.entry((from.clone(), to.clone())).or_insert_with(|| Edge::new(from, to))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub selected_node: Option<String>,
    pub pinned_cards: HashSet<String>,
    pub card_z_indices: HashMap<String, u32>,
    pub card_positions: HashMap<String, (f64, f64)>,
    pub card_sizes: HashMap<String, (f64, f64)>,
    pub card_tabs: HashMap<String, String>,
    pub next_z_index: u32,
    pub camera: Camera,
    pub dev_panel_open: bool,
    pub dragging_node: Option<String>,
    pub pinned_node: Option<String>,
    pub panning: bool,
    pub last_mouse_x: f64,
    pub last_mouse_y: f64,
    pub mouse_down_x: f64,
    pub mouse_down_y: f64,

    // Sidebar + node creation
    pub sidebar_open: bool,
    pub creating_node: Option<&'static str>,
    pub next_node_number: u32,

    // Connection drawing
    pub connecting_from: Option<(String, &'static str)>,

    // Files panel
    pub files_panel_open: bool,

    // Questions inbox panel
    pub questions_panel_open: bool,

    // Ctrl+E agent launcher
    pub agent_launcher_open: bool,

    // Right sidebar panel
    pub agent_panel_open: bool,
    pub agent_panel_width: Option<f64>,
    /// Zoom factor applied to the right agent panel (chat/config/inbox).
    /// 1.0 = default, 0.7..=1.6 is the dev-panel slider range.
    pub agent_panel_font_scale: f64,
    /// Set by the Files panel (or other sources) to request a scroll-to-entry in
    /// the specified agent's history view. (agent_id, created_at).
    /// Cleared by HistoryView after it scrolls.
    pub scroll_target: Option<(String, f64)>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            selected_node: None,
            pinned_cards: HashSet::new(),
            card_z_indices: HashMap::new(),
            card_positions: HashMap::new(),
            card_sizes: HashMap::new(),
            next_z_index: 1,
            // Start with camera centered so (0,0) world is in the middle of a typical viewport
            camera: Camera { x: 500.0, y: 350.0, zoom: 1.0 },
            dev_panel_open: false,
            dragging_node: None,
            pinned_node: None,
            panning: false,
            last_mouse_x: 0.0,
            last_mouse_y: 0.0,
            mouse_down_x: 0.0,
            mouse_down_y: 0.0,
            sidebar_open: true,
            creating_node: None,
            next_node_number: 1,
            connecting_from: None,
            card_tabs: HashMap::new(),
            files_panel_open: false,
            questions_panel_open: false,
            agent_launcher_open: false,
            agent_panel_open: true,
            agent_panel_width: None,
            agent_panel_font_scale: 1.0,
            scroll_target: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SimParams {
    pub repulsion_strength: f64,
    pub spring_stiffness: f64,
    pub spring_rest_length: f64,
    pub damping: f64,
    pub equilibrium_threshold: f64,
    pub workstream_attraction: f64,

    pub max_velocity: f64,
    pub node_mass: f64,
    pub pinned_mass: f64,
    pub history_batch_size: u32,

    /// Seconds over which a message edge linearly fades from full opacity
    /// down to `edge_min_opacity`. Live edges (spawn, unprocessed inbox,
    /// pending callbacks) ignore this and stay fully opaque.
    pub edge_fade_duration_secs: f64,
    /// Floor opacity for fully-faded historical edges. At 0.0, old edges
    /// disappear entirely (legacy TTL behavior). At > 0.0, the topology is
    /// always discoverable even for long-idle connections.
    pub edge_min_opacity: f64,
}

impl Default for SimParams {
    fn default() -> Self {
        Self {
            repulsion_strength: 500.0,
            spring_stiffness: 0.05,
            spring_rest_length: 200.0,
            damping: 0.5,
            equilibrium_threshold: 0.05,
            workstream_attraction: 0.03,

            max_velocity: 5.0,
            node_mass: 1.0,
            pinned_mass: 50.0,
            history_batch_size: 200,

            edge_fade_duration_secs: 15.0 * 60.0,
            edge_min_opacity: 0.2,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct SimState {
    pub running: bool,
    pub params: SimParams,
}


#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct ConnectionState {
    pub sse_connected: bool,
    pub last_event_at: Option<f64>,
    pub reconnect_attempts: u32,
    pub reconnecting: bool,
}


#[derive(Debug, Clone, PartialEq)]
#[derive(Default)]
pub struct WorkstreamState {
    pub workstreams: HashMap<String, WorkstreamInfo>,
}


impl WorkstreamState {
    pub fn count(&self) -> usize {
        self.workstreams.len()
    }
}

/// History buffer high watermark: drain when exceeded.
pub const HISTORY_BUFFER_HIGH: usize = 100;
/// History buffer low watermark: drain down to this many.
pub const HISTORY_BUFFER_LOW: usize = 50;
/// Inbox buffer high watermark: drain when exceeded.
pub const INBOX_BUFFER_HIGH: usize = 200;
/// Inbox buffer low watermark: drain down to this many.
pub const INBOX_BUFFER_LOW: usize = 100;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryStreamState {
    pub buffer: Vec<(String, HistoryEntry)>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamingState {
    pub streams: HashMap<String, String>, // agent_id → accumulated text
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct InboxStreamState {
    pub new_messages: Vec<(String, InboxMessage)>,
    pub processed_ids: Vec<(String, String)>,
}

/// A pending `ask_user` callback from an agent that needs a user response.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingQuestion {
    pub agent_id: String,
    pub agent_title: String,
    pub callback_id: String,
    pub question: String,
    pub options: Vec<String>,
    pub target_user: Option<String>,
    pub created_at: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskUserState {
    pub pending: Vec<PendingQuestion>,
}

/// Optimistic send feedback — messages the user has sent but SSE hasn't echoed yet.
/// Rendered as "Sending..." bubbles at the bottom of chat. Cleared when the
/// matching SSE `message.sent` entry arrives in the drain effect.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PendingSendsState {
    /// (agent_id, payload_text)
    pub messages: Vec<(String, String)>,
}

/// A file reference observed in some agent's history. Used by the global
/// Files panel to aggregate attachments across agents without re-scanning
/// history every render.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRef {
    pub filename: String,
    pub mime_type: String,
    pub agent_id: String,
    /// History entry timestamp (seconds since epoch, matches `HistoryEntry.created_at`).
    pub created_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FilesState {
    pub files: Vec<FileRef>,
}

impl FilesState {
    /// Insert a file reference if it's not already present. Dedup key is
    /// (filename, agent_id, created_at rounded to nearest second).
    pub fn insert_unique(&mut self, file: FileRef) {
        let ts_key = file.created_at as i64;
        let exists = self.files.iter().any(|f| {
            f.filename == file.filename
                && f.agent_id == file.agent_id
                && (f.created_at as i64) == ts_key
        });
        if !exists {
            self.files.push(file);
        }
    }
}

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
}

#[derive(Debug, Clone, PartialEq)]
pub enum ToastKind {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub message: String,
    pub created_at: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToastState {
    pub toasts: Vec<Toast>,
    next_id: u64,
}

impl ToastState {
    pub fn push(&mut self, kind: ToastKind, message: impl Into<String>) {
        self.next_id += 1;
        self.toasts.push(Toast {
            id: self.next_id,
            kind,
            message: message.into(),
            created_at: js_sys::Date::now(),
        });
    }

    pub fn remove(&mut self, id: u64) {
        self.toasts.retain(|t| t.id != id);
    }
}

/// GitHub OAuth connection state. Sourced from AMS via `GET /auth/github/status`
/// and updated live through `github.connected` / `github.disconnected` SSE events.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GithubAuthState {
    /// Before bootstrap fetch has resolved.
    #[default]
    Unknown,
    /// Server has no OAuth credentials — Connect/Disconnect won't work.
    NotConfigured,
    /// Server is configured but no account is currently linked.
    Disconnected,
    Connected {
        login: String,
        name: Option<String>,
        scopes: String,
        connected_by: Option<GithubConnectedBy>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct GithubConnectedBy {
    pub id: String,
    pub display_name: String,
}
