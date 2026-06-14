use dioxus::prelude::*;

use crate::components::shell::AddProviderModal;
use crate::helpers::errors::report_api_error;
use crate::helpers::format::truncate_text;
use crate::models::{CustomProvider, ToastKind, ToastState};
use crate::net::api;

// ============================================================================
// Custom providers — user-registered OpenAI-compatible endpoints. Distinct from
// the BYOK "API Keys" section above: a separate Saturn store, its own key,
// never surfaced in `/provider-keys`. List is fetched lazily on Settings open
// and refetched after each mutation; the spawn picker stays fresh via the
// `models.updated` SSE handler.
// ============================================================================

#[component]
pub fn CustomProvidersSection() -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut providers = use_signal(Vec::<CustomProvider>::new);
    let mut loaded = use_signal(|| false);
    let mut reload = use_signal(|| 0u32);
    let mut show_add = use_signal(|| false);

    use_effect(move || {
        // Read `reload` inside the closure so a bump re-runs the fetch.
        let _ = reload();
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_custom_providers().await {
                Ok(list) => {
                    if let Ok(mut p) = providers.try_write() {
                        *p = list;
                    }
                }
                Err(e) => report_api_error(&mut toasts, "Fetch custom providers", &e),
            }
            if let Ok(mut l) = loaded.try_write() {
                *l = true;
            }
        });
    });

    let list = providers.read().clone();
    let is_loaded = loaded();

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            div {
                class: "flex items-center justify-between gap-2",
                h4 {
                    class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                    "Custom Providers"
                }
                button {
                    class: "text-[11px] px-2 py-0.5 rounded border border-gold/50 text-gold hover:bg-gold/10",
                    onclick: move |_| show_add.set(true),
                    "+ Add provider"
                }
            }
            p {
                class: "text-xs text-gray-500",
                "OpenAI-compatible endpoints (OpenCode, OpenRouter, self-hosted, …). Each keeps its own key, separate from the API keys above."
            }
            if !is_loaded {
                p { class: "text-[11px] text-gray-600", "Loading…" }
            } else if list.is_empty() {
                p { class: "text-[11px] text-gray-600", "None yet. Add one to dispatch agents to its models." }
            } else {
                div {
                    class: "flex flex-col gap-2",
                    for p in list.iter() {
                        CustomProviderRow {
                            key: "{p.id}",
                            provider: p.clone(),
                            on_changed: move |_| { reload += 1; },
                        }
                    }
                }
            }
            if show_add() {
                AddProviderModal {
                    on_close: move |_| show_add.set(false),
                    on_saved: move |_| {
                        show_add.set(false);
                        reload += 1;
                    },
                }
            }
        }
    }
}

#[component]
fn CustomProviderRow(provider: CustomProvider, on_changed: EventHandler<()>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut removing = use_signal(|| false);

    let pid = provider.id.clone();
    let pname = provider.display_name.clone();
    let on_remove = move |_| {
        if removing() {
            return;
        }
        let msg = format!(
            "Remove provider “{pname}”? Its models leave the picker and agents pinned to them will error on the next dispatch."
        );
        let confirmed = web_sys::window()
            .and_then(|w| w.confirm_with_message(&msg).ok())
            .unwrap_or(false);
        if !confirmed {
            return;
        }
        removing.set(true);
        let pid = pid.clone();
        let pname = pname.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_custom_provider(&pid).await {
                Ok(()) => {
                    toasts
                        .write()
                        .push(ToastKind::Info, format!("Removed “{pname}”"));
                    on_changed.call(());
                }
                Err(e) => report_api_error(&mut toasts, "Remove custom provider", e),
            }
            if let Ok(mut r) = removing.try_write() {
                *r = false;
            }
        });
    };

    rsx! {
        div {
            class: "flex flex-col gap-1.5 px-2 py-1.5 bg-gray-800/40 border border-gray-800 rounded",
            div {
                class: "flex items-center justify-between gap-2",
                div {
                    class: "flex items-center gap-2 min-w-0",
                    span {
                        class: if provider.has_key { "w-1.5 h-1.5 rounded-full bg-emerald-400 flex-shrink-0" } else { "w-1.5 h-1.5 rounded-full bg-amber-400 flex-shrink-0" },
                        title: if provider.has_key { "Key set" } else { "No key" },
                    }
                    span { class: "text-cream text-xs truncate", "{provider.display_name}" }
                    span { class: "text-[10px] text-gray-600 truncate", "{truncate_text(&provider.base_url, 32)}" }
                }
                button {
                    class: "text-[11px] px-2 py-0.5 rounded text-rose-300 hover:text-rose-200 hover:bg-rose-900/40 disabled:opacity-50 flex-shrink-0",
                    disabled: removing(),
                    onclick: on_remove,
                    if removing() { "Removing…" } else { "Remove" }
                }
            }
            if provider.models.is_empty() {
                span { class: "text-[10px] text-amber-400/70", "No models — remove and re-add to attach some." }
            } else {
                div {
                    class: "flex flex-wrap gap-1",
                    for m in provider.models.iter() {
                        CustomModelChip {
                            key: "{m.id}",
                            model_pk: m.id.clone(),
                            label: m.display_label.clone(),
                            on_changed,
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn CustomModelChip(model_pk: String, label: String, on_changed: EventHandler<()>) -> Element {
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut removing = use_signal(|| false);

    let on_delete = move |_| {
        if removing() {
            return;
        }
        removing.set(true);
        let model_pk = model_pk.clone();
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_custom_model(&model_pk).await {
                Ok(()) => on_changed.call(()),
                Err(e) => report_api_error(&mut toasts, "Remove custom model", e),
            }
            if let Ok(mut r) = removing.try_write() {
                *r = false;
            }
        });
    };

    rsx! {
        span {
            class: "inline-flex items-center gap-1 text-[10px] text-mute bg-gray-800/60 border border-gray-700 rounded px-1.5 py-0.5",
            span { class: "font-mono truncate max-w-[140px]", "{label}" }
            button {
                class: "text-rose-300/80 hover:text-rose-200 disabled:opacity-50 leading-none",
                disabled: removing(),
                onclick: on_delete,
                "\u{00d7}"
            }
        }
    }
}
