use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener, ListenerHandle};

/// Returns a counter that increments every `interval_ms` ms, forcing a
/// re-render so time-dependent values (e.g. `relative_time`) recompute.
pub fn use_tick(interval_ms: u32) -> u64 {
    let mut tick = use_signal(|| 0u64);
    use_future(move || async move {
        let mut count = 0u64;
        loop {
            gloo_timers::future::TimeoutFuture::new(interval_ms).await;
            count += 1;
            tick.set(count);
        }
    });
    tick()
}

/// Whether a debounced autosave is still unflushed: non-zero `latest` edit
/// ticket differing from the `persisted` (saved/in-flight) ticket.
pub fn has_pending_save(latest: u32, persisted: u32) -> bool {
    latest != 0 && latest != persisted
}

/// Claim the one-time unmount flush: `true` for the first caller only —
/// collapses multiple in-flight debounce timers to a single save POST.
pub fn claim_unmount_flush(flushed: &std::cell::Cell<bool>) -> bool {
    !flushed.replace(true)
}

/// Flushes a debounced autosave on `visibilitychange → hidden` / `pagehide`
/// (best-effort on hard close). `flush` is registered once, so it MUST read
/// live signal state at fire time — per-render captures go stale on
/// component reuse. Listeners removed on unmount.
pub fn use_flush_on_hide(flush: impl FnMut() + 'static) {
    let handles: Rc<RefCell<Vec<ListenerHandle>>> = use_hook(|| Rc::new(RefCell::new(Vec::new())));

    {
        let handles = handles.clone();
        use_hook(move || {
            let flush: Rc<RefCell<dyn FnMut()>> = Rc::new(RefCell::new(flush));
            let window = web_sys::window().expect("no window");
            let document = window.document().expect("no document");
            let win_target: &web_sys::EventTarget = window.unchecked_ref();
            let doc_target: &web_sys::EventTarget = document.unchecked_ref();
            let mut h = handles.borrow_mut();

            // Flush only on the hidden transition, not when becoming visible.
            {
                let flush = flush.clone();
                let document = document.clone();
                h.push(add_listener(doc_target, "visibilitychange", move |_| {
                    if document.hidden() {
                        if let Ok(mut f) = flush.try_borrow_mut() {
                            f();
                        }
                    }
                }));
            }
            // Unload/bfcache path, not beforeunload: that disables bfcache in
            // some browsers and can't complete an async POST on hard close.
            {
                let flush = flush.clone();
                h.push(add_listener(win_target, "pagehide", move |_| {
                    if let Ok(mut f) = flush.try_borrow_mut() {
                        f();
                    }
                }));
            }
        });
    }

    {
        let handles = handles.clone();
        use_drop(move || handles.borrow_mut().clear());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_edits_nothing_to_flush() {
        // Ticket 0 = no edit has ever happened.
        assert!(!has_pending_save(0, 0));
    }

    #[test]
    fn fresh_edit_is_pending() {
        assert!(has_pending_save(3, 0));
    }

    #[test]
    fn edit_past_last_save_is_pending() {
        assert!(has_pending_save(3, 2));
    }

    #[test]
    fn already_persisted_is_not_pending() {
        assert!(!has_pending_save(3, 3));
    }

    #[test]
    fn unmount_flush_claimed_exactly_once() {
        // First timer flushes; the rest no-op — one POST per unmount.
        let flushed = std::cell::Cell::new(false);
        assert!(claim_unmount_flush(&flushed));
        assert!(!claim_unmount_flush(&flushed));
        assert!(!claim_unmount_flush(&flushed));
    }
}
