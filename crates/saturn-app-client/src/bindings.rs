//! Shared settings controller for both shells. Only local edits write storage:
//! echoing another window's unordered JSON map can cause a storage event loop.
use crate::{
    helpers::{dom, storage},
    models::{Action, KeyBinding, Keymap},
    settings::KEYMAP_SETTINGS_KEY,
};
use dioxus::prelude::*;
use std::rc::Rc;
use wasm_bindgen::JsCast;

pub(crate) fn platform() -> (bool, bool) {
    #[cfg(target_arch = "wasm32")]
    if let Some(ua) = web_sys::window().and_then(|w| w.navigator().user_agent().ok()) {
        let desktop = ua
            .split_ascii_whitespace()
            .any(|part| part == "SaturnDesktop/1");
        return (desktop, desktop && ua.contains("Macintosh"));
    }
    (false, false)
}

fn load(desktop: bool) -> Keymap {
    Keymap::restore(
        storage::get_json(KEYMAP_SETTINGS_KEY).unwrap_or_default(),
        desktop,
    )
}

fn root() -> Option<web_sys::Element> {
    web_sys::window()?.document()?.document_element()
}

pub fn use_keymap() -> Signal<Keymap> {
    let (desktop, _) = use_hook(platform);
    let mut map = use_context_provider(|| Signal::new(load(desktop)));
    use_hook(move || {
        if !desktop {
            return None;
        }
        let window = web_sys::window()?;
        Some(Rc::new(dom::add_listener(
            window.unchecked_ref(),
            "storage",
            move |event| {
                let Ok(event) = event.dyn_into::<web_sys::StorageEvent>() else {
                    return;
                };
                if event.key().is_none_or(|key| key == KEYMAP_SETTINGS_KEY) {
                    map.set(load(true));
                }
            },
        )))
    });
    use_effect(move || {
        if desktop {
            if let (Some(html), Ok(data)) = (root(), serde_json::to_string(&map.read().bindings)) {
                let _ = html.set_attribute("data-saturn-keymap", &data);
            }
        }
    });
    map
}

#[derive(Clone, Copy)]
pub struct Editor {
    map: Signal<Keymap>,
    mac: bool,
    pub capturing: Signal<Option<Action>>,
    pub conflict: Signal<Option<String>>,
}

impl Editor {
    pub fn actions(&self) -> Vec<Action> {
        self.map.read().actions().collect()
    }
    pub fn display(&self, action: Action) -> String {
        let label = self.map.read().binding(action).display();
        if self.mac {
            label.replacen("Ctrl + ", "Cmd + ", 1)
        } else {
            label
        }
    }
    pub fn capture(mut self, action: Action) {
        self.capturing.set(Some(action));
        self.conflict.set(None);
    }
    fn finish(mut self) {
        self.capturing.set(None);
        self.conflict.set(None);
    }
    fn commit(mut self, map: Keymap) {
        storage::set_json(KEYMAP_SETTINGS_KEY, &map.bindings);
        self.map.set(map);
        self.finish();
    }
    pub fn reset(self) {
        let mut map = self.map.peek().clone();
        map.reset();
        self.commit(map);
    }
    fn key(mut self, action: Action, event: web_sys::Event) {
        event.stop_immediate_propagation();
        event.prevent_default();
        let Ok(event) = event.dyn_into::<web_sys::KeyboardEvent>() else {
            return;
        };
        let key = event.key();
        if event.repeat()
            || event.is_composing()
            || matches!(key.as_str(), "Shift" | "Control" | "Alt" | "Meta")
        {
            return;
        }
        if key == "Escape" {
            self.finish();
            return;
        }
        let binding = KeyBinding::new(
            key,
            event.ctrl_key() || event.meta_key(),
            event.shift_key(),
            event.alt_key(),
        );
        let mut next = self.map.peek().clone();
        match next.rebind(action, binding) {
            Ok(()) => self.commit(next),
            Err(other) => self
                .conflict
                .set(Some(format!("Already bound to {}", other.label()))),
        }
    }
}

pub fn use_editor() -> Editor {
    let (desktop, mac) = use_hook(platform);
    let editor = Editor {
        map: use_context(),
        mac,
        capturing: use_signal(|| None),
        conflict: use_signal(|| None),
    };
    let listener = use_hook(|| Rc::new(std::cell::RefCell::new(None)));
    let cleanup = listener.clone();
    use_effect(move || {
        listener.borrow_mut().take();
        let action = (editor.capturing)();
        if let Some(html) = root().filter(|_| desktop) {
            let _ = html.toggle_attribute_with_force("data-saturn-key-capture", action.is_some());
        }
        if let (Some(action), Some(window)) = (action, web_sys::window()) {
            *listener.borrow_mut() = Some(dom::add_listener_with_capture(
                window.unchecked_ref(),
                "keydown",
                true,
                move |event| editor.key(action, event),
            ));
        }
    });
    use_drop(move || {
        cleanup.borrow_mut().take();
        if let Some(html) = root().filter(|_| desktop) {
            let _ = html.remove_attribute("data-saturn-key-capture");
        }
    });
    editor
}
