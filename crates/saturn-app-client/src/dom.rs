//! Browser access for the whole client. Off wasm every lookup is `None`, so callers
//! compile and server-render natively without their own cfg stubs.
use dioxus::prelude::*;
use std::{cell::RefCell, rc::Rc};
use wasm_bindgen::{closure::Closure, JsCast};

pub fn window() -> Option<web_sys::Window> {
    if cfg!(target_arch = "wasm32") {
        web_sys::window()
    } else {
        None
    }
}

pub fn document() -> Option<web_sys::Document> {
    window()?.document()
}

pub fn by_id(id: &str) -> Option<web_sys::Element> {
    document()?.get_element_by_id(id)
}

/// The page's `?query`; empty off wasm or when unreadable.
pub fn location_search() -> String {
    window()
        .and_then(|window| window.location().search().ok())
        .unwrap_or_default()
}

fn local_storage() -> Option<web_sys::Storage> {
    window()?.local_storage().ok().flatten()
}

/// The localStorage value for `key`; `None` off wasm or on any failure.
pub fn stored(key: &str) -> Option<String> {
    local_storage()?.get_item(key).ok().flatten()
}

pub fn store(key: &str, value: &str) -> bool {
    local_storage().is_some_and(|storage| storage.set_item(key, value).is_ok())
}

/// The mounted DOM element `id` as `T`, if present and of that type.
pub fn element<T: JsCast>(id: &str) -> Option<T> {
    by_id(id)?.dyn_into().ok()
}

/// Starts a clipboard write now, inside the user gesture; `None` where the
/// API is absent (insecure origins, some browsers).
pub fn write_clipboard(text: &str) -> Option<js_sys::Promise> {
    let navigator = window()?.navigator();
    let clipboard = js_sys::Reflect::get(navigator.as_ref(), &"clipboard".into()).ok()?;
    Some(
        clipboard
            .dyn_into::<web_sys::Clipboard>()
            .ok()?
            .write_text(text),
    )
}

pub async fn copy_text(text: &str) -> bool {
    match write_clipboard(text) {
        Some(promise) => wasm_bindgen_futures::JsFuture::from(promise).await.is_ok(),
        None => false,
    }
}

/// Window inner `(width, height)`; `fallback` for any unreadable dimension.
pub fn viewport(fallback: f64) -> (f64, f64) {
    let size = |value: Result<wasm_bindgen::JsValue, _>| {
        value
            .ok()
            .and_then(|value| value.as_f64())
            .unwrap_or(fallback)
    };
    window().map_or((fallback, fallback), |window| {
        (size(window.inner_width()), size(window.inner_height()))
    })
}

pub fn active() -> Option<web_sys::Element> {
    document()?.active_element()
}

pub(crate) fn capture(id: &str, pointer: i32, active: bool) {
    if let Some(element) = by_id(id) {
        let _ = if active {
            element.set_pointer_capture(pointer)
        } else {
            element.release_pointer_capture(pointer)
        };
    }
}

/// `performance.now()`; 0 off wasm.
pub(crate) fn now() -> f64 {
    window()
        .and_then(|window| window.performance())
        .map_or(0., |performance| performance.now())
}

/// Resolves with the rAF timestamp (same clock as [`now`]); at once off wasm.
pub(crate) async fn next_frame() -> f64 {
    let Some(window) = window() else {
        return f64::INFINITY;
    };
    let promise = js_sys::Promise::new(&mut |resolve, _| {
        let _ = window.request_animation_frame(&resolve);
    });
    wasm_bindgen_futures::JsFuture::from(promise)
        .await
        .ok()
        .and_then(|value| value.as_f64())
        .unwrap_or_else(now)
}

/// Runs `f` once on the next animation frame.
pub fn on_next_frame(f: impl FnOnce() + 'static) {
    if let Some(window) = window() {
        let _ = window.request_animation_frame(Closure::once_into_js(f).unchecked_ref());
    }
}

