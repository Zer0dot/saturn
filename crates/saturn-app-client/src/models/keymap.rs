//! Keymap model: actions, bindings, Escape cascade. Web-sys-free so
//! resolution logic is unit-testable on the host target.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A user-rebindable keyboard action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Action {
    ToggleDevPanel,
    ToggleNodesSidebar,
    ToggleAgentPanel,
    FitToViewport,
    ToggleAgentLauncher,
    CreateAgent,
    EscapeOrSettings,
    NewWindow,
    CloseWindow,
    ZoomIn,
    ZoomOut,
    ResetZoom,
}

impl Action {
    /// Every-platform actions with their default `(key, ctrl)` chords.
    const DEFAULTS: [(Action, &'static str, bool); 7] = [
        (Action::ToggleDevPanel, "d", false),
        (Action::ToggleNodesSidebar, "n", false),
        (Action::ToggleAgentPanel, "m", false),
        (Action::FitToViewport, "f", false),
        (Action::ToggleAgentLauncher, "e", true),
        (Action::CreateAgent, "c", false),
        (Action::EscapeOrSettings, "Escape", false),
    ];

    const DESKTOP: [(Action, &'static str); 5] = [
        (Action::NewWindow, "t"),
        (Action::CloseWindow, "w"),
        (Action::ZoomIn, "+"),
        (Action::ZoomOut, "-"),
        (Action::ResetZoom, "0"),
    ];

    pub fn label(&self) -> &'static str {
        match self {
            Action::ToggleDevPanel => "Toggle dev panel",
            Action::ToggleNodesSidebar => "Toggle agent list",
            Action::ToggleAgentPanel => "Toggle agent panel",
            Action::FitToViewport => "Fit to viewport",
            Action::ToggleAgentLauncher => "Open agent launcher",
            Action::CreateAgent => "Create agent",
            Action::EscapeOrSettings => "Open settings / dismiss",
            Action::NewWindow => "New Window",
            Action::CloseWindow => "Close Window",
            Action::ZoomIn => "Zoom In",
            Action::ZoomOut => "Zoom Out",
            Action::ResetZoom => "Reset Zoom",
        }
    }
}

/// A single key chord. `ctrl` means ctrl-OR-meta (Cmd), matching the window
/// listener's `ctrl_key() || meta_key()` handling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyBinding {
    pub key: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl KeyBinding {
    pub fn new(key: impl Into<String>, ctrl: bool, shift: bool, alt: bool) -> Self {
        let key = key.into();
        // Lowercase single alpha keys ('D'=='d'); named keys kept verbatim.
        let key = if key.chars().count() == 1 && key.chars().all(|c| c.is_ascii_alphabetic()) {
            key.to_ascii_lowercase()
        } else {
            key
        };
        Self {
            key,
            ctrl,
            shift,
            alt,
        }
    }

    pub fn display(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        parts.push(self.display_key());
        parts.join(" + ")
    }

    fn display_key(&self) -> String {
        match self.key.as_str() {
            "Escape" => "Esc".to_string(),
            k if k.chars().count() == 1 && k.chars().all(|c| c.is_ascii_alphabetic()) => {
                k.to_ascii_uppercase()
            }
            k => k.to_string(),
        }
    }
}

/// The full action -> binding map.
#[derive(Debug, Clone, PartialEq)]
pub struct Keymap {
    pub bindings: HashMap<Action, KeyBinding>,
}

impl Keymap {
    pub fn actions(&self) -> impl Iterator<Item = Action> {
        let desktop = self.bindings.contains_key(&Action::NewWindow);
        Action::DEFAULTS
            .into_iter()
            .map(|(action, ..)| action)
            .chain(
                Action::DESKTOP
                    .into_iter()
                    .map(|(action, _)| action)
                    .filter(move |_| desktop),
            )
    }

    pub fn restore(mut stored: HashMap<Action, KeyBinding>, desktop: bool) -> Self {
        let saved = Action::DESKTOP.map(|(action, _)| (action, stored.remove(&action)));
        let mut map = Self::defaults();
        map.merge(stored);
        if desktop {
            // Reserve existing shortcuts before assigning newly introduced defaults.
            for (action, chord) in saved {
                if let Some(chord) = chord {
                    let _ = map.rebind(action, chord);
                }
            }
            for (action, key) in Action::DESKTOP {
                if map.bindings.contains_key(&action) {
                    continue;
                }
                // Shift changes punctuation and digits on common keyboard layouts.
                let alternate = match action {
                    Action::ZoomIn => "i",
                    Action::ZoomOut => "o",
                    Action::ResetZoom => "r",
                    _ => key,
                };
                let chord = [
                    KeyBinding::new(key, true, false, false),
                    KeyBinding::new(alternate, true, true, false),
                ]
                .into_iter()
                .chain(('a'..='z').map(|key| KeyBinding::new(key.to_string(), true, true, true)))
                .find(|binding| map.conflict(action, binding).is_none())
                .expect("more chords than actions");
                map.bindings.insert(action, chord);
            }
        }
        map
    }

