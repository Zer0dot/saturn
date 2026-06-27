use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::helpers::dom::{add_listener, ListenerHandle};

/// Returns a counter that increments every `interval_ms` milliseconds,
/// forcing a re-render so time-dependent values (e.g. `relative_time`) recompute.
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

/// Whether a pending debounced autosave still needs to be flushed.
///
/// `latest` is the edit ticket of the most recent change; `persisted` is the
/// ticket whose save has already fired (or is in flight). A non-zero `latest`
/// that differs from `persisted` means an edit is still sitting behind the
/// debounce timer and would be lost if the page went away before the timer
/// elapsed. Pure so it can be unit-tested without a Dioxus/DOM runtime.
pub fn has_pending_save(latest: u32, persisted: u32) -> bool {
    latest != 0 && latest != persisted
}

/// Claim the one-time unmount flush for a component instance: returns `true`
/// for the first caller, `false` thereafter. Several debounce timers can still
/// be in flight when a component unmounts; each would otherwise POST the same
/// final graph state, so this collapses them to a single save. Pure so it can
/// be unit-tested without a Dioxus/DOM runtime.
pub fn claim_unmount_flush(flushed: &std::cell::Cell<bool>) -> bool {
    !flushed.replace(true)
}

/// Register `visibilitychange` (→ `document.hidden`) and `pagehide` listeners
/// that invoke `flush`, so a debounced autosave is persisted the instant the
/// page is backgrounded, tab-switched, or torn down instead of waiting out the
/// debounce timer — which never elapses once the tab is hidden, silently
/// dropping the pending edit.
///
/// `visibilitychange → hidden` is the reliable path: it fires on tab switch,
/// window minimize, and app switch while the page stays alive, so the flush's
/// async POST runs to completion. `pagehide` covers the unload / bfcache
/// transition (and unlike `beforeunload` it doesn't disable the back/forward
/// cache); a hard window-close mid-request still can't be guaranteed for an
/// async authenticated POST — that case is inherently best-effort.
///
/// `flush` is registered once (on first render), so it must read its decision
/// inputs from live signal handles at fire time — do NOT capture per-render
/// values into it; a stale capture would flush with outdated state if the
/// component is ever reused rather than remounted.
///
/// Listeners are removed when the calling component unmounts.
pub fn use_flush_on_hide(flush: impl FnMut() + 'static) {
    let handles: Rc<RefCell<Vec<ListenerHandle>>> = use_hook(|| Rc::new(RefCell::new(Vec::new())));

    // Register exactly once. `flush` reads live signal state at fire time
    // (see the doc above), so keeping the first render's closure is correct.
    {
        let handles = handles.clone();
        use_hook(move || {
            let flush: Rc<RefCell<dyn FnMut()>> = Rc::new(RefCell::new(flush));
            let window = web_sys::window().expect("no window");
            let document = window.document().expect("no document");
            let win_target: &web_sys::EventTarget = window.unchecked_ref();
            let doc_target: &web_sys::EventTarget = document.unchecked_ref();
            let mut h = handles.borrow_mut();

            // Tab switch / minimize / app switch / (most platforms) pre-close.
            // Only flush on the hidden transition, not when becoming visible.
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
            // Page being unloaded or entering the bfcache. (No `beforeunload`:
            // it can't reliably complete an async POST on a hard close anyway,
            // and registering it disables the back/forward cache in some
            // browsers — pagehide covers the same transition without that cost.)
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
        // Edited (ticket 3) but nothing persisted yet (0).
        assert!(has_pending_save(3, 0));
    }

    #[test]
    fn edit_past_last_save_is_pending() {
        // Saved up to ticket 2, then typed again (ticket 3) — flush needed.
        assert!(has_pending_save(3, 2));
    }

    #[test]
    fn already_persisted_is_not_pending() {
        // Latest edit already saved (or its save is in flight) — no flush.
        assert!(!has_pending_save(3, 3));
    }

    #[test]
    fn unmount_flush_claimed_exactly_once() {
        // First surviving debounce timer flushes; the rest are no-ops, so the
        // unmount produces a single POST regardless of how many were in flight.
        let flushed = std::cell::Cell::new(false);
        assert!(claim_unmount_flush(&flushed));
        assert!(!claim_unmount_flush(&flushed));
        assert!(!claim_unmount_flush(&flushed));
    }
}
