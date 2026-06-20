//! Bottom-right toast stack. Stays visible ~5s, then fades out before it's
//! removed from the stack; manual × triggers the same fade.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::models::{Toast, ToastKind, ToastState};

/// How long a toast stays fully visible before the fade-out begins.
const VISIBLE_MS: f64 = 5000.0;
/// Fade-out duration; must match the `duration-300` transition on the toast.
const FADE_MS: f64 = 300.0;

#[component]
pub fn Toasts() -> Element {
    let toasts = use_context::<Signal<ToastState>>();
    let list: Vec<Toast> = toasts.read().toasts.clone();

    rsx! {
        div {
            class: "fixed bottom-12 right-4 z-[10001] flex flex-col gap-2 items-end pointer-events-none",
            for toast in list.iter() {
                ToastItem { toast: toast.clone(), key: "{toast.id}" }
            }
        }
    }
}

#[component]
fn ToastItem(toast: Toast) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let toast_id = toast.id;
    // Drives the opacity transition: false while visible, true once the
    // fade-out has begun (set just before the toast leaves the stack).
    let mut exiting = use_signal(|| false);

    // Schedule the timed fade-out: flip `exiting` after VISIBLE_MS so the
    // opacity transition plays, then drop the toast from the stack once the
    // fade has finished. `try_write` because the item may unmount first (e.g.
    // the user closed it manually).
    use_hook(move || {
        let Some(win) = web_sys::window() else {
            return;
        };
        let fade = wasm_bindgen::closure::Closure::once(move || {
            if let Ok(mut e) = exiting.try_write() {
                *e = true;
            }
        });
        let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
            fade.as_ref().unchecked_ref(),
            VISIBLE_MS as i32,
        );
        fade.forget();

        let remove = wasm_bindgen::closure::Closure::once(move || {
            toasts.write().remove(toast_id);
        });
        let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
            remove.as_ref().unchecked_ref(),
            (VISIBLE_MS + FADE_MS) as i32,
        );
        remove.forget();
    });

    // Manual close: fade first, then remove after the transition so the × also
    // animates out instead of snapping away.
    let dismiss = move |_| {
        exiting.set(true);
        let Some(win) = web_sys::window() else {
            return;
        };
        let remove = wasm_bindgen::closure::Closure::once(move || {
            toasts.write().remove(toast_id);
        });
        let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
            remove.as_ref().unchecked_ref(),
            FADE_MS as i32,
        );
        remove.forget();
    };

    let (bg, border, icon) = match toast.kind {
        ToastKind::Info => ("bg-gray-800", "border-gray-600", "ℹ"),
        // emerald-800 (not 900) — 900 reads near-black against the Info
        // toast's gray-800 surface, making the success state hard to
        // distinguish from a neutral toast at a glance.
        ToastKind::Success => ("bg-emerald-800", "border-emerald-600", "✓"),
        ToastKind::Error => ("bg-rose-900", "border-rose-600", "✕"),
    };

    rsx! {
        div {
            class: "{bg} {border} border rounded-lg shadow-xl px-4 py-3 min-w-[280px] max-w-[420px] pointer-events-auto flex items-start gap-3 animate-[slide-in_150ms_ease-out] transition-opacity duration-300 ease-out",
            class: if exiting() { "opacity-0" } else { "opacity-100" },
            span {
                class: "text-sm font-bold flex-shrink-0",
                "{icon}"
            }
            span {
                class: "flex-1 text-sm text-gray-100",
                "{toast.message}"
            }
            button {
                class: "text-gray-400 hover:text-gray-100 text-xs flex-shrink-0",
                onclick: dismiss,
                "×"
            }
        }
    }
}
