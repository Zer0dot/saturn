//! The single notification path for every UI. Shared toast deadlines stay at
//! the root; the visible top-right stack follows native dialogs. Every notice
//! expires after `VISIBLE_MS` and offers the same close X for early dismissal.

use dioxus::prelude::*;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

use crate::models::{Toast, ToastKind, ToastState};
use saturn_app_client::ui::DialogNotificationHost;

/// How long a toast stays fully visible before the fade-out begins.
const VISIBLE_MS: f64 = 5000.0;
/// Fade-out duration; must match the `duration-300` transition on the toast.
const FADE_MS: f64 = 300.0;
/// Top-right, below the 65px production header (and the legacy toolbar), so
/// the stack never covers the avatar/name or header actions.
const STACK_CLASS: &str =
    "fixed right-4 z-[10001] flex flex-col gap-2 items-end pointer-events-none";
const STACK_STYLE: &str = "top: 4.5rem; right: 1rem;";

pub fn use_dialog_notification_host() {
    let mut toasts = use_context::<Signal<ToastState>>();
    let opened = use_callback(move |token| toasts.write().open_dialog_host(token));
    let closed = use_callback(move |token: String| toasts.write().close_dialog_host(&token));
    let viewport = use_callback(move |token| rsx! { ToastViewport { host: Some(token) } });
    use_context_provider(|| DialogNotificationHost {
        opened,
        closed,
        viewport,
    });
}

fn later(delay_ms: i32, action: impl FnOnce() + 'static) {
    #[cfg(target_arch = "wasm32")]
    {
        let Some(win) = web_sys::window() else { return };
        let callback = wasm_bindgen::closure::Closure::once(action);
        let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
            callback.as_ref().unchecked_ref(),
            delay_ms,
        );
        callback.forget();
    }
    #[cfg(all(not(target_arch = "wasm32"), test))]
    tests::schedule(delay_ms, Box::new(action));
    #[cfg(all(not(target_arch = "wasm32"), not(test)))]
    let _ = (delay_ms, action);
}

/// Early dismissal shares the expiry path: fade, then remove this exact id.
fn dismiss(mut toasts: Signal<ToastState>, toast_id: u64) {
    if !toasts.write().begin_exit(toast_id) {
        return;
    }
    later(FADE_MS as i32, move || {
        if let Ok(mut state) = toasts.try_write() {
            state.remove(toast_id);
        }
    });
}

#[component]
pub fn Toasts() -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let ids: Vec<u64> = toasts.read().toasts.iter().map(|toast| toast.id).collect();
    rsx! {
        for id in ids { ToastLifecycle { id, key: "{id}" } }
        ToastViewport {}
    }
}

#[component]
fn ToastLifecycle(id: u64) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    // This keyed owner never moves into a dialog: switching viewports cannot restart it.
    use_hook(move || {
        #[cfg(test)]
        tests::mounted(id);
        later(VISIBLE_MS as i32, move || {
            if let Ok(mut state) = toasts.try_write() {
                state.begin_exit(id);
            }
        });
        later((VISIBLE_MS + FADE_MS) as i32, move || {
            if let Ok(mut state) = toasts.try_write() {
                state.remove(id);
            }
        });
    });
    rsx! {}
}

#[component]
fn ToastViewport(#[props(default)] host: Option<String>) -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let state = toasts.read();
    if state.active_dialog_host() != host.as_deref() {
        return rsx! {};
    }
    let list = state.toasts.clone();
    drop(state);
    rsx! {
        div {
            class: STACK_CLASS,
            style: STACK_STYLE,
            aria_live: "polite",
            "data-toast-host": host.as_deref().unwrap_or("root"),
            // A fixed child can lie outside the dialog's rectangle without being a backdrop click.
            onpointerdown: move |event| event.stop_propagation(),
            onpointerup: move |event| event.stop_propagation(),
            for toast in list { ToastItem { key: "{toast.id}", toast } }
        }
    }
}

