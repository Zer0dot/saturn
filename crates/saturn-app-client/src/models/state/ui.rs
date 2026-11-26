use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::models::Camera;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryScrollPosition {
    pub top: i32,
    pub at_bottom: bool,
}

/// Session-lifetime scroll positions shared across remounted agent panels.
#[derive(Debug, Clone, Default)]
pub struct HistoryScrollState(Rc<RefCell<HashMap<String, HistoryScrollPosition>>>);

impl HistoryScrollState {
    pub fn get(&self, agent_id: &str) -> Option<HistoryScrollPosition> {
        self.0.borrow().get(agent_id).copied()
    }

    pub fn save(&self, agent_id: &str, position: HistoryScrollPosition) {
        self.0.borrow_mut().insert(agent_id.to_string(), position);
    }
}

/// Split out from `UiState` so 60Hz mousemove writes during drag/pan don't
/// invalidate subscribers of the larger UI signal (AgentPanel, HistoryView).
/// Read by canvas (delta math) and graph layer (ghost-preview / connection-drag).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PointerState {
    pub last_mouse_x: f64,
    pub last_mouse_y: f64,
}

/// Right chat drawer width, split out of `UiState` like `PointerState`: a
/// resize drag writes it every frame, which would otherwise re-render every
/// `UiState` subscriber. Read by the drawer wrapper, agent panel, Files panel
/// (jump-camera math), and minimap inset. `None` until first resize (persisted
/// resizes reload as `Some`) — callers fall back to a viewport-relative default.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AgentPanelWidth(pub Option<f64>);

/// Per-agent persistent UI state for the docked agent panel: active tab plus
/// a transient "just saved" marker that survives the local-N → UUID card
/// migration (unmount/re-seed of ConfigView) so it can still flash once.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CardState {
    pub tab: Option<String>,
    /// Set when `perform_save` re-keys a local draft to its server UUID; the
    /// re-seeded ConfigView consumes it once (shows "Saved!") then clears it.
    /// `bool` not timestamp — an auto-clear timer owns the revert.
    pub just_saved: bool,
}

/// A terminated agent armed for restore-placement. Set on "Restore" click;
/// the canvas's next click places it at that world coordinate and fires
/// `POST /agents/{id}/restore`. Carries display fields so the node renders
/// optimistically before the `agent.restored` SSE echo. Mutually exclusive
/// with `creating_node` — arming either cancels the other.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreDraft {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
}

/// Split out of `UiState` so pan writes (every mousemove) don't re-render
/// the many `UiState` subscribers.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraState {
    pub camera: Camera,
    pub panning: bool,
    pub mouse_down_x: f64,
    pub mouse_down_y: f64,
    /// `Some(id)` while `animate_camera_to` runs; each rAF tick bails if the
    /// id no longer matches. Direct camera writes must clear it.
    pub camera_anim_id: Option<u64>,
    /// Backdrop parallax tracker: follows camera pan/fit/jump but not
    /// zoom-around-cursor, so rings/stars hold still while zooming.
    pub parallax_pan: (f64, f64),
}

impl CameraState {
    /// Programmatic camera write: syncs parallax and cancels any tween.
    pub fn jump_to(&mut self, camera: Camera) {
        self.parallax_pan = (camera.x, camera.y);
        self.camera = camera;
        self.camera_anim_id = None;
    }
}