/// Runs `frame` on every animation frame until it returns false.
pub fn run_frames(mut frame: impl FnMut() -> bool + 'static) {
    type Callback = Rc<RefCell<Option<Closure<dyn FnMut()>>>>;
    fn schedule(callback: &Callback) {
        if let (Some(window), Some(closure)) = (window(), callback.borrow().as_ref()) {
            let _ = window.request_animation_frame(closure.as_ref().unchecked_ref());
        }
    }
    if window().is_none() {
        return;
    }
    let callback = Callback::default();
    let next = callback.clone();
    *callback.borrow_mut() = Some(Closure::new(move || {
        if frame() {
            schedule(&next);
        } else {
            // The closure owns its own cell; emptying it breaks the cycle.
            next.borrow_mut().take();
        }
    }));
    schedule(&callback);
}

/// Blocking `window.confirm`; false when the window is unavailable.
pub fn confirm(message: &str) -> bool {
    window()
        .and_then(|window| window.confirm_with_message(message).ok())
        .unwrap_or(false)
}

/// Shows or hides popover `id`; false when it already was, or is missing. Hold
/// no signal guard: closing moves focus, which runs handlers synchronously.
pub fn set_popover(id: &str, open: bool) -> bool {
    let Some(popover) = by_id(id) else {
        return false;
    };
    if popover.matches(":popover-open").unwrap_or(false) == open {
        return false;
    }
    let method = if open { "showPopover" } else { "hidePopover" };
    let _ = js_sys::Reflect::get(&popover, &method.into())
        .and_then(|method| method.dyn_into::<js_sys::Function>())
        .and_then(|method| method.call0(&popover));
    true
}

pub(crate) async fn sleep(ms: u32) {
    if window().is_some() {
        gloo_timers::future::TimeoutFuture::new(ms).await;
    }
}

/// A write guard notifies even when unchanged, so compare first. A dropped
/// signal (observer outliving its scope) is left alone.
pub(crate) fn set_if_changed<T: PartialEq + 'static>(mut signal: Signal<T>, next: T) {
    if signal.try_peek().is_ok_and(|current| *current != next) {
        if let Ok(mut current) = signal.try_write() {
            *current = next;
        }
    }
}

/// A DOM event listener that is removed when dropped.
pub struct Listener {
    target: web_sys::EventTarget,
    kind: &'static str,
    capture: bool,
    callback: Closure<dyn FnMut(web_sys::Event)>,
}

impl Listener {
    pub fn new<E: JsCast>(
        target: &web_sys::EventTarget,
        kind: &'static str,
        capture: bool,
        mut handle: impl FnMut(E) + 'static,
    ) -> Self {
        let callback = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
            handle(e.unchecked_into())
        });
        let _ = target.add_event_listener_with_callback_and_bool(
            kind,
            callback.as_ref().unchecked_ref(),
            capture,
        );
        Self {
            target: target.clone(),
            kind,
            capture,
            callback,
        }
    }
}

/// Registers a bubble-phase listener; the handle removes it on drop.
pub fn add_listener(
    target: &web_sys::EventTarget,
    kind: &'static str,
    handler: impl FnMut(web_sys::Event) + 'static,
) -> Listener {
    Listener::new(target, kind, false, handler)
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.target.remove_event_listener_with_callback_and_bool(
            self.kind,
            self.callback.as_ref().unchecked_ref(),
            self.capture,
        );
    }
}

/// A `ResizeObserver` that disconnects when dropped.
pub struct ResizeWatch {
    observer: web_sys::ResizeObserver,
    _callback: Closure<dyn FnMut(js_sys::Array, web_sys::ResizeObserver)>,
}

impl ResizeWatch {
    pub fn new(
        targets: &[&web_sys::Element],
        mut on_change: impl FnMut(js_sys::Array) + 'static,
    ) -> Option<Self> {
        let callback = Closure::new(move |entries, _: web_sys::ResizeObserver| on_change(entries));
        let observer = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()).ok()?;
        for target in targets {
            observer.observe(target);
        }
        Some(Self {
            observer,
            _callback: callback,
        })
    }
}

impl Drop for ResizeWatch {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

/// Holds the watch `make` builds for `key`, rebuilding it when `key` changes.
pub(crate) fn use_resize_watch<K: PartialEq + Clone + 'static>(
    key: K,
    make: impl Fn(&K) -> Option<ResizeWatch> + 'static,
) {
    let slot = use_hook(|| Rc::new(RefCell::new(None::<ResizeWatch>)));
    use_effect(use_reactive((&key,), move |(key,)| {
        *slot.borrow_mut() = make(&key);
    }));
}
