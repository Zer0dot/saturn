//! Bottom-right toast stack. Auto-dismisses after 5s; manual × to close.

use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::models::{Toast, ToastKind, ToastState};

const AUTO_DISMISS_MS: f64 = 5000.0;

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

    // Auto-dismiss timer
    use_hook(move || {
        let cb = wasm_bindgen::closure::Closure::once(move || {
            toasts.write().remove(toast_id);
        });
        if let Some(win) = web_sys::window() {
            let _ = win.set_timeout_with_callback_and_timeout_and_arguments_0(
                cb.as_ref().unchecked_ref(),
                AUTO_DISMISS_MS as i32,
            );
        }
        cb.forget();
    });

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
            class: "{bg} {border} border rounded-lg shadow-xl px-4 py-3 min-w-[280px] max-w-[420px] pointer-events-auto flex items-start gap-3 animate-[slide-in_150ms_ease-out]",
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
                onclick: move |_| { toasts.write().remove(toast_id); },
                "×"
            }
        }
    }
}
