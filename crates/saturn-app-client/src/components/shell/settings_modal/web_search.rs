use dioxus::prelude::*;

use crate::helpers::errors::report_api_error;
use crate::models::{ToastKind, ToastState, WebSearchState};
use crate::net::api;

/// Strict provider list, mirroring the runtime's `SearchProvider` enum.
const SEARCH_PROVIDERS: &[(&str, &str)] = &[("tavily", "Tavily"), ("exa", "Exa")];

/// Refetch `GET /web-search` (authoritative after any mutation) and release
/// one pending slot so the SSE handler resumes its own refetches.
async fn refetch_and_release(mut web_search: Signal<WebSearchState>) {
    let fresh = api::fetch_web_search().await;
    let mut st = web_search.write();
    if let Ok(f) = fresh {
        st.status = f;
        st.loaded = true;
    }
    if st.pending > 0 {
        st.pending -= 1;
    }
}

#[component]
pub fn WebSearchSection() -> Element {
    let web_search = use_context::<Signal<WebSearchState>>();
    let mut toasts = use_context::<Signal<ToastState>>();

    // Fetch on modal open; SSE keeps it fresh afterwards. No reactive reads —
    // runs once per mount.
    use_effect(move || {
        let mut ws = web_search;
        wasm_bindgen_futures::spawn_local(async move {
            match api::fetch_web_search().await {
                Ok(fresh) => {
                    let mut st = ws.write();
                    st.status = fresh;
                    st.loaded = true;
                }
                Err(e) => report_api_error(&mut toasts, "Fetch web-search settings", &e),
            }
        });
    });

    let (status, loaded) = {
        let st = web_search.read();
        (st.status.clone(), st.loaded)
    };

    rsx! {
        div {
            class: "p-4 flex flex-col gap-3",
            h4 {
                class: "text-xs font-semibold uppercase tracking-wide text-gray-400",
                "Web Search"
            }
            p {
                class: "text-xs text-gray-500",
                "Provider behind the agents' search_web tool. The first provider with a key is used until you pick one."
            }
            if loaded {
                div {
                    class: "flex gap-2",
                    for (id, label) in SEARCH_PROVIDERS.iter().copied() {
                        SearchProviderButton {
                            key: "sel-{id}",
                            provider_id: id,
                            label,
                            keyed: status.provider(id).set,
                            is_selected: status.selected.as_deref() == Some(id),
                        }
                    }
                }
                for (id, label) in SEARCH_PROVIDERS.iter().copied() {
                    SearchKeyRow {
                        key: "key-{id}",
                        provider_id: id,
                        label,
                        keyed: status.provider(id).set,
                        removable: status.provider(id).removable,
                    }
                }
            } else {
                p { class: "text-xs text-mute", "Loading…" }
            }
        }
    }
}

#[component]
fn SearchProviderButton(
    provider_id: &'static str,
    label: &'static str,
    keyed: bool,
    is_selected: bool,
) -> Element {
    let mut web_search = use_context::<Signal<WebSearchState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut saving = use_signal(|| false);

    rsx! {
        button {
            class: "flex-1 text-xs px-3 py-1.5 rounded border transition-colors disabled:opacity-50 flex items-center justify-center gap-1",
            class: if is_selected { "border-gold text-gold bg-gold/10" } else { "border-gray-700 text-mute hover:text-cream hover:border-gray-600" },
            disabled: saving() || is_selected || !keyed,
            title: if keyed { "" } else { "Add a key first" },
            onclick: move |_| {
                if saving() { return; }
                saving.set(true);
                web_search.write().pending += 1;
                wasm_bindgen_futures::spawn_local(async move {
                    if let Err(e) = api::select_web_search_provider(provider_id).await {
                        report_api_error(&mut toasts, "Select search provider", &e);
                    }
                    refetch_and_release(web_search).await;
                    // Local signal dies if the modal unmounts mid-save.
                    if let Ok(mut s) = saving.try_write() {
                        *s = false;
                    }
                });
            },
            "{label}"
            if saving() {
                span { class: "inline-block animate-spin", title: "Saving…", "⟳" }
            }
        }
    }
}

#[component]
fn SearchKeyRow(
    provider_id: &'static str,
    label: &'static str,
    keyed: bool,
    removable: bool,
) -> Element {
    let mut web_search = use_context::<Signal<WebSearchState>>();
    let mut toasts = use_context::<Signal<ToastState>>();
    let mut key_input = use_signal(String::new);
    let mut saving = use_signal(|| false);
    let mut removing = use_signal(|| false);
    let mut confirm_remove = use_signal(|| false);
    let mut error_msg = use_signal(|| None::<String>);

    let mut do_save = move || {
        if saving() {
            return;
        }
        let value = key_input.read().trim().to_string();
        if value.is_empty() {
            error_msg.set(Some("Paste a key first.".into()));
            return;
        }
        saving.set(true);
        error_msg.set(None);
        let verb = if keyed { "updated" } else { "saved" };
        web_search.write().pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            match api::set_web_search_key(provider_id, &value).await {
                Ok(()) => {
                    // Local signals die if the modal unmounts mid-save; try_write.
                    if let Ok(mut k) = key_input.try_write() {
                        *k = String::new();
                    }
                    toasts
                        .write()
                        .push(ToastKind::Success, format!("{label} search key {verb}"));
                }
                Err(e) => {
                    web_sys::console::warn_1(&format!("set_web_search_key failed: {e}").into());
                    if let Ok(mut em) = error_msg.try_write() {
                        *em = Some("Couldn't save — try again.".into());
                    }
                }
            }
            refetch_and_release(web_search).await;
            if let Ok(mut s) = saving.try_write() {
                *s = false;
            }
        });
    };

    let on_remove = move |_| {
        if removing() {
            return;
        }
        if !confirm_remove() {
            confirm_remove.set(true);
            return;
        }
        confirm_remove.set(false);
        removing.set(true);
        web_search.write().pending += 1;
        wasm_bindgen_futures::spawn_local(async move {
            match api::delete_web_search_key(provider_id).await {
                Ok(()) => toasts
                    .write()
                    .push(ToastKind::Success, format!("{label} search key removed")),
                Err(e) => report_api_error(&mut toasts, "Remove search key", &e),
            }
            refetch_and_release(web_search).await;
            if let Ok(mut r) = removing.try_write() {
                *r = false;
            }
        });
    };

    rsx! {
        div {
            class: "flex flex-col gap-1.5",
            div {
                class: "flex items-center justify-between",
                div {
                    class: "flex items-center gap-2",
                    span { class: if keyed { "text-gold text-[9px]" } else { "text-gray-600 text-[9px]" }, "●" }
                    span { class: "text-xs text-cream", "{label}" }
                    if keyed && !removable {
                        span { class: "text-[10px] text-gray-500", "key from server config" }
                    }
                }
                if removable {
                    button {
                        class: "text-[11px] px-2 py-0.5 rounded text-rose-300 hover:text-rose-200 hover:bg-rose-900/40 disabled:opacity-50",
                        disabled: removing(),
                        onclick: on_remove,
                        // Abandoned confirm shouldn't arm a later single click.
                        onmouseleave: move |_| confirm_remove.set(false),
                        if removing() { "Removing…" } else if confirm_remove() { "Confirm remove?" } else { "Remove key" }
                    }
                }
            }
            div {
                class: "flex gap-2",
                input {
                    r#type: "password",
                    autocomplete: "off",
                    spellcheck: "false",
                    placeholder: "Paste {label} API key…",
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
    }
}
