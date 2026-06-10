use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{AgentNode, Camera, Edge, HistoryEntry, InboxMessage, WorkstreamInfo};

pub type EdgeKey = (String, String);

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GraphState {
    pub nodes: HashMap<String, AgentNode>,
    pub edges: HashMap<EdgeKey, Edge>,
}

impl GraphState {
    pub fn agent_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn find_edge_mut(&mut self, from: &str, to: &str) -> Option<&mut Edge> {
        self.edges.get_mut(&(from.to_string(), to.to_string()))
    }

    pub fn ensure_edge(&mut self, from: String, to: String) -> &mut Edge {
        self.edges
            .entry((from, to))
            .or_insert_with_key(|(f, t)| Edge::new(f.clone(), t.clone()))
    }
}

/// Pointer tracking split out from `UiState` so that 60Hz mousemove writes
/// during drag/pan don't invalidate subscribers of the larger UI signal
/// (AgentPanel, HistoryView, etc.). Read by canvas (delta math) and graph
/// layer (ghost-preview + connection-drag position). Writes happen in the
/// Canvas mouse handlers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PointerState {
    pub last_mouse_x: f64,
    pub last_mouse_y: f64,
}

/// Per-agent persistent UI state for the docked agent panel. Carries the
/// active tab and a transient "just saved" marker used to flash the config
/// Save button on a local draft's first save — the marker survives the
/// local-N → UUID card migration that unmounts and re-seeds ConfigView, so
/// the reused panel can still show "Saved!" once.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CardState {
    pub tab: Option<String>,
    /// Set true when `perform_save` re-keys a local draft to its server UUID,
    /// keyed by the new UUID. The re-seeded ConfigView consumes it once to
    /// show "Saved!", then clears it so re-opening the agent later doesn't
    /// re-flash. `bool` (not a timestamp) because the auto-clear timer owns
    /// the revert, not a wall-clock comparison.
    pub just_saved: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub selected_node: Option<String>,
    pub cards: HashMap<String, CardState>,
    pub camera: Camera,
    pub dev_panel_open: bool,
    pub dragging_node: Option<String>,
    pub pinned_node: Option<String>,
    pub panning: bool,
    pub mouse_down_x: f64,
    pub mouse_down_y: f64,

    // Sidebar + node creation
    pub sidebar_open: bool,
    pub creating_node: Option<&'static str>,
    pub next_node_number: u32,

    // Files panel
    pub files_panel_open: bool,

    // Questions inbox panel
    pub questions_panel_open: bool,

    // Ctrl+E agent launcher
    pub agent_launcher_open: bool,

    // Right sidebar panel
    pub agent_panel_open: bool,
    pub agent_panel_width: Option<f64>,
    /// Agent id whose card-header name editor should open in edit mode +
    /// focus on the next render. Set when a draft is placed (canvas drop) so
    /// it lands on Chat with the cursor in the name; `CardHeader` consumes it
    /// once and clears it. User-placed agents only — SSE spawns don't focus.
    pub focus_name_edit: Option<String>,
    /// Agent id whose chat composer should grab focus on the next render. Set
    /// when a draft is named + saved (header editor → Enter) so the just-enabled
    /// composer is focused and the user can type immediately; `MessageInput`
    /// consumes it once and clears it.
    pub focus_composer: Option<String>,
    /// Zoom factor applied to the right agent panel (chat/config/inbox).
    /// 1.0 = default, 0.7..=1.6 is the dev-panel slider range.
    pub agent_panel_font_scale: f64,
    /// Set by the Files panel (or other sources) to request a scroll-to-entry in
    /// the specified agent's history view. (agent_id, created_at).
    /// Cleared by HistoryView after it scrolls.
    pub scroll_target: Option<(String, f64)>,

    /// Position snapshot captured at the start of a local drag. Used after
    /// drag-end to diff every node's current position against this snapshot
    /// and broadcast `PositionUpdate` for tethered neighbors the force sim
    /// pushed while the user was dragging. `None` outside of an active drag.
    pub drag_snapshot: Option<HashMap<String, (f64, f64)>>,
    /// True between drag-end and the first sim-settle (or the 3s safety
    /// timeout) — whichever fires first runs the diff-and-broadcast.
    pub pending_settle_broadcast: bool,
    /// Generation counter for in-flight camera animations. `Some(id)` while a
    /// `helpers::camera_anim::animate_camera_to` task is running; the task
    /// re-reads this each rAF and bails if the value no longer matches its
    /// own id. Any direct camera write must clear this to `None` to cancel
    /// the animation cleanly (otherwise the next animation tick would
    /// overwrite the new value).
    pub camera_anim_id: Option<u64>,

    /// Master toggle for the per-character typewriter rendering of the LLM
    /// streaming preview bubble. When false, falls back to snap-on-chunk.
    pub typewriter_enabled: bool,
    /// Target chars-per-second for the typewriter loop while the stream is
    /// still live (i.e. `agent.stream_chunk` events are arriving).
    pub typewriter_rate_cps: f64,
    /// Multiplier applied to `typewriter_rate_cps` after `agent.stream_end`
    /// fires but the visible cursor hasn't caught up to the target yet.
    /// Drains the backlog quickly so the bubble settles before the
    /// finalized history entry arrives.
    pub typewriter_drain_multiplier: f64,

    /// Toolbar gear icon + the spawn-gate (CreateButton with no provider keys
    /// set) both flip this. Lifted out of Toolbar's local `use_signal` so
    /// CreateButton can open the modal without a separate provider-router.
    pub settings_modal_open: bool,

    /// Parallax tracker for the viewport-anchored chart backdrop (ring band +
    /// starfield). Mirrors `camera.{x,y}` for pan operations but is **not
    /// updated by zoom-around-cursor** — so the rings/stars don't shift when
    /// the user zooms. Programmatic camera moves (fit-to-viewport, agent
    /// launcher, animate_camera_to) sync this to the new camera position so
    /// "pan to L" and "snap to L via F" give the same parallax offset.
    /// Default matches initial camera so the backdrop is in position before
    /// auto-fit fires.
    pub parallax_pan: (f64, f64),
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            selected_node: None,
            cards: HashMap::new(),
            // Start with camera centered so (0,0) world is in the middle of a typical viewport
            camera: Camera {
                x: 500.0,
                y: 350.0,
                zoom: 1.0,
            },
            dev_panel_open: false,
            dragging_node: None,
            pinned_node: None,
            panning: false,
            mouse_down_x: 0.0,
            mouse_down_y: 0.0,
            sidebar_open: true,
            creating_node: None,
            next_node_number: 1,
            files_panel_open: false,
            questions_panel_open: false,
            agent_launcher_open: false,
            agent_panel_open: true,
            agent_panel_width: None,
            focus_name_edit: None,
            focus_composer: None,
            agent_panel_font_scale: 1.0,
            scroll_target: None,
            drag_snapshot: None,
            pending_settle_broadcast: false,
            camera_anim_id: None,
            typewriter_enabled: true,
            typewriter_rate_cps: 90.0,
            typewriter_drain_multiplier: 3.0,
            settings_modal_open: false,
            parallax_pan: (500.0, 350.0),
        }
    }
}

