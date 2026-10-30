//! Shared toast deadlines stay at the root; the visible stack follows native dialogs.

use dioxus::prelude::*;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;

use crate::models::{Toast, ToastKind, ToastState};
use saturn_app_client::ui::DialogNotificationHost;

/// How long a toast stays fully visible before the fade-out begins.
const VISIBLE_MS: f64 = 5000.0;
/// Fade-out duration; must match the `duration-300` transition on the toast.
const FADE_MS: f64 = 300.0;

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
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (delay_ms, action);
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
            class: "fixed bottom-12 right-4 z-[10001] flex flex-col gap-2 items-end pointer-events-none",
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
    let mut toasts = use_context::<Signal<ToastState>>();
    let toast_id = toast.id;
    let exiting = toasts.read().is_exiting(toast_id);
    let dismiss = move |_| {
        if !toasts.write().begin_exit(toast_id) {
            return;
        }
        later(FADE_MS as i32, move || {
            if let Ok(mut state) = toasts.try_write() {
                state.remove(toast_id);
            }
        });
    };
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
            span { class: "flex-1 text-sm text-gray-100", style: "min-width: 0; overflow-wrap: anywhere;", "{toast.message}" }
            button {
                class: "text-gray-400 hover:text-gray-100 text-xs flex-shrink-0",
                onclick: dismiss,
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

    thread_local! {
        static STATE: Cell<Option<Signal<ToastState>>> = const { Cell::new(None) };
        static BRIDGE: Cell<Option<DialogNotificationHost>> = const { Cell::new(None) };
        static MOUNTS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }
    pub(super) fn mounted(id: u64) {
        MOUNTS.with(|mounts| mounts.borrow_mut().push(id));
    }
    fn root() -> Element {
        let state = use_context_provider(|| {
            let mut state = ToastState::default();
            for id in [1, 2] {
                state.toasts.push(Toast {
                    id,
                    kind: ToastKind::Success,
                    message: format!("notice {id}"),
                    created_at: id as f64,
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
