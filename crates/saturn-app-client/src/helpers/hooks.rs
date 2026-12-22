use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dioxus::prelude::*;

use saturn_app_client::dom::{add_listener, run_frames, window, Listener};
use wasm_bindgen::JsCast;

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
pub fn claim_unmount_flush(flushed: &Cell<bool>) -> bool {
    !flushed.replace(true)
}

/// Reads false once the component that created it has unmounted.
#[derive(Clone)]
pub struct Mounted(Rc<Cell<bool>>);

impl Mounted {
    pub fn get(&self) -> bool {
        self.0.get()
    }
}

/// One [`Mounted`] per component instance, stable across renders.
pub fn use_mounted() -> Mounted {
    let flag = use_hook(|| Rc::new(Cell::new(true)));
    let on_unmount = flag.clone();
    use_drop(move || on_unmount.set(false));
    Mounted(flag)
}

/// Sets a signal unless the component that owns it has unmounted.
pub fn set_if_mounted<T: 'static>(mut signal: Signal<T>, value: T) {
    if let Ok(mut current) = signal.try_write() {
        *current = value;
    }
}

/// Listens on the window from mount to unmount, ignoring events that are not an
/// `E` (autofill sends key events that are not `KeyboardEvent`s). `handler` is
/// registered once, so it MUST read live signal state.
pub fn use_window_listener<E: JsCast + 'static>(
    kind: &'static str,
    mut handler: impl FnMut(E) + 'static,
) {
    let slot = use_hook(|| Rc::new(RefCell::new(None::<Listener>)));
    let mut handle = Some(move |event: web_sys::Event| {
        if let Ok(event) = event.dyn_into::<E>() {
            handler(event);
        }
    });
    use_effect(move || {
        if let (Some(window), Some(handle)) = (window(), handle.take()) {
            *slot.borrow_mut() = Some(add_listener(&window, kind, handle));
        }
    });
}

/// Runs `frame` on every animation frame until the component unmounts.
pub fn use_frame_loop(mut frame: impl FnMut() + 'static) {
    let mounted = use_mounted();
    use_hook(move || {
        run_frames(move || {
            let live = mounted.get();
            if live {
                frame();
            }
            live
        })
    });
}

/// Calls `cb` only while `mounted`'s component is mounted. Teardown is
/// depth-first, so this covers any handler owned by an ancestor (a prop).
pub fn call_if_mounted<A: 'static>(mounted: &Mounted, cb: EventHandler<A>, arg: A) {
    if mounted.get() {
        cb.call(arg);
    }
}

/// Flushes a debounced autosave on `visibilitychange → hidden` / `pagehide`
/// (best-effort on hard close). `flush` is registered once, so it MUST read
/// live signal state at fire time — per-render captures go stale on
/// component reuse. Listeners removed on unmount.
pub fn use_flush_on_hide(flush: impl FnMut() + 'static) {
    use_hook(move || {
        let flush: Rc<RefCell<dyn FnMut()>> = Rc::new(RefCell::new(flush));
        let fire = move || {
            if let Ok(mut f) = flush.try_borrow_mut() {
                f();
            }
        };
        let window = web_sys::window().expect("no window");
        let document = window.document().expect("no document");
        let on_hidden = fire.clone();
        let doc = document.clone();
        // Flush only on the hidden transition, not when becoming visible.
        let visibility = add_listener(&document, "visibilitychange", move |_| {
            if doc.hidden() {
                on_hidden();
            }
        });
        // Unload/bfcache path, not beforeunload: that disables bfcache in
        // some browsers and can't complete an async POST on hard close.
        let pagehide = add_listener(&window, "pagehide", move |_| fire());
        Rc::new([visibility, pagehide])
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;

    thread_local! {
        static STASH: RefCell<Option<(Mounted, EventHandler<()>)>> = const { RefCell::new(None) };
        static HITS: Cell<u32> = const { Cell::new(0) };
    }

    static SHOW: GlobalSignal<bool> = Signal::global(|| true);
    static BUMP: GlobalSignal<u32> = Signal::global(|| 0);

    #[component]
    fn Child(on_saved: EventHandler<()>) -> Element {
        let mounted = use_mounted();
        let _ = BUMP();
        STASH.with(|s| *s.borrow_mut() = Some((mounted, on_saved)));
        rsx! { div {} }
    }

    // Handler is built here, so it dies with this scope — not with `Child`.
    #[component]
    fn Owner() -> Element {
        rsx! {
            Child { on_saved: move |_| HITS.with(|h| h.set(h.get() + 1)) }
        }
    }

    #[component]
    fn Root() -> Element {
        rsx! {
            if SHOW() {
                Owner {}
            }
        }
    }

    fn stashed_call() {
        STASH.with(|s| {
            let borrowed = s.borrow();
            let (mounted, cb) = borrowed.as_ref().expect("child rendered");
            call_if_mounted(mounted, *cb, ());
        });
    }

    // A per-render flag would leave later renders' handles stuck true.
    #[test]
    fn re_rendered_handle_still_flips_on_unmount() {
        let mut dom = VirtualDom::new(Root);
        dom.rebuild_in_place();
        dom.in_runtime(|| *BUMP.write() += 1);
        dom.render_immediate(&mut NoOpMutations);

        dom.in_runtime(|| *SHOW.write() = false);
        dom.render_immediate(&mut NoOpMutations);
        stashed_call();
        assert_eq!(HITS.with(|h| h.get()), 0);
    }

    #[test]
    fn guarded_call_survives_owner_unmount() {
        let mut dom = VirtualDom::new(Root);
        dom.rebuild_in_place();
        stashed_call();
        assert_eq!(HITS.with(|h| h.get()), 1);

        dom.in_runtime(|| *SHOW.write() = false);
        dom.render_immediate(&mut NoOpMutations);
        // Unguarded, this panics: the handler's generational box is gone.
        stashed_call();
        assert_eq!(HITS.with(|h| h.get()), 1);
    }

    #[test]
    fn pending_save_needs_an_edit_past_the_persisted_ticket() {
        // Ticket 0 = no edit has ever happened.
        for (latest, persisted, pending) in
            [(0, 0, false), (3, 0, true), (3, 2, true), (3, 3, false)]
        {
            assert_eq!(
                has_pending_save(latest, persisted),
                pending,
                "{latest} {persisted}"
            );
        }
    }

    #[test]
    fn unmount_flush_claimed_exactly_once() {
        // First timer flushes; the rest no-op — one POST per unmount.
        let flushed = Cell::new(false);
        assert!(claim_unmount_flush(&flushed));
        assert!(!claim_unmount_flush(&flushed));
        assert!(!claim_unmount_flush(&flushed));
    }
}
