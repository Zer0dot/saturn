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
        // Must match the capture flag from add time or the listener leaks.
        let _ = self.target.remove_event_listener_with_callback_and_bool(
            self.event_name,
            &self.js_fn,
            self.capture,
        );
    }
}

/// Revokes the blob preview URLs of removed draft attachments.
pub fn revoke_object_urls(files: &[crate::models::PendingFile]) {
    for file in files {
        if let Some(ref url) = file.preview_url {
            let _ = web_sys::Url::revoke_object_url(url);
        }
    }
}

/// Client-space point → canvas-relative offset; None if canvas isn't mounted.
pub fn client_to_canvas(client_x: f64, client_y: f64) -> Option<(f64, f64)> {
    let rect = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("canvas"))
        .map(|el| el.get_bounding_client_rect())?;
    Some(canvas_relative(client_x, client_y, rect.left(), rect.top()))
}

/// Pure client→canvas offset: subtract the canvas's client-space top-left.
pub fn canvas_relative(client_x: f64, client_y: f64, rect_left: f64, rect_top: f64) -> (f64, f64) {
    (client_x - rect_left, client_y - rect_top)
}

/// Register a bubble-phase listener; returned handle removes it on drop.
pub fn add_listener(
    target: &web_sys::EventTarget,
    event_name: &'static str,
    handler: impl FnMut(web_sys::Event) + 'static,
) -> ListenerHandle {
    add_listener_with_capture(target, event_name, false, handler)
}

/// Capture fires before bubble/window; pre-empts Dioxus's synthetic handlers.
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

/// Runs `f` once on the next animation frame.
pub fn next_frame(f: impl FnOnce() + 'static) {
    let cb = Closure::once(f);
    if let Some(window) = web_sys::window() {
        let _ = window.request_animation_frame(cb.as_ref().unchecked_ref());
    }
    cb.forget();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas_relative_subtracts_rect_origin() {
        // rect.top corrects the toolbar inset so placement lands at cursor.
        assert_eq!(canvas_relative(120.0, 80.0, 0.0, 48.0), (120.0, 32.0));
    }

    #[test]
    fn canvas_relative_zero_rect_is_identity() {
        assert_eq!(canvas_relative(300.0, 250.0, 0.0, 0.0), (300.0, 250.0));
    }
}