    pub fn defaults() -> Self {
        let bindings = Action::DEFAULTS
            .into_iter()
            .map(|(action, key, ctrl)| (action, KeyBinding::new(key, ctrl, false, false)))
            .collect();
        Self { bindings }
    }

    /// Overlay persisted overrides; actions absent from `stored` keep their
    /// defaults (forward-compat with actions added after overrides were saved).
    pub fn merge(&mut self, stored: HashMap<Action, KeyBinding>) {
        for (action, binding) in stored {
            self.bindings.insert(action, binding);
        }
    }

    pub fn lookup(&self, kb: &KeyBinding) -> Option<Action> {
        self.bindings
            .iter()
            .find(|(action, binding)| Self::matches(**action, binding, kb))
            .map(|(action, _)| *action)
    }

    // Native Zoom In also takes unshifted '=' and Shift+'+' with its default chord.
    fn matches(action: Action, chord: &KeyBinding, kb: &KeyBinding) -> bool {
        chord == kb
            || (action == Action::ZoomIn
                && chord.key == "+"
                && chord.ctrl
                && !chord.alt
                && !chord.shift
                && kb.ctrl
                && !kb.alt
                && (kb.key == "+" || (kb.key == "=" && !kb.shift)))
    }

    fn conflict(&self, action: Action, kb: &KeyBinding) -> Option<Action> {
        self.bindings.iter().find_map(|(&other, binding)| {
            (other != action
                && (Self::matches(other, binding, kb) || Self::matches(action, kb, binding)))
            .then_some(other)
        })
    }

    pub fn binding(&self, action: Action) -> KeyBinding {
        self.bindings
            .get(&action)
            .cloned()
            .unwrap_or_else(|| Self::defaults().bindings.remove(&action).unwrap())
    }

    /// Rebind `action` to `kb`; errors with the conflicting action if taken.
    pub fn rebind(&mut self, action: Action, kb: KeyBinding) -> Result<(), Action> {
        if let Some(other) = self.conflict(action, &kb) {
            return Err(other);
        }
        self.bindings.insert(action, kb);
        Ok(())
    }

