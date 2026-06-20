use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

/// A handle to a registered event listener. Removes the listener on drop.
pub struct ListenerHandle {
    target: web_sys::EventTarget,
    event_name: &'static str,
    js_fn: js_sys::Function,
    capture: bool,
}

impl Drop for ListenerHandle {
    fn drop(&mut self) {
        // Removal must pass the same capture flag the listener was added with,
        // otherwise the browser treats it as a different registration and the
        // listener leaks.
        let _ = self.target.remove_event_listener_with_callback_and_bool(
            self.event_name,
            &self.js_fn,
            self.capture,
        );
    }
}

/// Register a bubble-phase event listener, returning a handle that removes it on drop.
pub fn add_listener(
    target: &web_sys::EventTarget,
    event_name: &'static str,
    handler: impl FnMut(web_sys::Event) + 'static,
) -> ListenerHandle {
    add_listener_with_capture(target, event_name, false, handler)
}

/// Register an event listener with an explicit capture flag. Capture-phase
/// listeners fire before any bubble-phase listener on an ancestor (including
/// `window`), so a capture-phase handler that calls `stop_immediate_propagation`
/// can consume an event before other window listeners or Dioxus's delegated
/// synthetic handlers ever see it.
pub fn add_listener_with_capture(
    target: &web_sys::EventTarget,
    event_name: &'static str,
    capture: bool,
    handler: impl FnMut(web_sys::Event) + 'static,
) -> ListenerHandle {
    let closure = Closure::<dyn FnMut(web_sys::Event)>::new(handler);
    let js_fn: js_sys::Function = closure.as_ref().unchecked_ref::<js_sys::Function>().clone();
    let _ = target.add_event_listener_with_callback_and_bool(event_name, &js_fn, capture);
    closure.forget();
    ListenerHandle {
        target: target.clone(),
        event_name,
        js_fn,
        capture,
    }
}
