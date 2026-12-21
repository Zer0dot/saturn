//! User keymap routed to the production shell, not legacy canvas state.
use crate::models::{Action, KeyBinding, Keymap};
use dioxus::prelude::*;
#[cfg(any(target_arch = "wasm32", test))]
use saturn_app_client::surfaces::shell::AgentAction;
use saturn_app_client::surfaces::shell::ShellIntent;
use std::{cell::RefCell, rc::Rc};

#[derive(Clone)]
pub(super) struct Routes {
    pub route: EventHandler<ShellIntent>,
    pub selected: Option<String>,
    pub menu_open: bool,
    pub launcher_open: bool,
    pub loadout_open: bool,
}

impl Routes {
    fn escape(&self) {
        self.route.call(escape_intent(
            self.menu_open,
            self.launcher_open,
            self.loadout_open,
            self.selected.is_some(),
        ));
    }

    #[cfg(target_arch = "wasm32")]
    fn dispatch(&self, action: Action) -> bool {
        match action {
            Action::ToggleNodesSidebar => self.route.call(ShellIntent::ToggleSidebar),
            Action::ToggleAgentLauncher => self.route.call(ShellIntent::ToggleLauncher),
            Action::CreateAgent => self.route.call(ShellIntent::CreateAgent),
            Action::ToggleAgentPanel => {
                if let Some(intent) = loadout_toggle(self.selected.as_deref(), self.loadout_open) {
                    self.route.call(intent);
                }
            }
            Action::EscapeOrSettings => self.escape(),
            // Window/zoom actions are native; canvas-only actions stay in legacy.
            Action::NewWindow
            | Action::CloseWindow
            | Action::ZoomIn
            | Action::ZoomOut
            | Action::ResetZoom
            | Action::FitToViewport
            | Action::ToggleDevPanel => return false,
        }
        true
    }
}

pub(super) fn use_shortcuts(routes: Routes) -> EventHandler<()> {
    let keymap = use_context::<Signal<Keymap>>();
    // One listener per mounted root; it reads the latest routes, never rebinds.
    let latest = use_hook(|| Rc::new(RefCell::new(routes.clone())));
    *latest.borrow_mut() = routes;
    let listener_routes = latest.clone();
    let _listener = use_hook(move || {
        #[cfg(target_arch = "wasm32")]
        {
            use super::listener::Listener;
            use wasm_bindgen::JsCast;
            let window = web_sys::window()?;
            let handle = Listener::new(window.unchecked_into(), "keydown", true, move |event| {
                let Ok(key) = event.dyn_into::<web_sys::KeyboardEvent>() else {
                    return;
                };
                if key.default_prevented() || key.repeat() || key.is_composing() {
                    return;
                }
                let binding = KeyBinding::new(
                    key.key(),
                    key.ctrl_key() || key.meta_key(),
                    key.shift_key(),
                    key.alt_key(),
                );
                let action = keymap.peek().lookup(&binding);
                if !allows_shortcut(action, focus_target()) {
                    return;
                }
                let snapshot = listener_routes.borrow().clone();
                // Focused descendants use Shell's overlay cascade first.
                if key.key() == "Escape" {
                    if action == Some(Action::EscapeOrSettings) && !shell_has_focus() {
                        snapshot.escape();
                        key.prevent_default();
                        key.stop_propagation();
                    }
                    return;
                }
                let handled = if let Some(action) = action {
                    snapshot.dispatch(action)
                } else if binding == KeyBinding::new("g", false, false, false) {
                    snapshot.route.call(ShellIntent::NewChat);
                    true
                } else {
                    false
                };
                if handled {
                    key.prevent_default();
                    key.stop_propagation();
                }
            });
            Some(Rc::new(handle))
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = listener_routes;
            None::<Rc<()>>
        }
    });
    use_callback(move |_| {
        if keymap
            .peek()
            .lookup(&KeyBinding::new("Escape", false, false, false))
            == Some(Action::EscapeOrSettings)
        {
            let snapshot = latest.borrow().clone();
            snapshot.escape();
        }
    })
}