#[component]
fn ToastItem(toast: Toast) -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let toast_id = toast.id;
    let exiting = toasts.read().is_exiting(toast_id);
    let (bg, border, icon) = match toast.kind {
        ToastKind::Info => ("bg-gray-800", "border-gray-600", "ℹ"),
        ToastKind::Success => ("bg-emerald-800", "border-emerald-600", "✓"),
        ToastKind::Error => ("bg-rose-900", "border-rose-600", "✕"),
    };
    rsx! {
        div {
            class: "{bg} {border} border rounded-lg shadow-xl px-4 py-3 min-w-[280px] max-w-[420px] pointer-events-auto flex items-start gap-3 animate-[slide-in_150ms_ease-out] transition-opacity duration-300 ease-out",
            class: if exiting { "opacity-0" } else { "opacity-100" },
            style: "min-width: min(280px, calc(100vw - 2rem)); max-width: min(420px, calc(100vw - 2rem));",
            "data-toast-id": toast_id.to_string(),
            span { class: "text-sm font-bold flex-shrink-0", "{icon}" }
            span { class: "flex-1 text-sm text-gray-100", style: "min-width: 0; overflow-wrap: anywhere; white-space: pre-line;", "{toast.message}" }
            button {
                r#type: "button",
                class: "text-gray-400 hover:text-gray-100 text-xs flex-shrink-0",
                aria_label: "Dismiss notification",
                title: "Dismiss",
                onclick: move |_| dismiss(toasts, toast_id),
                "×"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dioxus::dioxus_core::NoOpMutations;
    use std::cell::{Cell, RefCell};

    type Timer = (i32, Box<dyn FnOnce()>);
    thread_local! {
        static STATE: Cell<Option<Signal<ToastState>>> = const { Cell::new(None) };
        static BRIDGE: Cell<Option<DialogNotificationHost>> = const { Cell::new(None) };
        static MOUNTS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
        static TIMERS: RefCell<Vec<Timer>> = RefCell::new(Vec::new());
    }
    pub(super) fn mounted(id: u64) {
        MOUNTS.with(|mounts| mounts.borrow_mut().push(id));
    }
    pub(super) fn schedule(delay_ms: i32, action: Box<dyn FnOnce()>) {
        TIMERS.with(|timers| timers.borrow_mut().push((delay_ms, action)));
    }
    fn take_timers() -> Vec<Timer> {
        TIMERS.with(|timers| std::mem::take(&mut *timers.borrow_mut()))
    }
    fn root() -> Element {
        let state = use_context_provider(|| {
            let mut state = ToastState::default();
            for id in [1, 2] {
                state.toasts.push(Toast {
                    id,
                    kind: ToastKind::Success,
                    message: format!("notice {id}"),
                });
            }
            Signal::new(state)
        });
        use_dialog_notification_host();
        STATE.with(|slot| slot.set(Some(state)));
        let bridge: DialogNotificationHost = consume_context();
        BRIDGE.with(|slot| slot.set(Some(bridge)));
        rsx! { Toasts {} {bridge.viewport.call("settings".into())} {bridge.viewport.call("nested".into())} }
    }
    fn html(dom: &mut VirtualDom) -> String {
        dom.render_immediate(&mut NoOpMutations);
        dioxus_ssr::render(dom)
    }

    fn stack_root() -> Element {
        let state = use_context_provider(|| Signal::new(ToastState::default()));
        STATE.with(|slot| slot.set(Some(state)));
        rsx! { Toasts {} }
    }

    #[test]
    fn every_notice_kind_uses_the_top_right_stack_close_x_and_expires() {
        take_timers();
        let mut dom = VirtualDom::new(stack_root);
        dom.rebuild_in_place();
        let mut state = STATE.with(Cell::get).unwrap();
        dom.in_runtime(|| {
            let mut toasts = state.write();
            toasts.push(ToastKind::Info, "info");
            toasts.push(ToastKind::Success, "success");
            toasts.push(ToastKind::Error, "error");
        });
        let snapshot = html(&mut dom);
        assert!(snapshot.contains(&format!("style=\"{STACK_STYLE}\"")));
        assert!(STACK_STYLE.starts_with("top:") && STACK_CLASS.contains("right-4"));
        assert!(
            !snapshot.contains("bottom-"),
            "no bottom-anchored stack remains"
        );
        assert_eq!(
            snapshot
                .matches("aria-label=\"Dismiss notification\"")
                .count(),
            3
        );
        let mut timers = take_timers();
        let delays: Vec<i32> = timers.iter().map(|(delay, _)| *delay).collect();
        let (visible, gone) = (VISIBLE_MS as i32, (VISIBLE_MS + FADE_MS) as i32);
        assert_eq!(delays, [visible, gone, visible, gone, visible, gone]);
        timers.sort_by_key(|(delay, _)| *delay);
        let removals = timers.split_off(3);
        for (_, action) in timers {
            dom.in_runtime(action);
        }
        let exiting = state.read();
        assert_eq!(exiting.toasts.len(), 3);
        assert!(exiting
            .toasts
            .iter()
            .all(|toast| exiting.is_exiting(toast.id)));
        drop(exiting);
        for (_, action) in removals {
            dom.in_runtime(action);
        }
        assert!(state.read().toasts.is_empty(), "every kind expires");
        assert!(!html(&mut dom).contains("data-toast-id"));
    }

    #[test]
    fn close_x_fades_then_removes_only_its_notice() {
        take_timers();
        let mut dom = VirtualDom::new(stack_root);
        dom.rebuild_in_place();
        let mut state = STATE.with(Cell::get).unwrap();
        let (first, second) = dom.in_runtime(|| {
            let mut toasts = state.write();
            (
                toasts.push_with_id(ToastKind::Error, "first"),
                toasts.push_with_id(ToastKind::Info, "second"),
            )
        });
        html(&mut dom);
        take_timers();
        dom.in_runtime(|| dismiss(state, first));
        assert!(state.read().is_exiting(first));
        assert!(html(&mut dom).contains("opacity-0"));
        let timers = take_timers();
        assert_eq!(
            timers.iter().map(|(delay, _)| *delay).collect::<Vec<_>>(),
            [FADE_MS as i32]
        );
        for (_, action) in timers {
            dom.in_runtime(action);
        }
        dom.in_runtime(|| dismiss(state, first));
        assert!(
            take_timers().is_empty(),
            "a removed notice cannot be dismissed twice"
        );
        let ids: Vec<u64> = state.read().toasts.iter().map(|toast| toast.id).collect();
        assert_eq!(ids, [second]);
        assert!(!state.read().is_exiting(second));
    }

    #[test]
    fn reactive_viewport_moves_once_without_remounting_deadlines_or_losing_exiting_ids() {
        MOUNTS.with(|mounts| mounts.borrow_mut().clear());
        let mut dom = VirtualDom::new(root);
        dom.rebuild_in_place();
        let mut state = STATE.with(Cell::get).unwrap();
        let bridge = BRIDGE.with(Cell::get).unwrap();
        assert!(html(&mut dom).contains("data-toast-host=\"root\""));
        for token in ["settings", "nested", "settings"] {
            dom.in_runtime(|| bridge.opened.call(token.into()));
        }
        let snapshot = html(&mut dom);
        assert!(snapshot.contains("data-toast-host=\"nested\""));
        assert_eq!(snapshot.matches("data-toast-id=\"1\"").count(), 1);
        dom.in_runtime(|| {
            state.write().begin_exit(1);
        });
        assert!(html(&mut dom).contains("opacity-0"));
        dom.in_runtime(|| bridge.closed.call("nested".into()));
        assert!(html(&mut dom).contains("data-toast-host=\"settings\""));
        assert!(state.read().is_exiting(1));
        dom.in_runtime(|| bridge.closed.call("settings".into()));
        let snapshot = html(&mut dom);
        assert!(snapshot.contains("data-toast-host=\"root\""));
        assert_eq!(snapshot.matches("data-toast-id=\"2\"").count(), 1);
        MOUNTS.with(|mounts| assert_eq!(&*mounts.borrow(), &[1, 2]));
        dom.in_runtime(|| state.write().remove(1));
        let snapshot = html(&mut dom);
        assert!(!snapshot.contains("notice 1"));
        assert!(snapshot.contains("notice 2"));
    }
}
