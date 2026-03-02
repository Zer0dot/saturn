use wasm_bindgen::closure::Closure;
use wasm_bindgen::JsCast;

/// A handle to a registered event listener. Removes the listener on drop.
pub struct ListenerHandle {
    target: web_sys::EventTarget,
    event_name: &'static str,
    js_fn: js_sys::Function,
}

impl Drop for ListenerHandle {
    fn drop(&mut self) {
        let _ = self
            .target
            .remove_event_listener_with_callback(self.event_name, &self.js_fn);
    }
}

/// Register an event listener, returning a handle that removes it on drop.
pub fn add_listener(
    target: &web_sys::EventTarget,
    event_name: &'static str,
    handler: impl FnMut(web_sys::Event) + 'static,
) -> ListenerHandle {
    let closure = Closure::<dyn FnMut(web_sys::Event)>::new(handler);
    let js_fn: js_sys::Function = closure.as_ref().unchecked_ref::<js_sys::Function>().clone();
    let _ = target.add_event_listener_with_callback(event_name, &js_fn);
    closure.forget();
    ListenerHandle {
        target: target.clone(),
        event_name,
        js_fn,
    }
}
