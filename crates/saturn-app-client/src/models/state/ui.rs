use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;

use crate::models::{Camera, ToastKind, ToastState};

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

/// Split out of `UiState` so 60Hz mousemove writes don't wake its readers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PointerState {
    pub last_mouse_x: f64,
    pub last_mouse_y: f64,
}

/// Right chat drawer width, split out of `UiState` for per-frame resize
/// writes; `None` until first resize (callers use a viewport default).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AgentPanelWidth(pub Option<f64>);

/// Per-agent docked-panel state; survives the local-N → UUID re-key.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CardState {
    pub tab: Option<String>,
    /// Consumed once by the re-seeded ConfigView to flash "Saved!".
    pub just_saved: bool,
}

/// A terminated agent armed for restore at the canvas's next click; mutually
/// exclusive with `creating_node`.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreDraft {
    pub id: String,
    pub title: String,
    pub role: Option<String>,
}

/// Split out of `UiState` so per-mousemove pan writes don't wake its readers.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraState {
    pub camera: Camera,
    pub panning: bool,
    pub mouse_down_x: f64,
    pub mouse_down_y: f64,
    /// Running tween id; direct camera writes must clear it.
    pub camera_anim_id: Option<u64>,
    /// Follows pan/fit/jump but not zoom, so the backdrop holds still on zoom.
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
    pub restoring_agent: Option<RestoreDraft>,
    pub next_node_number: u32,
    pub files_panel_open: bool,
    pub questions_panel_open: bool,
    pub agent_launcher_open: bool,
    pub agent_panel_open: bool,
    /// Agent whose name editor focuses on the next render; consumed once.
    pub focus_name_edit: Option<String>,
    /// Agent whose composer focuses on the next render; consumed once.
    pub focus_composer: Option<String>,
    /// Agent panel zoom factor, 0.5..=2.0.
    pub agent_panel_font_scale: f64,
    /// Production chat column maximum in CSS pixels.
    pub chat_width: u32,
    /// Pending scroll-to-entry `(agent_id, created_at)`; consumed once.
    pub scroll_target: Option<(String, f64)>,
    /// Positions at drag start, diffed at settle to broadcast pushed neighbours.
    pub drag_snapshot: Option<HashMap<String, (f64, f64)>>,
    /// Drag ended; the first sim settle (or 3s timeout) runs the broadcast.
    pub pending_settle_broadcast: bool,
    pub typewriter_enabled: bool,
    /// Typewriter chars per second while the stream is live.
    pub typewriter_rate_cps: f64,
    /// Rate multiplier after `agent.stream_end` to drain the backlog.
    pub typewriter_drain_multiplier: f64,
    pub show_hotkey_hints: bool,
    pub show_xyzoom: bool,
    pub show_minimap: bool,
    /// Linger before an auto-terminated node is swept; manual deletes skip it.
    pub terminated_linger_secs: f64,
    pub settings_modal_open: bool,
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
    Toggle,
    /// Opening with nothing selected would mount an empty panel.
    NeedsAgent,
}

pub fn resolve_agent_panel_toggle(panel_open: bool, has_agent: bool) -> AgentPanelToggle {
    if !panel_open && !has_agent {
        AgentPanelToggle::NeedsAgent
    } else {
        AgentPanelToggle::Toggle
    }
}

/// Applies one create request: the button, or its keyboard shortcut.
pub fn request_create_agent(
    has_keys: bool,
    mut ui: Signal<UiState>,
    mut toasts: Signal<ToastState>,
) {
    let mut ui = ui.write();
    let placing = ui.creating_node.take().is_some();
    if !has_keys {
        // The first dispatch would fail without an LLM key; open settings.
        if !std::mem::replace(&mut ui.settings_modal_open, true) {
            toasts
                .write()
                .push(ToastKind::Info, "Add an LLM API key to spawn agents");
        }
    } else if !placing {
        // An armed restore claims the same next canvas click.
        ui.restoring_agent = None;
        ui.creating_node = Some("agent");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opt_in_readouts_start_hidden_and_terminated_linger_is_thirty_seconds() {
        let ui = UiState::default();
        assert!(!ui.show_hotkey_hints && !ui.show_xyzoom && !ui.show_minimap);
        assert_eq!(ui.terminated_linger_secs, 30.0);
    }

    #[test]
    fn rekey_node_migrates_only_the_rekeyed_selection_drag_and_card() {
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

        let before = ui.clone();
        ui.rekey_node("local-2", "uuid-2");
        assert_eq!(ui, before);
    }

    #[test]
    fn create_requests_gate_on_keys_then_toggle_placement() {
        fn root() -> Element {
            let mut ui = use_signal(UiState::default);
            let mut toasts = use_signal(ToastState::default);
            // (has keys, modal open, placing) -> (modal open, placing, toasts)
            for (args, want) in [
                ((false, false, false), (true, false, 1)),
                ((false, false, true), (true, false, 1)),
                ((false, true, false), (true, false, 0)),
                ((true, false, false), (false, true, 0)),
                ((true, false, true), (false, false, 0)),
            ] {
                let (has_keys, settings_modal_open, placing) = args;
                toasts.set(ToastState::default());
                ui.set(UiState {
                    settings_modal_open,
                    creating_node: placing.then_some("agent"),
                    restoring_agent: Some(RestoreDraft {
                        id: "old".into(),
                        title: "Old".into(),
                        role: None,
                    }),
                    ..Default::default()
                });
                request_create_agent(has_keys, ui, toasts);
                let after = ui.peek();
                let got = (
                    after.settings_modal_open,
                    after.creating_node.is_some(),
                    toasts.peek().toasts.len(),
                );
                assert_eq!(got, want, "{args:?}");
                assert_eq!(after.restoring_agent.is_none(), want.1, "{args:?}");
            }
            rsx! {}
        }
        crate::helpers::testing::check_component(root);
    }

    #[test]
    fn panel_toggle_needs_an_agent_only_to_open() {
        // (panel open, has agent): closing is always allowed.
        for (args, want) in [
            ((false, false), AgentPanelToggle::NeedsAgent),
            ((false, true), AgentPanelToggle::Toggle),
            ((true, false), AgentPanelToggle::Toggle),
            ((true, true), AgentPanelToggle::Toggle),
        ] {
            assert_eq!(resolve_agent_panel_toggle(args.0, args.1), want, "{args:?}");
        }
    }

    #[test]
    fn history_scroll_positions_are_per_agent_and_shared_across_clones() {
        let state = HistoryScrollState::default();
        let remounted = state.clone();
        let at = |top, at_bottom| HistoryScrollPosition { top, at_bottom };
        state.save("agent-a", at(120, false));
        state.save("agent-b", at(900, true));
        remounted.save("agent-a", at(560, false));
        assert_eq!(state.get("agent-a"), Some(at(560, false)));
        assert_eq!(state.get("agent-b"), Some(at(900, true)));
        assert_eq!(state.get("agent-c"), None);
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
