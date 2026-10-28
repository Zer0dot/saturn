//! Existing user keymap, routed to opt-in controllers, not legacy canvas state.
use crate::models::{Action, KeyBinding, Keymap};
use dioxus::prelude::*;
#[cfg(any(target_arch = "wasm32", test))]
use saturn_app_client::surfaces::shell::AgentAction;
use saturn_app_client::surfaces::shell::ShellIntent;
use std::{cell::RefCell, rc::Rc};

#[derive(Clone)]
pub(super) struct Routes {
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub chat: EventHandler<ShellIntent>,
    pub navigation: EventHandler<ShellIntent>,
    pub configuration: EventHandler<ShellIntent>,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub selected: Option<String>,
    pub menu_open: bool,
    pub launcher_open: bool,
    pub loadout_open: bool,
}

impl Routes {
    fn escape(&self) {
        let intent = escape_intent(
            self.menu_open,
            self.launcher_open,
            self.loadout_open,
            self.selected.is_some(),
        );
        match intent {
            ShellIntent::NewChat => self.chat.call(intent),
            ShellIntent::Settings | ShellIntent::CloseLoadout => self.configuration.call(intent),
            _ => self.navigation.call(intent),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn dispatch(&self, action: Action) -> bool {
        match action {
            Action::ToggleNodesSidebar => self.navigation.call(ShellIntent::ToggleSidebar),
            Action::ToggleAgentLauncher => self.navigation.call(ShellIntent::ToggleLauncher),
            Action::CreateAgent => self.chat.call(ShellIntent::CreateAgent),
            Action::ToggleAgentPanel => {
                if let Some(intent) = loadout_toggle(self.selected.as_deref(), self.loadout_open) {
                    self.configuration.call(intent);
                }
            }
            Action::EscapeOrSettings => self.escape(),
            // These legacy canvas actions are intentionally unavailable, not
            // silently reinterpreted as a new product operation.
            Action::FitToViewport | Action::ToggleDevPanel => return false,
        }
        true
    }
}

pub(super) fn use_shortcuts(routes: Routes) -> EventHandler<()> {
    let keymap = use_context::<Signal<Keymap>>();
    // Listener lifetime is one mounted authenticated root. Update its callbacks
    // without retaining stale per-render EventHandlers or rebinding each key.
    let latest = use_hook(|| Rc::new(RefCell::new(routes.clone())));
    *latest.borrow_mut() = routes;
    let listener_routes = latest.clone();
    let _listener = use_hook(move || {
        #[cfg(target_arch = "wasm32")]
        {
            use wasm_bindgen::JsCast;
            let window = web_sys::window()?;
            let handle = Listener::new(window.unchecked_into(), move |event| {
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
                    snapshot.chat.call(ShellIntent::NewChat);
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
    EventHandler::new(move |_| {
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

/// Unlike the app-lifetime legacy helper, keep the Closure so logout/unmount
/// removes AND frees this listener; no forgotten closure retains old handlers.
#[cfg(target_arch = "wasm32")]
struct Listener {
    target: web_sys::EventTarget,
    callback: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}
#[cfg(target_arch = "wasm32")]
impl Listener {
    fn new(target: web_sys::EventTarget, handler: impl FnMut(web_sys::Event) + 'static) -> Self {
        use wasm_bindgen::JsCast;
        let callback = wasm_bindgen::closure::Closure::wrap(
            Box::new(handler) as Box<dyn FnMut(web_sys::Event)>
        );
        let _ = target.add_event_listener_with_callback_and_bool(
            "keydown",
            callback.as_ref().unchecked_ref(),
            true,
        );
        Self { target, callback }
    }
}
#[cfg(target_arch = "wasm32")]
impl Drop for Listener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        let _ = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        );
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
        assert!(matches!(
            escape_intent(true, true, true, true),
            ShellIntent::ToggleAgentMenu
        ));
        assert!(matches!(
            escape_intent(false, true, true, true),
            ShellIntent::ToggleLauncher
        ));
        assert!(matches!(
            escape_intent(false, false, true, true),
            ShellIntent::CloseLoadout
        ));
        assert!(matches!(
            escape_intent(false, false, false, true),
            ShellIntent::NewChat
        ));
        assert!(matches!(
            escape_intent(false, false, false, false),
            ShellIntent::Settings
        ));
    }

    #[test]
    fn panel_shortcut_closes_open_drawer_and_only_opens_a_selected_agent() {
        assert!(matches!(
            loadout_toggle(Some("agent"), true),
            Some(ShellIntent::CloseLoadout)
        ));
        assert!(matches!(
            loadout_toggle(None, true),
            Some(ShellIntent::CloseLoadout)
        ));
        assert!(
            matches!(loadout_toggle(Some("agent"), false), Some(ShellIntent::AgentAction { agent_id, action: AgentAction::Loadout }) if agent_id == "agent")
        );
        assert!(loadout_toggle(None, false).is_none());
    }
}