fn escape_intent(menu: bool, launcher: bool, loadout: bool, selected: bool) -> ShellIntent {
    if menu {
        ShellIntent::ToggleAgentMenu
    } else if launcher {
        ShellIntent::ToggleLauncher
    } else if loadout {
        ShellIntent::CloseLoadout
    } else if selected {
        ShellIntent::NewChat
    } else {
        ShellIntent::Settings
    }
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone, Copy)]
enum FocusTarget {
    Page,
    Composer,
    Editable,
    Dialog,
}

#[cfg(any(target_arch = "wasm32", test))]
fn allows_shortcut(action: Option<Action>, target: FocusTarget) -> bool {
    match target {
        FocusTarget::Page => true,
        FocusTarget::Composer => action == Some(Action::ToggleAgentLauncher),
        FocusTarget::Editable | FocusTarget::Dialog => false,
    }
}

#[cfg(target_arch = "wasm32")]
fn shell_has_focus() -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.active_element())
        .and_then(|element| element.closest(".ui-shell").ok().flatten())
        .is_some()
}

#[cfg(target_arch = "wasm32")]
fn focus_target() -> FocusTarget {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return FocusTarget::Dialog;
    };
    if document
        .query_selector("dialog[open]")
        .ok()
        .flatten()
        .is_some()
    {
        return FocusTarget::Dialog;
    }
    let Some(element) = document.active_element() else {
        return FocusTarget::Page;
    };
    if element
        .closest(".cv-composer-text")
        .ok()
        .flatten()
        .is_some()
    {
        FocusTarget::Composer
    } else if element
        .closest("input, textarea, select, [contenteditable]:not([contenteditable='false'])")
        .ok()
        .flatten()
        .is_some()
    {
        FocusTarget::Editable
    } else {
        FocusTarget::Page
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn loadout_toggle(selected: Option<&str>, open: bool) -> Option<ShellIntent> {
    if open {
        Some(ShellIntent::CloseLoadout)
    } else {
        selected.map(|agent_id| ShellIntent::AgentAction {
            agent_id: agent_id.into(),
            action: AgentAction::Loadout,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launcher_is_available_in_composer_without_enabling_letter_shortcuts_or_dialogs() {
        assert!(allows_shortcut(
            Some(Action::ToggleAgentLauncher),
            FocusTarget::Composer
        ));
        for action in [
            None,
            Some(Action::CreateAgent),
            Some(Action::EscapeOrSettings),
        ] {
            assert!(!allows_shortcut(action, FocusTarget::Composer));
        }
        for target in [FocusTarget::Editable, FocusTarget::Dialog] {
            assert!(!allows_shortcut(Some(Action::ToggleAgentLauncher), target));
        }
        assert!(allows_shortcut(
            Some(Action::ToggleAgentLauncher),
            FocusTarget::Page
        ));
    }

    #[test]
    fn escape_dismisses_overlays_before_returning_to_new_chat() {
        for (state, intent) in [
            ((true, true, true, true), ShellIntent::ToggleAgentMenu),
            ((false, true, true, true), ShellIntent::ToggleLauncher),
            ((false, false, true, true), ShellIntent::CloseLoadout),
            ((false, false, false, true), ShellIntent::NewChat),
            ((false, false, false, false), ShellIntent::Settings),
        ] {
            assert_eq!(escape_intent(state.0, state.1, state.2, state.3), intent);
        }
    }

    #[test]
    fn panel_shortcut_closes_open_drawer_and_only_opens_a_selected_agent() {
        assert_eq!(
            loadout_toggle(Some("agent"), true),
            Some(ShellIntent::CloseLoadout)
        );
        assert_eq!(loadout_toggle(None, true), Some(ShellIntent::CloseLoadout));
        assert_eq!(
            loadout_toggle(Some("agent"), false),
            Some(ShellIntent::AgentAction {
                agent_id: "agent".into(),
                action: AgentAction::Loadout
            })
        );
        assert_eq!(loadout_toggle(None, false), None);
    }
}