    pub fn reset(&mut self) {
        *self = Self::restore(
            HashMap::new(),
            self.bindings.contains_key(&Action::NewWindow),
        );
    }
}

/// The resolved effect of pressing Escape, given the current overlay state.
#[derive(Debug, PartialEq, Eq)]
pub enum EscapeOutcome {
    Ignore,
    DismissBoxSelect,
    CloseLauncher,
    ClearCreatingNode,
    ClearRestoring,
    CloseQuestions,
    CloseFiles,
    CloseDevPanel,
    ClosePanels,
    OpenSettings,
}

/// Snapshot of overlay state the Escape cascade reads.
#[derive(Default)]
pub struct OverlayFlags {
    pub settings_open: bool,
    pub lightbox_open: bool,
    pub tutorial_launched: bool,
    pub box_select_active: bool,
    pub dragging_node: bool,
    pub agent_launcher_open: bool,
    pub creating_node: bool,
    pub restoring_agent: bool,
    pub questions_panel_open: bool,
    pub files_panel_open: bool,
    pub dev_panel_open: bool,
    pub agent_panel_open: bool,
    pub sidebar_open: bool,
}

pub fn resolve_escape(f: &OverlayFlags) -> EscapeOutcome {
    // Modal overlays (ModalBackdrop/Spotlight) own their own Esc handling.
    if f.settings_open || f.lightbox_open || f.tutorial_launched {
        return EscapeOutcome::Ignore;
    }
    // Most-transient overlay wins: an open marquee/menu dies before panels.
    // Inert mid-drag: group membership derives from the selection, so a
    // dismissal would strand every non-handle member pinned.
    if f.box_select_active {
        return if f.dragging_node {
            EscapeOutcome::Ignore
        } else {
            EscapeOutcome::DismissBoxSelect
        };
    }
    if f.agent_launcher_open {
        EscapeOutcome::CloseLauncher
    } else if f.creating_node {
        EscapeOutcome::ClearCreatingNode
    } else if f.restoring_agent {
        EscapeOutcome::ClearRestoring
    } else if f.questions_panel_open {
        EscapeOutcome::CloseQuestions
    } else if f.files_panel_open {
        EscapeOutcome::CloseFiles
    } else if f.dev_panel_open {
        EscapeOutcome::CloseDevPanel
    } else if f.agent_panel_open || f.sidebar_open {
        EscapeOutcome::ClosePanels
    } else {
        EscapeOutcome::OpenSettings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(key: &str, ctrl: bool) -> KeyBinding {
        KeyBinding::new(key, ctrl, false, false)
    }

    #[test]
    fn window_chords_share_conflicts_and_reset_only_in_desktop_maps() {
        let mut map = Keymap::restore(HashMap::new(), true);
        let new = chord("T", true);
        let close = chord("W", true);
        assert_eq!(map.lookup(&new), Some(Action::NewWindow));
        assert_eq!(map.lookup(&close), Some(Action::CloseWindow));
        assert_eq!(
            map.rebind(Action::NewWindow, close.clone()),
            Err(Action::CloseWindow)
        );
        assert_eq!(
            map.rebind(Action::CreateAgent, new.clone()),
            Err(Action::NewWindow)
        );
        let changed = KeyBinding::new("j", true, true, false);
        map.rebind(Action::CloseWindow, changed.clone()).unwrap();
        assert_eq!(map.lookup(&changed), Some(Action::CloseWindow));
        assert_eq!(map.lookup(&close), None);
        assert_eq!(Keymap::restore(map.bindings.clone(), true), map);
        let mut browser = Keymap::restore(map.bindings.clone(), false);
        assert_eq!(browser, Keymap::defaults());
        browser.rebind(Action::CreateAgent, new).unwrap();
        browser.reset();
        assert_eq!(browser.actions().count(), Action::DEFAULTS.len());
        map.reset();
        assert_eq!(map.lookup(&close), Some(Action::CloseWindow));
        assert_eq!(map.lookup(&changed), None);
    }

    #[test]
    fn desktop_zoom_aliases_follow_rebind_and_preserve_legacy_shortcuts() {
        let mut map = Keymap::restore(HashMap::new(), true);
        let plus = chord("+", true);
        let shifted = KeyBinding::new("+", true, true, false);
        let equal = chord("=", true);
        for key in [&plus, &shifted, &equal] {
            assert_eq!(map.lookup(key), Some(Action::ZoomIn));
            assert_eq!(
                map.rebind(Action::CreateAgent, key.clone()),
                Err(Action::ZoomIn)
            );
        }
        map.rebind(Action::ZoomIn, chord("i", true)).unwrap();
        map.rebind(Action::CreateAgent, equal.clone()).unwrap();
        assert_eq!(map.rebind(Action::ZoomIn, plus), Err(Action::CreateAgent));
        assert_eq!(map.lookup(&shifted), None);
        assert_eq!(Keymap::restore(map.bindings.clone(), true), map);
        map.bindings.remove(&Action::ZoomIn);
        let upgraded = Keymap::restore(map.bindings, true);
        assert_eq!(upgraded.lookup(&equal), Some(Action::CreateAgent));
        for action in upgraded.actions() {
            assert_eq!(upgraded.lookup(&upgraded.binding(action)), Some(action));
        }
    }

    #[test]
    fn upgrading_preserves_preexisting_window_chord_overrides_without_duplicates() {
        let mut old = Keymap::defaults();
        let t = chord("t", true);
        old.rebind(Action::CreateAgent, t.clone()).unwrap();
        let map = Keymap::restore(old.bindings, true);
        assert_eq!(map.lookup(&t), Some(Action::CreateAgent));
        for action in map.actions() {
            assert_eq!(map.lookup(&map.binding(action)), Some(action));
        }
    }

    #[test]
    fn defaults_bind_expected_chords_and_round_trip() {
        let km = Keymap::defaults();
        assert_eq!(km.actions().count(), km.bindings.len());
        for (action, key, ctrl) in [
            (Action::ToggleDevPanel, "d", false),
            (Action::ToggleNodesSidebar, "n", false),
            (Action::ToggleAgentPanel, "m", false),
            (Action::FitToViewport, "f", false),
            (Action::ToggleAgentLauncher, "e", true),
            (Action::CreateAgent, "c", false),
            (Action::EscapeOrSettings, "Escape", false),
        ] {
            assert_eq!(km.binding(action), chord(key, ctrl));
            assert_eq!(km.lookup(&chord(key, ctrl)), Some(action));
        }
        let json = serde_json::to_string(&km.bindings).unwrap();
        let back: HashMap<Action, KeyBinding> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, km.bindings);
    }

    #[test]
    fn key_bindings_normalize_and_display() {
        for (key, normalized) in [
            ("D", "d"),
            ("Escape", "Escape"),
            ("Enter", "Enter"),
            ("/", "/"),
        ] {
            assert_eq!(chord(key, false).key, normalized);
        }
        for (binding, shown) in [
            (chord("e", true), "Ctrl + E"),
            (chord("Escape", false), "Esc"),
            (chord("f", false), "F"),
            (KeyBinding::new("n", false, true, false), "Shift + N"),
            (
                KeyBinding::new("x", true, true, true),
                "Ctrl + Alt + Shift + X",
            ),
        ] {
            assert_eq!(binding.display(), shown);
        }
    }

    #[test]
    fn rebind_rejects_duplicate_accepts_free_and_reset_restores() {
        let mut km = Keymap::defaults();
        assert_eq!(
            km.rebind(Action::ToggleDevPanel, chord("n", false)),
            Err(Action::ToggleNodesSidebar)
        );
        assert_eq!(km.rebind(Action::ToggleDevPanel, chord("z", false)), Ok(()));
        assert_eq!(km.binding(Action::ToggleDevPanel), chord("z", false));
        assert_eq!(
            km.rebind(Action::ToggleDevPanel, km.binding(Action::ToggleDevPanel)),
            Ok(()),
            "rebinding to its own key is not a conflict"
        );
        km.reset();
        assert_eq!(km, Keymap::defaults());
    }

    #[test]
    fn merge_overlays_partial_map_and_keeps_defaults_for_absent_actions() {
        let mut km = Keymap::defaults();
        km.merge(HashMap::from([(Action::ToggleDevPanel, chord("g", false))]));
        assert_eq!(km.binding(Action::ToggleDevPanel), chord("g", false));
        assert_eq!(km.binding(Action::EscapeOrSettings), chord("Escape", false));
        assert_eq!(km.binding(Action::ToggleNodesSidebar), chord("n", false));
        assert_eq!(km.bindings.len(), Action::DEFAULTS.len());
    }

    #[test]
    fn resolve_escape_cascade() {
        use EscapeOutcome::*;
        type SetFlags = fn(&mut OverlayFlags);
        let cases: [(SetFlags, EscapeOutcome); 19] = [
            (|_| {}, OpenSettings),
            // Modal overlays own Esc, even over box-select and the launcher.
            (|f| f.settings_open = true, Ignore),
            (|f| f.lightbox_open = true, Ignore),
            (|f| f.tutorial_launched = true, Ignore),
            (
                |f| {
                    f.settings_open = true;
                    f.box_select_active = true;
                    f.agent_launcher_open = true;
                },
                Ignore,
            ),
            (|f| f.box_select_active = true, DismissBoxSelect),
            (
                |f| {
                    f.box_select_active = true;
                    f.agent_launcher_open = true;
                    f.agent_panel_open = true;
                },
                DismissBoxSelect,
            ),
            // Box-select is inert mid-drag; a solo drag doesn't gate Escape.
            (
                |f| {
                    f.box_select_active = true;
                    f.dragging_node = true;
                },
                Ignore,
            ),
            (|f| f.dragging_node = true, OpenSettings),
            (|f| f.agent_launcher_open = true, CloseLauncher),
            (
                |f| {
                    f.agent_launcher_open = true;
                    f.agent_panel_open = true;
                    f.sidebar_open = true;
                },
                CloseLauncher,
            ),
            (|f| f.creating_node = true, ClearCreatingNode),
            (
                |f| {
                    f.creating_node = true;
                    f.questions_panel_open = true;
                    f.dev_panel_open = true;
                },
                ClearCreatingNode,
            ),
            (|f| f.restoring_agent = true, ClearRestoring),
            (|f| f.questions_panel_open = true, CloseQuestions),
            (|f| f.files_panel_open = true, CloseFiles),
            (|f| f.dev_panel_open = true, CloseDevPanel),
            (|f| f.agent_panel_open = true, ClosePanels),
            (|f| f.sidebar_open = true, ClosePanels),
        ];
        for (i, (set, want)) in cases.into_iter().enumerate() {
            let mut flags = OverlayFlags::default();
            set(&mut flags);
            assert_eq!(resolve_escape(&flags), want, "case {i}");
        }
    }
}
