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
    pub const ALL: [Action; 7] = [
        Action::ToggleDevPanel,
        Action::ToggleNodesSidebar,
        Action::ToggleAgentPanel,
        Action::FitToViewport,
        Action::ToggleAgentLauncher,
        Action::CreateAgent,
        Action::EscapeOrSettings,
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
        Action::ALL.into_iter().chain(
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
        let mut bindings = HashMap::new();
        bindings.insert(
            Action::ToggleDevPanel,
            KeyBinding::new("d", false, false, false),
        );
        bindings.insert(
            Action::ToggleNodesSidebar,
            KeyBinding::new("n", false, false, false),
        );
        bindings.insert(
            Action::ToggleAgentPanel,
            KeyBinding::new("m", false, false, false),
        );
        bindings.insert(
            Action::FitToViewport,
            KeyBinding::new("f", false, false, false),
        );
        bindings.insert(
            Action::ToggleAgentLauncher,
            KeyBinding::new("e", true, false, false),
        );
        bindings.insert(
            Action::CreateAgent,
            KeyBinding::new("c", false, false, false),
        );
        bindings.insert(
            Action::EscapeOrSettings,
            KeyBinding::new("Escape", false, false, false),
        );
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
    #[test]
    fn window_chords_share_conflicts_and_reset_only_in_desktop_maps() {
        let mut map = Keymap::restore(HashMap::new(), true);
        let new = KeyBinding::new("T", true, false, false);
        let close = KeyBinding::new("W", true, false, false);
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
        assert_eq!(browser.actions().count(), Action::ALL.len());
        map.reset();
        assert_eq!(map.lookup(&close), Some(Action::CloseWindow));
        assert_eq!(map.lookup(&changed), None);
    }

    #[test]
    fn desktop_zoom_aliases_follow_rebind_and_preserve_legacy_shortcuts() {
        let mut map = Keymap::restore(HashMap::new(), true);
        let plus = KeyBinding::new("+", true, false, false);
        let shifted = KeyBinding::new("+", true, true, false);
        let equal = KeyBinding::new("=", true, false, false);
        for key in [&plus, &shifted, &equal] {
            assert_eq!(map.lookup(key), Some(Action::ZoomIn));
            assert_eq!(
                map.rebind(Action::CreateAgent, key.clone()),
                Err(Action::ZoomIn)
            );
        }
        map.rebind(Action::ZoomIn, KeyBinding::new("i", true, false, false))
            .unwrap();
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
        let chord = KeyBinding::new("t", true, false, false);
        old.rebind(Action::CreateAgent, chord.clone()).unwrap();
        let map = Keymap::restore(old.bindings, true);
        assert_eq!(map.lookup(&chord), Some(Action::CreateAgent));
        for action in map.actions() {
            assert_eq!(map.lookup(&map.binding(action)), Some(action));
        }
    }
    use super::*;

    fn no_overlays() -> OverlayFlags {
        OverlayFlags {
            settings_open: false,
            lightbox_open: false,
            tutorial_launched: false,
            box_select_active: false,
            dragging_node: false,
            agent_launcher_open: false,
            creating_node: false,
            restoring_agent: false,
            questions_panel_open: false,
            files_panel_open: false,
            dev_panel_open: false,
            agent_panel_open: false,
            sidebar_open: false,
        }
    }

    #[test]
    fn defaults_has_all_actions_with_expected_bindings() {
        let km = Keymap::defaults();
        assert_eq!(km.bindings.len(), Action::ALL.len());
        for action in Action::ALL {
            assert!(km.bindings.contains_key(&action));
        }
        assert_eq!(
            km.binding(Action::ToggleDevPanel),
            KeyBinding::new("d", false, false, false)
        );
        assert_eq!(
            km.binding(Action::ToggleNodesSidebar),
            KeyBinding::new("n", false, false, false)
        );
        assert_eq!(
            km.binding(Action::ToggleAgentPanel),
            KeyBinding::new("m", false, false, false)
        );
        assert_eq!(
            km.binding(Action::FitToViewport),
            KeyBinding::new("f", false, false, false)
        );
        assert_eq!(
            km.binding(Action::ToggleAgentLauncher),
            KeyBinding::new("e", true, false, false)
        );
        assert_eq!(
            km.binding(Action::CreateAgent),
            KeyBinding::new("c", false, false, false)
        );
        assert_eq!(
            km.binding(Action::EscapeOrSettings),
            KeyBinding::new("Escape", false, false, false)
        );
    }

    #[test]
    fn create_agent_default_chord_is_plain_c() {
        let km = Keymap::defaults();
        let kb = km.binding(Action::CreateAgent);
        assert_eq!(kb, KeyBinding::new("c", false, false, false));
        assert!(!kb.ctrl && !kb.shift && !kb.alt);
        // A bare 'c' keypress resolves back to CreateAgent.
        assert_eq!(
            km.lookup(&KeyBinding::new("c", false, false, false)),
            Some(Action::CreateAgent)
        );
    }

    #[test]
    fn all_includes_create_agent_for_settings_render() {
        assert!(Action::ALL.contains(&Action::CreateAgent));
    }

    #[test]
    fn new_normalizes_alpha_but_keeps_named_keys() {
        assert_eq!(KeyBinding::new("D", false, false, false).key, "d");
        assert_eq!(KeyBinding::new("Escape", false, false, false).key, "Escape");
        assert_eq!(KeyBinding::new("Enter", false, false, false).key, "Enter");
        // single non-alpha char untouched
        assert_eq!(KeyBinding::new("/", false, false, false).key, "/");
    }

    #[test]
    fn lookup_round_trips_every_default() {
        let km = Keymap::defaults();
        for action in Action::ALL {
            let kb = km.binding(action);
            assert_eq!(km.lookup(&kb), Some(action));
        }
    }

    #[test]
    fn display_formats() {
        assert_eq!(
            KeyBinding::new("e", true, false, false).display(),
            "Ctrl + E"
        );
        assert_eq!(
            KeyBinding::new("Escape", false, false, false).display(),
            "Esc"
        );
        assert_eq!(KeyBinding::new("f", false, false, false).display(), "F");
        assert_eq!(
            KeyBinding::new("n", false, true, false).display(),
            "Shift + N"
        );
        // modifier order: Ctrl, Alt, Shift, key
        assert_eq!(
            KeyBinding::new("x", true, true, true).display(),
            "Ctrl + Alt + Shift + X"
        );
    }

    #[test]
    fn rebind_rejects_duplicate_accepts_free_and_reset_restores() {
        let mut km = Keymap::defaults();
        // 'n' is already ToggleNodesSidebar; binding ToggleDevPanel to it conflicts.
        let conflict = KeyBinding::new("n", false, false, false);
        assert_eq!(
            km.rebind(Action::ToggleDevPanel, conflict),
            Err(Action::ToggleNodesSidebar)
        );
        // 'z' is free
        let free = KeyBinding::new("z", false, false, false);
        assert_eq!(km.rebind(Action::ToggleDevPanel, free.clone()), Ok(()));
        assert_eq!(km.binding(Action::ToggleDevPanel), free);
        // rebinding to its own current key is fine (not a conflict)
        assert_eq!(
            km.rebind(Action::ToggleDevPanel, km.binding(Action::ToggleDevPanel)),
            Ok(())
        );
        km.reset();
        assert_eq!(km, Keymap::defaults());
    }

    #[test]
    fn merge_overlays_partial_map_and_keeps_defaults_for_absent_actions() {
        let mut km = Keymap::defaults();
        // Persisted map overriding one action and omitting the rest.
        let mut stored = HashMap::new();
        let rebound = KeyBinding::new("g", false, false, false);
        stored.insert(Action::ToggleDevPanel, rebound.clone());
        km.merge(stored);
        // Overridden action takes the stored binding.
        assert_eq!(km.binding(Action::ToggleDevPanel), rebound);
        // Absent actions keep their defaults.
        assert_eq!(
            km.binding(Action::EscapeOrSettings),
            KeyBinding::new("Escape", false, false, false)
        );
        assert_eq!(
            km.binding(Action::ToggleNodesSidebar),
            KeyBinding::new("n", false, false, false)
        );
        // Still covers every action.
        assert_eq!(km.bindings.len(), Action::ALL.len());
    }

    #[test]
    fn serde_round_trip() {
        let km = Keymap::defaults();
        let json = serde_json::to_string(&km.bindings).unwrap();
        let back: HashMap<Action, KeyBinding> = serde_json::from_str(&json).unwrap();
        assert_eq!(back, km.bindings);
    }

    #[test]
    fn resolve_escape_ignores_modal_overlays() {
        let mut f = no_overlays();
        f.settings_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::Ignore);

        let mut f = no_overlays();
        f.lightbox_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::Ignore);

        let mut f = no_overlays();
        f.tutorial_launched = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::Ignore);
    }

    #[test]
    fn resolve_escape_cascade_in_isolation() {
        let mut f = no_overlays();
        f.agent_launcher_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::CloseLauncher);

        let mut f = no_overlays();
        f.creating_node = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::ClearCreatingNode);

        let mut f = no_overlays();
        f.restoring_agent = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::ClearRestoring);

        let mut f = no_overlays();
        f.questions_panel_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::CloseQuestions);

        let mut f = no_overlays();
        f.files_panel_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::CloseFiles);

        let mut f = no_overlays();
        f.dev_panel_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::CloseDevPanel);

        let mut f = no_overlays();
        f.agent_panel_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::ClosePanels);

        let mut f = no_overlays();
        f.sidebar_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::ClosePanels);
    }

    #[test]
    fn resolve_escape_all_false_opens_settings() {
        assert_eq!(resolve_escape(&no_overlays()), EscapeOutcome::OpenSettings);
    }

    #[test]
    fn resolve_escape_is_inert_for_box_select_mid_drag() {
        let mut f = no_overlays();
        f.box_select_active = true;
        f.dragging_node = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::Ignore);
        f.dragging_node = false;
        assert_eq!(resolve_escape(&f), EscapeOutcome::DismissBoxSelect);
        // Inertness needs the conjunction: a solo drag doesn't gate Escape.
        f.box_select_active = false;
        f.dragging_node = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::OpenSettings);
    }

    #[test]
    fn resolve_escape_dismisses_box_select_first() {
        let mut f = no_overlays();
        f.box_select_active = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::DismissBoxSelect);

        // box-select beats launcher and panels...
        f.agent_launcher_open = true;
        f.agent_panel_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::DismissBoxSelect);

        // ...but modal overlays still own Esc.
        f.settings_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::Ignore);
    }

    #[test]
    fn resolve_escape_priority() {
        // launcher beats panels
        let mut f = no_overlays();
        f.agent_launcher_open = true;
        f.agent_panel_open = true;
        f.sidebar_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::CloseLauncher);

        // creating_node beats questions/files/panels
        let mut f = no_overlays();
        f.creating_node = true;
        f.questions_panel_open = true;
        f.dev_panel_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::ClearCreatingNode);

        // modal overlay beats everything in the cascade
        let mut f = no_overlays();
        f.settings_open = true;
        f.agent_launcher_open = true;
        assert_eq!(resolve_escape(&f), EscapeOutcome::Ignore);
    }
}