impl Default for CameraState {
    fn default() -> Self {
        Self {
            camera: Camera {
                x: 500.0,
                y: 350.0,
                zoom: 1.0,
            },
            panning: false,
            mouse_down_x: 0.0,
            mouse_down_y: 0.0,
            camera_anim_id: None,
            parallax_pan: (500.0, 350.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiState {
    pub selected_node: Option<String>,
    pub cards: HashMap<String, CardState>,
    pub dev_panel_open: bool,
    pub dragging_node: Option<String>,
    pub pinned_node: Option<String>,
    pub sidebar_open: bool,
    pub creating_node: Option<&'static str>,
    /// Set while a terminated agent is armed for restore-placement (see
    /// [`RestoreDraft`]). `None` outside of an active restore.
    pub restoring_agent: Option<RestoreDraft>,
    pub next_node_number: u32,

    pub files_panel_open: bool,

    pub questions_panel_open: bool,

    pub agent_launcher_open: bool,

    pub agent_panel_open: bool,
    /// Agent id whose card-header name editor opens in edit mode + focuses on
    /// the next render. Set on draft placement (canvas drop); `CardHeader`
    /// consumes it once. User-placed agents only — SSE spawns don't focus.
    pub focus_name_edit: Option<String>,
    /// Agent id whose chat composer grabs focus on the next render (draft
    /// naming save, edit-message prefill); `MessageInput` consumes it once
    /// and clears it.
    pub focus_composer: Option<String>,
    /// Zoom factor applied to the right agent panel (chat/config/inbox).
    /// 1.0 = default, 0.7..=1.6 is the dev-panel slider range.
    pub agent_panel_font_scale: f64,
    /// Production chat column maximum in CSS pixels; viewport limits still apply.
    pub chat_width: u32,
    /// Set (e.g. by the Files panel) to request scroll-to-entry `(agent_id,
    /// created_at)` in that agent's history view; cleared by HistoryView after.
    pub scroll_target: Option<(String, f64)>,

    /// Position snapshot at drag-start. After drag-end, diffed against
    /// current positions to broadcast `PositionUpdate` for tethered neighbors
    /// the force sim pushed during the drag. `None` outside an active drag.
    pub drag_snapshot: Option<HashMap<String, (f64, f64)>>,
    /// True between drag-end and the first sim-settle (or the 3s safety
    /// timeout) — whichever fires first runs the diff-and-broadcast.
    pub pending_settle_broadcast: bool,

    /// Master toggle for the per-character typewriter rendering of the LLM
    /// streaming preview bubble. When false, falls back to snap-on-chunk.
    pub typewriter_enabled: bool,
    /// Target chars-per-second for the typewriter loop while the stream is
    /// still live (i.e. `agent.stream_chunk` events are arriving).
    pub typewriter_rate_cps: f64,
    /// Multiplier on `typewriter_rate_cps` after `agent.stream_end` fires but
    /// the cursor hasn't caught up — drains the backlog before the finalized entry arrives.
    pub typewriter_drain_multiplier: f64,

    /// When true, toolbar renders keyboard-shortcut hint chips (D/N/M/F-style).
    /// Off by default; users opt in from Settings. Persisted.
    pub show_hotkey_hints: bool,

    /// When true, the bottom-left coordinate/zoom readout overlay renders. Off
    /// by default to keep the canvas clean; users opt in from Settings. Persisted.
    pub show_xyzoom: bool,

    /// When true, the bottom-right minimap overlay renders. Off by default to
    /// keep the canvas clean; users opt in from Settings. Persisted.
    pub show_minimap: bool,

    /// Seconds an auto-terminated (expired / terminate-on-callback) node stays
    /// greyed out on the canvas before it's swept off. Manual deletes skip the
    /// linger and vanish immediately. Persisted.
    pub terminated_linger_secs: f64,

    /// Toolbar gear icon + the BYOK spawn-gate both flip this. Lifted out of
    /// Toolbar's local `use_signal` so CreateButton can open it without a router.
    pub settings_modal_open: bool,

    /// Confirm-modal gates for canvas-wide Stop-all / Clear-all: trigger
    /// buttons live in Settings, modals render at the toolbar root. Transient.
    pub confirm_stop_all: bool,
    pub confirm_clear_all: bool,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            selected_node: None,
            cards: HashMap::new(),
            dev_panel_open: false,
            dragging_node: None,
            pinned_node: None,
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
            chat_width: crate::settings::CHAT_WIDTH_DEFAULT,
            scroll_target: None,
            drag_snapshot: None,
            pending_settle_broadcast: false,
            typewriter_enabled: true,
            typewriter_rate_cps: 90.0,
            typewriter_drain_multiplier: 3.0,
            show_hotkey_hints: false,
            show_xyzoom: false,
            show_minimap: false,
            terminated_linger_secs: 30.0,
            settings_modal_open: false,
            confirm_stop_all: false,
            confirm_clear_all: false,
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

    /// Migrate per-node UI state from a draft id to its server id. Includes
    /// `dragging_node`: a save landing mid-drag would otherwise leave the
    /// release unpin under the stale id, freezing remotes' nodes pinned.
    pub fn rekey_node(&mut self, old_id: &str, new_id: &str) {
        if self.selected_node.as_deref() == Some(old_id) {
            self.selected_node = Some(new_id.to_string());
        }
        if self.dragging_node.as_deref() == Some(old_id) {
            self.dragging_node = Some(new_id.to_string());
        }
        if let Some(card) = self.cards.remove(old_id) {
            self.cards.insert(new_id.to_string(), card);
        }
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
    fn rekey_node_migrates_selection_drag_and_card() {
        let mut ui = UiState {
            selected_node: Some("local-1".into()),
            dragging_node: Some("local-1".into()),
            ..Default::default()
        };
        ui.card_mut("local-1").just_saved = true;
        ui.rekey_node("local-1", "uuid-1");
        assert_eq!(ui.selected_node.as_deref(), Some("uuid-1"));
        // Mid-drag save: release must unpin under the server id, not local-1.
        assert_eq!(ui.dragging_node.as_deref(), Some("uuid-1"));
        assert!(!ui.cards.contains_key("local-1"));
        assert!(ui.cards["uuid-1"].just_saved);
    }

    #[test]
    fn rekey_node_leaves_unrelated_state_alone() {
        let mut ui = UiState {
            selected_node: Some("other".into()),
            dragging_node: Some("other".into()),
            ..Default::default()
        };
        ui.rekey_node("local-1", "uuid-1");
        assert_eq!(ui.selected_node.as_deref(), Some("other"));
        assert_eq!(ui.dragging_node.as_deref(), Some("other"));
        assert!(ui.cards.is_empty());
    }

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
        // Off by default; hint chips hidden until the user opts in from Settings.
        assert!(!UiState::default().show_hotkey_hints);
    }

    #[test]
    fn default_terminated_linger_is_thirty_seconds() {
        assert_eq!(UiState::default().terminated_linger_secs, 30.0);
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
        assert_eq!(
            resolve_agent_panel_toggle(true, false),
            AgentPanelToggle::Toggle
        );
        assert_eq!(
            resolve_agent_panel_toggle(true, true),
            AgentPanelToggle::Toggle
        );
    }

    #[test]
    fn history_scroll_positions_are_independent_per_agent() {
        let state = HistoryScrollState::default();
        let historical = HistoryScrollPosition {
            top: 420,
            at_bottom: false,
        };
        let following = HistoryScrollPosition {
            top: 900,
            at_bottom: true,
        };

        state.save("agent-a", historical);
        state.save("agent-b", following);

        assert_eq!(state.get("agent-a"), Some(historical));
        assert_eq!(state.get("agent-b"), Some(following));
        assert_eq!(state.get("agent-c"), None);
    }

    #[test]
    fn history_scroll_state_survives_context_clone_and_rerender_updates() {
        let state = HistoryScrollState::default();
        let remounted = state.clone();
        state.save(
            "agent-a",
            HistoryScrollPosition {
                top: 120,
                at_bottom: false,
            },
        );
        remounted.save(
            "agent-a",
            HistoryScrollPosition {
                top: 560,
                at_bottom: false,
            },
        );

        assert_eq!(state.get("agent-a").map(|position| position.top), Some(560));
    }

    #[test]
    fn jump_to_syncs_parallax_and_cancels_animation() {
        let mut state = CameraState {
            camera_anim_id: Some(3),
            ..Default::default()
        };
        state.camera.zoom = 2.0;
        let target = Camera {
            x: 10.0,
            y: 20.0,
            zoom: 1.5,
        };
        state.jump_to(target.clone());
        assert_eq!(state.camera, target);
        assert_eq!(state.parallax_pan, (10.0, 20.0));
        assert_eq!(state.camera_anim_id, None);
    }
}
