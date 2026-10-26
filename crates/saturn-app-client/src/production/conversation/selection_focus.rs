//! Explicit selection only; pending focus follows composer readiness, not a deadline.
use super::actions::Actions;
use dioxus::prelude::*;

pub(super) fn use_selection_focus(actions: Actions) -> EventHandler<String> {
    #[cfg(target_arch = "wasm32")]
    {
        use std::{cell::RefCell, rc::Rc};
        use wasm_bindgen::{closure::Closure, JsCast};
        let state = use_hook(|| Rc::new(RefCell::new(Pending::default())));
        let watched = state.clone();
        let watch = use_hook(move || {
            let weak = Rc::downgrade(&watched);
            let callback = Closure::wrap(Box::new(
                move |_: js_sys::Array, observer: web_sys::MutationObserver| {
                    if weak.upgrade().is_none_or(|state| attempt(&state, actions)) {
                        observer.disconnect();
                    }
                },
            )
                as Box<dyn FnMut(js_sys::Array, web_sys::MutationObserver)>);
            let observer = web_sys::MutationObserver::new(callback.as_ref().unchecked_ref()).ok();
            Rc::new(Watch {
                observer,
                _callback: callback,
            })
        });
        let (mounted, mounted_watch) = (state.clone(), watch.clone());
        use_drop(move || {
            mounted.borrow_mut().alive = false;
            mounted.borrow_mut().request = None;
            mounted_watch.disconnect();
        });
        let (interactions, interaction_watch) = (state.clone(), watch.clone());
        let _listeners = use_hook(move || {
            let Some(document) = web_sys::window().and_then(|window| window.document()) else {
                return Rc::new(Vec::new());
            };
            let target = document.unchecked_into();
            Rc::new(
                ["pointerdown", "keydown"]
                    .into_iter()
                    .map(|event| {
                        let (state, watch) = (interactions.clone(), interaction_watch.clone());
                        crate::helpers::dom::add_listener_with_capture(
                            &target,
                            event,
                            true,
                            move |_| {
                                let mut state = state.borrow_mut();
                                state.interaction = state.interaction.wrapping_add(1);
                                state.request = None;
                                watch.disconnect();
                            },
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        });
        EventHandler::new(move |agent: String| {
            let session = actions.flow.peek().session.clone();
            if !state.borrow().alive
                || session.user.is_none()
                || actions.ui.peek().selected_node.as_ref() != Some(&agent)
            {
                return;
            }
            let Some(document) = web_sys::window().and_then(|window| window.document()) else {
                return;
            };
            {
                let mut state = state.borrow_mut();
                state.serial = state.serial.wrapping_add(1);
                state.request = Some(Request {
                    serial: state.serial,
                    interaction: state.interaction,
                    session,
                    agent,
                    origin: document.active_element(),
                });
            }
            watch.observe(&document);
            if attempt(&state, actions) {
                watch.disconnect();
            }
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = actions;
        EventHandler::new(|_: String| {})
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone)]
struct Request {
    serial: u64,
    interaction: u64,
    session: super::flow::Session,
    agent: String,
    origin: Option<web_sys::Element>,
}
#[cfg(target_arch = "wasm32")]
struct Pending {
    serial: u64,
    interaction: u64,
    alive: bool,
    request: Option<Request>,
}
#[cfg(target_arch = "wasm32")]
impl Default for Pending {
    fn default() -> Self {
        Self {
            serial: 0,
            interaction: 0,
            alive: true,
            request: None,
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn attempt(state: &std::rc::Rc<std::cell::RefCell<Pending>>, actions: Actions) -> bool {
    use wasm_bindgen::JsCast;
    let Some(request) = state.borrow().request.clone() else {
        return true;
    };
    let current = state.borrow();
    let valid = current_request(
        request.serial,
        current.serial,
        request.interaction,
        current.interaction,
        current.alive,
    ) && actions.session_current(&request.session)
        && actions.ui.peek().selected_node.as_ref() == Some(&request.agent)
        && actions.send_capable(&request.agent);
    drop(current);
    if !valid {
        state.borrow_mut().request = None;
        return true;
    }
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return false;
    };
    let Some(input) = document
        .get_element_by_id("production-composer-text")
        .and_then(|element| element.dyn_into::<web_sys::HtmlTextAreaElement>().ok())
    else {
        return false;
    };
    let owner = format!("{}:{}", request.session.revision, request.agent);
    if input.get_attribute("data-composer-owner").as_deref() != Some(&owner)
        || !input.is_connected()
        || input.read_only()
        || input.disabled()
        || input.get_bounding_client_rect().height() == 0.
        || input.closest("[inert]").ok().flatten().is_some()
        || document
            .query_selector("dialog[open]")
            .ok()
            .flatten()
            .is_some()
    {
        return false;
    }
    if let Some(active) = document.active_element() {
        if active != input.clone().unchecked_into::<web_sys::Element>()
            && request.origin.as_ref() != Some(&active)
            && active
                .closest("input,textarea,select,[contenteditable='true']")
                .ok()
                .flatten()
                .is_some()
        {
            state.borrow_mut().request = None;
            return true;
        }
    }
    let options = web_sys::FocusOptions::new();
    options.set_prevent_scroll(true);
    if input.focus_with_options(&options).is_ok() {
        state.borrow_mut().request = None;
        return true;
    }
    false
}

#[cfg(target_arch = "wasm32")]
struct Watch {
    observer: Option<web_sys::MutationObserver>,
    _callback: wasm_bindgen::closure::Closure<dyn FnMut(js_sys::Array, web_sys::MutationObserver)>,
}
#[cfg(target_arch = "wasm32")]
impl Watch {
    fn disconnect(&self) {
        if let Some(observer) = &self.observer {
            observer.disconnect();
        }
    }
    fn observe(&self, document: &web_sys::Document) {
        self.disconnect();
        let Some(observer) = &self.observer else {
            return;
        };
        let input = web_sys::MutationObserverInit::new();
        input.set_child_list(true);
        input.set_subtree(true);
        input.set_attributes(true);
        input.set_attribute_filter(&js_sys::Array::of4(
            &"readonly".into(),
            &"disabled".into(),
            &"data-composer-owner".into(),
            &"style".into(),
        ));
        if let Ok(Some(slot)) = document.query_selector(".ui-shell-composer") {
            let _ = observer.observe_with_options(&slot, &input);
        }
        let boundary = web_sys::MutationObserverInit::new();
        boundary.set_attributes(true);
        boundary.set_attribute_filter(&js_sys::Array::of4(
            &"inert".into(),
            &"class".into(),
            &"style".into(),
            &"data-phase".into(),
        ));
        for selector in [".ui-shell", ".ui-shell-product", ".ui-shell-main"] {
            if let Ok(Some(node)) = document.query_selector(selector) {
                let _ = observer.observe_with_options(&node, &boundary);
            }
        }
        let mount = web_sys::MutationObserverInit::new();
        mount.set_child_list(true);
        mount.set_attributes(true);
        mount.set_attribute_filter(&js_sys::Array::of4(
            &"inert".into(),
            &"class".into(),
            &"style".into(),
            &"data-phase".into(),
        ));
        if let Ok(Some(main)) = document.query_selector(".ui-shell-main") {
            let _ = observer.observe_with_options(&main, &mount);
        }
        let dialog = web_sys::MutationObserverInit::new();
        dialog.set_attributes(true);
        dialog.set_attribute_filter(&js_sys::Array::of1(&"open".into()));
        if let Ok(dialogs) = document.query_selector_all("dialog[open]") {
            for index in 0..dialogs.length() {
                if let Some(node) = dialogs.item(index) {
                    let _ = observer.observe_with_options(&node, &dialog);
                    if let Some(parent) = node.parent_node() {
                        let _ = observer.observe_with_options(&parent, &mount);
                    }
                }
            }
        }
    }
}
#[cfg(target_arch = "wasm32")]
impl Drop for Watch {
    fn drop(&mut self) {
        self.disconnect();
    }
}

#[cfg(any(target_arch = "wasm32", test))]
fn current_request(expected: u64, current: u64, before: u64, now: u64, alive: bool) -> bool {
    alive && expected == current && before == now
}
#[cfg(test)]
mod tests {
    use super::current_request;
    #[test]
    fn pending_readiness_has_no_expiry_but_a_later_intent_or_interaction_cancels_it() {
        for _ready_transition in 0..1000 {
            assert!(current_request(2, 2, 9, 9, true));
        }
        assert!(!current_request(1, 2, 9, 9, true));
        assert!(!current_request(2, 2, 9, 10, true));
        assert!(!current_request(2, 2, 9, 9, false));
    }
}
