use std::collections::HashMap;

use crate::models::Camera;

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

/// Right chat drawer width, split out of `UiState` for the same reason as
/// `PointerState`: a resize drag writes it every frame, and routing that
/// through the large UI signal would re-render every `UiState` subscriber
/// (canvas, all nodes, overlays) each frame. Read by the drawer slide wrapper
/// (off-screen-park geometry), the agent panel (its own width), and the Files
/// panel (jump-camera math). `None` until the user first resizes — callers
/// fall back to a viewport-relative default.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AgentPanelWidth(pub Option<f64>);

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

/// A terminated agent armed for restore-placement. Set when the user clicks
/// "Restore" in the agents panel; the canvas's next click places the agent at
/// that world coordinate and fires `POST /agents/{id}/restore`. Carries the
/// display fields so the node can render immediately (optimistically) before
/// the `agent.restored` SSE echo arrives. Mutually exclusive with
/// `creating_node` — arming either cancels the other.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreDraft {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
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
    /// Set while a terminated agent is armed for restore-placement (see
    /// [`RestoreDraft`]). `None` outside of an active restore.
    pub restoring_agent: Option<RestoreDraft>,
    pub next_node_number: u32,

    // Files panel
    pub files_panel_open: bool,

    // Questions inbox panel
    pub questions_panel_open: bool,

    // Ctrl+E agent launcher
    pub agent_launcher_open: bool,

    // Right sidebar panel
    pub agent_panel_open: bool,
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

    /// When true, the toolbar renders the keyboard-shortcut hint chips
    /// (D/N/M/F-style). Off by default so the top bar stays uncluttered;
    /// users opt in from the Settings modal. Persisted.
    pub show_hotkey_hints: bool,

    /// When true, the bottom-left coordinate/zoom readout overlay renders. Off
    /// by default to keep the canvas clean; users opt in from Settings. Persisted.
    pub show_xyzoom: bool,

    /// When true, the bottom-right minimap overlay renders. Off by default to
    /// keep the canvas clean; users opt in from Settings. Persisted.
    pub show_minimap: bool,

    /// Toolbar gear icon + the spawn-gate (CreateButton with no provider keys
    /// set) both flip this. Lifted out of Toolbar's local `use_signal` so
    /// CreateButton can open the modal without a separate provider-router.
    pub settings_modal_open: bool,

    /// Confirm-modal gates for the canvas-wide Stop-all / Clear-all actions.
    /// The trigger buttons live in the Settings modal's Canvas Controls
    /// section; the confirm modals render at the toolbar root, so these flags
    /// bridge the two. Transient — not persisted.
    pub confirm_stop_all: bool,
    pub confirm_clear_all: bool,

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
            restoring_agent: None,
            next_node_number: 1,
            files_panel_open: false,
            questions_panel_open: false,
            agent_launcher_open: false,
            agent_panel_open: true,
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
            show_hotkey_hints: false,
            show_xyzoom: false,
            show_minimap: false,
            settings_modal_open: false,
            confirm_stop_all: false,
            confirm_clear_all: false,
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

/// Outcome of a request to toggle the docked agent panel.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentPanelToggle {
    /// Flip `agent_panel_open`.
    Toggle,
    /// Refuse to open — nothing is selected, so the panel would mount empty.
    NeedsAgent,
}

/// The agent panel only mounts for a selected agent, so opening it with nothing
/// selected would render nothing. Closing is always allowed.
pub fn resolve_agent_panel_toggle(panel_open: bool, has_agent: bool) -> AgentPanelToggle {
    if !panel_open && !has_agent {
        AgentPanelToggle::NeedsAgent
    } else {
        AgentPanelToggle::Toggle
    }
}

/// Outcome of a request to create/place an agent (the CREATE button onclick and
/// the keyboard shortcut share this).
#[derive(Debug, PartialEq, Eq)]
pub enum CreateAgentOutcome {
    /// No LLM key configured: cancel any armed placement and open the settings
    /// modal. `toast` is true unless the modal was already open (avoid stacking
    /// the same nudge on a re-press).
    OpenByokGate { toast: bool },
    /// Keys present and placement already armed: cancel it.
    CancelPlacement,
    /// Keys present, nothing armed: arm a fresh placement (also clears any armed
    /// restore — they share the canvas's next click and are mutually exclusive).
    ArmPlacement,
}

/// Spawning an agent with no LLM key would error on first dispatch, so gate on
/// BYOK and funnel into settings instead. With keys present this toggles
/// placement mode.
pub fn resolve_create_agent(
    has_keys: bool,
    modal_already_open: bool,
    placing: bool,
) -> CreateAgentOutcome {
    if !has_keys {
        return CreateAgentOutcome::OpenByokGate {
            toast: !modal_already_open,
        };
    }
    if placing {
        CreateAgentOutcome::CancelPlacement
    } else {
        CreateAgentOutcome::ArmPlacement
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_agent_byok_gate_toasts_when_modal_closed() {
        assert_eq!(
            resolve_create_agent(false, false, false),
            CreateAgentOutcome::OpenByokGate { toast: true }
        );
        // Armed placement is irrelevant once the gate fires — it gets cancelled.
        assert_eq!(
            resolve_create_agent(false, false, true),
            CreateAgentOutcome::OpenByokGate { toast: true }
        );
    }

    #[test]
    fn create_agent_byok_gate_suppresses_toast_when_modal_open() {
        assert_eq!(
            resolve_create_agent(false, true, false),
            CreateAgentOutcome::OpenByokGate { toast: false }
        );
    }

    #[test]
    fn create_agent_with_keys_arms_when_idle() {
        assert_eq!(
            resolve_create_agent(true, false, false),
            CreateAgentOutcome::ArmPlacement
        );
    }

    #[test]
    fn create_agent_with_keys_cancels_when_already_placing() {
        assert_eq!(
            resolve_create_agent(true, false, true),
            CreateAgentOutcome::CancelPlacement
        );
    }

    #[test]
    fn default_hides_hotkey_hints() {
        // Off by default so the toolbar's hint chips are hidden until the user
        // opts in from Settings.
        assert!(!UiState::default().show_hotkey_hints);
    }

    #[test]
    fn default_hides_xyzoom_and_minimap() {
        // Both canvas readouts start hidden; users opt in from Settings.
        let ui = UiState::default();
        assert!(!ui.show_xyzoom);
        assert!(!ui.show_minimap);
    }

    #[test]
    fn agent_panel_toggle_blocks_open_without_agent() {
        assert_eq!(
            resolve_agent_panel_toggle(false, false),
            AgentPanelToggle::NeedsAgent
        );
    }

    #[test]
    fn agent_panel_toggle_opens_when_agent_selected() {
        assert_eq!(
            resolve_agent_panel_toggle(false, true),
            AgentPanelToggle::Toggle
        );
    }

    #[test]
    fn agent_panel_toggle_close_always_allowed() {
        // Closing works regardless of selection.
        assert_eq!(
            resolve_agent_panel_toggle(true, false),
            AgentPanelToggle::Toggle
        );
        assert_eq!(
            resolve_agent_panel_toggle(true, true),
            AgentPanelToggle::Toggle
        );
    }
}
