//! Bottom-right toast stack: visible ~5s, then fades out (also via manual ×).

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
    // Opacity-transition flag: false while visible, true once fade begins.
    let mut exiting = use_signal(|| false);

    // Fade at VISIBLE_MS, then remove after the fade finishes. try_write
    // since the item may already be unmounted (e.g. closed manually).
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

    // Manual close: fade first, remove after transition so × animates out too.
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
        // emerald-800 (not 900 — too dark against Info's gray-800, reads neutral).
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