impl UiState {
    pub fn card_mut(&mut self, id: &str) -> &mut CardState {
        self.cards.entry(id.to_string()).or_default()
    }

    pub fn card_tab(&self, id: &str) -> Option<String> {
        self.cards.get(id).and_then(|c| c.tab.clone())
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

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SimState {
    pub running: bool,
    pub params: SimParams,
    /// Persistent agents participating in the force sim. Cached across ticks
    /// so the 60Hz rAF loop doesn't reallocate from `nodes.keys()` every
    /// frame. Excludes ephemeral forks (those go in `ephemeral_ids` and are
    /// positioned by the orbit step, not the force model).
    pub agent_ids: Vec<String>,
    /// Ephemeral forks. Excluded from force sim; positioned by
    /// `sim::update_orbits` at fixed radius around their `ephemeral_parent_id`.
    pub ephemeral_ids: Vec<String>,
    /// Monotonically-advancing orbit angle (radians). Incremented once per
    /// frame by `update_orbits`; each fork's render angle adds a per-slot
    /// offset on top.
    pub orbit_angle: f64,
}

impl SimState {
    /// Refresh `agent_ids` + `ephemeral_ids` to match `nodes`. Cheap path
    /// (same membership): no allocation. Otherwise rebuilds both caches.
    /// Ephemerals are recognized by `ephemeral_parent_id.is_some()`.
    pub fn sync_agent_ids(&mut self, nodes: &HashMap<String, super::AgentNode>) {
        // Cheap-path check: total membership unchanged AND each cached id
        // still has the same ephemeral classification.
        let total = self.agent_ids.len() + self.ephemeral_ids.len();
        let total_in_sync = total == nodes.len()
            && self.agent_ids.iter().all(|id| {
                nodes
                    .get(id)
                    .is_some_and(|n| n.ephemeral_parent_id.is_none())
            })
            && self.ephemeral_ids.iter().all(|id| {
                nodes
                    .get(id)
                    .is_some_and(|n| n.ephemeral_parent_id.is_some())
            });
        if total_in_sync {
            return;
        }
        self.agent_ids.clear();
        self.ephemeral_ids.clear();
        for (id, node) in nodes {
            if node.ephemeral_parent_id.is_some() {
                self.ephemeral_ids.push(id.clone());
            } else {
                self.agent_ids.push(id.clone());
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConnectionState {
    pub sse_connected: bool,
    pub last_event_at: Option<f64>,
    pub reconnect_attempts: u32,
    pub reconnecting: bool,
}

/// Saturn dispatcher pause state. Sourced from `GET /dispatcher/status` on SSE
/// connect and reconciled live by `dispatcher.paused` / `dispatcher.resumed`
/// events. Pause is in-memory-only Saturn-side, so we re-fetch on every SSE
/// reconnect — paused state can flip during our disconnect window.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DispatcherState {
    pub paused: bool,
    /// Unix seconds. `None` when not paused. Used by the paused banner to
    /// render a live "paused 4m 12s ago" counter.
    pub paused_since: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct WorkstreamState {
    pub workstreams: HashMap<String, WorkstreamInfo>,
}

/// Per-agent history buffer high watermark: drain when exceeded.
pub const HISTORY_BUFFER_HIGH: usize = 200;
/// Per-agent history buffer low watermark: drain down to this many.
pub const HISTORY_BUFFER_LOW: usize = 100;
/// Inbox buffer high watermark: drain when exceeded.
pub const INBOX_BUFFER_HIGH: usize = 200;
/// Inbox buffer low watermark: drain down to this many.
pub const INBOX_BUFFER_LOW: usize = 100;

/// Per-agent SSE history buffer. Partitioned so a chatty agent can't evict
/// entries belonging to an agent whose chat panel is currently closed — on
/// re-open, the `HistoryView` drains its own bucket alongside the REST refetch
/// (see the backfill pass in `card/history.rs`).
///
/// `invalidations` is a monotonic counter per agent bumped whenever Saturn
/// structurally rewrites that agent's history (compaction today; generalizes
/// to any future "history_replaced" event). `HistoryView` watches its own
/// agent's counter and triggers a fresh REST refetch when it advances.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryStreamState {
    pub buffers: HashMap<String, Vec<HistoryEntry>>,
    pub invalidations: HashMap<String, u64>,
}

impl HistoryStreamState {
    /// Push an entry into the target agent's bucket, applying the per-agent cap.
    pub fn push(&mut self, agent_id: String, entry: HistoryEntry) {
        let bucket = self.buffers.entry(agent_id).or_default();
        bucket.push(entry);
        if bucket.len() > HISTORY_BUFFER_HIGH {
            let excess = bucket.len() - HISTORY_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    /// Remove and return all queued entries for an agent. Returns an empty Vec
    /// when the bucket is missing or empty.
    pub fn take(&mut self, agent_id: &str) -> Vec<HistoryEntry> {
        self.buffers
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Non-destructive peek — used to check whether a drain is worth scheduling.
    pub fn has_pending(&self, agent_id: &str) -> bool {
        self.buffers.get(agent_id).is_some_and(|v| !v.is_empty())
    }

    /// Mark an agent's cached history as stale. Clears any queued SSE entries
    /// (they'd be pre-rewrite and pollute the fresh REST view) and bumps the
    /// invalidation counter so any mounted `HistoryView` re-fetches.
    pub fn invalidate(&mut self, agent_id: &str) {
        self.buffers.remove(agent_id);
        let counter = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *counter += 1;
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct StreamingState {
    pub streams: HashMap<String, String>, // agent_id → accumulated answer text
    pub reasoning: HashMap<String, String>, // agent_id → accumulated live reasoning
}

/// Per-agent SSE inbox buffer. Mirrors `HistoryStreamState`: per-agent
/// partitioning isolates chatty agents from quiet ones, and an
/// `invalidations` counter lets `AgentPanel` subscribe only to its own
/// agent's bumps instead of the global buffer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InboxStreamState {
    pub new_messages: HashMap<String, Vec<InboxMessage>>,
    pub processed_ids: HashMap<String, Vec<String>>,
    pub removed_ids: HashMap<String, Vec<String>>,
    pub invalidations: HashMap<String, u64>,
}

impl InboxStreamState {
    pub fn push_new(&mut self, agent_id: String, msg: InboxMessage) {
        let bucket = self.new_messages.entry(agent_id).or_default();
        bucket.push(msg);
        if bucket.len() > INBOX_BUFFER_HIGH {
            let excess = bucket.len() - INBOX_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    pub fn push_processed(&mut self, agent_id: String, id: String) {
        let bucket = self.processed_ids.entry(agent_id).or_default();
        bucket.push(id);
        if bucket.len() > INBOX_BUFFER_HIGH {
            let excess = bucket.len() - INBOX_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    pub fn push_removed(&mut self, agent_id: String, id: String) {
        let bucket = self.removed_ids.entry(agent_id).or_default();
        bucket.push(id);
        if bucket.len() > INBOX_BUFFER_HIGH {
            let excess = bucket.len() - INBOX_BUFFER_LOW;
            bucket.drain(..excess);
        }
    }

    pub fn take_new(&mut self, agent_id: &str) -> Vec<InboxMessage> {
        self.new_messages
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub fn take_processed(&mut self, agent_id: &str) -> Vec<String> {
        self.processed_ids
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub fn take_removed(&mut self, agent_id: &str) -> Vec<String> {
        self.removed_ids
            .get_mut(agent_id)
            .map(std::mem::take)
            .unwrap_or_default()
    }

    pub fn invalidate_agent(&mut self, agent_id: &str) {
        let n = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *n += 1;
    }
}

/// In-flight `ask_agent` relationships. Drives the dotted asker→target edge
/// rendered while a fork is answering. Populated on `agent.ask_agent` SSE,
/// removed on the matching `callback.fulfilled` / `callback.failed`.
///
/// Only carries the *agent*-as-asker case. `user.ask_agent` events skip this
/// state — there's no user node to anchor the edge to.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedEdgesState {
    /// `callback_id` → `(asker_id, target_id)`.
    pub by_callback: HashMap<String, AskedEdge>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AskedEdge {
    pub asker_id: String,
    pub target_id: String,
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
    /// Server-side intent hint. `None` for plain `ask_user`. Non-null values
    /// ending in `_credential` (e.g. `integration_credential`, `mcp_credential`,
    /// `watcher_credential`) request a masked-input + lock affordance.
    pub purpose: Option<String>,
    pub created_at: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskUserState {
    pub pending: Vec<PendingQuestion>,
    /// Callback ids the user pushed to "answer later" in the in-chat takeover.
    /// Session-scoped (no server concept): a deferred question stays out of the
    /// auto-takeover until a new question arrives or the user reopens it via the
    /// pending banner. Cleared when the question resolves or fails.
    pub deferred: HashSet<String>,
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
    /// (filename, agent_id) — filenames are content-addressed SHA prefixes
    /// (`docs/api/http.md`), so the same `(filename, agent_id)` is always the
    /// same physical file. If an existing entry has a later `created_at`
    /// (e.g. the user upload was scanned after a `read_upload` tool response),
    /// keep the smallest one so the panel reflects the original share time.
    pub fn insert_unique(&mut self, file: FileRef) {
        if let Some(existing) = self
            .files
            .iter_mut()
            .find(|f| f.filename == file.filename && f.agent_id == file.agent_id)
        {
            if file.created_at < existing.created_at {
                existing.created_at = file.created_at;
            }
            return;
        }
        self.files.push(file);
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

/// Per-agent cache of integration summaries plus a detail cache populated
/// lazily when the user opens an Edit modal. SSE-driven invalidation works
/// like `HistoryStreamState.invalidations`: bumping a counter triggers a
/// refetch in the consuming component.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IntegrationsState {
    pub summaries: HashMap<String, Vec<super::IntegrationSummary>>,
    pub details: HashMap<String, super::Integration>,
    /// Bumped on `integration.created/.updated/.deleted` events for the agent.
    /// IntegrationsView watches this and re-fetches the summary list.
    pub invalidations: HashMap<String, u64>,
}

impl IntegrationsState {
    pub fn invalidate_agent(&mut self, agent_id: &str) {
        let n = self.invalidations.entry(agent_id.to_string()).or_insert(0);
        *n += 1;
    }

    pub fn put_summaries(&mut self, agent_id: String, list: Vec<super::IntegrationSummary>) {
        self.summaries.insert(agent_id, list);
    }

    pub fn put_detail(&mut self, integration: super::Integration) {
        self.details.insert(integration.id.clone(), integration);
    }

    pub fn forget(&mut self, int_id: &str) {
        self.details.remove(int_id);
        for list in self.summaries.values_mut() {
            list.retain(|s| s.id != int_id);
        }
    }
}

/// Full-screen image viewer state. `Some(url)` shows the lightbox; `None` hides
/// it. Triggered by clicking a chat-bubble image; cleared by backdrop click or
/// Esc.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LightboxState {
    pub url: Option<String>,
}

/// Per-target history of questions asked of an agent. Seeded by a paginated
/// backfill from `GET /agents/{id}/asked-questions` when the Asked tab opens,
/// then kept live by `agent.ask_agent` / `user.ask_agent` SSE. Indexed by
/// target agent id so the "Asked" tab can subscribe to only its own slice via
/// the per-target invalidation counter (mirrors `InboxStreamState`'s pattern).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedQuestionsState {
    pub by_target: HashMap<String, Vec<AskedQuestion>>,
    pub invalidations: HashMap<String, u64>,
    pub pages: HashMap<String, AskedPage>,
}

impl AskedQuestionsState {
    /// Append a live (SSE-delivered) ask. No-op when an entry with the same
    /// `callback_id` is already present — it may have arrived via hydration,
    /// and callback ids are unique, so a second insert is always a duplicate.
    pub fn push(&mut self, target_id: String, q: AskedQuestion) {
        let entries = self.by_target.entry(target_id.clone()).or_default();
        if entries.iter().any(|e| e.callback_id == q.callback_id) {
            return;
        }
        entries.push(q);
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    /// Find an entry by callback id across all targets and update its status.
    /// Bumps the matching target's invalidation counter on hit.
    pub fn update_status(&mut self, callback_id: &str, status: AskedQuestionStatus) {
        for (target_id, entries) in self.by_target.iter_mut() {
            if let Some(entry) = entries.iter_mut().find(|e| e.callback_id == callback_id) {
                entry.status = status;
                *self.invalidations.entry(target_id.clone()).or_insert(0) += 1;
                return;
            }
        }
    }

    /// Merge a fetched page of asks for `target_id`. Upserts each row by
    /// `callback_id` (insert if absent; otherwise advance status but never
    /// regress a terminal status back to Pending — a live SSE entry can be
    /// fresher than the fetch snapshot). Advances the page cursor: `has_more`
    /// is true iff the server returned a full page. Bumps invalidation once.
    pub fn hydrate_page(
        &mut self,
        target_id: String,
        fetched: Vec<AskedQuestion>,
        requested: usize,
    ) {
        let returned = fetched.len();
        let entries = self.by_target.entry(target_id.clone()).or_default();
        Self::upsert_all(entries, fetched);
        let page = self.pages.entry(target_id.clone()).or_default();
        page.next_offset += returned;
        page.has_more = requested > 0 && returned == requested;
        page.initial_loaded = true;
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    /// Upsert a freshly-fetched page-0 batch WITHOUT advancing the page cursor.
    /// For a reconnect refresh: it picks up asks created (and statuses advanced)
    /// during the disconnect window while leaving scroll pagination intact.
    /// Known tradeoff: only the newest page is repaired — a disconnect window
    /// with more than one page of activity leaves deeper rows stale until a
    /// full reload re-hydrates from scratch.
    pub fn merge_refresh(&mut self, target_id: String, fetched: Vec<AskedQuestion>) {
        if fetched.is_empty() {
            return;
        }
        let entries = self.by_target.entry(target_id.clone()).or_default();
        Self::upsert_all(entries, fetched);
        *self.invalidations.entry(target_id).or_insert(0) += 1;
    }

    /// Insert-or-advance each fetched row by `callback_id`. Never regresses a
    /// terminal status back to Pending — a live SSE entry can be fresher than
    /// the fetch snapshot; every other transition takes the fetched status.
    fn upsert_all(entries: &mut Vec<AskedQuestion>, fetched: Vec<AskedQuestion>) {
        for q in fetched {
            match entries.iter_mut().find(|e| e.callback_id == q.callback_id) {
                Some(existing) => {
                    // Take the fetched status unless that would regress a
                    // terminal status back to Pending (live SSE got there first).
                    if !existing.status.is_terminal() || q.status.is_terminal() {
                        existing.status = q.status;
                    }
                }
                None => entries.push(q),
            }
        }
    }
}

/// Backfill page size for `GET /agents/{id}/asked-questions`. Shared by the
/// Asked tab's initial/scroll fetches and the SSE reconnect refresh.
pub const ASKED_PAGE_SIZE: usize = 50;

/// Pagination cursor for one target's Asked-tab backfill. Held in
/// `AskedQuestionsState` (not the view) so it survives the card's stale-hook
/// remount and tab re-entry doesn't re-page from zero.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AskedPage {
    pub next_offset: usize,
    pub has_more: bool,
    pub initial_loaded: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AskedQuestion {
    pub callback_id: String,
    pub asker: Asker,
    pub fork_id: String,
    pub question: String,
    pub options: Vec<String>,
    /// Seconds since epoch (matches `helpers::format::relative_time`).
    pub asked_at: f64,
    pub status: AskedQuestionStatus,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Asker {
    User(String),
    Agent(String),
    /// A scheduled ephemeral fork — no live SSE surfaces these, so they appear
    /// only via the asked-questions backfill.
    System,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AskedQuestionStatus {
    Pending,
    Resolved {
        response: String,
        options: Vec<String>,
        at: f64,
    },
    Failed {
        reason: String,
        at: f64,
    },
}

impl AskedQuestionStatus {
    /// Resolved/Failed are terminal; Pending isn't. Guards `hydrate_page`
    /// against regressing a status a live SSE event already advanced.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, AskedQuestionStatus::Pending)
    }
}

/// GitHub OAuth connection state. Sourced from Saturn via `GET /auth/github/status`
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
        connected_by: Option<super::UserRef>,
    },
}

#[cfg(test)]
mod asked_tests {
    use super::*;

    fn q(cb: &str, status: AskedQuestionStatus) -> AskedQuestion {
        AskedQuestion {
            callback_id: cb.to_string(),
            asker: Asker::Agent("a".to_string()),
            fork_id: "f".to_string(),
            question: "q".to_string(),
            options: vec![],
            asked_at: 0.0,
            status,
        }
    }

    fn resolved() -> AskedQuestionStatus {
        AskedQuestionStatus::Resolved {
            response: "r".to_string(),
            options: vec![],
            at: 1.0,
        }
    }

    #[test]
    fn hydrate_page_dedups_by_callback_id_and_advances_cursor() {
        let mut s = AskedQuestionsState::default();
        // Page 0: two rows, full page (requested 2) → has_more.
        s.hydrate_page(
            "t".to_string(),
            vec![q("c1", AskedQuestionStatus::Pending), q("c2", resolved())],
            2,
        );
        // Page 1 overlaps c2 (server window shifted) + adds c3; short page.
        s.hydrate_page(
            "t".to_string(),
            vec![q("c2", resolved()), q("c3", AskedQuestionStatus::Pending)],
            2,
        );
        let entries = &s.by_target["t"];
        assert_eq!(entries.len(), 3, "c2 is not duplicated across pages");
        let page = &s.pages["t"];
        // 2 returned + 2 returned = next_offset 4; second page was short (we
        // passed 2 rows but the dedup is client-side — `returned` counts what
        // the server sent, so has_more reflects requested==returned).
        assert_eq!(page.next_offset, 4);
        assert!(page.initial_loaded);
    }

    #[test]
    fn hydrate_page_does_not_regress_terminal_to_pending() {
        let mut s = AskedQuestionsState::default();
        s.push("t".to_string(), q("c1", resolved()));
        // A later (stale) fetch snapshot still shows it pending.
        s.hydrate_page(
            "t".to_string(),
            vec![q("c1", AskedQuestionStatus::Pending)],
            1,
        );
        assert!(
            s.by_target["t"][0].status.is_terminal(),
            "a terminal status survives a stale pending hydrate"
        );
    }

    #[test]
    fn hydrate_page_advances_pending_to_terminal() {
        let mut s = AskedQuestionsState::default();
        s.push("t".to_string(), q("c1", AskedQuestionStatus::Pending));
        s.hydrate_page("t".to_string(), vec![q("c1", resolved())], 1);
        assert!(s.by_target["t"][0].status.is_terminal());
    }

    #[test]
    fn has_more_false_on_short_page() {
        let mut s = AskedQuestionsState::default();
        s.hydrate_page(
            "t".to_string(),
            vec![q("c1", AskedQuestionStatus::Pending)],
            50,
        );
        assert!(
            !s.pages["t"].has_more,
            "1 row for a 50-row request → no more"
        );
    }

    #[test]
    fn push_is_noop_for_existing_callback_id() {
        let mut s = AskedQuestionsState::default();
        s.push("t".to_string(), q("c1", AskedQuestionStatus::Pending));
        let inv = s.invalidations["t"];
        s.push("t".to_string(), q("c1", resolved()));
        assert_eq!(s.by_target["t"].len(), 1, "duplicate push ignored");
        assert_eq!(s.invalidations["t"], inv, "no invalidation bump on dup");
    }
}
