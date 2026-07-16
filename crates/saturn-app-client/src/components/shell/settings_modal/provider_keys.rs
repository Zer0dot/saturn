use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::helpers::provider_models::{label_for, PROVIDERS};
use crate::models::{ModelsState, ProviderKeysState, ToastKind, ToastState};
use crate::net::api;

#[component]
pub fn ProviderKeysSection() -> Element {
    let provider_keys = use_context::<Signal<ProviderKeysState>>();
    let models = use_context::<Signal<ModelsState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    let mut selected_provider = use_signal(|| PROVIDERS[0].id.to_string());
    let mut key_input = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    let summary = provider_keys.read().summary.clone();
    let any_set = summary.any_set();

    let mut do_save = move || {
        if saving() {
            return;
        }
        let value = key_input.read().trim().to_string();
        if value.is_empty() {
            error_msg.set(Some("Paste a key first.".into()));
            return;
        }
        let provider = selected_provider.read().clone();
        // Snapshot old state first — server UPSERTs return 204 either way,
        // so this is the only way to tell updated vs saved.
        let was_set = provider_keys.read().summary.get(&provider);
        saving.set(true);
        error_msg.set(None);
        // Local signals die if the modal unmounts mid-save; use try_write(),
        // not .set(), to avoid a panic. `toasts` is context, .write() is safe.
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_provider_key(&provider, &value).await {
                Ok(()) => {
                    if let Ok(mut k) = key_input.try_write() {
                        *k = String::new();
                    }
                    let verb = if was_set { "updated" } else { "saved" };
                    toasts.write().push(
                        ToastKind::Success,
                        format!("{} key {verb}", label_for(&provider)),
                    );
                }
                Err(e) => {
                    // error_msg is user-facing; log the raw wire error to console.
                    web_sys::console::warn_1(&format!("set_provider_key failed: {e}").into());
                    if let Ok(mut em) = error_msg.try_write() {
                        *em = Some(friendly_byok_error(&e));
                    }
                }
            }
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "API Keys"
            }
            p {
                class: "text-xs text-gray-500",
                "Saturn calls LLMs with your keys. Encrypted at rest, never echoed back."
            }
            div {
                class: "flex flex-col gap-2",
                div {
                    class: "flex gap-2",
                    select {
                        class: "flex-shrink-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 focus:outline-none focus:border-gold",
                        value: "{selected_provider.read()}",
                        onchange: move |evt| selected_provider.set(evt.value()),
                        for p in PROVIDERS {
                            option { value: "{p.id}", "{p.label}" }
                        }
                    }
                    input {
                        r#type: "password",
                        autocomplete: "off",
                        spellcheck: "false",
                        placeholder: "Paste API key…",
                        class: "flex-1 min-w-0 bg-gray-800 border border-gray-700 text-cream text-xs rounded px-2 py-1.5 font-mono focus:outline-none focus:border-gold",
                        value: "{key_input.read()}",
                        oninput: move |evt| key_input.set(evt.value()),
                        onkeydown: move |evt: KeyboardEvent| {
                            if evt.key() == Key::Enter {
                                evt.prevent_default();
                                do_save();
                            }
                        },
                    }
                    button {
                        class: "text-xs px-3 py-1.5 rounded font-medium disabled:opacity-50 flex-shrink-0",
                        class: if saving() { "text-mute/60 border border-gray-700 bg-transparent" } else { "text-bg bg-gold hover:bg-amber" },
                        disabled: saving(),
                        onclick: move |_| do_save(),
                        if saving() { "Saving…" } else { "Save" }
                    }
                }
                if let Some(ref err) = *error_msg.read() {
                    p { class: "text-xs text-red-400", "{err}" }
                }
            }
            if any_set {
                div {
                    class: "flex flex-col gap-1.5 pt-1",
                    for p in PROVIDERS.iter().filter(|p| summary.get(p.id)) {
                        ProviderKeyRow { provider_id: p.id, provider_label: p.label }
                    }
                }
            // A dispatchable custom provider keeps agents working keyless here.
            } else if !models.read().any_dispatchable() {
                p {
                    class: "text-[11px] text-amber-400/80 pt-1",
                    "No keys set. Agents will error on dispatch until you add one."
                }
            }
        }
    }
}

#[component]
fn ProviderKeyRow(provider_id: &'static str, provider_label: &'static str) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut removing = use_signal(|| false);

    let on_remove = move |_| {
        if removing() {
            return;
        }
        let msg = format!(
            "Remove the {provider_label} API key? Agents using {provider_label} models will error on the next dispatch."
        );
        let confirmed = web_sys::window()
            .and_then(|w| w.confirm_with_message(&msg).ok())
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        removing.set(true);
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_provider_key(provider_id).await {
                Ok(()) => toasts
                    .write()
                    .push(ToastKind::Info, format!("{provider_label} key removed")),
                Err(e) => report_api_error(&mut toasts, "Remove provider key", e),
            }
            // try_write — row may be unmounted by SSE re-render when any_set flips.
            if let Ok(mut r) = removing.try_write() {
                *r = false;
            }
        });
    };

    rsx! {
        div {
            class: "flex items-center justify-between gap-2 text-xs px-2 py-1.5 bg-gray-800/40 border border-gray-800 rounded",
            div {
                class: "flex items-center gap-2 min-w-0",
                span {
                    class: "w-1.5 h-1.5 rounded-full bg-emerald-400 flex-shrink-0",
                }
                span { class: "text-cream truncate", "{provider_label}" }
            }
            button {
                class: "text-[11px] px-2 py-0.5 rounded text-rose-300 hover:text-rose-200 hover:bg-rose-900/40 disabled:opacity-50",
                disabled: removing(),
                onclick: on_remove,
                if removing() { "Removing…" } else { "Remove" }
            }
        }
    }
}

/// Maps BYOK endpoint error strings to a user-readable line; unrecognized
/// errors (401, 5xx, network) collapse to a generic retry prompt.
fn friendly_byok_error(err: &str) -> String {
    if err.contains("empty_value") {
        "Empty value rejected — paste an actual key.".into()
    } else if err.contains("invalid_provider") {
        "Saturn doesn't recognize that provider.".into()
    } else if err.contains("returned 401") {
        "Session expired — refresh the page and sign in again.".into()
    } else {
        "Couldn't save — try again.".into()
    }
}
