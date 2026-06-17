use dioxus::prelude::*;
use wasm_bindgen::JsCast;

use crate::models::{ToastKind, ToastState};
use crate::net::api;

const IMPORT_INPUT_ID: &str = "canvas-import-input";

/// Backup / restore the whole canvas as a single `.tar.gz`. Export is a plain
/// authenticated download; import replaces all state and restarts Saturn.
#[component]
pub fn BackupSection() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut importing = use_signal(|| false);

    // Read the chosen file out of the hidden input, confirm the destructive
    // replace, then upload. On success Saturn restarts; we reload once it's
    // likely back so the imported state renders cleanly.
    let on_file_change = move |_evt: Event<FormData>| {
        if importing() {
            return;
        }
        let Some(file) = picked_file() else {
            return;
        };

        let confirmed = web_sys::window()
            .and_then(|w| {
                w.confirm_with_message(
                    "Import this canvas? This REPLACES all current agents, messages, \
                     integrations, and history, then restarts Saturn. This cannot be undone.",
                )
                .ok()
            })
            .unwrap_or(false);
        if !confirmed {
            clear_input();
            return;
        }

        importing.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::import_canvas(&file).await {
                Ok(()) => {
                    toasts.write().push(
                        ToastKind::Success,
                        "Import staged — Saturn is restarting, reconnecting…",
                    );
                    // Give the runtime time to exit + come back, then reload.
                    gloo_timers::future::TimeoutFuture::new(4_000).await;
                    if let Some(loc) = web_sys::window().map(|w| w.location()) {
                        let _ = loc.reload();
                    }
                }
                Err(e) => {
                    toasts
                        .write()
                        .push(ToastKind::Error, format!("Import failed: {e}"));
                    // `importing` is a local `use_signal` — its storage is gone
                    // if the modal was closed mid-upload. `try_write` avoids the
                    // post-await unmount panic; `toasts` is app-lifetime context.
                    if let Ok(mut flag) = importing.try_write() {
                        *flag = false;
                    }
                    clear_input();
                }
            }
        });
    };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Canvas Backup"
            }
            p {
                class: "text-xs text-gray-500",
                "Download your whole canvas as a file, or restore one. The file keeps your \
                 agents, integrations, and saved API keys; GitHub and webhook tokens are \
                 stripped — reconnect those after importing."
            }
            div {
                class: "flex items-center gap-2",
                a {
                    class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 no-underline",
                    href: "/api/v1/canvas/export",
                    download: "saturn-canvas.tar.gz",
                    "Export canvas"
                }
                button {
                    class: "text-xs px-3 py-1.5 bg-gray-800 hover:bg-gray-700 text-white rounded border border-gray-700 disabled:opacity-40 disabled:cursor-not-allowed",
                    disabled: importing(),
                    onclick: move |_| trigger_input(),
                    if importing() { "Importing…" } else { "Import canvas" }
                }
            }
            // Hidden picker — the styled button above triggers it.
            input {
                id: IMPORT_INPUT_ID,
                r#type: "file",
                accept: ".gz,.tgz,application/gzip,application/x-gzip",
                class: "hidden",
                onchange: on_file_change,
            }
        }
    }
}

fn import_input() -> Option<web_sys::HtmlInputElement> {
    web_sys::window()?
        .document()?
        .get_element_by_id(IMPORT_INPUT_ID)?
        .dyn_into()
        .ok()
}

fn trigger_input() {
    if let Some(input) = import_input() {
        input.click();
    }
}

fn picked_file() -> Option<web_sys::File> {
    import_input()?.files()?.get(0)
}

/// Reset the picker so re-selecting the same file fires `onchange` again.
fn clear_input() {
    if let Some(input) = import_input() {
        input.set_value("");
    }
}
